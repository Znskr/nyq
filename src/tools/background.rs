//! Background shell processes: `bash` with `run_in_background` starts one and
//! returns its id; `bash_output` returns what it printed since the last read
//! plus its status; `process_write` sends it input (when started with
//! `interactive`); `process_wait` blocks until its output matches, a port
//! opens, or it exits; `kill_shell` stops it. Output is kept in memory (the
//! last [`BUF_CAP`] bytes per process), a dev-server URL it prints is noted,
//! and every process is killed when nyq exits.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::bash::{
    exit_note, finish_pumps, kill_group, reap_leftovers, render_output, spawn, terminate, WinJob,
    GRACE,
};
use super::{Registry, Tool, ToolCtx, ToolOutput};
use crate::types::ToolSpec;

/// Output kept per process; older bytes are dropped (and reported as such).
/// Storage is a lazily allocated, grow-on-demand ring: a process that prints
/// one byte does not retain the whole per-process cap.
const BUF_CAP: usize = 1024 * 1024;
/// Running processes accepted by default. `NYQ_BACKGROUND_MAX_PROCS` overrides
/// this for operators who need a smaller or larger fixed process budget.
const DEFAULT_MAX_LIVE: usize = 16;
/// Total table entries, including finished processes awaiting retrieval.
/// `NYQ_BACKGROUND_MAX_ENTRIES` overrides this fixed memory bound.
const DEFAULT_MAX_ENTRIES: usize = 256;
/// Retained output across the whole table. The default matches the worst case
/// of the per-process and process-count caps; operators can lower it with
/// `NYQ_BACKGROUND_MAX_OUTPUT_BYTES`.
const DEFAULT_OUTPUT_CAP: usize = BUF_CAP * DEFAULT_MAX_LIVE;
/// Only a bounded copy of the command is retained for display. Execution uses
/// the caller's original string; this cap keeps padding out of long-lived memory.
const COMMAND_KEEP: usize = 4096;
/// A finished process whose output has all been read is dropped after this.
const DONE_KEEP: Duration = Duration::from_secs(60);
/// Memory-pressure eviction keeps at least this tail of each process's output.
/// The per-entry minimum makes the aggregate output cap soft by at most
/// `max_entries * OUTPUT_TAIL_KEEP`, but prevents a noisy producer from
/// erasing every byte of a small victim.
const OUTPUT_TAIL_KEEP: usize = 4096;
/// A finished process nobody reads is still reaped, just more slowly, so the
/// table cannot accrete dead entries for the lifetime of a long session.
const DONE_UNREAD_KEEP: Duration = Duration::from_secs(10 * 60);
const WAIT_DEFAULT: u64 = 30;
const WAIT_MAX: u64 = 600;
const POLL: Duration = Duration::from_millis(100);
/// How long `process_write` lets the process answer before reading its output.
const WRITE_SETTLE: Duration = Duration::from_millis(300);

#[derive(Clone, Debug, PartialEq)]
enum State {
    Running,
    /// Exited on its own; `None` when it ended cleanly, else the exit note.
    Exited(Option<String>),
    Killed,
    Failed(String),
}

/// Bounded ring for one process's retained output. The backing allocation is
/// lazy and grows only when output arrives; when enough prefix bytes are
/// evicted it is compacted again so retained memory stays proportional to the
/// surviving output rather than to the fixed per-process cap.
struct OutputRing {
    /// Backing storage. Its length is the currently allocated ring capacity,
    /// which is zero until output arrives and never exceeds `capacity`.
    storage: Vec<u8>,
    /// Maximum logical capacity (`BUF_CAP` in production).
    capacity: usize,
    head: usize,
    len: usize,
}

impl OutputRing {
    fn new(capacity: usize) -> Self {
        Self {
            storage: Vec::new(),
            capacity,
            head: 0,
            len: 0,
        }
    }

    fn len(&self) -> usize {
        self.len
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Bytes of heap storage retained for this output. This is the memory
    /// charged to the table-wide budget, not merely the logical byte count.
    fn allocated_bytes(&self) -> usize {
        self.storage.capacity()
    }

    /// Copy the logical bytes into the start of a fresh allocation. Growth is
    /// geometric enough to avoid copying on every byte, but capped by need and
    /// by the configured maximum.
    fn ensure_allocated(&mut self, needed: usize) {
        let current = self.storage.len();
        if needed <= current {
            return;
        }
        let grown = current.saturating_mul(2).max(64);
        let new_capacity = needed.max(grown).min(self.capacity);
        let mut storage = vec![0; new_capacity];
        for (i, slot) in storage.iter_mut().enumerate().take(self.len) {
            *slot = self.storage[(self.head + i) % current];
        }
        self.storage = storage;
        self.head = 0;
    }

    /// Release excess storage once the live bytes are sparse in the current
    /// allocation. Empty rings release all storage immediately.
    fn release_sparse_storage(&mut self) {
        let current = self.storage.len();
        if self.len == 0 {
            self.head = 0;
            self.storage = Vec::new();
            return;
        }
        if current <= 1024 || self.len.saturating_mul(4) > current {
            return;
        }
        let new_capacity = self.len.next_power_of_two().max(64).min(self.capacity);
        if new_capacity >= current {
            return;
        }
        let mut storage = vec![0; new_capacity];
        for (i, slot) in storage.iter_mut().enumerate().take(self.len) {
            *slot = self.storage[(self.head + i) % current];
        }
        self.storage = storage;
        self.head = 0;
    }

    /// Append bytes, returning how many stream bytes were evicted or skipped
    /// from the front. A chunk larger than the ring keeps only its tail.
    fn push(&mut self, chunk: &[u8]) -> usize {
        let capacity = self.capacity;
        if chunk.is_empty() {
            return 0;
        }
        if capacity == 0 {
            return chunk.len();
        }
        if chunk.len() >= capacity {
            let dropped = self.len + (chunk.len() - capacity);
            self.ensure_allocated(capacity);
            self.storage[..capacity].copy_from_slice(&chunk[chunk.len() - capacity..]);
            self.head = 0;
            self.len = capacity;
            return dropped;
        }
        let final_len = self.len + chunk.len();
        self.ensure_allocated(final_len.min(capacity));
        let overflow = final_len.saturating_sub(capacity);
        if overflow > 0 {
            self.head = (self.head + overflow) % self.storage.len();
            self.len -= overflow;
        }
        let mut at = (self.head + self.len) % self.storage.len();
        for byte in chunk {
            self.storage[at] = *byte;
            at = (at + 1) % self.storage.len();
        }
        self.len += chunk.len();
        overflow
    }

    fn drop_front(&mut self, n: usize) -> usize {
        let n = n.min(self.len);
        if n > 0 {
            self.head = (self.head + n) % self.storage.len();
            self.len -= n;
        }
        self.release_sparse_storage();
        n
    }

    /// Compact the backing storage to approximately the live byte count. This
    /// is stronger than sparse-release heuristic: budget eviction must return
    /// memory, not merely advance the logical head.
    fn compact_to_fit(&mut self) {
        if self.len == 0 {
            self.head = 0;
            self.storage = Vec::new();
            return;
        }
        let new_capacity = self.len.next_power_of_two().max(64).min(self.capacity);
        if new_capacity >= self.storage.len() {
            return;
        }
        let bytes = self.bytes();
        let mut storage = vec![0; new_capacity];
        storage[..self.len].copy_from_slice(&bytes);
        self.storage = storage;
        self.head = 0;
    }

    /// Ordered newest view of the retained bytes. Callers need owned bytes:
    /// the point of a ring is that the logical prefix can straddle the end of
    /// its backing storage, so there is not always one contiguous slice.
    fn bytes(&self) -> Vec<u8> {
        if self.len == 0 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.len);
        for i in 0..self.len {
            out.push(self.storage[(self.head + i) % self.storage.len()]);
        }
        out
    }

    fn tail(&self, n: usize) -> Vec<u8> {
        let keep = n.min(self.len);
        self.bytes().split_off(self.len - keep)
    }
}

struct Proc {
    id: u32,
    command: String,
    cwd: PathBuf,
    /// The dev-server URL it printed, if any.
    url: Option<String>,
    /// Open stdin for `process_write` (interactive processes only).
    stdin: Option<Arc<tokio::sync::Mutex<tokio::process::ChildStdin>>>,
    started: Instant,
    ended: Option<Instant>,
    state: State,
    pid: u32,
    job: Option<Arc<WinJob>>,
    kill_requested: bool,
    buf: OutputRing,
    /// Absolute offset of the ring buffer's front byte (bytes dropped from
    /// the front).
    base: u64,
    /// Absolute offset up to which `bash_output` has returned output.
    read: u64,
}

