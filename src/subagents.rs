//! Named subagents: their saved state (one JSON file per subagent next to the
//! session, `<session id>.agents/<name>.json`, so resuming a session restores
//! them), the live registry the TUI draws progress lines from, and `/agents`.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::types::{Item, Usage};

pub const MAX_NAME: usize = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// Working on a message (a stale `running` on disk reads as interrupted).
    Running,
    /// Finished its last message; ready for follow-ups.
    Idle,
    /// Its last message was cancelled, timed out or failed part-way.
    Interrupted,
    /// Stopped by the user or the model; `resume` reopens it.
    Stopped,
}

impl Status {
    pub fn label(self) -> &'static str {
        match self {
            Status::Running => "running",
            Status::Idle => "idle",
            Status::Interrupted => "interrupted",
            Status::Stopped => "stopped",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub name: String,
    /// "explore" or "general".
    pub mode: String,
    #[serde(default)]
    pub description: String,
    pub created: DateTime<Utc>,
    pub updated: DateTime<Utc>,
    pub status: Status,
    /// Messages it has worked on.
    #[serde(default)]
    pub turns: u32,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub items: Vec<Item>,
    /// "worktree" when the child works in its own git worktree; fixed at
    /// creation. Absent (shared workspace) in records from older versions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<String>,
    /// The child's live worktree; None once merged or removed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<crate::worktree::Worktree>,
    /// The taint its current message was delegated with, kept so a resumed
    /// turn still treats that message as evidence (see `crate::taint`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delegation: Option<crate::taint::Delegation>,
    /// What its taint index keeps across turns: the tainted messages it was
    /// given and the files written from untrusted content (see
    /// `crate::taint::Ledger`). Absent in records from older versions.
    #[serde(
        default,
        deserialize_with = "crate::taint::de_ledger",
        skip_serializing_if = "crate::taint::Ledger::is_empty"
    )]
    pub taint: crate::taint::Ledger,
    /// The agent profile it was created with, as it was then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<crate::agent_profiles::Profile>,
}

impl Record {
    pub fn new(name: &str, mode: &str, description: &str) -> Self {
        let now = Utc::now();
        Self {
            name: name.into(),
            mode: mode.into(),
            description: description.into(),
            created: now,
            updated: now,
            status: Status::Idle,
            turns: 0,
            tool_calls: 0,
            usage: Usage::default(),
            items: Vec::new(),
            isolation: None,
            worktree: None,
            delegation: None,
            taint: Default::default(),
            profile: None,
        }
    }

    /// The status, with a `running` left behind by a dead process as interrupted.
    pub fn effective_status(&self, dir: &Path) -> Status {
        match self.status {
            Status::Running if !is_live(&key(dir, &self.name)) => Status::Interrupted,
            s => s,
        }
    }

    /// The last non-empty answer.
    pub fn last_answer(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|i| match i {
            Item::Assistant { text } if !text.trim().is_empty() => Some(text.trim()),
            _ => None,
        })
    }
}

/// Where a session's subagents are kept.
pub fn store_dir(session_path: &Path) -> PathBuf {
    session_path.with_extension("agents")
}

