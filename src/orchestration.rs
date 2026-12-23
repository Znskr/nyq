//! Durable, single-writer session inbox. The journal is authoritative; workers
//! are process-local and interrupted work is never automatically replayed.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::Notify;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub args: Value,
    pub state: String,
    pub result: Option<String>,
    pub delivered: bool,
    /// Untrusted provenance the child carried into this result. Kept outside
    /// the report text so child output cannot forge or remove it.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "crate::taint::de_labels"
    )]
    pub labels: crate::taint::Labels,
    /// The task a message joined: the one its child was already working on,
    /// whose report answers for both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined: Option<String>,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    version: u8,
    sequence: u64,
    jobs: Vec<Job>,
}
pub struct Store {
    file: File,
    pub jobs: Vec<Job>,
    sequence: u64,
    pub notify: Arc<Notify>,
    pub active: std::collections::HashSet<String>,
    pub failure: Option<String>,
    pub outputs: HashMap<String, crate::tools::ToolOutput>,
    /// A report or message arrived while this process runs. One left over
    /// from an earlier run waits for the user's next prompt instead.
    pub arrived: bool,
}
type Shared = Arc<Mutex<Store>>;
static STORES: OnceLock<Mutex<HashMap<PathBuf, Shared>>> = OnceLock::new();
const MAX_RECORD: usize = 16 * 1024 * 1024;
/// Messages that may wait for one child.
const MAX_WAITING: usize = 64;
impl Store {
    fn open(dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join("orchestration.jsonl");
        if std::fs::symlink_metadata(dir)?.file_type().is_symlink() {
            bail!("Refusing linked orchestration directory");
        }
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            if !meta.is_file() || meta.file_type().is_symlink() {
                bail!("Journal must be a regular, unlinked file");
            }
        }
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        file.try_lock()
            .context("This session's orchestration is open in another process")?;
        let mut data = Vec::new();
        Read::by_ref(&mut file)
            .take(128 * 1024 * 1024 + 1)
            .read_to_end(&mut data)?;
        if data.len() > 128 * 1024 * 1024 {
            bail!("Orchestration journal exceeds 128 MiB; preserve it for repair");
        }
        let mut jobs = Vec::new();
        let mut sequence = 0;
        let mut end = 0;
        for line in data.split_inclusive(|b| *b == b'\n') {
            if line.last() != Some(&b'\n') {
                break;
            }
            if line.len() > MAX_RECORD {
                bail!("Oversized orchestration record");
            }
            let entry: Entry = serde_json::from_slice(line)
                .context("Corrupt orchestration journal; original preserved")?;
            if entry.version != 1 || entry.sequence != sequence + 1 {
                bail!("Invalid orchestration version or sequence");
            }
            sequence = entry.sequence;
            jobs = entry.jobs;
            end += line.len();
        }
        if end != data.len() {
            let backup = dir.join(format!("orchestration-tail-{}.bin", uuid::Uuid::new_v4()));
            crate::session::write_private(&backup, &data[end..])?;
            file.set_len(end as u64)?;
            file.sync_all()?;
        }
        use std::io::{Seek, SeekFrom};
        file.seek(SeekFrom::End(0))?;
        let mut store = Self {
            file,
            jobs,
            sequence,
            notify: Arc::new(Notify::new()),
            active: Default::default(),
            failure: None,
            outputs: Default::default(),
            arrived: false,
        };
        let mut next = store.jobs.clone();
        let mut changed = false;
        for job in &mut next {
            if job.state == "running" {
                job.state = "interrupted".into();
                job.result = Some("Interrupted by process exit. Inspect workspace and child transcript before sending a new task; uncertain tool effects were not replayed.".into());
                changed = true;
            }
        }
        if changed {
            let interrupted: std::collections::HashSet<_> = next
                .iter()
                .filter(|j| j.state == "interrupted")
                .map(|j| j.name.clone())
                .collect();
            for job in &mut next {
                if job.state == "queued" && interrupted.contains(&job.name) {
                    job.state = "interrupted".into();
                    job.result = Some("Follow-up held because this child's previous run was interrupted. Inspect its checkpoint and workspace, then explicitly resend this task.".into());
                }
            }
            store.commit(next)?;
        }
        // Persist file creation as well as contents.
        #[cfg(unix)]
        File::open(dir)?.sync_all()?;
        Ok(store)
    }
    pub fn commit(&mut self, jobs: Vec<Job>) -> Result<()> {
        let mut bytes = serde_json::to_vec(&Entry {
            version: 1,
            sequence: self.sequence + 1,
            jobs: jobs.clone(),
        })?;
        bytes.push(b'\n');
        if bytes.len() > MAX_RECORD {
            bail!("Orchestration record limit reached");
        }
        use std::io::{Seek, SeekFrom};
        let start = self.file.seek(SeekFrom::End(0))?;
        if start + bytes.len() as u64 > 128 * 1024 * 1024 {
            bail!("Orchestration journal limit reached; start a new session");
        }
        if let Err(e) = self
            .file
            .write_all(&bytes)
            .and_then(|_| self.file.sync_all())
        {
            // Don't append future transitions after a partial record.
            self.file
                .set_len(start)
                .context("Journal rollback failed; restart required")?;
            self.file.sync_all()?;
            return Err(e.into());
        }
        self.sequence += 1;
        self.jobs = jobs;
        self.notify.notify_one();
        Ok(())
    }
}
pub fn store(dir: &Path) -> Result<Shared> {
    let mut stores = STORES
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some(s) = stores.get(dir) {
        return Ok(s.clone());
    }
    let s = Arc::new(Mutex::new(Store::open(dir)?));
    stores.insert(dir.to_owned(), s.clone());
    Ok(s)
}
pub fn enqueue(dir: &Path, name: &str, args: &Value) -> Result<String> {
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let id = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    if id.is_empty()
        || id.len() > 128
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        bail!("request_id must be 1–128 letters, digits, dash, underscore or dot");
    }
    if let Some(job) = s.jobs.iter().find(|j| j.id == id) {
        // The work is the model's arguments; the taint dispatch attached
        // may differ between retries of the same work.
        let work = |args: &Value| {
            let mut args = args.clone();
            if let Some(map) = args.as_object_mut() {
                map.remove(crate::tools::subagent::DELEGATION_ARG);
            }
            args
        };
        if job.name != name || work(&job.args) != work(args) {
            bail!("request_id already belongs to different work");
        }
        return Ok(id);
    }
    if s.jobs.len() >= 1000 {
        bail!("Session orchestration limit of 1000 tasks reached");
    }
    let waiting = s
        .jobs
        .iter()
        .filter(|j| j.name == name && j.state == "queued");
    if waiting.count() >= MAX_WAITING {
        bail!("{MAX_WAITING} messages already wait for `{name}`; this one was not queued");
    }
    let mut next = s.jobs.clone();
    next.push(Job {
        id: id.clone(),
        name: name.into(),
        args: args.clone(),
        state: "queued".into(),
        result: None,
        delivered: false,
        labels: Vec::new(),
        joined: None,
    });
    s.commit(next)?;
    Ok(id)
}