impl Proc {
    fn push(&mut self, chunk: &[u8]) {
        if self.url.is_none() {
            // Look a little before the chunk too, in case a URL was split.
            let mut window = self.buf.tail(256);
            window.extend_from_slice(chunk);
            self.url = server_url(&String::from_utf8_lossy(&window));
        }
        let dropped = self.buf.push(chunk);
        self.base += dropped as u64;
    }

    /// Drop `n` bytes from the front of the ring, returning how many were
    /// actually dropped. `base` is the absolute-stream accounting that lets a
    /// later read explain the gap.
    fn drop_front(&mut self, n: usize) -> usize {
        let n = self.buf.drop_front(n);
        self.base += n as u64;
        n
    }

    /// Bytes already returned by `bash_output` do not need memory for the
    /// unread-output contract. They are the first candidates when the global
    /// output budget is tight. This advances `read` together with `base`, so
    /// dropping them is not misreported as unread data loss.
    fn discard_read_prefix(&mut self) -> usize {
        let end = self.base + self.buf.len() as u64;
        let read_len = self.read.clamp(self.base, end).saturating_sub(self.base) as usize;
        self.drop_front(read_len)
    }

    fn bytes(&self) -> Vec<u8> {
        self.buf.bytes()
    }

    fn runtime(&self) -> Duration {
        self.ended
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(self.started)
    }

    fn status(&self) -> String {
        let t = duration(self.runtime());
        match &self.state {
            State::Running if self.url.is_some() => format!(
                "running for {t}, serving {}",
                self.url.as_deref().unwrap_or("")
            ),
            State::Running => format!("running for {t}"),
            State::Exited(None) => format!("exited with code 0 after {t}"),
            State::Exited(Some(note)) => format!("exited ({note}) after {t}"),
            State::Killed => format!("killed after {t}"),
            State::Failed(e) => format!("failed: {e}"),
        }
    }

    fn short_state(&self) -> String {
        match &self.state {
            State::Running => "running".into(),
            State::Exited(None) => "exit 0".into(),
            State::Exited(Some(note)) => note.replace("exit code ", "exit "),
            State::Killed => "killed".into(),
            State::Failed(_) => "failed".into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Limits {
    max_live: usize,
    max_entries: usize,
    max_output_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_live: DEFAULT_MAX_LIVE,
            max_entries: DEFAULT_MAX_ENTRIES,
            max_output_bytes: DEFAULT_OUTPUT_CAP,
        }
    }
}

fn positive_or(value: Option<String>, default: usize) -> usize {
    value
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(default)
}

fn limits() -> Limits {
    let defaults = Limits::default();
    Limits {
        max_live: positive_or(
            std::env::var("NYQ_BACKGROUND_MAX_PROCS").ok(),
            defaults.max_live,
        ),
        max_entries: positive_or(
            std::env::var("NYQ_BACKGROUND_MAX_ENTRIES").ok(),
            defaults.max_entries,
        ),
        max_output_bytes: positive_or(
            std::env::var("NYQ_BACKGROUND_MAX_OUTPUT_BYTES").ok(),
            defaults.max_output_bytes,
        ),
    }
}

#[derive(Default)]
struct Table {
    procs: Vec<Proc>,
    next: u32,
}

impl Table {
    fn live(&self) -> usize {
        self.procs
            .iter()
            .filter(|p| p.state == State::Running)
            .count()
    }

    /// Heap bytes retained for process output. Rings grow on demand, so this
    /// is deliberately their allocated storage rather than their logical fill.
    fn output_bytes(&self) -> usize {
        self.procs.iter().map(|p| p.buf.allocated_bytes()).sum()
    }

    fn admission_error(&self, limits: Limits) -> Option<String> {
        let live = self.live();
        if live >= limits.max_live {
            return Some(format!(
                "background process limit reached ({live}/{} running). Stop one with kill_shell or wait for it to exit before starting another",
                limits.max_live
            ));
        }
        if self.procs.len() >= limits.max_entries {
            return Some(format!(
                "background process table limit reached ({}/{} entries). Read or forget finished processes, or use /reset before starting another",
                self.procs.len(),
                limits.max_entries
            ));
        }
        let output = self.output_bytes();
        if output >= limits.max_output_bytes {
            return Some(format!(
                "background output memory limit reached ({output}/{} bytes across processes). Read output with bash_output, stop processes with kill_shell, or use /reset before starting another",
                limits.max_output_bytes
            ));
        }
        None
    }

    /// Allocate an id without ever reusing one still present in the table.
    /// Zero is skipped so `0` remains visibly invalid in user-facing input.
    fn allocate_id(&mut self) -> Option<u32> {
        let start = self.next;
        loop {
            self.next = self.next.wrapping_add(1);
            if self.next == start {
                return None;
            }
            if self.next == 0 {
                continue;
            }
            if !self.procs.iter().any(|p| p.id == self.next) {
                return Some(self.next);
            }
        }
    }
}

/// Each conversation has its own processes: another one can neither read nor
/// stop them, and closing it stops only its own.
static TABLE: crate::instance::PerInstance<Mutex<Table>> =
    crate::instance::PerInstance::new(Default::default);

fn table() -> std::sync::MutexGuard<'static, Table> {
    TABLE.get().lock().unwrap_or_else(|e| e.into_inner())
}

fn with_proc<T>(id: u32, f: impl FnOnce(&mut Proc) -> T) -> Option<T> {
    let mut t = table();
    compact_finished(&mut t);
    t.procs.iter_mut().find(|p| p.id == id).map(f)
}

fn fully_read(p: &Proc) -> bool {
    p.read >= p.base + p.buf.len() as u64
}

fn reap_finished(p: &Proc, now: Instant) -> bool {
    let Some(ended) = p.ended else {
        return false;
    };
    let keep = if fully_read(p) {
        DONE_KEEP
    } else {
        DONE_UNREAD_KEEP
    };
    now.saturating_duration_since(ended) >= keep
}

/// Drop dead entries after their bounded retention interval. Fully read
/// entries go quickly; unread entries still go eventually rather than acting
/// as permanent memory and table-entry storage.
fn compact_finished(table: &mut Table) {
    let now = Instant::now();
    table.procs.retain(|p| !reap_finished(p, now));
}

/// Make room for one new entry without ever exceeding the total-entry bound.
/// Finished entries are the only eviction candidates; running processes are
/// governed by the separate live-process limit.
fn evict_finished_for_entry_budget(table: &mut Table, limits: Limits) {
    while table.procs.len() >= limits.max_entries {
        let Some(index) = table.procs.iter().position(|p| p.state != State::Running) else {
            break;
        };
        table.procs.remove(index);
    }
}

fn evict_buffer_preserving_tail(p: &mut Proc) {
    let keep = OUTPUT_TAIL_KEEP.min(p.buf.len());
    let drop = p.buf.len() - keep;
    p.drop_front(drop);
    p.buf.compact_to_fit();
}

/// Enforce the table-wide retained-output budget. Already-read bytes are
/// evicted first because dropping them cannot violate the unread-output
/// contract. A push that takes the table over budget drops its own ring first;
/// remaining pressure is taken from the largest running rings because those
/// processes are still producing output. Finished unread output is the fallback
/// once running output cannot satisfy the budget. Memory-pressure eviction
/// keeps the minimum tail but compacts the allocation so memory is actually
/// released. Base/read accounting reports the resulting gap honestly.
fn trim_output_budget_with_offender(table: &mut Table, limits: Limits, offender: Option<u32>) {
    for p in &mut table.procs {
        p.discard_read_prefix();
    }
    let mut exhausted = Vec::new();
    while table.output_bytes() > limits.max_output_bytes {
        let available = |p: &&Proc| !p.buf.is_empty() && !exhausted.contains(&p.id);
        let offender_index =
            offender.and_then(|id| table.procs.iter().position(|p| p.id == id && available(&p)));
        let index = offender_index.or_else(|| {
            table
                .procs
                .iter()
                .enumerate()
                .filter(|(_, p)| p.state == State::Running && available(p))
                .max_by_key(|(_, p)| p.buf.allocated_bytes())
                .map(|(i, _)| i)
        });
        let index = index.or_else(|| {
            table
                .procs
                .iter()
                .enumerate()
                .filter(|(_, p)| available(p))
                .max_by_key(|(_, p)| p.buf.allocated_bytes())
                .map(|(i, _)| i)
        });
        let Some(index) = index else {
            break;
        };
        let id = table.procs[index].id;
        let before = table.output_bytes();
        evict_buffer_preserving_tail(&mut table.procs[index]);
        if table.output_bytes() == before {
            exhausted.push(id);
        }
    }
}