/// Letters, digits, `-` and `_`; it is also the file name.
/// A saved child mode cannot be more permissive than the parent. `general`
/// and `external:` stay only when the parent is yolo; anything else is explore.
pub fn clamp_mode(saved: &str, parent: crate::permissions::Mode) -> String {
    let open = parent.is_yolo();
    if let Some(name) = saved.strip_prefix("external:") {
        if open
            && !name.is_empty()
            && !name.contains('/')
            && !name.contains(' ')
            && !name.contains('\0')
        {
            return saved.to_string();
        }
        return "explore".into();
    }
    if saved == "general" && open {
        "general".into()
    } else {
        "explore".into()
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

pub fn load(dir: &Path, name: &str) -> Result<Option<Record>> {
    if !valid_name(name) {
        bail!(
            "invalid subagent name `{name}` (use letters, digits, '-' and '_', at most {MAX_NAME})"
        );
    }
    let p = path(dir, name);
    match std::fs::read(&p) {
        Ok(data) => Ok(Some(
            serde_json::from_slice(&data).with_context(|| format!("reading {}", p.display()))?,
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", p.display())),
    }
}

/// Copy the named subagents of one session to another (`/fork`). Queued tasks
/// stay with the original, so nothing runs twice.
pub fn copy_all(from: &Path, to: &Path) -> Result<()> {
    let from_dir = store_dir(from);
    let Ok(entries) = std::fs::read_dir(&from_dir) else {
        return Ok(());
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|_| path.extension().is_some_and(|e| e == "json"))
        else {
            continue;
        };
        names.push(name.to_string());
    }
    copy(from, to, &names)
}

/// The same for some of them.
pub fn copy(from: &Path, to: &Path, names: &[String]) -> Result<()> {
    let (from, to) = (store_dir(from), store_dir(to));
    for name in names {
        if let Some(record) = load(&from, name)? {
            save(&to, &record)?;
        }
    }
    Ok(())
}

/// The named subagents a conversation had started before item `at` and has
/// not used since: the saved ones are as they were then.
pub fn as_of(session: &Path, items: &[Item], at: usize) -> Vec<String> {
    let uses = |items: &[Item], name: &str| {
        items.iter().any(|item| {
            let Item::ToolCall { arguments, .. } = item else {
                return false;
            };
            let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
            args["name"] == name || args["id"] == name
        })
    };
    list(&store_dir(session))
        .into_iter()
        .map(|r| r.name)
        .filter(|name| uses(&items[..at], name) && !uses(&items[at..], name))
        .collect()
}

pub fn save(dir: &Path, record: &Record) -> Result<()> {
    let p = path(dir, &record.name);
    let data = serde_json::to_vec(record)?;
    crate::session::write_private(&p, &data).with_context(|| format!("saving {}", p.display()))
}

/// Every saved subagent, oldest first.
pub fn list(dir: &Path) -> Vec<Record> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut all: Vec<Record> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| serde_json::from_slice(&std::fs::read(p).ok()?).ok())
        .collect();
    all.sort_by_key(|r: &Record| r.created);
    all
}

/// How many subagents a session may keep.
pub const MAX_OPEN: usize = 256;

/// An error when a session has no room for another subagent.
pub fn check_room(dir: &Path) -> Result<()> {
    let open = std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .count()
    });
    anyhow::ensure!(
        open < MAX_OPEN,
        "this session already has {MAX_OPEN} subagents; close those that are done first"
    );
    Ok(())
}

/// What the parent is told about a subagent with each request.
#[derive(Clone, Deserialize)]
struct Brief {
    name: String,
    mode: String,
    #[serde(default)]
    description: String,
    created: DateTime<Utc>,
    status: Status,
    #[serde(default)]
    profile: Option<crate::agent_profiles::Profile>,
}

/// The [`Brief`] in a record's file, read again only when the file changed:
/// a record holds a whole conversation.
fn brief(path: &Path) -> Option<Brief> {
    type Seen = (std::time::SystemTime, u64, Brief);
    static SEEN: Mutex<std::collections::BTreeMap<PathBuf, Seen>> =
        Mutex::new(std::collections::BTreeMap::new());
    let meta = std::fs::metadata(path).ok()?;
    let at = (meta.modified().ok()?, meta.len());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((modified, len, brief)) = seen.get(path) {
        if (*modified, *len) == at {
            return Some(brief.clone());
        }
    }
    let brief: Brief = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    seen.insert(path.to_path_buf(), (at.0, at.1, brief.clone()));
    Some(brief)
}

/// The note that lists a session's subagents for its main agent ("" without
/// any): what each is doing and what it is for.
pub fn roster(dir: &Path) -> String {
    const SHOWN: usize = 30;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return String::new();
    };
    let mut all: Vec<Brief> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| brief(&p))
        .collect();
    if all.is_empty() {
        return String::new();
    }
    all.sort_by_key(|b| b.created);
    let mut out = String::from(
        "- Your subagents (send related work to one that has the context; close one you no longer need):",
    );
    let more = all.len().saturating_sub(SHOWN);
    for b in &all[more..] {
        let state = match b.status {
            _ if is_live(&key(dir, &b.name)) => "working",
            Status::Running | Status::Interrupted => "cut short",
            s => s.label(),
        };
        let profile = b
            .profile
            .as_ref()
            .map(|p| format!(", profile {}", p.name))
            .unwrap_or_default();
        out.push_str(&format!("\n  - {} ({}{profile}): {state}", b.name, b.mode));
        if !b.description.is_empty() {
            out.push_str(&format!(" · {}", flat(&b.description, 100)));
        }
    }
    if more > 0 {
        out.push_str(&format!("\n  - and {more} older ones (action list)"));
    }
    out
}