/// Whether a queued job is only a message: nothing in it changes how its
/// child runs, and it carries no tainted delegation, so it may join the turn
/// the child is in.
fn only_message(job: &Job) -> bool {
    job.args.as_object().is_some_and(|args| {
        args.iter().all(|(key, value)| {
            value.is_null()
                || matches!(
                    key.as_str(),
                    "action" | "name" | "id" | "task" | "description" | "mode" | "request_id"
                )
        })
    })
}

/// Take the messages waiting for `name` into the turn it is in, in order, up
/// to the first that needs a turn of its own.
pub fn join(dir: &Path, name: &str) -> Result<Vec<String>> {
    if !dir.join("orchestration.jsonl").exists() {
        return Ok(Vec::new());
    }
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let host = s
        .jobs
        .iter()
        .find(|j| j.name == name && j.state == "running")
        .map(|j| j.id.clone());
    let mut next = s.jobs.clone();
    let mut texts = Vec::new();
    for job in next
        .iter_mut()
        .filter(|j| j.name == name && j.state == "queued")
        .take_while(|j| only_message(j))
    {
        job.state = "joined".into();
        job.result =
            Some("Delivered to the child while it worked; its next report covers it.".into());
        job.delivered = true;
        job.joined.clone_from(&host);
        texts.extend(job.args["task"].as_str().map(str::to_string));
    }
    if !texts.is_empty() {
        s.commit(next)?;
    }
    Ok(texts)
}

/// Whether `name` works on a queued job right now.
pub fn is_running(dir: &Path, name: &str) -> bool {
    dir.join("orchestration.jsonl").exists()
        && store(dir).is_ok_and(|shared| {
            let s = shared.lock().unwrap_or_else(|e| e.into_inner());
            s.jobs
                .iter()
                .any(|j| j.name == name && j.state == "running")
        })
}