fn trim_output_budget(table: &mut Table, limits: Limits) {
    trim_output_budget_with_offender(table, limits, None);
}

pub(super) fn push_output(id: u32, chunk: &[u8]) {
    let mut t = table();
    compact_finished(&mut t);
    if let Some(p) = t.procs.iter_mut().find(|p| p.id == id) {
        p.push(chunk);
    }
    trim_output_budget_with_offender(&mut t, limits(), Some(id));
}

fn duration(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m{:02}s", s / 60, s % 60),
        _ => format!("{}h{:02}m", s / 3600, (s % 3600) / 60),
    }
}

/// Keep only a bounded display copy of the command in the long-lived process
/// table. The original command string is passed to the OS before this copy is
/// made; truncation affects `/background` display only.
fn retained_command(command: &str) -> String {
    if command.len() <= COMMAND_KEEP {
        return command.to_string();
    }
    let mut end = COMMAND_KEEP;
    while !command.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &command[..end])
}

/// Start `command` in the background (sandboxed like `bash`). Returns its id.
/// An `interactive` process keeps its stdin open for `process_write`.
pub(crate) fn start(
    command: &str,
    cwd: &Path,
    sandbox: &crate::sandbox::Policy,
    interactive: bool,
) -> Result<u32, String> {
    if let Some(error) = super::bash::ci_network_git_block(command) {
        return Err(error);
    }
    // Records the .git symlinks a sandboxed command could swap; the wait
    // task re-checks them after the process exits (or is killed) and Drop
    // covers a dropped task. Warnings land in the process output.
    let git_guard = crate::sandbox::GitLinkGuard::watch(sandbox, cwd);
    // Admission and id allocation happen before the process exists. Holding
    // this mutex across spawn keeps concurrent starts from racing past the
    // live-process budget; spawn is synchronous and never calls back into
    // this table.
    let mut t = table();
    compact_finished(&mut t);
    let limits = limits();
    trim_output_budget(&mut t, limits);
    evict_finished_for_entry_budget(&mut t, limits);
    if let Some(error) = t.admission_error(limits) {
        return Err(error);
    }
    let id = t
        .allocate_id()
        .ok_or_else(|| "background process ids are exhausted".to_string())?;
    let (mut child, job) =
        spawn(command, cwd, sandbox, interactive, None).map_err(|e| e.to_string())?;
    let pid = child.id().unwrap_or(0);
    let job = job.map(Arc::new);
    let stdin = child
        .stdin
        .take()
        .map(|s| Arc::new(tokio::sync::Mutex::new(s)));
    t.procs.push(Proc {
        id,
        command: retained_command(command),
        cwd: cwd.to_path_buf(),
        url: None,
        stdin,
        started: Instant::now(),
        ended: None,
        state: State::Running,
        pid,
        job: job.clone(),
        kill_requested: false,
        buf: OutputRing::new(BUF_CAP),
        base: 0,
        read: 0,
    });
    drop(t);
    let mut pumps = Vec::new();
    if let Some(out) = child.stdout.take() {
        pumps.push(tokio::spawn(pump(out, id)));
    }
    if let Some(err) = child.stderr.take() {
        pumps.push(tokio::spawn(pump(err, id)));
    }
    let moved = Moved {
        child,
        pid,
        job: None,
        git_guard,
        pumps,
        started: Instant::now(),
    };
    tokio::spawn(watch(id, moved, job, None));
    Ok(id)
}

/// A running command and what its wait task needs.
pub(super) struct Moved {
    pub child: tokio::process::Child,
    pub pid: u32,
    pub job: Option<WinJob>,
    pub git_guard: crate::sandbox::GitLinkGuard,
    pub pumps: Vec<tokio::task::JoinHandle<()>>,
    pub started: Instant,
}

/// Wait for process `id` to end and record how. `stop` ends it, as an
/// interrupt does for a command its turn moved here.
async fn watch(
    id: u32,
    mut p: Moved,
    job: Option<Arc<WinJob>>,
    stop: Option<tokio_util::sync::CancellationToken>,
) {
    let stopped = async {
        match stop {
            Some(token) => token.cancelled_owned().await,
            None => std::future::pending().await,
        }
    };
    let status = tokio::select! {
        status = p.child.wait() => status,
        _ = stopped => {
            with_proc(id, |p| p.kill_requested = true);
            terminate(&mut p.child, p.pid, job.as_deref())
                .await
                .ok_or_else(|| std::io::Error::other("could not confirm that it exited"))
        }
    };
    reap_leftovers(&mut p.child, p.pid, job.as_deref()).await;
    finish_pumps(p.pumps).await;
    for warning in &p.git_guard.finish() {
        push_output(id, format!("\n{warning}").as_bytes());
    }
    with_proc(id, |p| {
        p.ended = Some(Instant::now());
        p.stdin = None;
        p.state = match status {
            _ if p.kill_requested => State::Killed,
            Ok(s) => State::Exited(exit_note(&s)),
            Err(e) => State::Failed(e.to_string()),
        };
    });
}

/// Whether the table takes one more running process.
pub(super) fn room() -> Result<(), String> {
    let mut t = table();
    compact_finished(&mut t);
    let limits = limits();
    trim_output_budget(&mut t, limits);
    evict_finished_for_entry_budget(&mut t, limits);
    t.admission_error(limits).map_or(Ok(()), Err)
}

/// Take over a command that ran in the foreground. `redirect` sends its later
/// output to the new process id and returns what it printed so far. Cancelling
/// `turn` stops the command.
pub(super) fn adopt(
    mut p: Moved,
    command: &str,
    cwd: &Path,
    turn: &tokio_util::sync::CancellationToken,
    redirect: impl FnOnce(u32) -> String,
) -> (u32, String) {
    let job = p.job.take().map(Arc::new);
    let id = {
        let mut t = table();
        // Ids run out only with four billion processes in the table.
        let id = t.allocate_id().unwrap_or(u32::MAX);
        t.procs.push(Proc {
            id,
            command: retained_command(command),
            cwd: cwd.to_path_buf(),
            url: None,
            stdin: None,
            started: p.started,
            ended: None,
            state: State::Running,
            pid: p.pid,
            job: job.clone(),
            kill_requested: false,
            buf: OutputRing::new(BUF_CAP),
            base: 0,
            read: 0,
        });
        id
    };
    let output = redirect(id);
    with_proc(id, |p| p.url = p.url.take().or_else(|| server_url(&output)));
    tokio::spawn(watch(id, p, job, Some(turn.clone())));
    (id, output)
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(mut r: R, id: u32) {
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                push_output(id, &buf[..n]);
            }
        }
    }
}

/// New output since the last read, with a status header.
pub(crate) fn read_new(id: u32) -> Result<String, String> {
    with_proc(id, |p| {
        let mut dropped = 0;
        if p.read < p.base {
            dropped = p.base - p.read;
            p.read = p.base;
        }
        let from = (p.read - p.base) as usize;
        let bytes = p.bytes();
        let mut slice = &bytes[from..];
        if p.state == State::Running {
            // Hold back a multi-byte character that is still being written.
            if let Err(e) = std::str::from_utf8(slice) {
                if e.error_len().is_none() {
                    slice = &slice[..e.valid_up_to()];
                }
            }
        }
        p.read += slice.len() as u64;
        let mut out = format!("[process {} {}]\n", p.id, p.status());
        if dropped > 0 {
            out.push_str(&format!(
                "[{dropped} bytes of earlier output were dropped before this read]\n"
            ));
        }
        if slice.is_empty() {
            out.push_str("(no new output)");
        } else {
            out.push_str(&crate::sandbox::first_notes_only(render_output(slice, 0)));
        }
        out
    })
    .ok_or_else(|| format!("no background process with id {id}"))
}