/// Remove a subagent for good, stopping it first if it is working. When the
/// user does it, the parent is told about work it was waiting for.
pub fn close(dir: &Path, name: &str, by_user: bool) -> Result<String> {
    let Some(record) = load(dir, name)? else {
        bail!("No subagent named `{name}` in this session.");
    };
    let mut lost = String::new();
    if dir.join("orchestration.jsonl").exists() {
        let owed = crate::orchestration::matching(dir, &[name.to_string()])?
            .iter()
            .any(|j| matches!(j.state.as_str(), "queued" | "running"));
        lost = dropped(crate::orchestration::cancel(dir, name)?);
        if owed && by_user {
            crate::orchestration::post(
                dir,
                name,
                "The user closed this subagent; its work was cancelled.",
                Vec::new(),
            )?;
        }
    }
    if cancel_live(&key(dir, name), true) {
        return Ok(format!(
            "Closing `{name}`; its current work is cancelled.{lost}"
        ));
    }
    forget(dir, record)?;
    Ok(format!("Closed `{name}`.{lost}"))
}

/// " 2 waiting messages were dropped." or nothing.
fn dropped(messages: usize) -> String {
    match messages {
        0 => String::new(),
        1 => " 1 waiting message was dropped.".into(),
        n => format!(" {n} waiting messages were dropped."),
    }
}

/// Delete a subagent's files, with an unmerged worktree.
pub(crate) fn forget(dir: &Path, record: Record) -> Result<()> {
    if let Some(wt) = record.worktree {
        wt.remove()?;
    }
    std::fs::remove_file(path(dir, &record.name))
        .with_context(|| format!("deleting subagent {}", record.name))
}

/// Cancel all subagents of a conversation the user is leaving. Returns how
/// many tasks that cut short.
pub fn leave(session: &Path) -> usize {
    let dir = store_dir(session);
    let cut = crate::orchestration::leave(&dir).unwrap_or_else(|e| {
        crate::ui::error(&format!("{e:#}"));
        0
    });
    let prefix = key(&dir, "");
    for l in live().iter() {
        if l.key.as_ref().is_some_and(|k| k.starts_with(&prefix)) {
            l.cancel.cancel();
        }
    }
    cut
}