/// Cancel what `name` works on and what waits for it, without a report.
/// Returns how many messages it had not started on.
pub fn cancel(dir: &Path, name: &str) -> Result<usize> {
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = s.jobs.clone();
    let mut dropped = 0;
    for j in &mut next {
        if j.name == name && matches!(j.state.as_str(), "queued" | "running") {
            dropped += usize::from(j.state == "queued");
            j.state = "cancelled".into();
            j.result = Some("Cancelled by user".into());
            j.delivered = true;
        }
    }
    s.commit(next)?;
    Ok(dropped)
}

/// Cancel all work of a conversation that is being left, without a report.
/// Returns how many tasks were cut short.
pub fn leave(dir: &Path) -> Result<usize> {
    if !dir.join("orchestration.jsonl").exists() {
        return Ok(0);
    }
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    s.arrived = false;
    let mut next = s.jobs.clone();
    let mut cut = 0;
    for j in &mut next {
        if matches!(j.state.as_str(), "queued" | "running") {
            j.state = "cancelled".into();
            j.result = Some("Cancelled: the user went to another conversation".into());
            j.delivered = true;
            cut += 1;
        }
    }
    if cut > 0 {
        s.commit(next)?;
    }
    Ok(cut)
}

/// Whether a report or message came in that the parent has not seen.
pub fn has_news(dir: &Path) -> bool {
    // Not opened here: without work in this process there is no news.
    let store = STORES.get().and_then(|stores| {
        stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(dir)
            .cloned()
    });
    store.is_some_and(|shared| {
        let s = shared.lock().unwrap_or_else(|e| e.into_inner());
        s.arrived && s.jobs.iter().any(|j| !j.delivered && j.result.is_some())
    })
}
pub fn pending(dir: &Path) -> Result<bool> {
    Ok(store(dir)?
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .iter()
        .any(|j| matches!(j.state.as_str(), "queued" | "running")))
}
pub fn results(dir: &Path) -> Result<Vec<(String, String, crate::taint::Labels)>> {
    Ok(store(dir)?
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .jobs
        .iter()
        .filter(|j| !j.delivered && j.result.is_some())
        .map(|j| {
            (
                j.id.clone(),
                format!(
                    "[Child {} · task {} · {}]\n{}",
                    j.name,
                    j.id,
                    j.state,
                    j.result.as_deref().unwrap_or_default()
                ),
                j.labels.clone(),
            )
        })
        .collect())
}
pub fn acknowledge(dir: &Path, id: &str) -> Result<()> {
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let mut next = s.jobs.clone();
    if let Some(j) = next.iter_mut().find(|j| j.id == id) {
        j.delivered = true;
    }
    s.commit(next)
}
#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum WriteIdentity {
    #[cfg(unix)]
    Unix {
        dev: u64,
        ino: u64,
    },
    #[cfg(windows)]
    Windows {
        volume: u64,
        index: u64,
    },
    Path(PathBuf),
}

/// Canonicalize as much of `path` as exists and reattach the missing tail.
fn canonical_existing(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut missing = Vec::new();
    loop {
        if let Ok(real) = crate::winpath::canonicalize(&existing) {
            let mut out = real;
            for part in missing.iter().rev() {
                out.push(part);
            }
            return out;
        }
        let Some(part) = existing.file_name().map(std::ffi::OsStr::to_os_string) else {
            return path.to_path_buf();
        };
        missing.push(part);
        if !existing.pop() {
            return path.to_path_buf();
        }
    }
}

/// The identity mutually exclusive writes share. Device+inode (or the Windows
/// volume/file index) makes hardlinks and symlink aliases the same file; a
/// canonical path is the fallback for files that do not exist yet.
fn write_identity(path: &Path) -> WriteIdentity {
    let canonical = canonical_existing(path);
    if let Ok(meta) = std::fs::metadata(&canonical) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            return WriteIdentity::Unix {
                dev: meta.dev(),
                ino: meta.ino(),
            };
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION, FILE_FLAG_BACKUP_SEMANTICS,
            };
            // `MetadataExt`'s by-handle accessors are still unstable. Query the
            // same volume serial/file index through the stable Win32 handle API;
            // BACKUP_SEMANTICS also lets directories participate in identity
            // comparison when a write plan names one.
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true);
            opts.custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
            if let Ok(file) = opts.open(&canonical) {
                let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
                if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } != 0 {
                    return WriteIdentity::Windows {
                        volume: u64::from(info.dwVolumeSerialNumber),
                        index: (u64::from(info.nFileIndexHigh) << 32)
                            | u64::from(info.nFileIndexLow),
                    };
                }
            }
        }
    }
    WriteIdentity::Path(canonical)
}