/// Stop process `id` (TERM, then KILL after a grace period).
pub(crate) async fn kill(id: u32) -> Result<String, String> {
    let (pid, job) = with_proc(id, |p| {
        if p.state != State::Running {
            return Err(format!("process {id} is not running ({})", p.status()));
        }
        p.kill_requested = true;
        Ok((p.pid, p.job.clone()))
    })
    .ok_or_else(|| format!("no background process with id {id}"))??;
    kill_group(pid, "TERM", job.as_deref());
    let running = || with_proc(id, |p| p.state == State::Running).unwrap_or(false);
    let deadline = Instant::now() + GRACE;
    while running() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    if running() {
        kill_group(pid, "KILL", job.as_deref());
        let deadline = Instant::now() + GRACE * 2;
        while running() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
    Ok(with_proc(id, |p| format!("process {id}: {}", p.status())).unwrap_or_default())
}

/// Send `text` to the process's stdin, closing it afterwards when `close`.
pub(crate) async fn write(id: u32, text: &str, close: bool) -> Result<(), String> {
    let stdin = with_proc(id, |p| {
        if p.state != State::Running {
            return Err(format!("process {id} is not running ({})", p.status()));
        }
        p.stdin.clone().ok_or_else(|| {
            format!("process {id} has no open stdin; start it with bash {{\"run_in_background\": true, \"interactive\": true}}")
        })
    })
    .ok_or_else(|| format!("no background process with id {id}"))??;
    let mut pipe = stdin.lock().await;
    let result = async {
        pipe.write_all(text.as_bytes()).await?;
        pipe.flush().await
    }
    .await;
    if let Err(e) = result {
        with_proc(id, |p| p.stdin = None);
        return Err(format!("could not write to process {id}: {e}"));
    }
    if close {
        let _ = pipe.shutdown().await;
        with_proc(id, |p| p.stdin = None);
    }
    Ok(())
}

/// What `process_wait` waits for; with neither, the process's exit.
pub(crate) struct WaitFor {
    pub pattern: Option<Regex>,
    pub port: Option<u16>,
}

async fn port_open(port: u16) -> bool {
    let connect = tokio::net::TcpStream::connect(("127.0.0.1", port));
    matches!(
        tokio::time::timeout(Duration::from_millis(250), connect).await,
        Ok(Ok(_))
    )
}

/// Wait until `cond` holds, the process exits, `timeout` passes or `cancel`
/// fires; then return why, followed by the new output.
pub(crate) async fn wait(
    id: u32,
    cond: &WaitFor,
    timeout: Duration,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<String, String> {
    let deadline = Instant::now() + timeout;
    let reason = loop {
        let (running, matched) = with_proc(id, |p| {
            let from = p.read.saturating_sub(p.base) as usize;
            let bytes = p.bytes();
            let unread = String::from_utf8_lossy(&bytes[from.min(bytes.len())..]);
            let matched = cond
                .pattern
                .as_ref()
                .is_some_and(|re| re.is_match(&strip_ansi(&unread)));
            (p.state == State::Running, matched)
        })
        .ok_or_else(|| format!("no background process with id {id}"))?;
        if matched {
            break "the output matched the pattern".to_string();
        }
        if let Some(port) = cond.port {
            if port_open(port).await {
                break format!("port {port} is accepting connections");
            }
        }
        if !running {
            break if cond.pattern.is_some() || cond.port.is_some() {
                "the process ended before the condition was met".to_string()
            } else {
                "the process ended".to_string()
            };
        }
        if Instant::now() >= deadline {
            break format!(
                "timed out after {}s; the condition was not met",
                timeout.as_secs()
            );
        }
        tokio::select! {
            _ = tokio::time::sleep(POLL) => {}
            _ = cancel.cancelled() => return Err("Cancelled by user.".into()),
        }
    };
    Ok(format!("[wait: {reason}]\n{}", read_new(id)?))
}

/// One line per tracked process, for the model's per-turn context.
pub(crate) fn context_lines() -> Vec<String> {
    let mut t = table();
    compact_finished(&mut t);
    t.procs
        .iter()
        .map(|p| {
            let cmd: String = p
                .command
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(120)
                .collect();
            let stdin = if p.stdin.is_some() {
                ", stdin open"
            } else {
                ""
            };
            // Without the time it has run, so the line changes only when the
            // process does.
            let status = match (&p.state, &p.url) {
                (State::Running, Some(url)) => format!("running, serving {url}"),
                (State::Running, None) => "running".into(),
                _ => p.status(),
            };
            format!(
                "- #{} `{cmd}` in {} (pid {}): {status}{stdin}",
                p.id,
                p.cwd.display(),
                p.pid,
            )
        })
        .collect()
}

/// Kill every running background process (on exit).
pub(crate) fn kill_all() {
    for p in table()
        .procs
        .iter_mut()
        .filter(|p| p.state == State::Running)
    {
        p.kill_requested = true;
        kill_group(p.pid, "KILL", p.job.as_deref());
    }
}

/// Stop every background process and forget them (`/reset`).
pub(crate) fn forget_all() -> usize {
    kill_all();
    let mut t = table();
    let n = t.procs.len();
    t.procs.clear();
    n
}

/// Drop ANSI escape sequences (colors, cursor moves) from terminal output.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        if chars.next_if_eq(&'[').is_some() {
            for n in chars.by_ref() {
                if ('@'..='~').contains(&n) {
                    break;
                }
            }
        } else if chars.next_if_eq(&']').is_some() {
            // OSC: up to BEL or ESC \.
            while let Some(n) = chars.next() {
                if n == '\x07' || (n == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                    break;
                }
            }
        } else {
            chars.next();
        }
    }
    out
}

/// The last local server URL (`http://localhost:3000`, `http://127.0.0.1:8080/`,
/// `http://0.0.0.0:5173`) the output mentions, ready to open (terminal colors
/// are ignored).
fn server_url(text: &str) -> Option<String> {
    let text = &strip_ansi(text);
    let mut found = None;
    for (i, _) in text.match_indices("http") {
        let rest = &text[i..];
        if !(rest.starts_with("http://") || rest.starts_with("https://")) {
            continue;
        }
        let end = rest
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']' | '`' | ',')
            })
            .unwrap_or(rest.len());
        let url = rest[..end].trim_end_matches(['.', ';', ':']);
        let host = url
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        let name = host.rsplit_once(':').map_or(host, |(h, _)| h);
        if matches!(
            name,
            "localhost" | "127.0.0.1" | "0.0.0.0" | "[::1]" | "[::]"
        ) {
            found = Some(
                url.replacen("0.0.0.0", "localhost", 1)
                    .replacen("[::]", "localhost", 1),
            );
        }
    }
    found
}

/// Summary lines for `/background logs`: status, the first and last 20
/// lines of output, and a detected server URL.
fn log_lines(id: u32) -> Result<Vec<String>, String> {
    with_proc(id, |p| {
        let text = strip_ansi(&String::from_utf8_lossy(&p.bytes()));
        let cmd: String = p
            .command
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        let mut out = vec![format!("#{} {} · {cmd}", p.id, p.status())];
        if p.base > 0 {
            out.push(format!("[{} earlier bytes were dropped]", p.base));
        }
        let lines: Vec<&str> = text.lines().collect();
        if lines.is_empty() {
            out.push("(no output yet)".into());
        } else if lines.len() <= 40 {
            out.extend(lines.iter().map(|l| l.to_string()));
        } else {
            out.extend(lines[..20].iter().map(|l| l.to_string()));
            out.push(format!("… {} more lines …", lines.len() - 40));
            out.extend(lines[lines.len() - 20..].iter().map(|l| l.to_string()));
        }
        if let Some(url) = server_url(&text) {
            out.push(format!("url: {url}"));
        }
        out
    })
    .ok_or_else(|| format!("no background process with id {id}"))
}

/// The server URL process `id` printed, and whether it is still running.
fn url_of(id: u32) -> Result<(String, bool), String> {
    with_proc(id, |p| {
        let url = server_url(&strip_ansi(&String::from_utf8_lossy(&p.bytes())));
        url.map(|u| (u, p.state == State::Running))
            .ok_or_else(|| format!("process {id} has not printed a local server URL"))
    })
    .ok_or_else(|| format!("no background process with id {id}"))?
}

/// `id`, `#id`, or `last` (the most recent process).
fn parse_id(v: &Value) -> Option<u32> {
    if let Some(n) = v.as_u64() {
        return u32::try_from(n).ok();
    }
    let s = v.as_str()?.trim();
    if s == "last" {
        return table().procs.last().map(|p| p.id);
    }
    s.trim_start_matches('#').parse().ok()
}