/// Returns once a subagent of `session` has reported or sent a message.
pub async fn news(session: Option<&Path>) {
    let Some(dir) = session.map(store_dir) else {
        return std::future::pending().await;
    };
    while !crate::orchestration::has_news(&dir) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Whether conversation `of` has subagents at work.
pub fn working(of: crate::instance::Id) -> bool {
    live().iter().any(|l| l.instance == of)
}

/// Mark a subagent stopped, cancelling it if it is working.
pub fn stop(dir: &Path, name: &str) -> Result<String> {
    let Some(mut record) = load(dir, name)? else {
        bail!("No subagent named `{name}` in this session.");
    };
    let mut lost = String::new();
    if dir.join("orchestration.jsonl").exists() {
        lost = dropped(crate::orchestration::cancel(dir, name)?);
    }
    let was_live = cancel_live(&key(dir, name), false);
    let mut removed = String::new();
    if !was_live {
        record.status = Status::Stopped;
        record.updated = Utc::now();
        // Stopping discards an isolated child's unmerged worktree. A live
        // child's runner removes it once the turn has wound down.
        if let Some(wt) = record.worktree.take() {
            wt.remove()?;
            removed = format!(" Its worktree {} was removed.", wt.path.display());
        }
        save(dir, &record)?;
    }
    Ok(if was_live {
        format!("Stopping `{name}`; its current work is cancelled.{lost}")
    } else if record.isolation.is_some() {
        format!("Stopped `{name}`.{removed}{lost}")
    } else {
        format!("Stopped `{name}`. Resume it to send it more messages.{lost}")
    })
}

/// What stopping the parent's turn did to its named subagents: those
/// updated since `since` that are now interrupted or stopped, as
/// `name (status)`. Their transcripts are kept and `resume` continues them.
fn cut_short_since(dir: &Path, since: DateTime<Utc>) -> Vec<String> {
    list(dir)
        .into_iter()
        .filter(|r| r.updated >= since)
        .filter_map(|r| match r.effective_status(dir) {
            s @ (Status::Interrupted | Status::Stopped) => {
                Some(format!("{} ({})", r.name, s.label()))
            }
            _ => None,
        })
        .collect()
}

/// The notice after an interrupted turn, naming subagents it cut short.
pub fn interrupted_notice(session: Option<&Path>, since: DateTime<Utc>) -> String {
    let cut = session
        .map(|p| cut_short_since(&store_dir(p), since))
        .unwrap_or_default();
    if cut.is_empty() {
        return "Interrupted.".into();
    }
    format!(
        "Interrupted. Subagents stopped with it: {}. Their work so far is kept; ask nyq to resume them, or see /agents.",
        cut.join(", ")
    )
}

// ------------------------------------------------------------ live registry

struct Live {
    id: u64,
    instance: crate::instance::Id,
    /// `<store dir>#<name>` for named subagents.
    key: Option<String>,
    label: String,
    started: Instant,
    calls: usize,
    last: String,
    /// When the call named in `last` began, while it runs.
    call: Option<Instant>,
    cancel: CancellationToken,
    stopped: bool,
    /// Its record goes once it has wound down.
    closed: bool,
}

impl Live {
    /// The call it is in, for how long: `bash npm test for 4m12s`.
    fn in_call(&self) -> Option<String> {
        self.call.map(|at| {
            let took = crate::agent::short_time(at.elapsed());
            format!("{} for {took}", self.last)
        })
    }
}

static LIVE: Mutex<Vec<Live>> = Mutex::new(Vec::new());
static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

fn live() -> std::sync::MutexGuard<'static, Vec<Live>> {
    LIVE.lock().unwrap_or_else(|e| e.into_inner())
}

pub fn key(dir: &Path, name: &str) -> String {
    format!("{}#{name}", dir.display())
}

pub fn is_live(key: &str) -> bool {
    live().iter().any(|l| l.key.as_deref() == Some(key))
}

/// What the running subagent `name` is doing: `working, in bash npm test for
/// 4m12s`; None when it isn't running.
pub fn activity(dir: &Path, name: &str) -> Option<String> {
    let key = key(dir, name);
    let all = live();
    let l = all.iter().find(|l| l.key.as_ref() == Some(&key))?;
    Some(match l.in_call() {
        Some(call) => format!("working, in {call}"),
        None => "working".into(),
    })
}

fn cancel_live(key: &str, close: bool) -> bool {
    let mut all = live();
    let mut hit = false;
    for l in all.iter_mut().filter(|l| l.key.as_deref() == Some(key)) {
        l.stopped = true;
        l.closed |= close;
        l.cancel.cancel();
        hit = true;
    }
    hit
}

/// A running subagent's entry in the live registry; removed on drop.
pub struct LiveGuard(u64);

impl LiveGuard {
    /// Register a running subagent; None when `key` is already running.
    pub fn start(key: Option<String>, label: &str, cancel: CancellationToken) -> Option<Self> {
        let mut all = live();
        if key.is_some() && all.iter().any(|l| l.key == key) {
            return None;
        }
        let id = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        all.push(Live {
            id,
            instance: crate::instance::current(),
            key,
            label: label.into(),
            started: Instant::now(),
            calls: 0,
            last: String::new(),
            call: None,
            cancel,
            stopped: false,
            closed: false,
        });
        Some(Self(id))
    }

    pub fn tool(&self, tool: &str, summary: &str) {
        if let Some(l) = live().iter_mut().find(|l| l.id == self.0) {
            l.calls += 1;
            let shown = format!("{tool} {summary}");
            l.last = crate::tools::redact::scrub(shown.trim()).into_owned();
            l.call = Some(Instant::now());
        }
    }