/// Per-workspace write exclusion. Every mutating call holds this while it
/// runs. Writers that declare their paths share a gate through per-path
/// mutexes, so disjoint writes (checked by the dispatch wave scheduler)
/// overlap; a writer that cannot declare its paths takes the gate
/// exclusively and excludes all other writers.
pub struct Writer {
    /// Shared by declared-path writers; exclusive for unknown writers.
    gate: Arc<tokio::sync::RwLock<()>>,
    /// One mutex per canonical declared write identity.
    paths: Mutex<HashMap<WriteIdentity, Arc<tokio::sync::Mutex<()>>>>,
}

/// A held writer lock: the gate plus any per-path mutexes.
pub struct WriterGuard {
    _read: Option<tokio::sync::OwnedRwLockReadGuard<()>>,
    _write: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    _paths: Vec<tokio::sync::OwnedMutexGuard<()>>,
}

impl Writer {
    /// Lock the declared write `paths`: shared gate plus each path's mutex,
    /// taken in sorted order so concurrent writers cannot deadlock.
    pub async fn lock_paths(self: &Arc<Self>, paths: &[PathBuf]) -> WriterGuard {
        let gate = self.gate.clone().read_owned().await;
        let mut sorted: Vec<WriteIdentity> = paths.iter().map(|p| write_identity(p)).collect();
        sorted.sort();
        sorted.dedup();
        let mut held = Vec::with_capacity(sorted.len());
        for path in sorted {
            let lock = self
                .paths
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(path)
                .or_default()
                .clone();
            held.push(lock.lock_owned().await);
        }
        WriterGuard {
            _read: Some(gate),
            _write: None,
            _paths: held,
        }
    }

    /// Exclusive access for a call whose write paths cannot be listed.
    pub async fn lock_unknown(self: &Arc<Self>) -> WriterGuard {
        WriterGuard {
            _read: None,
            _write: Some(self.gate.clone().write_owned().await),
            _paths: Vec::new(),
        }
    }
}

pub fn writer(cwd: &Path) -> Arc<Writer> {
    static WRITERS: OnceLock<Mutex<HashMap<PathBuf, Arc<Writer>>>> = OnceLock::new();
    WRITERS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entry(cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned()))
        .or_insert_with(|| {
            Arc::new(Writer {
                gate: Arc::new(tokio::sync::RwLock::new(())),
                paths: Mutex::new(HashMap::new()),
            })
        })
        .clone()
}

/// Deliver a message to the parent: an already-finished job, so the
/// between-step delivery puts it into the parent's transcript as evidence.
/// `labels` is the untrusted provenance of what the sender has seen.
pub fn post(dir: &Path, from: &str, text: &str, labels: crate::taint::Labels) -> Result<String> {
    let shared = store(dir)?;
    let mut s = shared.lock().unwrap_or_else(|e| e.into_inner());
    if s.jobs.len() >= 1000 {
        bail!("Session orchestration limit of 1000 tasks reached");
    }
    let id = uuid::Uuid::new_v4().to_string();
    let mut next = s.jobs.clone();
    next.push(Job {
        id: id.clone(),
        name: from.into(),
        args: serde_json::json!({"action": "message"}),
        state: "succeeded".into(),
        result: Some(format!("[message from {from}] {text}")),
        delivered: false,
        labels,
        joined: None,
    });
    s.arrived = true;
    s.commit(next)?;
    Ok(id)
}

/// Jobs whose id or child name is in `ids`, and those such a job joined, in
/// journal order.
pub fn matching(dir: &Path, ids: &[String]) -> Result<Vec<Job>> {
    let shared = store(dir)?;
    let s = shared.lock().unwrap_or_else(|e| e.into_inner());
    let named = |j: &Job| ids.iter().any(|i| *i == j.id || *i == j.name);
    let hosts: Vec<&String> = s
        .jobs
        .iter()
        .filter(|j| named(j))
        .filter_map(|j| j.joined.as_ref())
        .collect();
    Ok(s.jobs
        .iter()
        .filter(|j| named(j) || hosts.contains(&&j.id))
        .cloned()
        .collect())
}

/// Take a finished job's full output (its undo log), if the worker left one.
pub fn take_output(dir: &Path, id: &str) -> Result<Option<crate::tools::ToolOutput>> {
    Ok(store(dir)?
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .outputs
        .remove(id))
}