/// Lines for `/background`.
pub(crate) fn list_lines() -> Vec<String> {
    let mut t = table();
    compact_finished(&mut t);
    let t = &*t;
    if t.procs.is_empty() {
        return vec!["No background processes.".into()];
    }
    t.procs
        .iter()
        .map(|p| {
            let cmd: String = p
                .command
                .lines()
                .next()
                .unwrap_or("")
                .chars()
                .take(80)
                .collect();
            let url = server_url(&strip_ansi(&String::from_utf8_lossy(&p.bytes())))
                .map(|u| format!("  url: {u}"))
                .unwrap_or_default();
            format!(
                "  #{:<3} {:<10} {:>7}  {cmd}{url}",
                p.id,
                p.short_state(),
                duration(p.runtime())
            )
        })
        .collect()
}

/// `/background`, `/background logs|open|kill ID|last`.
pub(crate) async fn slash(args: &[&str]) {
    let id = |which: &str| parse_id(&Value::String(which.to_string()));
    match args {
        [] | ["list"] => crate::ui::list(&list_lines()),
        ["logs" | "log", which] => match id(which)
            .ok_or_else(|| "usage: /background logs ID|last".to_string())
            .and_then(log_lines)
        {
            Ok(lines) => crate::ui::list(&lines),
            Err(e) => crate::ui::error(&e),
        },
        ["open", which] => match id(which)
            .ok_or_else(|| "usage: /background open ID|last".to_string())
            .and_then(url_of)
        {
            Ok((url, running)) => {
                crate::login::open_browser(&url);
                crate::ui::info(&format!("  Opened {url}"));
                if !running {
                    crate::ui::info("  That process has stopped, so the page may not load.");
                }
            }
            Err(e) => crate::ui::error(&e),
        },
        ["kill" | "stop", which] => match parse_id(&Value::String(which.to_string())) {
            Some(id) => match kill(id).await {
                Ok(msg) => crate::ui::info(&format!("  Stopped {msg}")),
                Err(e) => crate::ui::error(&e),
            },
            None => crate::ui::error("usage: /background kill ID|last"),
        },
        _ => crate::ui::error("usage: /background [list] | /background logs|open|kill ID|last"),
    }
}

fn id_arg(args: &Value, tool: &str) -> Result<u32, ToolOutput> {
    args.get("id").and_then(parse_id).ok_or_else(|| {
        ToolOutput::err(format!(
            "{tool}: missing or invalid `id` (a background process id)"
        ))
    })
}

const ID_SCHEMA: &str = "Background process id returned by bash with run_in_background.";

struct ProcessWrite;

#[async_trait::async_trait]
impl Tool for ProcessWrite {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "process_write".into(),
            description: "Send input to the stdin of a background process started with bash \
                {\"run_in_background\": true, \"interactive\": true}, e.g. a REPL line or an answer to a \
                prompt. Include \"\\n\" to press Enter. Returns the process's output shortly afterwards; \
                use process_wait to block until a specific reply. close_stdin sends end-of-file."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": ID_SCHEMA},
                    "text": {"type": "string", "description": "Text to write, exactly (add \\n for Enter)."},
                    "close_stdin": {"type": "boolean", "description": "Close stdin after writing (end of input)."}
                },
                "required": ["id"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        // Writes to a child process's stdin.
        super::Effects {
            reads: false,
            writes: super::Writes::Unknown,
            exec: true,
            net: false,
        }
    }

    fn summary(&self, args: &Value) -> String {
        let text: String = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .escape_debug()
            .take(80)
            .collect();
        format!("{} {text}", BashOutput.summary(args))
            .trim_end()
            .to_string()
    }

    fn preview(&self, args: &Value, _ctx: &ToolCtx) -> Option<String> {
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        let close = if args.get("close_stdin").and_then(Value::as_bool) == Some(true) {
            "\n(then close stdin)"
        } else {
            ""
        };
        Some(format!("{text}{close}"))
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        let id = match id_arg(&args, "process_write") {
            Ok(id) => id,
            Err(out) => return out,
        };
        let text = args.get("text").and_then(Value::as_str).unwrap_or("");
        let close = args
            .get("close_stdin")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if text.is_empty() && !close {
            return ToolOutput::err("process_write: give `text` to send, or close_stdin.");
        }
        if let Err(e) = write(id, text, close).await {
            return ToolOutput::err(format!("process_write: {e}"));
        }
        tokio::time::sleep(WRITE_SETTLE).await;
        read_new(id).map_or_else(ToolOutput::err, ToolOutput::ok)
    }
}

struct ProcessWait;

#[async_trait::async_trait]
impl Tool for ProcessWait {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "process_wait".into(),
            description: "Wait for a background process instead of polling bash_output: until its new output \
                matches `pattern` (a regex), until TCP `port` on localhost accepts connections, or (with \
                neither) until it exits. Also returns when the process ends or after timeout_secs \
                (default 30, max 600). Returns why it stopped waiting plus the output since the last read."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "id": {"type": "integer", "description": ID_SCHEMA},
                    "pattern": {"type": "string", "description": "Regular expression to wait for in new output."},
                    "port": {"type": "integer", "description": "Wait until this localhost TCP port accepts connections."},
                    "timeout_secs": {"type": "integer", "description": "Give up after this many seconds (default 30, max 600)."}
                },
                "required": ["id"]
            }),
        }
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        // Only observes a process (and optionally probes a local port).
        super::Effects {
            reads: false,
            writes: super::Writes::Known(vec![]),
            exec: false,
            net: true,
        }
    }

    fn summary(&self, args: &Value) -> String {
        let what = args
            .get("pattern")
            .and_then(Value::as_str)
            .map(|p| format!("/{p}/"))
            .or_else(|| args.get("port").map(|p| format!("port {p}")))
            .unwrap_or_else(|| "exit".into());
        format!("{} {what}", BashOutput.summary(args))
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let id = match id_arg(&args, "process_wait") {
            Ok(id) => id,
            Err(out) => return out,
        };
        let pattern = match args
            .get("pattern")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
        {
            Some(p) => match Regex::new(p) {
                Ok(re) => Some(re),
                Err(e) => {
                    return ToolOutput::err(format!("process_wait: invalid pattern {p:?}: {e}"))
                }
            },
            None => None,
        };
        let port = match args.get("port").filter(|v| !v.is_null()) {
            Some(v) => match v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|n| *n > 0)
            {
                Some(n) => Some(n),
                None => return ToolOutput::err("process_wait: `port` must be a TCP port number."),
            },
            None => None,
        };
        if let Some(deadline) = ctx.deadline {
            if let Err(error) = super::bash::turn_time_left(deadline) {
                return ToolOutput::err(format!("process_wait: {error}"));
            }
        }
        let mut secs = args
            .get("timeout_secs")
            .and_then(Value::as_u64)
            .unwrap_or(WAIT_DEFAULT)
            .clamp(1, WAIT_MAX);
        let mut capped_by_turn = false;
        if let Some(deadline) = ctx.deadline {
            if let Ok(remaining) = super::bash::turn_time_left(deadline) {
                let remaining = remaining.as_secs().max(1);
                if remaining < secs {
                    secs = remaining;
                    capped_by_turn = true;
                }
            }
        }
        match wait(
            id,
            &WaitFor { pattern, port },
            Duration::from_secs(secs),
            &ctx.cancel,
        )
        .await
        {
            Ok(mut text) => {
                if capped_by_turn && text.starts_with("[wait: timed out") {
                    super::bash::push_line(
                        &mut text,
                        "The wait was shortened because the turn's wall-clock budget is nearly exhausted; do not start another long wait.",
                    );
                }
                ToolOutput::ok(text)
            }
            Err(e) => ToolOutput::err(format!("process_wait: {e}")),
        }
    }
}

struct BashOutput;

#[async_trait::async_trait]
impl Tool for BashOutput {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash_output".into(),
            description:
                "New output of a background process since the last read, and whether it still runs."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "integer", "description": ID_SCHEMA}},
                "required": ["id"]
            }),
        }
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects::none()
    }

    fn summary(&self, args: &Value) -> String {
        args.get("id")
            .map(|v| {
                format!(
                    "#{}",
                    v.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| v.to_string())
                )
            })
            .unwrap_or_default()
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        match id_arg(&args, "bash_output") {
            Ok(id) => read_new(id).map_or_else(ToolOutput::err, ToolOutput::ok),
            Err(out) => out,
        }
    }
}

struct KillShell;