    /// The call [`Self::tool`] named has ended.
    pub fn tool_done(&self) {
        if let Some(l) = live().iter_mut().find(|l| l.id == self.0) {
            l.call = None;
        }
    }

    /// Whether it was closed while it worked.
    pub fn closed(&self) -> bool {
        live().iter().any(|l| l.id == self.0 && l.closed)
    }

    /// Whether `stop` cancelled it.
    pub fn stopped(&self) -> bool {
        live().iter().any(|l| l.id == self.0 && l.stopped)
    }
}

impl Drop for LiveGuard {
    fn drop(&mut self) {
        live().retain(|l| l.id != self.0);
    }
}

/// One compact line per running subagent of `of`, for the TUI's status area.
pub fn live_lines(of: crate::instance::Id) -> Vec<String> {
    live()
        .iter()
        .filter(|l| l.instance == of)
        .map(|l| {
            let calls = match l.calls {
                0 => "starting".to_string(),
                1 => "1 tool call".to_string(),
                n => format!("{n} tool calls"),
            };
            let long = |at: &Instant| at.elapsed().as_secs() >= 60;
            let last = match l.in_call().filter(|_| l.call.as_ref().is_some_and(long)) {
                Some(call) => format!(" · {call}"),
                None if l.last.is_empty() => String::new(),
                None => format!(" · {}", l.last),
            };
            format!(
                "{} · {calls}{last} ({}s)",
                l.label,
                l.started.elapsed().as_secs()
            )
        })
        .collect()
}

// ------------------------------------------------------------ /agents

pub const USAGE: &str =
    "Usage: /agents [list|show NAME|send NAME MESSAGE|resume NAME|stop NAME|close NAME]";

pub(crate) fn ago(t: DateTime<Utc>) -> String {
    let s = (Utc::now() - t).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s ago"),
        60..3600 => format!("{}m ago", s / 60),
        3600..86400 => format!("{}h ago", s / 3600),
        _ => format!("{}d ago", s / 86400),
    }
}

fn flat(s: &str, max: usize) -> String {
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if s.chars().count() > max {
        format!("{}…", s.chars().take(max - 1).collect::<String>())
    } else {
        s
    }
}

pub fn list_lines(dir: &Path) -> Vec<String> {
    let all = list(dir);
    if all.is_empty() {
        return vec![
            "No named subagents in this session (the model creates them with subagent `name`)."
                .into(),
        ];
    }
    let w = all.iter().map(|r| r.name.len()).max().unwrap_or(4).max(4);
    let mut lines = vec![format!(
        "{:w$}  {:7}  {:11}  {:>5}  {:>5}  {:8}  description",
        "name", "mode", "status", "turns", "tools", "updated"
    )];
    for r in &all {
        lines.push(
            format!(
                "{:w$}  {:7}  {:11}  {:>5}  {:>5}  {:8}  {}",
                r.name,
                r.mode,
                r.effective_status(dir).label(),
                r.turns,
                r.tool_calls,
                ago(r.updated),
                flat(&r.description, 60)
            )
            .trim_end()
            .to_string(),
        );
    }
    if dir.join("orchestration.jsonl").exists() {
        match crate::orchestration::store(dir) {
            Ok(shared) => {
                let store = shared.lock().unwrap_or_else(|e| e.into_inner());
                for job in &store.jobs {
                    lines.push(format!(
                        "task {} · {} · {}{}",
                        job.id,
                        job.name,
                        job.state,
                        if job.result.is_some() && !job.delivered {
                            " · result pending"
                        } else {
                            ""
                        }
                    ));
                }
            }
            Err(e) => lines.push(format!("Orchestration: {e:#}")),
        }
    }
    lines
}