/// Child contexts inherit the parent's usage session ID, not its journal path.
pub fn enabled(session_id: &str) -> bool {
    STORES.get().is_some_and(|stores| {
        stores
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .any(|p| p.file_stem().and_then(|s| s.to_str()) == Some(session_id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn writer_aliases_share_one_file_identity() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real.txt");
        std::fs::write(&real, b"x").unwrap();
        let hard = d.path().join("hard.txt");
        std::fs::hard_link(&real, &hard).unwrap();
        let w = writer(d.path());
        let guard = w.lock_paths(std::slice::from_ref(&real)).await;
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(40),
            w.lock_paths(std::slice::from_ref(&hard))
        )
        .await
        .is_err());
        drop(guard);
        w.lock_paths(&[hard]).await;
        #[cfg(unix)]
        {
            let link = d.path().join("link.txt");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let guard = w.lock_paths(&[real]).await;
            assert!(tokio::time::timeout(
                std::time::Duration::from_millis(40),
                w.lock_paths(&[link])
            )
            .await
            .is_err());
            drop(guard);
        }
    }

    #[test]
    fn durable_queue_and_retry() {
        let d = tempfile::tempdir().unwrap();
        let args = serde_json::json!({"task":"inspect", "request_id":"one"});
        assert_eq!(enqueue(d.path(), "reader", &args).unwrap(), "one");
        enqueue(d.path(), "reader", &args).unwrap();
        assert_eq!(store(d.path()).unwrap().lock().unwrap().jobs.len(), 1);
        assert!(enqueue(d.path(), "other", &args).is_err());
    }
    /// Open a store that was just closed. A process that another test is
    /// starting right now has a copy of the lock for a moment.
    fn reopen(dir: &Path) -> Store {
        for _ in 0..100 {
            if let Ok(store) = Store::open(dir) {
                return store;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        Store::open(dir).unwrap()
    }
    #[test]
    fn restart_marks_running_interrupted_and_preserves_queue() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path()).unwrap();
        let j = |state: &str| Job {
            id: state.into(),
            name: state.into(),
            args: Value::Null,
            state: state.into(),
            result: None,
            delivered: false,
            labels: Vec::new(),
            joined: None,
        };
        s.commit(vec![j("running"), j("queued")]).unwrap();
        assert!(Store::open(d.path()).is_err());
        drop(s);
        let s = reopen(d.path());
        assert_eq!(s.jobs[0].state, "interrupted");
        assert_eq!(s.jobs[1].state, "queued");
    }
    #[test]
    fn queued_followup_is_held_after_uncertain_previous_run() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path()).unwrap();
        let job = |state: &str| Job {
            id: state.into(),
            name: "same-child".into(),
            args: Value::Null,
            state: state.into(),
            result: None,
            delivered: false,
            labels: Vec::new(),
            joined: None,
        };
        s.commit(vec![job("running"), job("queued")]).unwrap();
        drop(s);
        let s = reopen(d.path());
        assert!(s.jobs.iter().all(|j| j.state == "interrupted"));
        assert!(s.jobs[1]
            .result
            .as_ref()
            .unwrap()
            .contains("explicitly resend"));
    }

    #[test]
    fn posted_message_is_a_pending_result() {
        let d = tempfile::tempdir().unwrap();
        let id = post(d.path(), "worker", "found it", Vec::new()).unwrap();
        let results = results(d.path()).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, id);
        assert!(results[0].1.contains("[message from worker] found it"));
        assert!(!pending(d.path()).unwrap());
        assert_eq!(matching(d.path(), &["worker".into()]).unwrap().len(), 1);
        assert_eq!(
            matching(d.path(), std::slice::from_ref(&id)).unwrap().len(),
            1
        );
        assert!(matching(d.path(), &["other".into()]).unwrap().is_empty());
        assert!(take_output(d.path(), &id).unwrap().is_none());
    }

    #[test]
    fn truncated_tail_recovers_but_complete_corruption_is_rejected() {
        let d = tempfile::tempdir().unwrap();
        let mut s = Store::open(d.path()).unwrap();
        s.commit(vec![]).unwrap();
        s.file.write_all(b"{partial").unwrap();
        drop(s);
        let mut s = reopen(d.path());
        assert_eq!(s.sequence, 1);
        s.file.write_all(b"invalid\n").unwrap();
        drop(s);
        assert!(Store::open(d.path()).is_err());
    }
}