#[async_trait::async_trait]
impl Tool for KillShell {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "kill_shell".into(),
            description: "Stop a background process started with bash run_in_background (its whole process group).".into(),
            parameters: json!({
                "type": "object",
                "properties": {"id": {"type": "integer", "description": ID_SCHEMA}},
                "required": ["id"]
            }),
        }
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        // Signals a child process's group.
        super::Effects {
            reads: false,
            writes: super::Writes::Unknown,
            exec: true,
            net: false,
        }
    }

    fn summary(&self, args: &Value) -> String {
        BashOutput.summary(args)
    }

    async fn run(&self, args: Value, _ctx: &ToolCtx) -> ToolOutput {
        match id_arg(&args, "kill_shell") {
            Ok(id) => kill(id)
                .await
                .map_or_else(ToolOutput::err, |m| ToolOutput::ok(format!("Stopped {m}."))),
            Err(out) => out,
        }
    }
}

/// The `bash` result for a command started with `run_in_background`.
pub(crate) fn started_message(
    command: &str,
    cwd: &Path,
    sandbox: &crate::sandbox::Policy,
    interactive: bool,
) -> ToolOutput {
    match start(command, cwd, sandbox, interactive) {
        Ok(id) => {
            let input = if interactive {
                format!(" Send input with process_write {{\"id\": {id}, \"text\": \"…\\n\"}}.")
            } else {
                String::new()
            };
            ToolOutput::ok(format!(
                "Started background process {id}. Read its output with bash_output {{\"id\": {id}}}, or wait for a \
                 line, a port or its exit with process_wait {{\"id\": {id}, \"pattern\": \"…\"}}.{input} Stop it with \
                 kill_shell {{\"id\": {id}}}. It is killed when nyq exits."
            ))
        }
        Err(e) => ToolOutput::err(format!("bash: {e}")),
    }
}

pub fn register(r: &mut Registry) {
    r.add(Box::new(BashOutput));
    r.add(Box::new(ProcessWrite));
    r.add(Box::new(ProcessWait));
    r.add(Box::new(KillShell));
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn policy() -> crate::sandbox::Policy {
        crate::sandbox::Policy {
            mode: crate::sandbox::Mode::Off,
            ..Default::default()
        }
    }

    async fn wait_until(id: u32, f: impl Fn(&Proc) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !with_proc(id, |p| f(p)).unwrap() {
            assert!(
                Instant::now() < deadline,
                "timed out waiting on process {id}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn output_is_read_incrementally_and_exit_status_reported() {
        let dir = tempfile::tempdir().unwrap();
        // The child prints `one` and then blocks in `cat` until stdin closes.
        // Unlike a sleep, that makes the first-read ordering deterministic:
        // `two` cannot be produced before the test releases stdin.
        let id = start(
            "printf 'one\n'; cat >/dev/null; printf 'two\n'; exit 3",
            dir.path(),
            &policy(),
            true,
        )
        .unwrap();
        wait_until(id, |p| String::from_utf8_lossy(&p.bytes()).contains("one")).await;
        let first = read_new(id).unwrap();
        assert!(first.contains("running for"), "{first}");
        assert!(first.contains("one") && !first.contains("two"), "{first}");
        write(id, "", true).await.unwrap();
        wait_until(id, |p| p.state != State::Running).await;
        let second = read_new(id).unwrap();
        assert!(second.contains("exited (exit code 3)"), "{second}");
        assert!(
            second.contains("two") && !second.contains("one"),
            "{second}"
        );
        let third = read_new(id).unwrap();
        assert!(third.ends_with("(no new output)"), "{third}");
        assert!(kill(id).await.unwrap_err().contains("not running"));
        assert!(list_lines()
            .iter()
            .any(|l| l.contains(&format!("#{id}")) && l.contains("exit 3")));
    }

    #[test]
    fn processes_belong_to_the_conversation_that_started_them() {
        use crate::instance::{runtime, scope, Id};
        let (a, b) = (Id(51), Id(52));
        let dir = tempfile::tempdir().unwrap();
        let (one, two) = (runtime(a).unwrap(), runtime(b).unwrap());
        // `start` spawns onto the runtime, so its output comes from there.
        let run = |id: Id, rt: &tokio::runtime::Runtime, cmd: &str| {
            let _in = rt.enter();
            scope(id, || start(cmd, dir.path(), &policy(), false).unwrap())
        };
        let x = run(a, &one, "echo from-a; sleep 60");
        let y = run(b, &two, "echo from-b; sleep 60");
        let read = |id: Id, proc: u32, want: &str| {
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                let out = scope(id, || read_new(proc)).unwrap();
                if out.contains(want) {
                    return out;
                }
                assert!(Instant::now() < end, "{out}");
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        assert!(!read(a, x, "from-a").contains("from-b"));
        assert!(!read(b, y, "from-b").contains("from-a"));
        assert_eq!(scope(a, context_lines).len(), 1);
        // Closing one conversation leaves the other's processes alone.
        scope(a, kill_all);
        std::thread::sleep(Duration::from_millis(100));
        let running = |id: Id| {
            scope(id, || {
                table()
                    .procs
                    .iter()
                    .filter(|p| p.state == State::Running)
                    .count()
            })
        };
        assert_eq!((running(a), running(b)), (0, 1));
        scope(b, kill_all);
    }

    #[tokio::test]
    async fn many_tiny_finished_processes_do_not_exhaust_output_memory() {
        let dir = tempfile::tempdir().unwrap();
        let mut ids = Vec::new();
        for _ in 0..24 {
            let id = start("printf x", dir.path(), &policy(), false).unwrap();
            wait_until(id, |p| p.state != State::Running).await;
            ids.push(id);
        }
        let t = table();
        let entries: Vec<_> = t.procs.iter().filter(|p| ids.contains(&p.id)).collect();
        assert_eq!(entries.len(), 24);
        assert!(
            entries.iter().all(|p| p.buf.allocated_bytes() < 1024),
            "tiny output must not allocate the whole per-process cap"
        );
        let retained: usize = entries.iter().map(|p| p.buf.allocated_bytes()).sum();
        assert!(
            retained < BUF_CAP,
            "24 one-byte processes retained {retained} bytes"
        );
        assert!(retained <= DEFAULT_OUTPUT_CAP);
    }

    #[test]
    fn server_urls_and_escapes() {
        assert_eq!(
            strip_ansi("\x1b[1;32mready\x1b[0m \x1b]8;;x\x07link"),
            "ready link"
        );
        let out =
            "Local:   \x1b[36mhttp://localhost:5173/\x1b[39m\n  Network: http://192.168.1.4:5173/";
        assert_eq!(
            server_url(&strip_ansi(out)).as_deref(),
            Some("http://localhost:5173/")
        );
        assert_eq!(
            server_url("Listening on http://0.0.0.0:8000.").as_deref(),
            Some("http://localhost:8000")
        );
        assert_eq!(server_url("see https://example.com/docs").as_deref(), None);
        assert_eq!(
            server_url("a http://127.0.0.1:1 then http://localhost:2/x").as_deref(),
            Some("http://localhost:2/x")
        );
    }

    #[tokio::test]
    async fn logs_show_head_tail_and_url() {
        let dir = tempfile::tempdir().unwrap();
        let id = start(
            "for i in $(seq 1 60); do echo line$i; done; echo 'at http://localhost:4321'",
            dir.path(),
            &policy(),
            false,
        )
        .unwrap();
        wait_until(id, |p| p.state != State::Running).await;
        let lines = log_lines(id).unwrap();
        assert!(
            lines[0].starts_with(&format!("#{id} exited with code 0")),
            "{lines:?}"
        );
        assert_eq!(lines[1], "line1");
        assert!(
            lines.contains(&"… 21 more lines …".to_string()),
            "{lines:?}"
        );
        assert_eq!(lines.last().unwrap(), "url: http://localhost:4321");
        assert_eq!(
            url_of(id).unwrap(),
            ("http://localhost:4321".to_string(), false)
        );
        assert!(list_lines()
            .iter()
            .any(|l| l.contains(&format!("#{id}")) && l.ends_with("url: http://localhost:4321")));
        assert!(log_lines(999_999).is_err());
    }

    #[tokio::test]
    async fn kill_stops_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let id = start(
            "echo started; sleep 885533 & sleep 885533",
            dir.path(),
            &policy(),
            false,
        )
        .unwrap();
        wait_until(id, |p| !p.buf.is_empty()).await;
        let msg = kill(id).await.unwrap();
        assert!(msg.contains("killed"), "{msg}");
        assert!(read_new(id).unwrap().contains("killed after"));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let pgrep = std::process::Command::new("pgrep")
            .arg("-f")
            .arg("885533")
            .output()
            .unwrap();
        assert!(
            pgrep.stdout.is_empty(),
            "leftover processes: {}",
            String::from_utf8_lossy(&pgrep.stdout)
        );
        assert!(read_new(999_999).is_err());
    }

    #[tokio::test]
    async fn an_expired_turn_deadline_rejects_process_wait() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            sandbox: Arc::new(policy()),
            deadline: Some(Instant::now() - Duration::from_millis(1)),
            ..Default::default()
        };
        let out = ProcessWait
            .run(json!({"id": 999_999, "timeout_secs": 30}), &ctx)
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("wall-clock budget is exhausted"));
    }

    #[tokio::test]
    async fn turn_deadline_caps_process_wait() {
        let dir = tempfile::tempdir().unwrap();
        let id = start("sleep 10", dir.path(), &policy(), false).unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            sandbox: Arc::new(policy()),
            deadline: Some(Instant::now() + Duration::from_millis(1100)),
            ..Default::default()
        };
        let started = Instant::now();
        let out = ProcessWait
            .run(json!({"id": id, "timeout_secs": 10}), &ctx)
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content
                .contains("wall-clock budget is nearly exhausted"),
            "{}",
            out.content
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = kill(id).await;
    }

    #[tokio::test]
    async fn bash_tool_starts_in_background_and_buffer_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            sandbox: Arc::new(policy()),
            ..Default::default()
        };
        let mut r = Registry::default();
        super::super::bash::register(&mut r);
        register(&mut r);
        let started = Instant::now();
        let out = r
            .get("bash")
            .unwrap()
            .run(json!({"command": "head -c 1500000 /dev/zero | tr '\\0' x; sleep 30", "run_in_background": true}), &ctx)
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!out.is_error, "{}", out.content);
        let id: u32 = out
            .content
            .split_whitespace()
            .nth(3)
            .unwrap()
            .trim_end_matches('.')
            .parse()
            .unwrap();
        wait_until(id, |p| p.base + p.buf.len() as u64 >= 1_500_000).await;
        assert_eq!(with_proc(id, |p| p.buf.len()).unwrap(), BUF_CAP);
        let read = r
            .get("bash_output")
            .unwrap()
            .run(json!({"id": id}), &ctx)
            .await;
        assert!(
            read.content
                .contains("bytes of earlier output were dropped"),
            "{}",
            &read.content[..200]
        );
        assert!(read.content.contains("[output truncated"));
        let killed = r
            .get("kill_shell")
            .unwrap()
            .run(json!({"id": format!("#{id}")}), &ctx)
            .await;
        assert!(!killed.is_error, "{}", killed.content);
    }

    #[tokio::test]
    async fn interactive_input_and_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let id = start(
            "while read line; do echo \"got $line\"; done; echo bye",
            dir.path(),
            &policy(),
            true,
        )
        .unwrap();
        write(id, "hello\n", false).await.unwrap();
        let cond = WaitFor {
            pattern: Some(Regex::new("got hel+o").unwrap()),
            port: None,
        };
        let out = wait(id, &cond, Duration::from_secs(10), &cancel)
            .await
            .unwrap();
        assert!(
            out.starts_with("[wait: the output matched the pattern]") && out.contains("got hello"),
            "{out}"
        );
        write(id, "", true).await.unwrap();
        let exit = WaitFor {
            pattern: None,
            port: None,
        };
        let out = wait(id, &exit, Duration::from_secs(10), &cancel)
            .await
            .unwrap();
        assert!(
            out.contains("[wait: the process ended]") && out.contains("bye"),
            "{out}"
        );
        assert!(write(id, "x", false)
            .await
            .unwrap_err()
            .contains("not running"));

        let quiet = start("sleep 30", dir.path(), &policy(), false).unwrap();
        assert!(write(quiet, "x", false)
            .await
            .unwrap_err()
            .contains("no open stdin"));
        let cond = WaitFor {
            pattern: Some(Regex::new("never").unwrap()),
            port: None,
        };
        let out = wait(quiet, &cond, Duration::from_secs(1), &cancel)
            .await
            .unwrap();
        assert!(out.contains("timed out after 1s"), "{out}");
        kill(quiet).await.unwrap();
    }

    #[tokio::test]
    async fn waits_for_a_port_and_notes_server_urls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let cmd =
            format!("printf '\\033[32m  Local:   http://localhost:{port}/\\033[0m\\n'; sleep 30");
        let id = start(&cmd, dir.path(), &policy(), false).unwrap();
        let cancel = tokio_util::sync::CancellationToken::new();
        let out = wait(
            id,
            &WaitFor {
                pattern: None,
                port: Some(port),
            },
            Duration::from_secs(10),
            &cancel,
        )
        .await
        .unwrap();
        assert!(out.contains(&format!("port {port} is accepting")), "{out}");
        wait_until(id, |p| p.url.is_some()).await;
        let line = context_lines()
            .into_iter()
            .find(|l| l.starts_with(&format!("- #{id} ")))
            .unwrap();
        assert!(
            line.contains(&format!("serving http://localhost:{port}/")),
            "{line}"
        );
        kill(id).await.unwrap();
    }

    #[test]
    fn server_urls_are_found_in_colored_output() {
        assert_eq!(
            server_url("  ➜  Local:   \x1b[36mhttp://localhost:\x1b[1m5173\x1b[22m/\x1b[39m")
                .as_deref(),
            Some("http://localhost:5173/")
        );
        assert_eq!(
            server_url("Listening on http://0.0.0.0:8000.").as_deref(),
            Some("http://localhost:8000")
        );
        assert_eq!(server_url("see https://docs.rs/tokio for docs"), None);
    }
}