/// A subagent's details and a digest of its transcript.
pub fn show_lines(dir: &Path, name: &str, max_items: usize) -> Result<Vec<String>> {
    let Some(r) = load(dir, name)? else {
        bail!("No subagent named `{name}` in this session.");
    };
    let mut lines = vec![
        format!(
            "{} · {} · {}",
            r.name,
            r.mode,
            r.effective_status(dir).label()
        ),
        format!(
            "  {} turns · {} tool calls · ↑{} ↓{} tokens · created {} · updated {}",
            r.turns,
            r.tool_calls,
            r.usage.input_tokens,
            r.usage.output_tokens,
            ago(r.created),
            ago(r.updated)
        ),
    ];
    if !r.description.is_empty() {
        lines.push(format!("  {}", flat(&r.description, 200)));
    }
    let digest: Vec<String> = r
        .items
        .iter()
        .filter_map(|i| match i {
            Item::User { text, .. } => Some(format!("  ▸ {}", flat(text, 160))),
            Item::Assistant { text } if !text.trim().is_empty() => {
                Some(format!("  ◂ {}", flat(text, 160)))
            }
            Item::ToolCall {
                name, arguments, ..
            } => Some(format!("    {name} {}", flat(arguments, 100))),
            Item::Compaction { .. } => Some("  (earlier messages compacted)".into()),
            _ => None,
        })
        .collect();
    if let Some(doing) = activity(dir, name) {
        lines.push(format!("  {doing}"));
    }
    if digest.len() > max_items {
        lines.push(format!("  … {} earlier entries", digest.len() - max_items));
    }
    lines.extend(
        digest
            .into_iter()
            .rev()
            .take(max_items)
            .collect::<Vec<_>>()
            .into_iter()
            .rev(),
    );
    Ok(lines)
}

/// `/agents ARGS` for the session stored at `session_path`.
pub fn command(session_path: Option<&Path>, args: &[&str]) -> Result<Vec<String>> {
    let Some(session_path) = session_path else {
        bail!("No session: subagents are kept with a saved session.");
    };
    let dir = store_dir(session_path);
    Ok(match args {
        [] | ["list"] => list_lines(&dir),
        ["show" | "inspect", name] => show_lines(&dir, name, 30)?,
        ["send", name, message @ ..] if !message.is_empty() => {
            if !valid_name(name) {
                bail!("Invalid child name");
            }
            let record =
                load(&dir, name)?.ok_or_else(|| anyhow::anyhow!("No child named `{name}`"))?;
            if record.status == Status::Stopped {
                bail!("Resume `{name}` first");
            }
            let args = serde_json::json!({"action":"send", "name":name, "task":message.join(" "), "mode":record.mode});
            let id = crate::orchestration::enqueue(&dir, name, &args)?;
            vec![if is_live(&key(&dir, name)) {
                format!("Task {id}: `{name}` reads it at its next step.")
            } else {
                format!("Queued task {id} for `{name}`.")
            }]
        }
        ["resume", name] => {
            let mut record =
                load(&dir, name)?.ok_or_else(|| anyhow::anyhow!("No child named `{name}`"))?;
            if is_live(&key(&dir, name)) {
                bail!("Child is still running");
            }
            record.status = Status::Idle;
            save(&dir, &record)?;
            vec![format!(
                "Reopened `{name}` for new messages. Interrupted tool effects are not replayed."
            )]
        }
        ["stop", name] => vec![stop(&dir, name)?],
        ["close" | "delete" | "remove", name] => vec![close(&dir, name, true)?],
        _ => vec![USAGE.into()],
    })
}

tokio::task_local! {
    pub(crate) static CHECKPOINT: (PathBuf, String);
}

pub(crate) fn checkpoint(items: &[Item]) -> Result<()> {
    CHECKPOINT
        .try_with(|(dir, name)| -> Result<()> {
            let mut record =
                load(dir, name)?.ok_or_else(|| anyhow::anyhow!("Child record disappeared"))?;
            record.items = items.to_vec();
            record.updated = Utc::now();
            save(dir, &record)
        })
        .unwrap_or(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fork_takes_subagents_unchanged_since_its_prompt() {
        let t = tempfile::tempdir().unwrap();
        let (from, to) = (t.path().join("a.jsonl"), t.path().join("b.jsonl"));
        for name in ["early", "both", "late"] {
            save(&store_dir(&from), &Record::new(name, "explore", "")).unwrap();
        }
        let call = |name: &str| Item::ToolCall {
            id: name.into(),
            name: "subagent".into(),
            arguments: serde_json::json!({ "name": name }).to_string(),
        };
        let items = [
            call("early"),
            call("both"),
            Item::user("x"),
            call("both"),
            call("late"),
        ];
        let names = as_of(&from, &items, 2);
        assert_eq!(names, ["early"]);
        copy(&from, &to, &names).unwrap();
        assert_eq!(list(&store_dir(&to)).len(), 1);
    }

    #[test]
    fn an_interrupted_turn_names_the_subagents_it_cut_short() {
        let t = tempfile::tempdir().unwrap();
        let session = t.path().join("s.jsonl");
        let dir = store_dir(&session);
        let since = Utc::now();
        let mut old = Record::new("old", "general", "earlier");
        old.status = Status::Interrupted;
        old.updated = since - chrono::Duration::hours(1);
        let mut scout = Record::new("scout", "explore", "find it");
        scout.status = Status::Interrupted;
        let mut done = Record::new("done", "explore", "finished");
        done.status = Status::Idle;
        for r in [&old, &scout, &done] {
            save(&dir, r).unwrap();
        }
        assert_eq!(cut_short_since(&dir, since), ["scout (interrupted)"]);
        let notice = interrupted_notice(Some(&session), since);
        assert!(
            notice.starts_with("Interrupted. Subagents stopped with it: scout (interrupted)."),
            "{notice}"
        );
        assert_eq!(interrupted_notice(None, since), "Interrupted.");
    }

    #[test]
    fn store_round_trip_and_commands() {
        let t = tempfile::tempdir().unwrap();
        let session = t.path().join("sessions/abc.jsonl");
        let dir = store_dir(&session);
        assert_eq!(dir, t.path().join("sessions/abc.agents"));
        assert!(command(Some(&session), &[]).unwrap()[0].starts_with("No named subagents"));

        let mut r = Record::new("scout", "explore", "find the parser");
        r.items = vec![
            Item::user("look"),
            Item::Assistant {
                text: "found it".into(),
            },
        ];
        r.turns = 1;
        save(&dir, &r).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("scout.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let back = load(&dir, "scout").unwrap().unwrap();
        assert_eq!(back.last_answer(), Some("found it"));
        assert!(load(&dir, "../x").is_err());
        assert!(load(&dir, "ghost").unwrap().is_none());

        let lines = command(Some(&session), &["list"]).unwrap();
        assert!(
            lines[1].starts_with("scout") && lines[1].contains("idle"),
            "{lines:?}"
        );
        let lines = command(Some(&session), &["show", "scout"]).unwrap();
        assert!(
            lines.iter().any(|l| l.contains("▸ look"))
                && lines.iter().any(|l| l.contains("◂ found it")),
            "{lines:?}"
        );

        // A `running` record from a dead process reads as interrupted.
        let mut stale = back.clone();
        stale.status = Status::Running;
        save(&dir, &stale).unwrap();
        assert_eq!(
            load(&dir, "scout").unwrap().unwrap().effective_status(&dir),
            Status::Interrupted
        );

        assert!(command(Some(&session), &["stop", "scout"]).unwrap()[0].starts_with("Stopped"));
        assert_eq!(
            load(&dir, "scout").unwrap().unwrap().status,
            Status::Stopped
        );
        assert!(command(Some(&session), &["stop", "ghost"]).is_err());
        command(Some(&session), &["delete", "scout"]).unwrap();
        assert!(list(&dir).is_empty());
        assert_eq!(command(Some(&session), &["what"]).unwrap(), [USAGE]);
        assert!(command(None, &[]).is_err());
    }

    #[test]
    fn live_registry_tracks_and_stops() {
        let cancel = CancellationToken::new();
        let k = key(Path::new("/tmp/live-test.agents"), "w");
        let guard = LiveGuard::start(Some(k.clone()), "w: task", cancel.clone()).unwrap();
        assert!(LiveGuard::start(Some(k.clone()), "again", CancellationToken::new()).is_none());
        guard.tool("read_file", "src/a.rs");
        assert!(live_lines(crate::instance::FIRST)
            .iter()
            .any(|l| l.starts_with("w: task · 1 tool call · read_file src/a.rs")));
        assert!(cancel_live(&k, false));
        assert!(cancel.is_cancelled() && guard.stopped());
        drop(guard);
        assert!(!is_live(&k));
    }
}