#[cfg(test)]
mod retain {
    use super::*;

    fn ring(text: &str) -> OutputRing {
        let mut ring = OutputRing::new(BUF_CAP);
        ring.push(text.as_bytes());
        ring
    }

    fn proc(command: &str, ended: Option<Instant>, buf: &str, read: u64) -> Proc {
        Proc {
            id: 1,
            command: command.into(),
            cwd: PathBuf::new(),
            url: None,
            stdin: None,
            started: Instant::now(),
            ended,
            state: State::Exited(Some("exit code 0".into())),
            pid: 1,
            job: None,
            kill_requested: false,
            buf: ring(buf),
            base: 0,
            read,
        }
    }

    #[test]
    fn finished_processes_are_reaped_whether_read_or_not() {
        let ended = Instant::now();
        let read_later = ended + DONE_KEEP;
        let mut procs = vec![
            proc("done", Some(ended), "all", 3),
            proc("pending", Some(ended), "still here", 0),
            proc("live", None, "running", 0),
        ];
        procs.retain(|p| !reap_finished(p, read_later));
        let commands: Vec<_> = procs.iter().map(|p| p.command.as_str()).collect();
        assert_eq!(commands, ["pending", "live"]);
        assert!(!reap_finished(&procs[0], ended + DONE_KEEP));
        assert!(reap_finished(&procs[0], ended + DONE_UNREAD_KEEP));
    }

    #[test]
    fn output_ring_keeps_the_newest_bytes_in_order() {
        let mut ring = OutputRing::new(5);
        assert_eq!(ring.push(b"abcde"), 0);
        assert_eq!(ring.push(b"fg"), 2);
        assert_eq!(ring.bytes(), b"cdefg");
        assert_eq!(ring.tail(3), b"efg");
        assert_eq!(ring.drop_front(2), 2);
        assert_eq!(ring.bytes(), b"efg");
        assert_eq!(ring.push(b"123456789"), 7);
        assert_eq!(ring.bytes(), b"56789");
    }

    #[test]
    fn admission_refuses_live_count_and_output_budgets_clearly() {
        let limits = Limits {
            max_live: 2,
            max_entries: 10,
            max_output_bytes: 100,
        };
        let mut table = Table::default();
        let mut one = proc("one", None, "", 0);
        one.id = 1;
        one.state = State::Running;
        let mut two = proc("two", None, "", 0);
        two.id = 2;
        two.state = State::Running;
        table.procs.extend([one, two]);
        let error = table.admission_error(limits).unwrap();
        assert!(
            error.contains("background process limit reached (2/2 running)")
                && error.contains("kill_shell"),
            "{error}"
        );
        table.procs[0].state = State::Exited(None);
        assert!(table.admission_error(limits).is_none());

        table.procs[0] = proc("output", None, "more than three bytes", 0);
        let tight = Limits {
            max_live: 10,
            max_entries: 10,
            max_output_bytes: 3,
        };
        let error = table.admission_error(tight).unwrap();
        assert!(
            error.contains("background output memory limit reached")
                && error.contains("across processes"),
            "{error}"
        );
    }

    #[test]
    fn output_budget_evicts_read_bytes_before_unread_bytes() {
        let read_text = "r".repeat(5000);
        let unread_text = "u".repeat(5000);
        let mut read_proc = proc("read", None, &read_text, 5000);
        read_proc.state = State::Exited(None);
        let mut unread_proc = proc("unread", None, &unread_text, 0);
        unread_proc.id = 2;
        unread_proc.state = State::Running;
        let mut table = Table {
            procs: vec![read_proc, unread_proc],
            next: 2,
        };
        trim_output_budget(
            &mut table,
            Limits {
                max_live: 10,
                max_entries: 10,
                max_output_bytes: 5000,
            },
        );
        assert_eq!(table.procs[0].buf.len(), 0);
        assert_eq!(table.procs[0].buf.allocated_bytes(), 0);
        assert_eq!(table.procs[1].bytes(), unread_text.as_bytes());

        trim_output_budget(
            &mut table,
            Limits {
                max_live: 10,
                max_entries: 10,
                max_output_bytes: 1,
            },
        );
        assert_eq!(table.procs[1].buf.len(), OUTPUT_TAIL_KEEP);
        assert_eq!(table.procs[1].base, 5000 - OUTPUT_TAIL_KEEP as u64);
        assert_eq!(table.procs[1].buf.allocated_bytes(), OUTPUT_TAIL_KEEP);
        assert!(
            table.output_bytes() > 1,
            "the minimum tail is preserved even when the configured budget cannot fit it"
        );
    }

    #[test]
    fn output_budget_evicts_running_buffers_before_finished_unread_output() {
        let dead_text = "d".repeat(5000);
        let running_text = "r".repeat(5000);
        let mut dead = proc("dead", Some(Instant::now()), &dead_text, 0);
        dead.state = State::Exited(None);
        let mut running = proc("running", None, &running_text, 0);
        running.id = 2;
        running.state = State::Running;
        let mut table = Table {
            procs: vec![dead, running],
            next: 2,
        };
        trim_output_budget(
            &mut table,
            Limits {
                max_live: 10,
                max_entries: 10,
                max_output_bytes: 9096,
            },
        );
        assert_eq!(table.procs[0].bytes(), dead_text.as_bytes());
        assert_eq!(table.procs[1].buf.len(), OUTPUT_TAIL_KEEP);
        assert_eq!(table.procs[1].buf.allocated_bytes(), OUTPUT_TAIL_KEEP);
        assert_eq!(table.procs[1].base, 5000 - OUTPUT_TAIL_KEEP as u64);
        assert!(table.output_bytes() <= 9096);
    }

    #[test]
    fn output_budget_preserves_a_small_victims_tail() {
        let noisy_bytes = "n".repeat(5000);
        let mut victim = proc("finished victim", Some(Instant::now()), "v", 0);
        victim.state = State::Exited(None);
        let mut noisy_one = proc("noisy one", None, &noisy_bytes, 0);
        noisy_one.id = 2;
        noisy_one.state = State::Running;
        let mut noisy_two = proc("noisy two", None, &noisy_bytes, 0);
        noisy_two.id = 3;
        noisy_two.state = State::Running;
        let mut table = Table {
            procs: vec![victim, noisy_one, noisy_two],
            next: 3,
        };
        trim_output_budget(
            &mut table,
            Limits {
                max_live: 10,
                max_entries: 10,
                max_output_bytes: 2048,
            },
        );
        assert_eq!(table.procs[0].bytes(), b"v");
        assert_eq!(table.procs[1].buf.len(), OUTPUT_TAIL_KEEP);
        assert_eq!(table.procs[2].buf.len(), OUTPUT_TAIL_KEEP);
        assert!(
            table.output_bytes() > 2048,
            "preserving every minimum tail can exceed a too-small configured cap"
        );
    }

    #[test]
    fn output_budget_trims_the_pushing_offender_first() {
        let victim_bytes = "v".repeat(2048);
        let quiet_bytes = "q".repeat(2048);
        let offender_bytes = "x".repeat(5000);
        let mut victim = proc("finished victim", Some(Instant::now()), &victim_bytes, 0);
        victim.state = State::Exited(None);
        let mut quiet = proc("quiet running", None, &quiet_bytes, 0);
        quiet.id = 2;
        quiet.state = State::Running;
        let mut offender = proc("offender", None, &offender_bytes, 0);
        offender.id = 3;
        offender.state = State::Running;
        let mut table = Table {
            procs: vec![victim, quiet, offender],
            next: 3,
        };
        trim_output_budget_with_offender(
            &mut table,
            Limits {
                max_live: 10,
                max_entries: 10,
                max_output_bytes: 8192,
            },
            Some(3),
        );
        assert_eq!(table.procs[0].bytes(), victim_bytes.as_bytes());
        assert_eq!(table.procs[1].bytes(), quiet_bytes.as_bytes());
        assert_eq!(table.procs[2].buf.len(), OUTPUT_TAIL_KEEP);
        assert_eq!(table.procs[2].base, 5000 - OUTPUT_TAIL_KEEP as u64);
        assert!(table.output_bytes() <= 8192);
    }

    #[test]
    fn many_tiny_output_processes_stay_under_the_memory_budget() {
        let mut table = Table::default();
        for id in 0..64 {
            let mut p = proc("printf x", Some(Instant::now()), "x", 0);
            p.id = id;
            table.procs.push(p);
        }
        assert!(
            table.procs.iter().all(|p| p.buf.allocated_bytes() < 1024),
            "tiny output must not allocate the whole per-process cap"
        );
        assert!(
            table.output_bytes() < BUF_CAP,
            "64 tiny outputs retained {} bytes",
            table.output_bytes()
        );
        trim_output_budget(&mut table, Limits::default());
        assert!(table.output_bytes() <= DEFAULT_OUTPUT_CAP);
        assert!(
            table.procs.iter().all(|p| p.bytes() == b"x"),
            "tiny unread output survives while the table is within budget"
        );
    }

    #[test]
    fn output_ring_allocation_is_lazy_and_released() {
        let mut ring = OutputRing::new(BUF_CAP);
        assert_eq!(ring.allocated_bytes(), 0);
        assert_eq!(ring.push(b"x"), 0);
        assert!(ring.allocated_bytes() > 0);
        assert!(ring.allocated_bytes() < 1024);
        assert_eq!(ring.drop_front(1), 1);
        assert_eq!(ring.allocated_bytes(), 0);
    }

    #[test]
    fn total_entry_bound_evicts_finished_entries_before_admission() {
        let limits = Limits {
            max_live: 10,
            max_entries: 2,
            max_output_bytes: 1024,
        };
        let mut finished = proc("finished", Some(Instant::now()), "", 0);
        finished.state = State::Exited(None);
        let mut running = proc("running", None, "", 0);
        running.id = 2;
        running.state = State::Running;
        let mut table = Table {
            procs: vec![finished, running],
            next: 2,
        };
        evict_finished_for_entry_budget(&mut table, limits);
        assert_eq!(table.procs.len(), 1);
        assert_eq!(table.procs[0].command, "running");
    }

    #[test]
    fn retained_commands_are_bounded_at_utf8_boundaries() {
        assert_eq!(retained_command("short"), "short");
        let mut long = "x".repeat(COMMAND_KEEP + 100);
        long.insert(COMMAND_KEEP - 1, 'é');
        let retained = retained_command(&long);
        assert!(retained.len() <= COMMAND_KEEP + "…".len());
        assert!(retained.ends_with('…'));
    }

    #[test]
    fn limits_and_ids_are_allocated_defensively() {
        assert_eq!(positive_or(Some("7".into()), 3), 7);
        assert_eq!(positive_or(Some("0".into()), 3), 3);
        assert_eq!(positive_or(Some("junk".into()), 3), 3);
        assert_eq!(positive_or(None, 3), 3);

        let mut table = Table {
            next: u32::MAX,
            ..Default::default()
        };
        assert_eq!(table.allocate_id(), Some(1));
        let mut one = proc("one", None, "", 0);
        one.id = 1;
        table.procs.push(one);
        table.next = u32::MAX;
        assert_eq!(table.allocate_id(), Some(2));
    }
}
