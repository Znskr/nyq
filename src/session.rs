//! Saved conversations: one JSONL file per session under `<home>/sessions`.
//!
//! Line 1 is a header (`{"type":"session",...}`). Later metadata lines are
//! `{"type":"title","title":...}` from `/rename`, `{"type":"prefs",...}` with
//! the model settings in effect (and the folder, once it is resumed in another),
//! and `{"type":"permissions","state":...}` with
//! the session's permission grants and, in an optional `taint` field, the
//! main agent's taint ledger (`crate::taint::Ledger`: tainted inputs and
//! files written from untrusted content), the latest of each wins. Every other
//! line is one [`Item`]. Files are append-only, so a crash can at worst
//! truncate the last line, which loading tolerates.
//!
//! Listings read each file once and cache the result in `<id>.summary`,
//! reused while the transcript's size and modification time are unchanged.
//!
//! Two sidecars keep crash-safety records out of the transcript, so older
//! nyq versions (which treat unknown lines as corruption) can still open it:
//!
//! - `<id>.calls`, the call journal: side-effecting tool calls that were
//!   requested but have no saved result yet, `pending` (not handed to the
//!   tool) or `started` (its side effects may have happened). Loading after a
//!   crash uses it to tell a call that never ran from one whose outcome is
//!   unknown (see [`repairs_with`]). Replaced atomically on every change.
//! - `<id>.meta`, an append-only JSON-lines log that is never shown to the
//!   model: `attempt` records for failed or retried model requests, and
//!   `compaction_start`/`compaction_end` markers. A start without an end on
//!   load means nyq stopped mid-compaction; it is reported and ignored. The
//!   end marker is written only after the summary *and* the kept tail are
//!   saved, so an open marker followed by a `Compaction` item means the tail
//!   may be incomplete: loading cuts the transcript back to just before that
//!   item, restoring the pre-compaction items that are still in the file.

pub mod history;

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::types::Item;

/// Result for a journalled call that was still `pending`: it never ran.
pub(crate) const NOT_STARTED: &str = "[nyq] This call did not run: nyq stopped while it was waiting to start \
(for example at an approval prompt). Nothing was executed; make the call again if it is still needed.";
/// Result for a journalled call that had `started`.
pub(crate) const OUTCOME_UNKNOWN: &str = "[nyq] OUTCOME UNKNOWN: nyq stopped while this call was running, before \
its result was saved. It may have completed, partly completed or failed. Do not repeat it blindly: check the \
current state first (files, git status, running processes) and run it again only if it is still needed and \
safe to repeat.";
/// Result for a side-effecting call the journal has no record of (an older
/// session, or a subagent, which has no journal).
pub(crate) const UNRECORDED: &str = "[nyq] OUTCOME UNKNOWN: nyq stopped before this call's result was saved, \
and there is no record of whether it started. Assume it may have run: check the current state before \
repeating it.";
/// Result for a pure read that did not finish.
pub(crate) const READ_INTERRUPTED: &str =
    "[nyq] This read-only call did not finish before nyq stopped. It has \
no side effects, so it is safe to repeat if you still need the result.";
/// Longest error text kept in an `attempt` record.
const ATTEMPT_ERROR_MAX: usize = 500;
const TITLE_MAX: usize = 60;
const PREVIEW_MAX: usize = 240;
/// Longest `/rename` title, in bytes. Listings may still shorten it.
pub const MAX_TITLE_BYTES: usize = 240;
/// Shown when no prompt can name the session.
pub const UNTITLED: &str = "Untitled session";
/// The title of a session whose first prompt is only images.
pub const IMAGE_TITLE: &str = "Image session";
/// Sessions larger than this are reported by `nyq doctor`.
pub const OVERSIZED_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Meta {
    pub id: String,
    pub created: DateTime<Utc>,
    /// Last activity: when the transcript was last written.
    pub updated: DateTime<Utc>,
    pub cwd: PathBuf,
    pub model: String,
    /// `/rename` title, or the first prompt when the session was never renamed.
    pub title: String,
    /// The first prompt, on one line (searched by the picker).
    #[serde(default)]
    pub preview: String,
    /// User turns in the whole transcript.
    #[serde(default)]
    pub turns: usize,
    /// Model settings last used in the session.
    #[serde(default)]
    pub prefs: Option<Prefs>,
    #[serde(skip)]
    pub path: PathBuf,
}

/// Model settings saved with a session and restored when it is resumed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Prefs {
    pub provider: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub fast: bool,
    /// The saved connection in use, when the provider is one: the session
    /// only goes on while it is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection: Option<crate::provider::connection::Identity>,
    /// Instructions the editor added to the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename = "session")]
struct Header {
    #[serde(default = "current_version")]
    version: u32,
    id: String,
    created: DateTime<Utc>,
    cwd: PathBuf,
    model: String,
}

fn current_version() -> u32 {
    1
}

/// Resolve files independently of header readability (needed for salvage).
fn source_path(dir: &Path, which: &str, cwd: &Path) -> Result<PathBuf> {
    if which == "last" {
        return Ok(find(dir, which, cwd)?.path);
    }
    ensure_identifier(which)?;
    let mut matches = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "jsonl") {
            if let Some(id) = path.file_stem().and_then(|s| s.to_str()) {
                if id == which {
                    return Ok(path);
                }
                if id.starts_with(which) {
                    matches.push(path);
                }
            }
        }
    }
    match matches.as_slice() {
        [path] => Ok(path.clone()),
        [] => bail!("No session matches '{which}'"),
        _ => bail!(
            "'{which}' is ambiguous; it matches {} sessions",
            matches.len()
        ),
    }
}
fn ensure_identifier(which: &str) -> Result<()> {
    if which.is_empty()
        || !which
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid session id");
    }
    Ok(())
}

/// Salvage readable records, leaving all source bytes unchanged.
pub fn recover(dir: &Path, which: &str, cwd: &Path) -> Result<(String, usize, usize)> {
    let path = source_path(dir, which, cwd)?;
    let data = read_private_bytes(&path)?;
    let header = data
        .split(|b| *b == b'\n')
        .next()
        .and_then(|line| serde_json::from_slice::<Header>(line).ok());
    let source_id = header.as_ref().map(|h| h.id.clone()).unwrap_or_default();
    let mut recovered = Session::create(
        dir,
        header.as_ref().map_or(cwd, |h| h.cwd.as_path()),
        header.as_ref().map_or("unknown", |h| h.model.as_str()),
    )?;
    let mut payload = recovered.pending_header.take().expect("new header");
    payload.push('\n');
    let (mut kept, mut skipped) = (0, 0);
    // Taint signatures are bound to the source session id. The copy is a new
    // session, so those lines will not verify after the header id changes.
    // Carry the union and re-sign it for the new id below.
    let mut carried = crate::taint::Ledger::default();
    let mut last_state: Option<serde_json::Value> = None;
    for (i, line) in data.split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) || (i == 0 && header.is_some()) {
            continue;
        }
        if let Ok(item) = serde_json::from_slice::<Item>(line) {
            payload.push_str(&serde_json::to_string(&item)?);
            kept += 1;
        } else if is_meta_line(line) {
            let value: serde_json::Value = serde_json::from_slice(line)?;
            let valid = match value["type"].as_str() {
                Some("title") => value["title"].is_string(),
                Some("permissions" | "intent") => true,
                Some("workset") => value["state"].is_object(),
                _ => serde_json::from_value::<Prefs>(value.clone()).is_ok(),
            };
            if !valid {
                skipped += 1;
                continue;
            }
            if value["type"] == "permissions" {
                if let Some(state) = value.get("state").cloned() {
                    if let Some(taint) = state.get(TAINT_FIELD) {
                        if let Some((ledger, _)) = crate::grants::verified_taint(&source_id, taint)
                        {
                            carried.absorb(&ledger);
                        }
                    }
                    last_state = Some(state);
                }
            }
            payload.push_str(&serde_json::to_string(&value)?);
        } else {
            skipped += 1;
            continue;
        }
        payload.push('\n');
    }
    if !carried.is_empty() {
        let signed = crate::grants::sign_taint(&recovered.id, 1, &carried)
            .context("signing recovered taint")?;
        let mut state = last_state
            .filter(|s| s.is_object())
            .unwrap_or_else(|| serde_json::json!({}));
        if let Some(obj) = state.as_object_mut() {
            obj.insert(TAINT_FIELD.into(), signed);
            payload.push_str(&serde_json::to_string(&serde_json::json!({
                "type": "permissions",
                "state": state
            }))?);
            payload.push('\n');
        }
    }
    if kept == 0 {
        bail!("No readable items found; source unchanged");
    }
    write_private(&recovered.path, payload.as_bytes())?;
    // The copy keeps what the journal knows about unanswered calls.
    if let Ok(journal) = fs::read(calls_path(&path)) {
        let _ = write_private(&calls_path(&recovered.path), &journal);
    }
    Ok((recovered.id.clone(), kept, skipped))
}

/// Upgrade the header atomically; refuse malformed bodies rather than losing data.
pub fn migrate(dir: &Path, which: &str, cwd: &Path) -> Result<bool> {
    migrate_path(&source_path(dir, which, cwd)?, cwd)
}

/// What `nyq session migrate --all` did.
#[derive(Debug, Default, Serialize)]
pub struct MigrateAll {
    /// Sessions upgraded to the current format.
    pub migrated: Vec<String>,
    /// Sessions already in the current format (left untouched).
    pub current: usize,
    /// Sessions without a readable header: not migrated; `nyq session
    /// recover ID` salvages them.
    pub needs_recover: Vec<String>,
    /// Sessions whose migration failed, with why; each was left unchanged.
    pub failed: Vec<(String, String)>,
}

/// Migrate every saved session in `dir` that has a header from an older
/// format. Each one goes through [`migrate`]'s checks (whole body parsed
/// first, atomic replace, session lock held), and a failure leaves that file
/// unchanged and does not stop the others. Files without a readable header
/// are not touched: they need `nyq session recover`, which keeps the source.
pub fn migrate_all(dir: &Path, cwd: &Path) -> Result<MigrateAll> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(MigrateAll::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let mut paths: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    paths.sort();
    let mut report = MigrateAll::default();
    for path in paths {
        let id = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let header = read_private_bytes(&path).map(|data| {
            let first = data.split(|b| *b == b'\n').next().unwrap_or_default();
            serde_json::from_slice::<serde_json::Value>(first)
                .ok()
                .filter(|v| {
                    v["type"] == "session" && serde_json::from_slice::<Header>(first).is_ok()
                })
        });
        match header {
            Err(e) => report.failed.push((id, format!("{e:#}"))),
            Ok(None) => report.needs_recover.push(id),
            Ok(Some(v))
                if v.get("version").and_then(serde_json::Value::as_u64)
                    == Some(u64::from(current_version())) =>
            {
                report.current += 1
            }
            Ok(Some(_)) => match migrate_path(&path, cwd) {
                Ok(true) => report.migrated.push(id),
                Ok(false) => report.current += 1,
                Err(e) => report.failed.push((id, format!("{e:#}"))),
            },
        }
    }
    Ok(report)
}

fn migrate_path(path: &Path, cwd: &Path) -> Result<bool> {
    // A nyq that has this session open holds the lock on its sidecar: refuse
    // rather than rewrite under it (its appends would go to the old inode).
    // No sidecar means no nyq has ever opened it for writing in this format,
    // so none is created here and the directory is left as it was.
    let _lock = match fs::symlink_metadata(lock_path(path)) {
        Ok(_) => Some(lock_session(path)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("checking {}", path.display())),
    };
    let data = read_private_bytes(path)?;
    let first_end = data
        .iter()
        .position(|b| *b == b'\n')
        .map_or(data.len(), |n| n + 1);
    let first = &data[..first_end];
    let mut value = serde_json::from_slice::<serde_json::Value>(first).ok();
    let has_header = value.as_ref().is_some_and(|v| v["type"] == "session");
    let body = if has_header {
        &data[first_end..]
    } else {
        &data[..]
    };
    for (i, line) in body.split(|b| *b == b'\n').enumerate() {
        if line.iter().all(u8::is_ascii_whitespace) || is_meta_line(line) {
            continue;
        }
        serde_json::from_slice::<Item>(line)
            .with_context(|| format!("line {} is corrupt; use nyq session recover", i + 1))?;
    }
    let header = if has_header {
        let v = value.as_mut().expect("header value");
        let _: Header = serde_json::from_value(v.clone())
            .context("invalid session header; use nyq session recover")?;
        if let Some(version) = v.get("version") {
            let version = version.as_u64().context("invalid session version")?;
            if version > u64::from(current_version()) {
                bail!("unsupported session version {version}");
            }
            if version == u64::from(current_version()) {
                return Ok(false);
            }
        }
        v["version"] = serde_json::json!(current_version());
        serde_json::to_string(v)?
    } else {
        serde_json::to_string(&Header {
            version: current_version(),
            id: path
                .file_stem()
                .and_then(|s| s.to_str())
                .context("invalid filename")?
                .into(),
            created: Utc::now(),
            cwd: cwd.into(),
            model: "unknown".into(),
        })?
    };
    let mut bytes = header.into_bytes();
    bytes.push(b'\n');
    bytes.extend_from_slice(body);
    if !bytes.ends_with(b"\n") {
        bytes.push(b'\n');
    }
    write_private(path, &bytes)?;
    Ok(true)
}

pub struct Session {
    pub id: String,
    pub path: PathBuf,
    /// Header line still to be written (new sessions, before the first append).
    pending_header: Option<String>,
    /// Items accepted by `append` whose write has not landed yet.
    queued: Vec<String>,
    /// A prefs line not yet written; a new session writes it with its header.
    pending_prefs: Option<String>,
    /// The latest prefs given to `set_prefs` (or read when loading).
    prefs: Option<Prefs>,
    /// The folder it moved to since its header was written.
    moved: Option<PathBuf>,
    file: Option<File>,
    /// Held while the session is open (see `lock_session`).
    lock: Option<File>,
    /// The latest permissions line: read on load, then what was last written.
    permissions: Option<serde_json::Value>,
    /// The latest working-set line: read on load, then what was last written.
    workset: Option<serde_json::Value>,
    /// Every `intent` metadata record in the file, oldest first.
    intents: Vec<serde_json::Value>,
    /// Side-effecting calls without a saved result (mirrors `<id>.calls`).
    calls: BTreeMap<String, CallEntry>,
    /// Given a title in this run.
    titled: bool,
    /// Where an open compaction stands (see [`Compacting`]).
    compacting: Compacting,
    /// What loading had to repair; empty for a new or clean session.
    pub recovery: Recovery,
    /// Highest taint-ledger sequence signed for this session, or seen on a
    /// verified line. The next save uses one higher.
    taint_seq: u64,
}

/// The `compaction_start` marker's state while it is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Compacting {
    /// No marker is open.
    #[default]
    No,
    /// Started; the summary is not saved. Any other item abandons it.
    Started,
    /// The summary is saved and the kept tail is being re-appended. Only
    /// [`Session::compaction_end`] closes the marker: until then a crash
    /// leaves it open and the next load drops the summary and partial tail.
    Summarized,
    /// `compaction_end` was called but the tail could not be written yet; the
    /// next successful write closes the marker.
    Ending,
}

/// Where a requested tool call stands before its result is saved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallState {
    /// The model asked for it; it has not been handed to the tool yet
    /// (still being approved, or queued behind another call).
    Pending,
    /// Handed to the tool: its side effects may have happened.
    Started,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CallEntry {
    pub name: String,
    pub state: CallState,
    /// One line naming what the call does (redacted), for the recovery notice.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<DateTime<Utc>>,
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    calls: BTreeMap<String, CallEntry>,
}

/// `<id>.jsonl` → `<id>.calls`.
fn calls_path(path: &Path) -> PathBuf {
    path.with_extension("calls")
}

/// `<id>.jsonl` → `<id>.meta`. Not `<id>.meta.jsonl`: listings (in this and
/// older versions) take every `*.jsonl` file for a transcript.
fn meta_path(path: &Path) -> PathBuf {
    path.with_extension("meta")
}

/// The call journal of a transcript; empty when missing or unreadable.
fn read_journal(path: &Path) -> BTreeMap<String, CallEntry> {
    fs::read(calls_path(path))
        .ok()
        .and_then(|b| serde_json::from_slice::<Journal>(&b).ok())
        .map(|j| j.calls)
        .unwrap_or_default()
}

/// Every readable record of a transcript's `<id>.meta` log, oldest first.
/// Damaged lines are skipped: the log is for audit only.
pub(crate) fn meta_records(path: &Path) -> Vec<serde_json::Value> {
    let Ok(data) = fs::read(meta_path(path)) else {
        return Vec::new();
    };
    data.split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter(|v| v.get("type").is_some_and(serde_json::Value::is_string))
        .collect()
}

/// Append one record to `<id>.meta` (created 0600). `sync` makes it durable
/// before returning (compaction markers order against transcript writes).
pub(crate) fn append_meta(path: &Path, record: &serde_json::Value, sync: bool) -> Result<()> {
    let path = meta_path(path);
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    let mut file = crate::tools::safeio::open_append_private(&path, false)
        .with_context(|| format!("saving {}", path.display()))?;
    file.write_all(line.as_bytes())
        .and_then(|_| if sync { file.sync_data() } else { Ok(()) })
        .with_context(|| format!("saving {}", path.display()))
}

/// A compaction that began and never ended: the last `compaction_start` in
/// the log has no `compaction_end` after it.
struct OpenCompaction {
    /// When it started (empty if unrecorded).
    ts: String,
    /// The transcript's length when it started: everything the compaction
    /// wrote lies at or after this offset.
    transcript_len: Option<u64>,
}

fn open_compaction(records: &[serde_json::Value]) -> Option<OpenCompaction> {
    let last = records.iter().rposition(|r| {
        matches!(
            r["type"].as_str(),
            Some("compaction_start" | "compaction_end")
        )
    })?;
    let r = &records[last];
    (r["type"] == "compaction_start").then(|| OpenCompaction {
        ts: r["ts"].as_str().unwrap_or("").to_string(),
        transcript_len: r["transcript_len"].as_u64(),
    })
}

/// What loading a session repaired, reported to the user by every frontend.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Recovery {
    /// A half-written final line was cut off.
    pub torn_tail: bool,
    /// 1-based line numbers that could not be read and were skipped (the
    /// file keeps them; `nyq session recover` makes a clean copy).
    pub skipped_lines: Vec<usize>,
    /// Calls that may have run before nyq stopped: `name summary`.
    pub unknown: Vec<String>,
    /// Calls that were requested but never started.
    pub not_started: usize,
    /// Read-only calls that did not finish.
    pub reads: usize,
    /// Results without a matching call, or repeated results, left out.
    pub dropped_results: usize,
    /// A compaction that started and never finished: when it started.
    pub interrupted_compaction: Option<String>,
}

impl Recovery {
    pub fn is_empty(&self) -> bool {
        *self == Recovery::default()
    }

    /// One line per finding, for the `Recovered: …` notices.
    pub fn notes(&self) -> Vec<String> {
        let plural = |n: usize| if n == 1 { "" } else { "s" };
        let mut out = Vec::new();
        if !self.unknown.is_empty() {
            out.push(format!(
                "{} call{} may have run before nyq stopped (outcome unknown; the model was told to check before repeating): {}",
                self.unknown.len(),
                plural(self.unknown.len()),
                self.unknown.join("; ")
            ));
        }
        if self.not_started > 0 {
            out.push(format!(
                "{} requested call{} never started and did not run.",
                self.not_started,
                plural(self.not_started)
            ));
        }
        if self.reads > 0 {
            out.push(format!(
                "{} read-only call{} did not finish (no side effects).",
                self.reads,
                plural(self.reads)
            ));
        }
        if self.torn_tail {
            out.push("Cut off a half-written last line of the session file.".into());
        }
        if !self.skipped_lines.is_empty() {
            let lines: Vec<String> = self
                .skipped_lines
                .iter()
                .take(5)
                .map(usize::to_string)
                .collect();
            out.push(format!(
                "Skipped {} unreadable line{} in the session file (line {}{}); the file keeps them, and `nyq session recover ID` makes a clean copy.",
                self.skipped_lines.len(),
                plural(self.skipped_lines.len()),
                lines.join(", "),
                if self.skipped_lines.len() > 5 { ", …" } else { "" }
            ));
        }
        if self.dropped_results > 0 {
            out.push(format!(
                "Left out {} tool result{} without a matching call.",
                self.dropped_results,
                plural(self.dropped_results)
            ));
        }
        if let Some(ts) = &self.interrupted_compaction {
            let when = if ts.is_empty() {
                String::new()
            } else {
                format!(" (started {ts})")
            };
            out.push(format!(
                "A compaction was interrupted{when} and was ignored; the conversation is unchanged."
            ));
        }
        out
    }

    fn merge(&mut self, other: Recovery) {
        self.torn_tail |= other.torn_tail;
        self.skipped_lines.extend(other.skipped_lines);
        self.unknown.extend(other.unknown);
        self.not_started += other.not_started;
        self.reads += other.reads;
        self.dropped_results += other.dropped_results;
        self.interrupted_compaction = self
            .interrupted_compaction
            .take()
            .or(other.interrupted_compaction);
    }
}

impl Session {
    /// New session. The file is only created on the first append so that
    /// empty sessions leave nothing behind.
    pub fn create(dir: &Path, cwd: &Path, model: &str) -> Result<Self> {
        Self::create_as(dir, cwd, model, uuid::Uuid::new_v4().to_string())
    }

    /// [`Session::create`] with an id the caller made: a UUID not in use.
    pub fn create_as(dir: &Path, cwd: &Path, model: &str, id: String) -> Result<Self> {
        let header = Header {
            version: current_version(),
            id: id.clone(),
            created: Utc::now(),
            cwd: cwd.to_path_buf(),
            model: model.to_string(),
        };
        Ok(Self {
            path: dir.join(format!("{id}.jsonl")),
            id,
            pending_header: Some(serde_json::to_string(&header)?),
            queued: Vec::new(),
            pending_prefs: None,
            prefs: None,
            moved: None,
            file: None,
            lock: None,
            permissions: None,
            workset: None,
            intents: Vec::new(),
            calls: BTreeMap::new(),
            titled: false,
            compacting: Compacting::No,
            recovery: Recovery::default(),
            taint_seq: 0,
        })
    }

    /// Record the model settings in use. Only changes are written; a session
    /// that is not saved yet writes them with its first item.
    pub fn set_prefs(&mut self, prefs: &Prefs) -> Result<()> {
        if self.prefs.as_ref() == Some(prefs) {
            return Ok(());
        }
        let mut value = serde_json::to_value(prefs)?;
        value["type"] = "prefs".into();
        self.pending_prefs = Some(serde_json::to_string(&value)?);
        self.prefs = Some(prefs.clone());
        self.flush_queue()
    }

    /// Add instructions to the system prompt of this session.
    pub fn set_instructions(&mut self, text: String) -> Result<()> {
        let mut prefs = self.prefs.clone().unwrap_or_default();
        prefs.instructions = Some(text);
        self.set_prefs(&prefs)
    }

    pub fn instructions(&self) -> Option<&str> {
        self.prefs.as_ref()?.instructions.as_deref()
    }

    /// The session goes on in `cwd`: it is listed there from now on. The
    /// folder travels in a `prefs` line, which older versions know.
    pub fn set_workspace(&mut self, cwd: &Path) -> Result<()> {
        self.moved = Some(cwd.to_path_buf());
        let mut value = match &self.prefs {
            Some(prefs) => serde_json::to_value(prefs)?,
            None => serde_json::json!({}),
        };
        value["type"] = "prefs".into();
        value["cwd"] = serde_json::to_value(cwd)?;
        self.queued.push(serde_json::to_string(&value)?);
        self.flush_queue()
    }

    pub fn append(&mut self, item: &Item) -> Result<()> {
        let line = serde_json::to_string(item)
            .with_context(|| format!("encoding a session item for {}", self.id))?;
        self.queued.push(line);
        let saved = self.flush_queue();
        match self.compacting {
            // The summary is in: the marker stays open until the kept tail
            // after it is saved too (`compaction_end`).
            Compacting::Started if matches!(item, Item::Compaction { .. }) => {
                self.compacting = Compacting::Summarized;
            }
            // Any other item first means it ended without one (cancelled or
            // failed).
            Compacting::Started => self.close_compaction("abandoned"),
            Compacting::Ending if saved.is_ok() => self.finish_compaction()?,
            _ => {}
        }
        saved?;
        // The result is saved: the call is settled.
        if let Item::ToolResult { id, .. } = item {
            if self.calls.remove(id).is_some() {
                self.write_journal()?;
            }
        }
        Ok(())
    }

    /// Journal side-effecting calls the model just requested, as `(id, name)`,
    /// before any of them is approved or run. Their `ToolCall` items must be
    /// saved already.
    pub fn calls_requested(&mut self, calls: &[(String, String)]) -> Result<()> {
        if calls.is_empty() {
            return Ok(());
        }
        for (id, name) in calls {
            self.calls.insert(
                id.clone(),
                CallEntry {
                    name: name.clone(),
                    state: CallState::Pending,
                    summary: String::new(),
                    started: None,
                },
            );
        }
        self.write_journal()
    }

    /// Mark a journalled call as handed to its tool. The transcript is synced
    /// first, so the call itself is on disk before any side effect, then the
    /// journal is replaced atomically. Calls that were never journalled (pure
    /// reads) are ignored.
    pub fn call_started(&mut self, id: &str, summary: &str) -> Result<()> {
        let Some(entry) = self.calls.get_mut(id) else {
            return Ok(());
        };
        entry.state = CallState::Started;
        entry.summary = crate::ui::one_line(&crate::tools::redact::scrub(summary), 120);
        entry.started = Some(Utc::now());
        self.flush_queue()?;
        if let Some(file) = &self.file {
            file.sync_data()
                .with_context(|| format!("syncing session {}", self.id))?;
        }
        self.write_journal()
    }

    /// Replace `<id>.calls` with the open calls (temp file, fsync, rename),
    /// or remove it when every call is settled.
    fn write_journal(&mut self) -> Result<()> {
        let path = calls_path(&self.path);
        if self.calls.is_empty() {
            return match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(e).with_context(|| format!("clearing {}", path.display()))
                }
                Err(_) => Ok(()),
                // Best effort: a removal lost to a power cut only brings back
                // entries that loading recognizes as settled.
                Ok(()) => {
                    let _ = sync_dir(path.parent().unwrap_or(Path::new(".")));
                    Ok(())
                }
            };
        }
        let journal = Journal {
            version: 1,
            calls: self.calls.clone(),
        };
        let bytes = serde_json::to_vec(&journal)?;
        write_private(&path, &bytes).with_context(|| format!("saving {}", path.display()))
    }

    /// The calls journalled and not yet settled, by id.
    #[cfg(test)]
    pub fn open_calls(&self) -> &BTreeMap<String, CallEntry> {
        &self.calls
    }

    /// Record a failed or retried model request in `<id>.meta`, for audit.
    /// Never shown to the model. Skipped while the session is not saved.
    pub fn record_attempt(&mut self, error: &str, partial_text_len: usize) -> Result<()> {
        let error = crate::tools::redact::scrub(error);
        let error: String = error.chars().take(ATTEMPT_ERROR_MAX).collect();
        self.write_meta(serde_json::json!({
            "type": "attempt",
            "error": error,
            "partial_text_len": partial_text_len,
            "ts": Utc::now().to_rfc3339(),
        }))
    }

    /// Mark the start of a compaction in `<id>.meta`. If nyq stops before
    /// [`Session::compaction_end`], the next load reports it and ignores it.
    pub fn compaction_start(&mut self) -> Result<()> {
        let len = self
            .file
            .as_ref()
            .and_then(|f| f.metadata().ok())
            .map(|m| m.len());
        // Durable before the summary can reach the transcript, so a summary
        // on disk always has its start marker.
        self.write_meta_synced(
            serde_json::json!({
                "type": "compaction_start",
                "ts": Utc::now().to_rfc3339(),
                "transcript_len": len,
            }),
            true,
        )?;
        self.compacting = if self.pending_header.is_none() {
            Compacting::Started
        } else {
            Compacting::No
        };
        Ok(())
    }

    /// Mark a compaction as finished: its summary and the kept tail after it
    /// are saved. Until this is called, a crash leaves the marker open and
    /// the next load discards the summary and whatever tail was re-appended.
    /// It also covers compactions that save no summary item.
    pub fn compaction_end(&mut self) -> Result<()> {
        match self.compacting {
            Compacting::No => Ok(()),
            Compacting::Started => {
                self.compacting = Compacting::No;
                self.write_meta(serde_json::json!({
                    "type": "compaction_end",
                    "ts": Utc::now().to_rfc3339(),
                    "outcome": "done",
                }))
            }
            Compacting::Summarized | Compacting::Ending => {
                self.compacting = Compacting::Ending;
                self.finish_compaction()
            }
        }
    }

    /// Close a compaction whose summary is saved, once every queued item of
    /// its tail is written and synced. If the tail cannot be written yet, the
    /// marker stays open (`Ending`) and the next successful write closes it.
    fn finish_compaction(&mut self) -> Result<()> {
        self.flush_queue()?;
        if let Some(file) = &self.file {
            file.sync_data()
                .with_context(|| format!("syncing session {}", self.id))?;
        }
        self.compacting = Compacting::No;
        self.write_meta_synced(
            serde_json::json!({
                "type": "compaction_end",
                "ts": Utc::now().to_rfc3339(),
                "outcome": "done",
            }),
            true,
        )
    }

    /// Close an open compaction that ended without a summary. Best effort:
    /// at worst the next load reports it as interrupted.
    fn close_compaction(&mut self, outcome: &str) {
        self.compacting = Compacting::No;
        let _ = self.write_meta(serde_json::json!({
            "type": "compaction_end",
            "ts": Utc::now().to_rfc3339(),
            "outcome": outcome,
        }));
    }

    fn write_meta(&mut self, record: serde_json::Value) -> Result<()> {
        self.write_meta_synced(record, false)
    }

    fn write_meta_synced(&mut self, record: serde_json::Value, sync: bool) -> Result<()> {
        if self.pending_header.is_some() {
            return Ok(());
        }
        append_meta(&self.path, &record, sync)
    }

    /// Write anything still queued from an earlier failed append.
    pub fn flush(&mut self) -> Result<()> {
        self.flush_queue()
    }

    /// Whether the session has been written to disk (and can be resumed).
    pub fn is_saved(&self) -> bool {
        self.pending_header.is_none() && self.path.exists()
    }

    /// Write the header (once) and every queued item. A failed write is rolled
    /// back and the items stay queued for the next attempt.
    fn flush_queue(&mut self) -> Result<()> {
        let prefs_only = self.pending_prefs.is_some() && self.pending_header.is_none();
        if self.queued.is_empty() && !prefs_only {
            return Ok(());
        }
        self.ensure_file()?;
        let file = self.file.as_mut().expect("file opened above");
        let start = file
            .seek(SeekFrom::End(0))
            .with_context(|| format!("saving session {}", self.id))?;
        let mut payload = String::new();
        for line in self
            .pending_header
            .iter()
            .chain(&self.pending_prefs)
            .chain(&self.queued)
        {
            payload.push_str(line);
            payload.push('\n');
        }
        if let Err(e) = file
            .write_all(payload.as_bytes())
            .and_then(|_| file.flush())
        {
            let _ = rollback(file, start);
            return Err(e).with_context(|| format!("saving session {}", self.id));
        }
        self.pending_header = None;
        self.pending_prefs = None;
        self.queued.clear();
        Ok(())
    }

    fn ensure_file(&mut self) -> Result<()> {
        if self.file.is_some() {
            return Ok(());
        }
        // Every component is opened with O_NOFOLLOW. A symlinked sessions
        // directory or a symlinked transcript is refused instead of created
        // through the link.
        let file = crate::tools::safeio::open_append_private(&self.path, true)
            .with_context(|| format!("opening {}", self.path.display()))?;
        if self.lock.is_none() {
            self.lock = Some(lock_session(&self.path)?);
        }
        self.file = Some(file);
        Ok(())
    }

    /// Append a title metadata line. The latest one is what listings show.
    pub fn set_title(&mut self, title: &str) -> Result<()> {
        let line = serde_json::to_string(&serde_json::json!({ "type": "title", "title": title }))
            .with_context(|| format!("encoding a session title for {}", self.id))?;
        self.queued.push(line);
        self.titled = true;
        self.flush_queue()
    }

    pub(crate) fn is_titled(&self) -> bool {
        self.titled
    }

    /// Record the session's permission state (skipped when unchanged). The
    /// saved taint ledger (see [`Session::save_taint`]) is kept unless
    /// `state` brings its own.
    pub fn save_permissions(&mut self, mut state: serde_json::Value) -> Result<()> {
        if let (Some(map), Some(taint)) = (
            state.as_object_mut(),
            self.permissions.as_ref().and_then(|p| p.get(TAINT_FIELD)),
        ) {
            map.entry(TAINT_FIELD).or_insert_with(|| taint.clone());
        }
        self.write_permissions(state)
    }

    /// Record the main agent's taint ledger in the permissions line's
    /// optional `taint` field (skipped when unchanged). The signature covers
    /// this session's id and a sequence number that only increases. A save
    /// never drops a file or input already on the ledger: taint is monotonic.
    /// Older builds ignore the field; a ledger they signed (no session id)
    /// does not verify and restores as empty.
    pub fn save_taint(&mut self, ledger: &crate::taint::Ledger) -> Result<()> {
        let mut merged = self.saved_taint();
        merged.absorb(ledger);
        if merged == self.saved_taint() {
            return Ok(());
        }
        let seq = self.taint_seq.saturating_add(1);
        let value = crate::grants::sign_taint(&self.id, seq, &merged)
            .with_context(|| format!("signing the taint ledger for {}", self.id))?;
        let mut state = match &self.permissions {
            Some(serde_json::Value::Object(map)) => map.clone(),
            _ => serde_json::Map::new(),
        };
        state.insert(TAINT_FIELD.into(), value);
        self.write_permissions(serde_json::Value::Object(state))?;
        self.taint_seq = seq;
        Ok(())
    }

    /// The main agent's taint ledger saved with this session, read
    /// leniently: empty when absent or unreadable.
    pub fn saved_taint(&self) -> crate::taint::Ledger {
        crate::taint::ledger_from(self.permissions.as_ref().and_then(|p| p.get(TAINT_FIELD)))
    }

    fn write_permissions(&mut self, state: serde_json::Value) -> Result<()> {
        if self.permissions.as_ref() == Some(&state) {
            return Ok(());
        }
        let line =
            serde_json::to_string(&serde_json::json!({ "type": "permissions", "state": state }))
                .with_context(|| format!("encoding permissions for {}", self.id))?;
        self.queued.push(line);
        self.flush_queue()?;
        self.permissions = Some(state);
        Ok(())
    }

    /// The permission state saved with this session, if any.
    pub fn saved_permissions(&self) -> Option<&serde_json::Value> {
        self.permissions.as_ref()
    }

    /// Record the session's working set (skipped when unchanged).
    pub fn save_workset(&mut self, state: serde_json::Value) -> Result<()> {
        if self.workset.as_ref() == Some(&state) {
            return Ok(());
        }
        let line = serde_json::to_string(&serde_json::json!({ "type": "workset", "state": state }))
            .with_context(|| format!("encoding the working set for {}", self.id))?;
        self.queued.push(line);
        self.flush_queue()?;
        self.workset = Some(state);
        Ok(())
    }

    /// The working-set state saved with this session, if any.
    pub fn saved_workset(&self) -> Option<&serde_json::Value> {
        self.workset.as_ref()
    }

    /// Append one intent record (`note_intent` or a mutating tool's intent).
    pub fn append_intent(&mut self, record: &serde_json::Value) -> Result<()> {
        let mut value = record.clone();
        value["type"] = "intent".into();
        let line = serde_json::to_string(&value)
            .with_context(|| format!("encoding an intent for {}", self.id))?;
        self.queued.push(line);
        self.flush_queue()?;
        self.intents.push(record.clone());
        Ok(())
    }

    /// Take over what `/fork` keeps besides the transcript: the working set,
    /// the intents and the taint ledger (signed again for this session).
    /// Permission grants stay with the original.
    pub fn copy_state(&mut self, from: &Session) -> Result<()> {
        if let Some(state) = from.saved_workset() {
            self.save_workset(state.clone())?;
        }
        for record in from.saved_intents() {
            self.append_intent(record)?;
        }
        if let Some(prefs) = from.prefs.as_ref().filter(|p| p.instructions.is_some()) {
            self.set_prefs(prefs)?;
        }
        self.save_taint(&from.saved_taint())
    }

    /// Every intent record saved with this session, oldest first.
    pub fn saved_intents(&self) -> &[serde_json::Value] {
        &self.intents
    }

    /// Replace the file with its header, keeping the session id and settings.
    /// The new header is written by rename, then the file is reopened for append,
    /// so a crash cannot leave a zero-length session.
    pub fn clear_transcript(&mut self) -> Result<()> {
        self.queued.clear();
        self.permissions = None;
        self.taint_seq = 0;
        self.workset = None;
        self.intents.clear();
        self.calls.clear();
        self.write_journal()?;
        let header = self.header_line()?;
        if self.file.is_none() && !self.path.exists() {
            self.pending_header = Some(header);
            return Ok(());
        }
        let mut bytes = header.into_bytes();
        bytes.push(b'\n');
        // Drop the old handle so the replacement can be opened (the session
        // keeps its lock, which lives on a separate file).
        self.file.take();
        write_private(&self.path, &bytes)
            .with_context(|| format!("clearing session {}", self.id))?;
        self.ensure_file()?;
        self.pending_header = None;
        // The settings stay; write them again.
        if let Some(prefs) = self.prefs.take() {
            self.set_prefs(&prefs)?;
        }
        match self.moved.take() {
            Some(cwd) => self.set_workspace(&cwd),
            None => Ok(()),
        }
    }

    fn header_line(&self) -> Result<String> {
        if let Some(header) = &self.pending_header {
            return Ok(header.clone());
        }
        let file = crate::tools::safeio::open_read_private(&self.path, false)
            .with_context(|| format!("reading {}", self.path.display()))?;
        let mut line = String::new();
        BufReader::new(file)
            .read_line(&mut line)
            .with_context(|| format!("reading {}", self.path.display()))?;
        if line.ends_with('\n') {
            line.pop();
        }
        if line.ends_with('\r') {
            line.pop();
        }
        if line.is_empty() {
            bail!("session {} is missing its header", self.id);
        }
        Ok(line)
    }
}

/// Exclusive lock for the life of the open session file. A second process
/// that already holds it is refused instead of interleaving appends or
/// trimming the file out from under a live turn.
///
/// Releasing the previous handle and locking the new one can overlap for a
/// moment (the old descriptor is closed on another thread, or `close` has not
/// dropped the lock yet), so a busy lock is retried briefly. A session that
/// is actually still open stays locked for much longer than this.
fn lock_session(path: &Path) -> Result<File> {
    // Lock a sidecar file, not the transcript: Windows locks are mandatory
    // and would stop every other reader (listing, resume, copy) of the log.
    // The sidecar uses the same no-symlink walk as the transcript.
    let lock_path = lock_path(path);
    let file = crate::tools::safeio::open_append_private(&lock_path, true)
        .with_context(|| format!("opening {}", lock_path.display()))?;
    let mut tries = 0u32;
    loop {
        match file.try_lock() {
            Ok(()) => {
                // For whoever finds it locked (see `open_by`).
                let pid = std::process::id().to_string();
                let _ = file
                    .set_len(0)
                    .and_then(|_| (&file).write_all(pid.as_bytes()));
                return Ok(file);
            }
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("locking {}", path.display()));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                tries += 1;
                if tries == 20 {
                    bail!("{} is already open in another nyq process", path.display());
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    }
}

/// Whether some nyq process has this session open.
pub fn is_open(path: &Path) -> bool {
    crate::tools::safeio::open_read_private(&lock_path(path), false)
        .is_ok_and(|f| matches!(f.try_lock_shared(), Err(std::fs::TryLockError::WouldBlock)))
}

/// The process that has this session open, if it says so.
pub fn open_by(path: &Path) -> Option<u32> {
    let text = crate::tools::safeio::open_read_private(&lock_path(path), false)
        .and_then(std::io::read_to_string)
        .ok()?;
    text.trim().parse().ok().filter(|_| is_open(path))
}

/// `<id>.jsonl` → `<id>.jsonl.lock`.
fn lock_path(path: &Path) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(".lock");
    PathBuf::from(p)
}

impl Drop for Session {
    fn drop(&mut self) {
        match self.compacting {
            Compacting::Started => self.close_compaction("abandoned"),
            // Close it only if the whole tail can still be written; otherwise
            // leave it open so the next load restores the pre-compaction items.
            Compacting::Ending => {
                let _ = self.finish_compaction();
            }
            Compacting::Summarized | Compacting::No => {}
        }
        if let Some(lock) = self.lock.as_ref() {
            let _ = lock.unlock();
        }
    }
}

fn rollback(file: &mut File, start: u64) -> std::io::Result<()> {
    file.seek(SeekFrom::Start(start))?;
    file.set_len(start)
}

/// Atomically replace `path` (file 0600, parent directory 0700 on Unix).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::tools::safeio::write_private_atomic(path, bytes)
}

/// Make a rename in `dir` durable: without it, a power loss can leave the
/// directory pointing at the old file (or none) although the data was synced.
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    crate::tools::safeio::sync_dir(dir)
}

/// All sessions, most recently active first.
pub fn list(dir: &Path) -> Result<Vec<Meta>> {
    Ok(list_report(dir)?.0)
}

/// All readable sessions (most recently active first) and the paths of
/// session files that could not be read.
pub fn list_report(dir: &Path) -> Result<(Vec<Meta>, Vec<PathBuf>)> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", dir.display())),
    };
    let (mut all, mut skipped) = (Vec::new(), Vec::new());
    for path in entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
    {
        match cached_meta(&path) {
            Some(meta) => all.push(meta),
            None => skipped.push(path),
        }
    }
    all.sort_by_key(|m: &Meta| std::cmp::Reverse(m.updated));
    Ok((all, skipped))
}

/// The `nyq sessions` warning for unreadable files, if any.
pub fn skipped_warning(skipped: usize) -> Option<String> {
    (skipped > 0).then(|| {
        format!(
            "skipped {skipped} unreadable saved session{} (see nyq doctor)",
            if skipped == 1 { "" } else { "s" }
        )
    })
}

/// `<id>.jsonl` → `<id>.summary`.
fn summary_path(path: &Path) -> PathBuf {
    path.with_extension("summary")
}

#[derive(Serialize, Deserialize)]
struct Summary {
    len: u64,
    modified: DateTime<Utc>,
    meta: Meta,
}

/// [`read_meta`], reusing the cached summary while the file is unchanged.
fn cached_meta(path: &Path) -> Option<Meta> {
    let stat = fs::metadata(path).ok()?;
    let modified: DateTime<Utc> = stat.modified().ok()?.into();
    let cache = summary_path(path);
    if let Some(summary) = fs::read(&cache)
        .ok()
        .and_then(|b| serde_json::from_slice::<Summary>(&b).ok())
        .filter(|s| s.len == stat.len() && s.modified == modified)
    {
        return Some(Meta {
            path: path.into(),
            ..summary.meta
        });
    }
    let mut meta = read_meta(path)?;
    meta.updated = modified;
    let summary = Summary {
        len: stat.len(),
        modified,
        meta,
    };
    if let Ok(bytes) = serde_json::to_vec(&summary) {
        let _ = write_private(&cache, &bytes);
    }
    Some(summary.meta)
}

/// The title of the session saved at `path`; None while nothing names it.
pub(crate) fn saved_title(path: &Path) -> Option<String> {
    read_meta(path).map(|m| m.title).filter(|t| t != UNTITLED)
}

/// Header, title, first prompt, turn count and latest prefs; `None` if the
/// file is unreadable. `updated` is the creation time until the caller sets it.
fn read_meta(path: &Path) -> Option<Meta> {
    let mut lines =
        BufReader::new(crate::tools::safeio::open_read_private(path, false).ok()?).lines();
    let header: Header = serde_json::from_str(&lines.next()?.ok()?).ok()?;
    let mut cwd = header.cwd;
    let mut custom = None;
    let mut first: Option<(String, String)> = None;
    let mut image_only = false;
    let mut turns = 0;
    let mut prefs = None;
    for line in lines.map_while(Result::ok) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        match value.get("type").and_then(|t| t.as_str()) {
            Some("title") => {
                if let Some(title) = value
                    .get("title")
                    .and_then(|t| t.as_str())
                    .filter(|t| !t.trim().is_empty())
                {
                    custom = Some(title.to_string());
                }
            }
            Some("prefs") => {
                if let Some(to) = value["cwd"].as_str() {
                    cwd = to.into();
                }
                prefs = serde_json::from_value(value).ok().or(prefs);
            }
            Some("user") => {
                turns += 1;
                if first.is_some() {
                    continue;
                }
                let text = value.get("text").and_then(|t| t.as_str()).unwrap_or("");
                let trimmed = text.trim();
                if !trimmed.is_empty() && !is_slash_only(trimmed) {
                    first = Some((title_of(text), preview_of(text)));
                } else if value["images"].as_array().is_some_and(|i| !i.is_empty()) {
                    image_only = true;
                }
            }
            _ => {}
        }
    }
    let (derived, preview) = first.unzip();
    // An image-only first prompt names the session even if text follows.
    let derived = if image_only {
        Some(IMAGE_TITLE.to_string())
    } else {
        derived
    };
    let preview = preview.unwrap_or_default();
    Some(Meta {
        id: header.id,
        created: header.created,
        updated: header.created,
        cwd,
        model: header.model,
        title: custom.or(derived).unwrap_or_else(|| UNTITLED.into()),
        preview,
        turns,
        prefs,
        path: path.into(),
    })
}

/// A lone slash command (`/compact`), which says nothing about the session.
fn is_slash_only(trimmed: &str) -> bool {
    trimmed.starts_with('/') && !trimmed.contains('\n')
}

/// A user-supplied `/rename` title: trimmed, printable, at most [`MAX_TITLE_BYTES`].
pub fn validate_title(raw: &str) -> Result<String> {
    let title = raw.trim();
    if title.is_empty() {
        bail!("Use: /rename <title>");
    }
    if title.len() > MAX_TITLE_BYTES {
        bail!("title is too long");
    }
    if title.chars().any(char::is_control) {
        bail!("title must be printable text");
    }
    Ok(title.to_string())
}

/// Turn a model's reply into a 1–6 word title.
pub fn generated_title(raw: &str) -> Result<String> {
    let line = raw
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let line = line
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’'));
    let mut words: Vec<&str> = line.split_whitespace().collect();
    if words.len() > 6 {
        words.truncate(6);
    }
    let mut title = words.join(" ");
    while title.ends_with(['.', '!', '?', ',', ':', ';']) {
        title.pop();
        title = title.trim_end().to_string();
    }
    let title: String = title.chars().filter(|c| !c.is_control()).collect();
    validate_title(&title).map_err(|_| anyhow::anyhow!("the model did not return a usable title"))
}

/// The permissions state field holding the main agent's taint ledger.
const TAINT_FIELD: &str = "taint";

/// A `title`, `prefs`, `permissions`, `workset` or `intent` metadata line
/// (not a transcript item).
fn is_meta_line(line: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(line)
        .ok()
        .is_some_and(|value| {
            matches!(
                value["type"].as_str(),
                Some("title" | "prefs" | "permissions" | "workset" | "intent")
            )
        })
}

/// The state of the last `permissions` line, and the highest taint sequence
/// that verified for `session_id`.
///
/// Taint is the union of every ledger whose MAC was computed for this
/// session. A later line that verifies but lists fewer files does not drop
/// them, and a MAC for a different session is ignored. The returned taint
/// value is that union (not the raw last line), so an unsigned or foreign
/// ledger cannot be what resume restores.
fn latest_permissions(data: &[u8], session_id: &str) -> (Option<serde_json::Value>, u64) {
    let mut last: Option<serde_json::Value> = None;
    let mut union = crate::taint::Ledger::default();
    let mut max_seq = 0u64;
    for line in data.split(|b| *b == b'\n') {
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
            continue;
        };
        if value.get("type").and_then(|t| t.as_str()) != Some("permissions") {
            continue;
        }
        let state = value
            .get("state")
            .cloned()
            .unwrap_or(serde_json::Value::Null);
        if let Some(taint) = state.get(TAINT_FIELD) {
            if let Some((ledger, seq)) = crate::grants::verified_taint(session_id, taint) {
                union.absorb(&ledger);
                max_seq = max_seq.max(seq);
            }
        }
        last = Some(state);
    }
    let Some(mut state) = last else {
        return (None, 0);
    };
    let taint = if union.is_empty() {
        None
    } else {
        serde_json::to_value(&union).ok()
    };
    if let Some(obj) = state.as_object_mut() {
        match taint {
            Some(taint) => {
                obj.insert(TAINT_FIELD.to_string(), taint);
            }
            None => {
                obj.remove(TAINT_FIELD);
            }
        }
    } else if let Some(taint) = taint {
        state = serde_json::json!({ TAINT_FIELD: taint });
    }
    (Some(state), max_seq)
}

/// The state of the last `workset` line.
fn latest_workset(data: &[u8]) -> Option<serde_json::Value> {
    data.rsplit(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .find(|v| v["type"] == "workset")
        .map(|mut v| v["state"].take())
}

/// Every `intent` line's record (`type` stripped), oldest first.
fn intent_records(data: &[u8]) -> Vec<serde_json::Value> {
    data.split(|b| *b == b'\n')
        .filter_map(|line| serde_json::from_slice::<serde_json::Value>(line).ok())
        .filter(|v| v["type"] == "intent")
        .map(|mut v| {
            v.as_object_mut().map(|o| o.remove("type"));
            v
        })
        .collect()
}

/// The first non-empty line, at most `max` characters.
fn first_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    clip(line, max)
}

fn clip(line: &str, max: usize) -> String {
    if line.chars().count() > max {
        let cut: String = line.chars().take(max - 1).collect();
        format!("{}…", cut.trim_end())
    } else {
        line.to_string()
    }
}

/// The title a session gets from its first prompt.
pub fn title_of(text: &str) -> String {
    first_line(text, TITLE_MAX)
}

/// The whole prompt on one line, for searching and previews.
fn preview_of(text: &str) -> String {
    clip(
        &text.split_whitespace().collect::<Vec<_>>().join(" "),
        PREVIEW_MAX,
    )
}

/// The full id of an unreadable session file matched exactly or uniquely by prefix.
fn unreadable_match(skipped: &[PathBuf], which: &str) -> Option<String> {
    if which == "last" {
        return None;
    }
    let id = |path: &PathBuf| {
        path.file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_owned)
    };
    if let Some(exact) = skipped.iter().filter_map(id).find(|id| id == which) {
        return Some(exact);
    }
    let matches: Vec<String> = skipped
        .iter()
        .filter_map(id)
        .filter(|id| id.starts_with(which))
        .collect();
    (matches.len() == 1).then(|| matches[0].clone())
}

/// The error for a session id that names a file too broken or old to list.
fn unreadable_error(which: &str, id: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "saved session '{which}' is unreadable or uses an older format; run `nyq session recover {id}`"
    )
}

/// Resolve `last`, an id, or a unique id prefix to one session in `dir`.
pub fn find(dir: &Path, which: &str, cwd: &Path) -> Result<Meta> {
    let (all, skipped) = list_report(dir)?;
    if all.is_empty() {
        if let Some(id) = unreadable_match(&skipped, which) {
            return Err(unreadable_error(which, &id));
        }
        if skipped.is_empty() {
            bail!("No saved sessions in {}", dir.display());
        }
        bail!(
            "No readable saved sessions in {}; skipped {} unreadable session file{} (see nyq doctor)",
            dir.display(),
            skipped.len(),
            if skipped.len() == 1 { "" } else { "s" }
        );
    }
    if which == "last" {
        return all
            .into_iter()
            .find(|m| same_cwd(&m.cwd, cwd))
            .ok_or_else(|| {
                anyhow::anyhow!("No saved conversation in this directory (use -r to pick one)")
            });
    }
    if let Some(meta) = all.iter().find(|m| m.id == which) {
        return Ok(meta.clone());
    }
    let matches: Vec<Meta> = all
        .into_iter()
        .filter(|m| m.id.starts_with(which))
        .collect();
    match matches.as_slice() {
        [] => match unreadable_match(&skipped, which) {
            Some(id) => Err(unreadable_error(which, &id)),
            None => bail!("No session matches '{which}' (see `nyq sessions` or /sessions)."),
        },
        [meta] => Ok(meta.clone()),
        many => bail!(
            "'{which}' is ambiguous; it matches {} sessions: {}",
            many.len(),
            many.iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Print a short transcript summary for `nyq session show` (with `json`,
/// the session's metadata and every stored item).
pub fn print_summary(dir: &Path, which: &str, cwd: &Path, json: bool) -> Result<()> {
    let meta = find(dir, which, cwd)?;
    let items = read_stored_items(&meta.path)?;
    if json {
        let mut value = meta.to_json();
        let count = |f: fn(&Item) -> bool| items.iter().filter(|i| f(i)).count();
        value["stats"] = serde_json::json!({
            "items": items.len(),
            "user": count(|i| matches!(i, Item::User { .. })),
            "assistant": count(|i| matches!(i, Item::Assistant { text } if !text.trim().is_empty())),
            "tool_calls": count(|i| matches!(i, Item::ToolCall { .. })),
        });
        value["items"] = serde_json::to_value(&items)?;
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        println!("{}", format_summary(&meta, &items));
    }
    Ok(())
}

impl Meta {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "title": self.title,
            "created": self.created.to_rfc3339(),
            "updated": self.updated.to_rfc3339(),
            "cwd": self.cwd,
            "model": self.model,
            "preview": self.preview,
            "turns": self.turns,
            "prefs": self.prefs,
        })
    }
}

/// Delete one saved session. Does not open it for append.
pub fn delete(dir: &Path, which: &str, cwd: &Path) -> Result<Meta> {
    let meta = find(dir, which, cwd)?;
    fs::remove_file(&meta.path).with_context(|| format!("deleting {}", meta.path.display()))?;
    let _ = fs::remove_file(lock_path(&meta.path));
    let _ = fs::remove_file(calls_path(&meta.path));
    let _ = fs::remove_file(meta_path(&meta.path));
    let _ = fs::remove_file(summary_path(&meta.path));
    let _ = fs::remove_file(history::queue_path(&meta.path));
    // Updates kept for an embedding program.
    let _ = fs::remove_file(meta.path.with_extension("stream"));
    // Its named subagents go with it.
    let _ = fs::remove_dir_all(crate::subagents::store_dir(&meta.path));
    if let Some(home) = dir.parent() {
        crate::tools::artifacts::remove_session(home, &meta.id);
        crate::usage::remove_session(home, &meta.id);
        crate::events::remove(home, &meta.path, &meta.id);
        let _ = fs::remove_file(home.join("tapes").join(format!("{}.cast", meta.id)));
    }
    Ok(meta)
}

/// Whether two working directories are the same place. Canonical paths match
/// through symlinks; Windows and macOS also ignore ASCII case.
pub fn same_cwd(saved: &Path, current: &Path) -> bool {
    if saved == current {
        return true;
    }
    let left = crate::winpath::canonicalize(saved).unwrap_or_else(|_| saved.to_path_buf());
    let right = crate::winpath::canonicalize(current).unwrap_or_else(|_| current.to_path_buf());
    if left == right {
        return true;
    }
    case_fold_eq(&left, &right)
}

#[cfg(any(windows, target_os = "macos"))]
fn case_fold_eq(left: &Path, right: &Path) -> bool {
    left.to_string_lossy()
        .eq_ignore_ascii_case(&right.to_string_lossy())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn case_fold_eq(_: &Path, _: &Path) -> bool {
    false
}

pub fn format_summary(meta: &Meta, items: &[Item]) -> String {
    let mut users = 0usize;
    let mut assistants = 0usize;
    let mut tools = 0usize;
    let mut body = String::new();
    for item in items {
        let line = match item {
            Item::User { text, images, .. } => {
                users += 1;
                body.push_str(&format!("\n[turn {users}]\n"));
                let images = match images.len() {
                    0 => String::new(),
                    1 => " [1 image]".into(),
                    n => format!(" [{n} images]"),
                };
                format!("user: {}{images}", preview_line(text))
            }
            Item::Assistant { text } if !text.trim().is_empty() => {
                assistants += 1;
                format!("assistant: {}", preview_line(text))
            }
            Item::ToolCall { name, .. } => {
                tools += 1;
                format!("tool: {name}")
            }
            Item::Compaction { summary } => format!("summary: {}", preview_line(summary)),
            _ => continue,
        };
        body.push_str(&line);
        body.push('\n');
    }
    let model = match &meta.prefs {
        Some(p) => format!(
            "{} · {}{}{}",
            p.provider,
            p.model,
            p.effort
                .as_deref()
                .map(|e| format!(" · effort {e}"))
                .unwrap_or_default(),
            if p.fast { " · fast" } else { "" }
        ),
        None => meta.model.clone(),
    };
    let mut out = format!(
        "{}\ntitle: {}\ncreated: {}\nupdated: {}\ndirectory: {}\nmodel: {}\nhistory: {} items · {} turns · {} assistant · {} tool calls\n",
        meta.id,
        meta.title,
        meta.created.to_rfc3339(),
        meta.updated.to_rfc3339(),
        meta.cwd.display(),
        model,
        items.len(),
        users,
        assistants,
        tools,
    );
    if body.is_empty() {
        out.push_str("\n(no messages yet)\n");
    } else {
        out.push_str(&body);
    }
    // Saved text must not be able to drive the terminal it is shown on.
    crate::textsafe::escape_controls(&out)
}

/// The last `n` finished turns, oldest first, each as its messages and the
/// names of the tools it called. `running`: the newest turn has not ended.
pub fn last_turns(items: &[Item], n: usize, running: bool) -> Vec<Vec<serde_json::Value>> {
    let mut turns: Vec<Vec<serde_json::Value>> = Vec::new();
    for item in items {
        let entry = match item {
            Item::User { text, .. } => {
                turns.push(Vec::new());
                serde_json::json!({"user": text})
            }
            Item::Assistant { text } if !text.trim().is_empty() => {
                serde_json::json!({"assistant": text.trim()})
            }
            Item::ToolCall { name, .. } => serde_json::json!({"tool": name}),
            _ => continue,
        };
        match turns.last_mut() {
            Some(turn) => turn.push(entry),
            None => turns.push(vec![entry]),
        }
    }
    if running {
        turns.pop();
    }
    turns.split_off(turns.len().saturating_sub(n))
}

pub fn format_turns(title: &str, turns: &[Vec<serde_json::Value>]) -> String {
    let mut out = format!("{title}\n");
    if turns.is_empty() {
        out.push_str("\n(no finished turns)\n");
    }
    for entry in turns.iter().flatten().filter_map(|e| e.as_object()) {
        for (kind, text) in entry {
            let text = text.as_str().unwrap_or_default();
            let gap = if kind == "tool" { "" } else { "\n" };
            out.push_str(&format!("{gap}{kind}: {text}\n"));
        }
    }
    // Saved text must not be able to drive the terminal it is shown on.
    crate::textsafe::escape_controls(&out)
}

fn preview_line(text: &str) -> String {
    first_line(text, 120)
}

/// Every readable item of a transcript, before and after compactions, read
/// leniently (damaged lines skipped). For `session_search`.
pub(crate) fn transcript_items(path: &Path) -> Result<Vec<Item>> {
    let data = read_private_bytes(path)?;
    Ok(parse_items(&data).items)
}

fn read_private_bytes(path: &Path) -> Result<Vec<u8>> {
    let mut file = crate::tools::safeio::open_read_private(path, false)
        .with_context(|| format!("reading {}", path.display()))?;
    read_transcript_capped(&mut file, path)
}

/// Read one transcript with its hard resume cap. The bytes are bounded before
/// parsing or HMAC validation can allocate for an attacker-enlarged file.
fn read_transcript_capped(file: &mut File, path: &Path) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    std::io::Read::take(&mut *file, OVERSIZED_BYTES.saturating_add(1))
        .read_to_end(&mut data)
        .with_context(|| format!("reading {}", path.display()))?;
    if data.len() as u64 > OVERSIZED_BYTES {
        bail!(
            "{} exceeds the {} MiB session transcript limit; refusing to load it",
            path.display(),
            OVERSIZED_BYTES / (1024 * 1024)
        );
    }
    Ok(data)
}

fn read_stored_items(path: &Path) -> Result<Vec<Item>> {
    let data = read_private_bytes(path)?;
    Ok(read_items(&data, path)?.0)
}

/// Load a session by id, unique id prefix, or `last` (newest in the
/// given cwd). Returns the session reopened for appending plus its items.
///
/// Loading is forgiving: a torn final record is cut off, an unreadable line
/// elsewhere is skipped (and left in the file), results without a call are
/// left out, and every call without a result gets one that says whether it
/// never ran, may have run, or is safe to repeat (see [`repairs_with`]).
/// `Session::recovery` lists what was repaired.
pub fn load(dir: &Path, which: &str, cwd: &Path) -> Result<(Session, Meta, Vec<Item>)> {
    let meta = find(dir, which, cwd)?;

    let mut file = crate::tools::safeio::open_read_private(&meta.path, true)
        .with_context(|| format!("opening {}", meta.path.display()))?;
    // This descriptor is kept for appending, so it gets the same 0600 as a
    // transcript opened by `open_append_private`.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("securing {}", meta.path.display()))?;
    }
    let lock = lock_session(&meta.path)?;
    let mut data = read_transcript_capped(&mut file, &meta.path)?;
    let mut parsed = parse_items(&data);
    // A compaction that never ended may have saved its summary and only part
    // of the kept tail. Its writes all start at that `Compaction` line, after
    // the pre-compaction items (still in the file): cut back to that line so
    // the transcript reads as it did before the compaction, now and on every
    // later load (new items are appended after the cut).
    let open = open_compaction(&meta_records(&meta.path));
    if let Some(cut) = open.as_ref().and_then(|o| {
        let start = o.transcript_len?;
        parsed
            .last_compaction
            .filter(|&at| at as u64 >= start && at <= data.len())
    }) {
        file.set_len(cut as u64)
            .and_then(|_| file.sync_data())
            .with_context(|| format!("restoring {}", meta.path.display()))?;
        data.truncate(cut);
        parsed = parse_items(&data);
    }
    let good = parsed.good;
    let mut recovery = Recovery {
        torn_tail: !data[good..]
            .iter()
            .all(|b| b.is_ascii_whitespace() || *b == 0),
        skipped_lines: parsed.skipped,
        ..Recovery::default()
    };
    let (permissions, taint_seq) = latest_permissions(&data[..good], &meta.id);
    let workset = latest_workset(&data[..good]);
    let intents = intent_records(&data[..good]);
    if good < data.len() || !data[..good].ends_with(b"\n") {
        // Drop a half-written final record (including a torn UTF-8 byte) and
        // make sure appends start on a fresh line. The lock is already held.
        file.set_len(good as u64)
            .with_context(|| format!("repairing {}", meta.path.display()))?;
        if good == 0 || !data[..good].ends_with(b"\n") {
            file.seek(SeekFrom::End(0))?;
            file.write_all(b"\n")?;
            file.flush()?;
        }
    }
    let journal = read_journal(&meta.path);
    let mut session = Session {
        id: meta.id.clone(),
        path: meta.path.clone(),
        pending_header: None,
        queued: Vec::new(),
        pending_prefs: None,
        prefs: meta.prefs.clone(),
        moved: header_cwd(&data)
            .filter(|cwd| *cwd != meta.cwd)
            .map(|_| meta.cwd.clone()),
        file: Some(file),
        lock: Some(lock),
        permissions,
        workset,
        intents,
        calls: BTreeMap::new(),
        titled: false,
        compacting: Compacting::No,
        recovery: Recovery::default(),
        taint_seq,
    };
    let mut items = parsed.items;
    // Everything before the latest compaction is summarized by it.
    if let Some(i) = items
        .iter()
        .rposition(|it| matches!(it, Item::Compaction { .. }))
    {
        items.drain(..i);
    }
    let (mut items, report) = normalize(items, &journal);
    recovery.merge(report);
    // Calls at the end of the transcript get their results appended, so the
    // file reads the same way next time and new items follow them.
    let (tail, report) = repairs_with(&items, &journal);
    recovery.merge(report);
    for item in tail {
        session.append(&item)?;
        items.push(item);
    }
    // Every call is settled now; anything left in the journal is stale.
    if !journal.is_empty() {
        session.write_journal()?;
    }
    // A compaction that never ended changed nothing (its summary and partial
    // tail were cut off above). Close it so it is reported once.
    if let Some(open) = open {
        recovery.interrupted_compaction = Some(open.ts);
        session.close_compaction("interrupted");
    }
    session.recovery = recovery;
    Ok((session, meta, items))
}

/// The folder in the first line of a transcript.
fn header_cwd(data: &[u8]) -> Option<PathBuf> {
    let line = data.split(|b| *b == b'\n').next()?;
    Some(serde_json::from_slice::<Header>(line).ok()?.cwd)
}

/// The items of a session file, read leniently.
struct Parsed {
    items: Vec<Item>,
    /// Byte offset of each item's line.
    offsets: Vec<usize>,
    /// Byte length of the prefix that ends with the last readable record.
    good: usize,
    /// 1-based numbers of unreadable lines that were skipped.
    skipped: Vec<usize>,
    /// Byte offset of the line holding the last `Compaction` item.
    last_compaction: Option<usize>,
}

/// Items after the header plus the byte length of the well-formed prefix.
/// An unparsable final record (crash mid-write, including torn UTF-8) is
/// ignored; an unparsable record elsewhere is an error. `nyq doctor` and
/// `nyq session show` use this strict reader; [`load`] uses [`parse_items`].
fn read_items(data: &[u8], path: &Path) -> Result<(Vec<Item>, usize)> {
    let parsed = parse_items(data);
    if let Some(&line) = parsed.skipped.first() {
        let raw = data
            .split(|b| *b == b'\n')
            .nth(line - 1)
            .unwrap_or_default();
        let e = serde_json::from_slice::<Item>(raw)
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        bail!("{}: line {line} is corrupt: {e}", path.display());
    }
    Ok((parsed.items, parsed.good))
}

/// Like [`read_items`], but an unreadable record that is not the last one is
/// skipped and reported instead of failing the whole file.
fn parse_items(data: &[u8]) -> Parsed {
    let mut items = Vec::new();
    let mut offsets = Vec::new();
    let mut skipped = Vec::new();
    let mut last_compaction = None;
    let mut good = 0;
    let mut offset = 0;
    let mut n = 0usize;
    while offset < data.len() {
        let end = data[offset..]
            .iter()
            .position(|b| *b == b'\n')
            .map(|i| offset + i + 1)
            .unwrap_or(data.len());
        let raw = &data[offset..end];
        let mut line = raw.strip_suffix(b"\n").unwrap_or(raw);
        line = line.strip_suffix(b"\r").unwrap_or(line);
        let blank = line.iter().all(|b| b.is_ascii_whitespace() || *b == 0);
        if n > 0 && !blank && !is_meta_line(line) {
            match serde_json::from_slice::<Item>(line) {
                Ok(item) => {
                    if matches!(item, Item::Compaction { .. }) {
                        last_compaction = Some(offset);
                    }
                    items.push(item);
                    offsets.push(offset);
                }
                Err(_) if end == data.len() => break,
                Err(_) => skipped.push(n + 1),
            }
        }
        good = end;
        offset = end;
        n += 1;
    }
    Parsed {
        items,
        offsets,
        good,
        skipped,
        last_compaction,
    }
}

/// The synthetic result for a call that has no saved result, by what the
/// journal knows about it.
fn unanswered(name: &str, entry: Option<&CallEntry>, recovery: &mut Recovery) -> &'static str {
    match entry.map(|e| e.state) {
        Some(CallState::Started) => {
            let summary = entry.map(|e| e.summary.as_str()).unwrap_or("");
            let label = if summary.is_empty() || summary.starts_with(name) {
                summary.to_string()
            } else {
                format!("{name} {summary}")
            };
            recovery.unknown.push(if label.trim().is_empty() {
                name.to_string()
            } else {
                label.trim().to_string()
            });
            OUTCOME_UNKNOWN
        }
        Some(CallState::Pending) => {
            recovery.not_started += 1;
            NOT_STARTED
        }
        None if crate::agent::is_pure_read(name) => {
            recovery.reads += 1;
            READ_INTERRUPTED
        }
        None => {
            recovery.unknown.push(name.to_string());
            UNRECORDED
        }
    }
}

/// Make a transcript well-formed in memory: drop results with no earlier
/// call and repeated results, and answer calls that are followed by other
/// conversation but never got a result (possible after a skipped line), with
/// a result placed right after their run of calls. Calls at the very end are
/// left to [`repairs_with`]. The file is not changed.
fn normalize(items: Vec<Item>, journal: &BTreeMap<String, CallEntry>) -> (Vec<Item>, Recovery) {
    let mut recovery = Recovery::default();
    let tail_start = tail_start(&items);
    let answered: HashSet<String> = items
        .iter()
        .filter_map(|item| match item {
            Item::ToolResult { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    let mut called: HashSet<String> = HashSet::new();
    let mut seen_results: HashSet<String> = HashSet::new();
    let mut out: Vec<Item> = Vec::with_capacity(items.len());
    // Calls of the current call/result run still waiting for a result.
    let mut open: Vec<(String, String)> = Vec::new();
    let close = |open: &mut Vec<(String, String)>, out: &mut Vec<Item>, recovery: &mut Recovery| {
        for (id, name) in open.drain(..) {
            let text = unanswered(&name, journal.get(&id), recovery);
            out.push(Item::ToolResult {
                id,
                output: text.into(),
                is_error: true,
                labels: Vec::new(),
            });
        }
    };
    for (i, item) in items.into_iter().enumerate() {
        match &item {
            Item::ToolCall { id, name, .. } => {
                called.insert(id.clone());
                if !answered.contains(id) && i < tail_start {
                    open.push((id.clone(), name.clone()));
                }
            }
            Item::ToolResult { id, .. } => {
                if !called.contains(id) || !seen_results.insert(id.clone()) {
                    recovery.dropped_results += 1;
                    continue;
                }
            }
            _ => close(&mut open, &mut out, &mut recovery),
        }
        out.push(item);
    }
    close(&mut open, &mut out, &mut recovery);
    (out, recovery)
}

/// Where the trailing run of tool calls and results starts.
fn tail_start(items: &[Item]) -> usize {
    items
        .iter()
        .rposition(|i| !matches!(i, Item::ToolCall { .. } | Item::ToolResult { .. }))
        .map_or(0, |p| p + 1)
}

/// What [`health`] found in the sessions directory.
#[derive(Debug, Default, PartialEq)]
pub struct Health {
    /// Saved sessions.
    pub count: usize,
    /// Sessions needing repair, each with the command that repairs it.
    pub problems: Vec<String>,
    /// Ids of readable sessions in an older format (`nyq session migrate`).
    pub outdated: Vec<String>,
    /// Older sessions that were not read.
    pub unread: usize,
}

/// `nyq doctor`: how many sessions are saved, and each of the `newest` that
/// can't be resumed as is, with the command that repairs it. Stops reading
/// after `limit`.
pub fn health(dir: &Path, newest: usize, limit: std::time::Duration) -> Health {
    let Ok(entries) = fs::read_dir(dir) else {
        return Health::default();
    };
    let started = std::time::Instant::now();
    let mut problems = Vec::new();
    let mut outdated = Vec::new();
    let mut paths: Vec<_> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
        .collect();
    let count = paths.len();
    paths
        .sort_by_cached_key(|p| std::cmp::Reverse(fs::metadata(p).and_then(|m| m.modified()).ok()));
    let mut read = 0;
    for path in paths {
        if read == newest || started.elapsed() > limit {
            break;
        }
        read += 1;
        let id = path
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if fs::metadata(&path).map(|m| m.len()).unwrap_or(0) > OVERSIZED_BYTES {
            problems.push(format!(
                "{id}: over {} MB; resume refuses it, /compact is unavailable until it is salvaged or deleted",
                OVERSIZED_BYTES / (1024 * 1024)
            ));
            continue;
        }
        let Ok(data) = read_private_bytes(&path) else {
            problems.push(format!("{id}: unreadable"));
            continue;
        };
        let first = data.split(|b| *b == b'\n').next().unwrap_or_default();
        let header = serde_json::from_slice::<serde_json::Value>(first).ok();
        let problem = if !header.as_ref().is_some_and(|v| v["type"] == "session")
            || serde_json::from_slice::<Header>(first).is_err()
        {
            Some("missing or invalid header; run `nyq session recover ID`")
        } else if read_items(&data, &path).is_err() {
            Some("corrupt lines; run `nyq session recover ID`")
        } else {
            if header.is_some_and(|v| v.get("version").is_none()) {
                outdated.push(id.clone());
            }
            None
        };
        if let Some(p) = problem {
            problems.push(format!("{id}: {}", p.replace("ID", &id)));
        }
    }
    problems.sort();
    outdated.sort();
    Health {
        count,
        problems,
        outdated,
        unread: count - read,
    }
}

/// Files that belong to sessions whose transcript is gone, by session. Anything changed
/// within a day, or whose session is open, is left out: a run with
/// `--no-save` has no transcript either.
pub fn leftovers(home: &Path, dir: &Path) -> Vec<Vec<PathBuf>> {
    let day = std::time::Duration::from_secs(24 * 60 * 60);
    let mut found: BTreeMap<String, Option<Vec<PathBuf>>> = BTreeMap::new();
    let parents = [
        dir.to_path_buf(),
        home.join("artifacts"),
        home.join("requests"),
    ];
    for entry in parents.iter().flat_map(fs::read_dir).flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let id = match name.split_once('.') {
            Some((
                id,
                "jsonl.lock" | "calls" | "meta" | "summary" | "usage" | "events" | "agents"
                | "queue",
            )) if entry.path().parent() == Some(dir) => id,
            None if entry.path().parent() != Some(dir) => name.as_str(),
            _ => continue,
        };
        let transcript = dir.join(format!("{id}.jsonl"));
        if uuid::Uuid::parse_str(id).is_err() || transcript.symlink_metadata().is_ok() {
            continue;
        }
        // One recent file means the whole session is.
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > day));
        let files = found
            .entry(id.to_string())
            .or_insert_with(|| Some(Vec::new()));
        match files {
            Some(paths) if old && !is_open(&transcript) => paths.push(entry.path()),
            _ => *files = None,
        }
    }
    found.into_values().flatten().collect()
}

/// Remove them; returns what could not be. Links are removed, not followed.
pub fn remove_leftovers(found: &[Vec<PathBuf>]) -> Vec<String> {
    let mut failed = Vec::new();
    for path in found.iter().flatten() {
        let result = match path.symlink_metadata() {
            Ok(m) if m.is_dir() => fs::remove_dir_all(path),
            Ok(_) => fs::remove_file(path),
            Err(_) => Ok(()),
        };
        if let Err(e) = result {
            failed.push(format!("{}: {e}", path.display()));
        }
    }
    failed
}

/// Synthetic results for trailing tool calls that never got one, so the next
/// request to the model is well-formed. Without a journal (a subagent, or an
/// older session) a call that is not a pure read may have run.
pub(crate) fn repairs(items: &[Item]) -> Vec<Item> {
    repairs_with(items, &BTreeMap::new()).0
}

/// [`repairs`], using what the call journal knows: a call still `pending`
/// never ran, a `started` one has an unknown outcome, and a pure read with
/// no entry is safe to repeat.
pub(crate) fn repairs_with(
    items: &[Item],
    journal: &BTreeMap<String, CallEntry>,
) -> (Vec<Item>, Recovery) {
    let tail = &items[tail_start(items)..];
    let answered: HashSet<&str> = tail
        .iter()
        .filter_map(|i| match i {
            Item::ToolResult { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let mut recovery = Recovery::default();
    let repairs = tail
        .iter()
        .filter_map(|i| match i {
            Item::ToolCall { id, name, .. } if !answered.contains(id.as_str()) => {
                Some(Item::ToolResult {
                    id: id.clone(),
                    output: unanswered(name, journal.get(id), &mut recovery).into(),
                    is_error: true,
                    labels: Vec::new(),
                })
            }
            _ => None,
        })
        .collect();
    (repairs, recovery)
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::*;

    #[test]
    fn last_turns_leave_out_the_running_one() {
        let user = |t: &str| Item::User {
            text: t.into(),
            images: Vec::new(),
            labels: Default::default(),
        };
        let said = |t: &str| Item::Assistant { text: t.into() };
        let items = [
            user("one"),
            said("1"),
            user("two"),
            said("2"),
            user("three"),
        ];
        let text = |n, running| format_turns("T", &last_turns(&items, n, running));
        assert_eq!(text(1, true), "T\n\nuser: two\n\nassistant: 2\n");
        assert_eq!(text(1, false), "T\n\nuser: three\n");
        assert_eq!(last_turns(&items, 9, true).len(), 2);
        assert!(text(1, true).contains("two") && last_turns(&[], 3, true).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn leftovers_are_old_files_without_a_transcript() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("sessions");
        let [gone, kept, fresh] = std::array::from_fn(|_| uuid::Uuid::new_v4().to_string());
        let outside = home.path().join("outside");
        for d in [
            dir.join(format!("{gone}.agents")),
            home.path().join("artifacts").join(&gone),
            outside.clone(),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        let link = dir.join(format!("{gone}.agents/link"));
        std::os::unix::fs::symlink(&outside, link).unwrap();
        for name in [
            format!("{gone}.meta"),
            format!("{kept}.meta"),
            format!("{kept}.jsonl"),
            format!("{fresh}.meta"),
            "notes.meta".into(),
        ] {
            fs::write(dir.join(name), "{}").unwrap();
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 86400);
        let age = |p: PathBuf| File::open(p).unwrap().set_modified(old).unwrap();
        for name in ["agents", "meta"] {
            age(dir.join(format!("{gone}.{name}")));
        }
        assert!(
            leftovers(home.path(), &dir).is_empty(),
            "its artifacts are new"
        );
        age(home.path().join("artifacts").join(&gone));
        age(dir.join(format!("{kept}.meta")));
        age(dir.join("notes.meta"));
        let found = leftovers(home.path(), &dir);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].len(), 3);
        assert!(found[0].iter().all(|p| p.to_string_lossy().contains(&gone)));
        assert!(remove_leftovers(&found).is_empty());
        assert!(leftovers(home.path(), &dir).is_empty());
        assert!(outside.is_dir() && dir.join(format!("{fresh}.meta")).exists());
    }

    #[test]
    fn health_reads_the_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        for (name, age) in [("old", 100), ("new", 0)] {
            let path = dir.path().join(format!("{name}.jsonl"));
            fs::write(&path, "broken").unwrap();
            let at = std::time::SystemTime::now() - std::time::Duration::from_secs(age);
            File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(at)
                .unwrap();
        }
        let found = health(dir.path(), 1, std::time::Duration::MAX);
        assert_eq!((found.count, found.unread), (2, 1));
        assert!(found.problems[0].starts_with("new:"), "{found:?}");
    }

    #[test]
    fn an_open_session_is_seen_without_taking_its_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.jsonl");
        assert!(!is_open(&path));
        let held = lock_session(&path).unwrap();
        assert!(is_open(&path));
        drop(held);
        assert!(!is_open(&path));
    }

    fn user(t: &str) -> Item {
        Item::user(t)
    }
    fn call(id: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn transcript_and_lock_refuse_a_symlinked_directory() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        fs::create_dir(&real).unwrap();
        let sessions = tmp.path().join("sessions");
        symlink(&real, &sessions).unwrap();
        let mut s = Session::create(&sessions, Path::new("/w"), "m").unwrap();
        let err = s.append(&user("hello")).expect_err("symlink dir");
        let shown = format!("{err:#}");
        assert!(shown.contains("symlink"), "{shown}");
        assert!(real.read_dir().unwrap().next().is_none());

        fs::create_dir(tmp.path().join("plain")).unwrap();
        let mut s = Session::create(&tmp.path().join("plain"), Path::new("/w"), "m").unwrap();
        s.append(&user("hello")).unwrap();
        let path = s.path.clone();
        drop(s);
        let link = path.with_file_name("linked.jsonl");
        symlink(&path, &link).unwrap();
        let err = crate::tools::safeio::open_read_private(&link, true).unwrap_err();
        assert!(err.to_string().contains("symlink"), "{err}");
        let lock = {
            let mut name = path.into_os_string();
            name.push(".lock");
            std::path::PathBuf::from(name)
        };
        symlink(&lock, tmp.path().join("plain").join("alias.jsonl.lock")).unwrap();
        // A lock whose final component is a symlink is not the file we flock.
        assert!(crate::tools::safeio::open_append_private(
            &tmp.path().join("plain").join("alias.jsonl.lock"),
            true
        )
        .is_err());
    }

    #[test]
    fn create_is_lazy_and_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let mut s = Session::create(&dir, Path::new("/w"), "m1").unwrap();
        assert!(!dir.exists());
        assert!(list(&dir).unwrap().is_empty());
        s.append(&user("hello there\nsecond line")).unwrap();
        s.append(&Item::Assistant { text: "hi".into() }).unwrap();
        let first = fs::read_to_string(&s.path).unwrap();
        let header: serde_json::Value =
            serde_json::from_str(first.lines().next().unwrap()).unwrap();
        assert_eq!(header["type"], "session");
        assert_eq!(header["id"], s.id.as_str());
        assert_eq!(header["model"], "m1");

        let metas = list(&dir).unwrap();
        assert_eq!(metas.len(), 1);
        assert_eq!(metas[0].title, "hello there");
        let id = s.id.clone();
        drop(s);
        let (_, meta, items) = load(&dir, &id, Path::new("/w")).unwrap();
        assert_eq!(meta.cwd, Path::new("/w"));
        assert_eq!(
            items,
            vec![
                user("hello there\nsecond line"),
                Item::Assistant { text: "hi".into() }
            ]
        );
    }

    #[test]
    fn title_truncates() {
        let t = title_of(&"x".repeat(100));
        assert_eq!(t.chars().count(), TITLE_MAX);
        assert!(t.ends_with('…'));
        assert_eq!(title_of("  \n short "), "short");
    }

    #[test]
    fn last_prefix_and_ambiguity() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut ids = Vec::new();
        for (cwd, text) in [("/a", "one"), ("/b", "two"), ("/c", "three")] {
            let mut s = Session::create(dir, Path::new(cwd), "m").unwrap();
            s.append(&user(text)).unwrap();
            ids.push(s.id.clone());
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        // Newest first.
        let titles: Vec<_> = list(dir).unwrap().into_iter().map(|m| m.title).collect();
        assert_eq!(titles, ["three", "two", "one"]);
        assert_eq!(load(dir, "last", Path::new("/a")).unwrap().1.title, "one");
        assert!(load(dir, "last", Path::new("/zzz"))
            .err()
            .unwrap()
            .to_string()
            .contains("No saved conversation in this directory"));
        assert_eq!(
            load(dir, &ids[1][..8], Path::new("/")).unwrap().1.title,
            "two"
        );
        assert!(load(dir, "", Path::new("/"))
            .err()
            .unwrap()
            .to_string()
            .contains("ambiguous"));
        assert!(load(dir, "nope", Path::new("/"))
            .err()
            .unwrap()
            .to_string()
            .contains("No session"));
        // Garbage files are skipped silently.
        fs::write(dir.join("junk.jsonl"), "not json\n").unwrap();
        assert_eq!(list(dir).unwrap().len(), 3);
    }

    #[test]
    fn truncated_tail_and_repair() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("run it")).unwrap();
        s.append(&call("c1")).unwrap();
        s.append(&call("c2")).unwrap();
        s.append(&Item::ToolResult {
            id: "c1".into(),
            output: "ok".into(),
            is_error: false,
            labels: Vec::new(),
        })
        .unwrap();
        drop(s);
        let path = dir.join(
            fs::read_dir(dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name(),
        );
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"type":"tool_res"#).unwrap();
        drop(f);

        let (mut s, _, items) = load(dir, "last", Path::new("/w")).unwrap();
        assert_eq!(items.len(), 5);
        assert_eq!(
            items[4],
            Item::ToolResult {
                id: "c2".into(),
                // No journal says whether `bash` started: it may have run.
                output: UNRECORDED.into(),
                is_error: true,
                labels: Vec::new(),
            }
        );
        s.append(&Item::Assistant {
            text: "done".into(),
        })
        .unwrap();

        // The file is consistent: reloading needs no further repair.
        drop(s);
        let (_, _, again) = load(dir, "last", Path::new("/w")).unwrap();
        assert_eq!(again.len(), 6);
        assert_eq!(again[4], items[4]);
        assert!(repairs(&again).is_empty());
    }

    fn named_call(id: &str, name: &str) -> Item {
        Item::ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: "{}".into(),
        }
    }

    fn result(id: &str) -> Item {
        Item::ToolResult {
            id: id.into(),
            output: "ok".into(),
            is_error: false,
            labels: Vec::new(),
        }
    }

    /// The result each call got, in transcript order.
    fn outputs(items: &[Item]) -> Vec<(String, String)> {
        items
            .iter()
            .filter_map(|i| match i {
                Item::ToolResult { id, output, .. } => Some((id.clone(), output.clone())),
                _ => None,
            })
            .collect()
    }

    fn header_line(id: &str) -> String {
        format!(
            r#"{{"type":"session","version":1,"id":"{id}","created":"2026-01-01T00:00:00Z","cwd":"/w","model":"m"}}"#
        )
    }

    fn line(item: &Item) -> String {
        serde_json::to_string(item).unwrap()
    }

    /// What an older nyq requires of a transcript: every line after the
    /// header is an item or a title/prefs/permissions line, and listing the
    /// directory finds no unreadable session files.
    fn old_reader_accepts(dir: &Path, path: &Path) {
        let data = fs::read(path).unwrap();
        for (i, raw) in data.split(|b| *b == b'\n').enumerate().skip(1) {
            if raw.is_empty() {
                continue;
            }
            assert!(
                serde_json::from_slice::<Item>(raw).is_ok() || is_meta_line(raw),
                "line {} is not readable by older versions: {}",
                i + 1,
                String::from_utf8_lossy(raw)
            );
        }
        read_items(&data, path).unwrap();
        let (_, unreadable) = list_report(dir).unwrap();
        assert!(unreadable.is_empty(), "{unreadable:?}");
    }

    #[test]
    fn crash_with_pending_and_started_calls() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("ship it")).unwrap();
        for item in [
            named_call("c1", "bash"),
            named_call("c2", "edit_file"),
            named_call("c3", "read_file"),
        ] {
            s.append(&item).unwrap();
        }
        // The loop journals the side-effecting calls only.
        s.calls_requested(&[
            ("c1".into(), "bash".into()),
            ("c2".into(), "edit_file".into()),
        ])
        .unwrap();
        s.call_started(
            "c1",
            "make deploy TOKEN=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        )
        .unwrap();
        let journal = calls_path(&s.path);
        let saved: Journal = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(saved.calls["c1"].state, CallState::Started);
        assert!(saved.calls["c1"].started.is_some());
        assert!(
            !saved.calls["c1"].summary.contains("ghp_abc"),
            "summary is redacted"
        );
        assert_eq!(saved.calls["c2"].state, CallState::Pending);
        assert!(!saved.calls.contains_key("c3"));
        let id = s.id.clone();
        // Crash: no results are saved.
        drop(s);

        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(
            outputs(&items),
            vec![
                ("c1".to_string(), OUTCOME_UNKNOWN.to_string()),
                ("c2".to_string(), NOT_STARTED.to_string()),
                ("c3".to_string(), READ_INTERRUPTED.to_string()),
            ]
        );
        assert_eq!(s.recovery.unknown.len(), 1);
        assert!(s.recovery.unknown[0].starts_with("bash make deploy"));
        assert_eq!(s.recovery.not_started, 1);
        assert_eq!(s.recovery.reads, 1);
        let notes = s.recovery.notes();
        assert_eq!(notes.len(), 3, "{notes:?}");
        assert!(notes[0].contains("may have run"));
        assert!(notes[1].contains("never started"));
        assert!(notes[2].contains("read-only"));
        // The repairs are saved and the journal is cleared.
        assert!(!journal.exists());
        assert!(s.open_calls().is_empty());
        old_reader_accepts(dir, &s.path);
        drop(s);
        let (s, _, again) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(again, items);
        assert!(s.recovery.is_empty(), "{:?}", s.recovery);
    }

    #[test]
    fn a_saved_result_settles_the_call() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("go")).unwrap();
        s.append(&call("c1")).unwrap();
        s.append(&call("c2")).unwrap();
        s.calls_requested(&[("c1".into(), "bash".into()), ("c2".into(), "bash".into())])
            .unwrap();
        s.call_started("c1", "ls").unwrap();
        // A call that was never journalled (a pure read) is ignored.
        s.call_started("nope", "x").unwrap();
        assert_eq!(s.open_calls().len(), 2);
        s.append(&result("c1")).unwrap();
        let journal = calls_path(&s.path);
        let saved: Journal = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
        assert_eq!(saved.calls.keys().collect::<Vec<_>>(), ["c2"]);
        s.append(&result("c2")).unwrap();
        assert!(!journal.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            s.calls_requested(&[("c3".into(), "bash".into())]).unwrap();
            let mode = fs::metadata(&journal).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        s.record_attempt("boom", 0).unwrap();
        let id = s.id.clone();
        drop(s);
        assert!(meta_path(&dir.join(format!("{id}.jsonl"))).exists());
        delete(dir, &id, Path::new("/w")).unwrap();
        assert!(!journal.exists());
        assert!(!meta_path(&dir.join(format!("{id}.jsonl"))).exists());
    }

    #[test]
    fn crash_mid_write_cuts_the_torn_line() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("go")).unwrap();
        s.append(&call("c1")).unwrap();
        s.calls_requested(&[("c1".into(), "bash".into())]).unwrap();
        s.call_started("c1", "cargo test").unwrap();
        let path = s.path.clone();
        drop(s);
        // nyq died while writing the result.
        let mut f = OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(br#"{"type":"tool_result","id":"c1","out"#)
            .unwrap();
        drop(f);

        let (s, _, items) = load(dir, "last", Path::new("/w")).unwrap();
        assert!(s.recovery.torn_tail);
        assert!(s.recovery.skipped_lines.is_empty());
        assert_eq!(
            outputs(&items),
            vec![("c1".to_string(), OUTCOME_UNKNOWN.to_string())]
        );
        assert!(s
            .recovery
            .notes()
            .iter()
            .any(|n| n.contains("half-written")));
        old_reader_accepts(dir, &path);
        drop(s);
        let (s, _, again) = load(dir, "last", Path::new("/w")).unwrap();
        assert_eq!(again, items);
        assert!(s.recovery.is_empty());
    }

    #[test]
    fn a_damaged_middle_line_is_skipped_and_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let path = dir.join("abc.jsonl");
        let lines = [
            header_line("abc"),
            line(&user("first")),
            line(&call("c1")),
            "{\"type\":\"tool_result\",\"id\":\"c1\",\"output\":\"o\u{fffd}".into(),
            line(&Item::Assistant {
                text: "next".into(),
            }),
            line(&result("ghost")),
            line(&user("second")),
            line(&named_call("c2", "grep")),
            line(&result("c2")),
            line(&result("c2")),
            line(&Item::Assistant {
                text: "done".into(),
            }),
        ];
        let bytes = format!("{}\n", lines.join("\n"));
        fs::write(&path, &bytes).unwrap();

        let (s, _, items) = load(dir, "abc", Path::new("/w")).unwrap();
        assert_eq!(s.recovery.skipped_lines, vec![4]);
        assert_eq!(s.recovery.dropped_results, 2);
        assert_eq!(s.recovery.unknown, vec!["bash".to_string()]);
        assert_eq!(
            items,
            vec![
                user("first"),
                call("c1"),
                Item::ToolResult {
                    id: "c1".into(),
                    output: UNRECORDED.into(),
                    is_error: true,
                    labels: Vec::new(),
                },
                Item::Assistant {
                    text: "next".into()
                },
                user("second"),
                named_call("c2", "grep"),
                result("c2"),
                Item::Assistant {
                    text: "done".into()
                },
            ]
        );
        let notes = s.recovery.notes();
        assert!(notes.iter().any(|n| n.contains("line 4")), "{notes:?}");
        assert!(
            notes.iter().any(|n| n.contains("2 tool results")),
            "{notes:?}"
        );
        drop(s);
        // The file is not rewritten, so `recover` still has every byte, and
        // the strict reader (`nyq doctor`) still names the damage.
        assert_eq!(fs::read_to_string(&path).unwrap(), bytes);
        assert!(read_items(bytes.as_bytes(), &path).is_err());
        let problems = health(dir, usize::MAX, std::time::Duration::MAX).problems;
        assert!(
            problems.iter().any(|p| p.contains("corrupt lines")),
            "{problems:?}"
        );
    }

    #[test]
    fn an_interrupted_compaction_is_reported_once_and_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("long work")).unwrap();
        s.append(&Item::Assistant { text: "ok".into() }).unwrap();
        s.compaction_start().unwrap();
        // Crash: the summary and the end marker never land (and no clean
        // shutdown closes the marker).
        s.compacting = Compacting::No;
        let id = s.id.clone();
        drop(s);

        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.interrupted_compaction.is_some());
        assert!(s
            .recovery
            .notes()
            .iter()
            .any(|n| n.contains("compaction was interrupted")));
        assert_eq!(
            items,
            vec![user("long work"), Item::Assistant { text: "ok".into() }]
        );
        let records = meta_records(&s.path);
        assert_eq!(records.last().unwrap()["outcome"], "interrupted");
        old_reader_accepts(dir, &s.path);
        drop(s);
        let (s, _, _) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.is_empty(), "{:?}", s.recovery);
    }

    #[test]
    fn compaction_markers_close_on_success_cancel_and_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        // Nothing is written for a session that is not saved yet.
        s.compaction_start().unwrap();
        s.compaction_end().unwrap();
        s.append(&user("a")).unwrap();
        assert!(meta_records(&s.path).is_empty());
        // Done: the summary is saved, then the end marker.
        s.compaction_start().unwrap();
        s.append(&Item::Compaction {
            summary: "sum".into(),
        })
        .unwrap();
        s.compaction_end().unwrap();
        // Cancelled: the next item closes it.
        s.compaction_start().unwrap();
        s.append(&user("b")).unwrap();
        // Failed, then the session closed.
        s.compaction_start().unwrap();
        let id = s.id.clone();
        drop(s);
        let records = meta_records(&dir.join(format!("{id}.jsonl")));
        let kinds: Vec<String> = records
            .iter()
            .map(|r| {
                format!(
                    "{} {}",
                    r["type"].as_str().unwrap(),
                    r["outcome"].as_str().unwrap_or("")
                )
            })
            .collect();
        assert_eq!(
            kinds,
            [
                "compaction_start ",
                "compaction_end done",
                "compaction_start ",
                "compaction_end abandoned",
                "compaction_start ",
                "compaction_end abandoned"
            ]
        );
        assert!(records[0]["transcript_len"].as_u64().unwrap() > 0);
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.is_empty(), "{:?}", s.recovery);
        assert_eq!(
            items[0],
            Item::Compaction {
                summary: "sum".into()
            }
        );
    }

    fn deploy_result() -> Item {
        Item::ToolResult {
            id: "c1".into(),
            output: "deployed".into(),
            is_error: false,
            labels: Vec::new(),
        }
    }

    /// The transcript a compaction starts from: an earlier summary, then a
    /// finished `bash make deploy` and an answer.
    fn compacted_before(dir: &Path) -> (Session, Vec<Item>) {
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        let before = vec![
            Item::Compaction {
                summary: "older".into(),
            },
            user("deploy it"),
            Item::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: r#"{"command":"make deploy"}"#.into(),
            },
            deploy_result(),
            Item::Assistant {
                text: "deployed".into(),
            },
        ];
        s.append(&user("first")).unwrap();
        for item in &before {
            s.append(item).unwrap();
        }
        (s, before)
    }

    #[test]
    fn a_crash_while_the_kept_tail_is_rewritten_restores_the_pre_compaction_items() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut s, before) = compacted_before(dir);
        s.compaction_start().unwrap();
        s.append(&Item::Compaction {
            summary: "new".into(),
        })
        .unwrap();
        // The summary is saved, but the marker stays open until the tail is.
        assert_eq!(
            meta_records(&s.path).last().unwrap()["type"],
            "compaction_start"
        );
        // Crash after re-appending only part of the kept tail: the call is
        // back, its result is not.
        s.append(&before[1]).unwrap();
        s.append(&before[2]).unwrap();
        let id = s.id.clone();
        drop(s);
        assert_eq!(
            meta_records(&dir.join(format!("{id}.jsonl")))
                .last()
                .unwrap()["type"],
            "compaction_start",
            "a summarized compaction must not be closed on exit"
        );

        let (mut s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(items, before, "{:?}", s.recovery);
        assert!(s.recovery.interrupted_compaction.is_some());
        assert!(s.recovery.unknown.is_empty(), "{:?}", s.recovery);
        assert!(!fs::read_to_string(&s.path).unwrap().contains("\"new\""));
        old_reader_accepts(dir, &s.path);
        // Later turns follow the restored items, and the cut sticks.
        s.append(&user("next")).unwrap();
        drop(s);
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.is_empty(), "{:?}", s.recovery);
        let mut expected = before.clone();
        expected.push(user("next"));
        assert_eq!(items, expected);
    }

    #[test]
    fn a_compaction_closes_only_after_its_tail_is_saved() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut s, before) = compacted_before(dir);
        s.compaction_start().unwrap();
        let summary = Item::Compaction {
            summary: "new".into(),
        };
        s.append(&summary).unwrap();
        for item in &before[1..] {
            s.append(item).unwrap();
            // A tail item is not a cancelled compaction.
            assert_eq!(
                meta_records(&s.path).last().unwrap()["type"],
                "compaction_start"
            );
        }
        s.compaction_end().unwrap();
        let last = meta_records(&s.path).last().cloned().unwrap();
        assert_eq!(
            (last["type"].as_str(), last["outcome"].as_str()),
            (Some("compaction_end"), Some("done"))
        );
        let id = s.id.clone();
        drop(s);
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.is_empty(), "{:?}", s.recovery);
        let mut expected = vec![summary];
        expected.extend_from_slice(&before[1..]);
        assert_eq!(items, expected);
    }

    #[test]
    fn an_open_marker_without_its_summary_keeps_the_earlier_compaction() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let (mut s, before) = compacted_before(dir);
        s.compaction_start().unwrap();
        // Crash before the summary lands.
        s.compacting = Compacting::No;
        let id = s.id.clone();
        drop(s);
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(s.recovery.interrupted_compaction.is_some());
        assert_eq!(items, before);
        assert!(fs::read_to_string(&s.path).unwrap().contains("\"older\""));
    }

    #[test]
    fn journal_replacement_syncs_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let path = dir.join("x.calls");
        write_private(&path, b"{}").unwrap();
        write_private(&path, b"{\"version\":1}").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"{\"version\":1}");
        // The directory itself is opened and synced (a missing one fails).
        sync_dir(&dir).unwrap();
        #[cfg(unix)]
        assert!(sync_dir(&dir.join("missing")).is_err());
        // No temp file is left behind.
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("x.calls")]);
    }

    #[test]
    fn attempts_are_kept_out_of_the_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        s.record_attempt(
            &format!(
                "HTTP 500 (key sk-ant-abcdefghijklmnopqrstuvwxyz) {}",
                "x".repeat(900)
            ),
            42,
        )
        .unwrap();
        s.append(&Item::Assistant {
            text: "hello".into(),
        })
        .unwrap();
        let records = meta_records(&s.path);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["type"], "attempt");
        assert_eq!(records[0]["partial_text_len"], 42);
        assert!(records[0]["ts"].is_string());
        let error = records[0]["error"].as_str().unwrap();
        assert!(error.starts_with("HTTP 500"));
        assert!(!error.contains("abcdefghijklmnop"), "{error}");
        assert!(error.chars().count() <= ATTEMPT_ERROR_MAX);
        old_reader_accepts(dir, &s.path);
        let id = s.id.clone();
        drop(s);
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(
            items,
            vec![
                user("hi"),
                Item::Assistant {
                    text: "hello".into()
                }
            ]
        );
        assert!(s.recovery.is_empty());
    }

    #[test]
    fn older_sessions_without_a_journal_load() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        // As written by an older nyq: no version, no sidecars, a crash after
        // two calls.
        let path = dir.join("old.jsonl");
        let lines = [
            r#"{"type":"session","id":"old","created":"2026-01-01T00:00:00Z","cwd":"/w","model":"m"}"#
                .to_string(),
            r#"{"type":"title","title":"Old one"}"#.into(),
            line(&user("go")),
            line(&named_call("c1", "bash")),
            line(&named_call("c2", "glob")),
        ];
        fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        let (s, meta, items) = load(dir, "old", Path::new("/w")).unwrap();
        assert_eq!(meta.title, "Old one");
        assert_eq!(
            outputs(&items),
            vec![
                ("c1".to_string(), UNRECORDED.to_string()),
                ("c2".to_string(), READ_INTERRUPTED.to_string()),
            ]
        );
        assert_eq!(s.recovery.unknown, vec!["bash".to_string()]);
        assert_eq!(s.recovery.reads, 1);
        assert!(!calls_path(&path).exists());
        old_reader_accepts(dir, &path);
        // A stray or damaged journal is harmless.
        drop(s);
        fs::write(calls_path(&path), b"{not json").unwrap();
        let (s, _, again) = load(dir, "old", Path::new("/w")).unwrap();
        assert_eq!(again, items);
        assert!(s.recovery.is_empty());
    }

    #[test]
    fn recover_copies_the_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("go")).unwrap();
        s.append(&call("c1")).unwrap();
        s.calls_requested(&[("c1".into(), "bash".into())]).unwrap();
        s.call_started("c1", "rm -rf build").unwrap();
        let id = s.id.clone();
        drop(s);
        let (copy, kept, _) = recover(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(kept, 2);
        let (s, _, items) = load(dir, &copy, Path::new("/w")).unwrap();
        assert_eq!(
            outputs(&items),
            vec![("c1".to_string(), OUTCOME_UNKNOWN.to_string())]
        );
        assert!(s.recovery.unknown[0].contains("rm -rf build"));
    }

    #[test]
    fn complete_last_line_without_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("x.jsonl");
        let header = r#"{"type":"session","id":"abc","created":"2026-01-01T00:00:00Z","cwd":"/w","model":"m"}"#;
        fs::write(
            &path,
            format!("{header}\n{}", serde_json::to_string(&user("hi")).unwrap()),
        )
        .unwrap();
        let (mut s, meta, items) = load(tmp.path(), "abc", Path::new("/w")).unwrap();
        assert_eq!(meta.title, "hi");
        assert_eq!(items, vec![user("hi")]);
        s.append(&user("again")).unwrap();
        drop(s);
        assert_eq!(load(tmp.path(), "abc", Path::new("/w")).unwrap().2.len(), 2);
    }

    #[test]
    fn torn_utf8_tail_keeps_the_previous_item() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("kept")).unwrap();
        drop(s);
        let path = dir.join(
            fs::read_dir(dir)
                .unwrap()
                .next()
                .unwrap()
                .unwrap()
                .file_name(),
        );
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&[0xc3])
            .unwrap();
        let (_, _, items) = load(dir, "last", Path::new("/w")).unwrap();
        assert_eq!(items, vec![user("kept")]);
    }

    #[test]
    fn failed_append_keeps_the_header_and_retries() {
        let tmp = tempfile::tempdir().unwrap();
        let blocker = tmp.path().join("sessions");
        fs::write(&blocker, "x").unwrap();
        let mut s = Session::create(&blocker, Path::new("/w"), "m").unwrap();
        assert!(s.append(&user("one")).is_err());
        fs::remove_file(&blocker).unwrap();
        s.append(&user("two")).unwrap();
        drop(s);
        let (_, _, items) = load(&blocker, "last", Path::new("/w")).unwrap();
        assert_eq!(items, vec![user("one"), user("two")]);
    }

    #[test]
    fn partial_record_is_rolled_back() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("f");
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .unwrap();
        f.write_all(b"header\n").unwrap();
        let start = f.stream_position().unwrap();
        f.write_all(b"PARTIAL").unwrap();
        rollback(&mut f, start).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"header\n");
    }

    #[cfg(unix)]
    #[test]
    fn session_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let mut s = Session::create(&dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&s.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let path = s.path.clone();
        drop(s);
        let mut perms = fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o644);
        fs::set_permissions(&path, perms).unwrap();
        let (mut s, _, _) = load(&dir, "last", Path::new("/w")).unwrap();
        s.append(&user("again")).unwrap();
        assert_eq!(
            fs::metadata(&s.path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn a_title_line_overrides_the_first_message_and_is_not_an_item() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hello there")).unwrap();
        s.set_title("Ship the parser").unwrap();
        s.append(&Item::Assistant {
            text: "done".into(),
        })
        .unwrap();
        s.set_title("say \"hi\"").unwrap();
        let raw = fs::read_to_string(&s.path).unwrap();
        assert!(raw.contains("\"type\":\"title\""));
        assert_eq!(list(dir).unwrap()[0].title, "say \"hi\"");
        drop(s);
        let (mut s, meta, items) = load(dir, "last", Path::new("/w")).unwrap();
        assert_eq!(meta.title, "say \"hi\"");
        assert_eq!(
            items,
            vec![
                user("hello there"),
                Item::Assistant {
                    text: "done".into()
                }
            ]
        );
        let summary = format_summary(&meta, &items);
        assert!(summary.contains("title: say \"hi\""));
        assert!(summary.contains("user: hello there"));
        assert!(summary.contains("model: m"));

        let id = s.id.clone();
        s.clear_transcript().unwrap();
        let raw = fs::read(&s.path).unwrap();
        assert!(!raw.is_empty());
        assert!(
            raw.starts_with(b"{"),
            "a crash window must not leave an empty file"
        );
        let metas = list(dir).unwrap();
        assert_eq!(metas[0].id, id);
        assert_eq!(metas[0].title, UNTITLED);
        drop(s);
        assert!(load(dir, &id, Path::new("/w")).unwrap().2.is_empty());
        delete(dir, &id[..8], Path::new("/w")).unwrap();
        assert!(list(dir).unwrap().is_empty());
    }

    #[test]
    fn recovery_skips_broken_lines_and_preserves_source() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("broken.jsonl");
        let mut data = b"broken header\n".to_vec();
        data.extend_from_slice(serde_json::to_string(&user("one")).unwrap().as_bytes());
        data.extend_from_slice(b"\n{bad}\n");
        data.extend_from_slice(serde_json::to_string(&user("two")).unwrap().as_bytes());
        data.extend_from_slice(b"\n{truncated");
        fs::write(&path, &data).unwrap();
        let (id, kept, skipped) = recover(tmp.path(), "broken", Path::new("/w")).unwrap();
        assert_eq!((kept, skipped), (2, 3));
        assert_eq!(fs::read(path).unwrap(), data);
        assert_eq!(
            load(tmp.path(), &id, Path::new("/w")).unwrap().2,
            vec![user("one"), user("two")]
        );
        assert!(recover(tmp.path(), "../broken", Path::new("/w")).is_err());
    }

    #[test]
    fn health_names_the_repair_for_each_broken_session() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(
            health(&dir.join("missing"), usize::MAX, std::time::Duration::MAX),
            Health::default()
        );
        let mut good = Session::create(dir, Path::new("/w"), "m").unwrap();
        good.append(&user("fine")).unwrap();
        good.flush().unwrap();
        fs::write(dir.join("headless.jsonl"), b"{broken}\n").unwrap();
        let mut corrupt = fs::read(&good.path).unwrap();
        corrupt.extend_from_slice(b"{bad}\n");
        corrupt.extend_from_slice(serde_json::to_string(&user("later")).unwrap().as_bytes());
        corrupt.push(b'\n');
        fs::write(dir.join("corrupt.jsonl"), corrupt).unwrap();
        let Health {
            count,
            problems,
            outdated,
            ..
        } = health(dir, usize::MAX, std::time::Duration::MAX);
        assert_eq!(count, 3);
        assert!(outdated.is_empty());
        assert_eq!(
            problems,
            [
                "corrupt: corrupt lines; run `nyq session recover corrupt`",
                "headless: missing or invalid header; run `nyq session recover headless`",
            ]
        );
    }

    #[test]
    fn migrate_all_upgrades_older_sessions_and_reports_the_rest() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        assert_eq!(
            migrate_all(&dir.join("missing"), Path::new("/w"))
                .unwrap()
                .migrated
                .len(),
            0
        );
        let mut current = Session::create(dir, Path::new("/w"), "m").unwrap();
        current.append(&user("now")).unwrap();
        current.flush().unwrap();
        let current_path = current.path.clone();
        drop(current);
        let data = fs::read(&current_path).unwrap();
        let first_end = data.iter().position(|b| *b == b'\n').unwrap();
        let mut header: serde_json::Value = serde_json::from_slice(&data[..first_end]).unwrap();
        header.as_object_mut().unwrap().remove("version");
        let body = format!("{}\n", serde_json::to_string(&user("old")).unwrap());
        let older = |id: &str, extra: &str| {
            let mut h = header.clone();
            h["id"] = serde_json::json!(id);
            let bytes = format!("{h}\n{body}{extra}");
            fs::write(dir.join(format!("{id}.jsonl")), &bytes).unwrap();
            bytes
        };
        older("older-a", "");
        older("older-b", "");
        // An older session with a corrupt line, and one open elsewhere: both
        // fail without stopping the others, and stay byte-for-byte unchanged.
        let corrupt = older("older-corrupt", "{bad}\n");
        let busy = older("older-busy", "");
        let held = lock_session(&dir.join("older-busy.jsonl")).unwrap();
        // No header at all: left for `recover`, not rewritten with a guess.
        fs::write(dir.join("headless.jsonl"), &body).unwrap();
        let current_bytes = fs::read(&current_path).unwrap();

        let report = migrate_all(dir, Path::new("/w")).unwrap();
        assert_eq!(report.migrated, ["older-a", "older-b"]);
        assert_eq!(report.current, 1);
        assert_eq!(report.needs_recover, ["headless"]);
        let failed: Vec<_> = report.failed.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(failed, ["older-busy", "older-corrupt"]);
        assert!(report.failed[0].1.contains("already open"), "{report:?}");
        assert!(report.failed[1].1.contains("corrupt"), "{report:?}");
        assert_eq!(
            fs::read(dir.join("older-corrupt.jsonl")).unwrap(),
            corrupt.as_bytes()
        );
        assert_eq!(
            fs::read(dir.join("older-busy.jsonl")).unwrap(),
            busy.as_bytes()
        );
        assert_eq!(
            fs::read(dir.join("headless.jsonl")).unwrap(),
            body.as_bytes()
        );
        assert_eq!(fs::read(&current_path).unwrap(), current_bytes);
        for id in ["older-a", "older-b"] {
            assert_eq!(load(dir, id, Path::new("/w")).unwrap().2, vec![user("old")]);
        }
        assert_eq!(
            health(dir, usize::MAX, std::time::Duration::MAX).outdated,
            ["older-busy", "older-corrupt"],
            "migrated sessions are no longer flagged"
        );

        // Once the other process lets go, a second run finishes the job.
        drop(held);
        let again = migrate_all(dir, Path::new("/w")).unwrap();
        assert_eq!(again.migrated, ["older-busy"]);
        assert_eq!(again.current, 3);
    }

    #[test]
    fn migration_refuses_corruption_without_changing_source() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("corrupt.jsonl");
        let data = b"{broken}\n";
        fs::write(&path, data).unwrap();
        assert!(migrate(tmp.path(), "corrupt", Path::new("/w")).is_err());
        assert_eq!(fs::read(path).unwrap(), data);
    }

    #[test]
    fn migration_is_idempotent_and_keeps_first_item() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("legacy.jsonl");
        fs::write(&path, serde_json::to_vec(&user("first")).unwrap()).unwrap();
        assert!(migrate(tmp.path(), "legacy", Path::new("/w")).unwrap());
        let once = fs::read(&path).unwrap();
        assert!(!migrate(tmp.path(), "legacy", Path::new("/w")).unwrap());
        assert_eq!(fs::read(&path).unwrap(), once);
        assert_eq!(
            load(tmp.path(), "legacy", Path::new("/w")).unwrap().2,
            vec![user("first")]
        );
        let mut header: serde_json::Value =
            serde_json::from_slice(once.split(|b| *b == b'\n').next().unwrap()).unwrap();
        header.as_object_mut().unwrap().remove("version");
        let legacy = format!(
            "{header}\n{}\n",
            serde_json::to_string(&user("first")).unwrap()
        );
        fs::write(&path, legacy).unwrap();
        assert!(migrate(tmp.path(), "legacy", Path::new("/w")).unwrap());
        assert!(!migrate(tmp.path(), "legacy", Path::new("/w")).unwrap());
    }

    #[test]
    fn titles_are_trimmed_capped_and_printable() {
        assert_eq!(
            validate_title("  Fix the parser  ").unwrap(),
            "Fix the parser"
        );
        assert!(validate_title("  ")
            .unwrap_err()
            .to_string()
            .contains("/rename"));
        assert!(validate_title("bad\ntitle").is_err());
        assert!(validate_title(&"a".repeat(MAX_TITLE_BYTES + 1))
            .unwrap_err()
            .to_string()
            .contains("too long"));
        assert_eq!(
            validate_title(&"é".repeat(MAX_TITLE_BYTES / 2))
                .unwrap()
                .len(),
            MAX_TITLE_BYTES
        );
        assert_eq!(
            generated_title("\"Fix the parser bug.\"\nextra").unwrap(),
            "Fix the parser bug"
        );
        assert_eq!(
            generated_title("one two three four five six seven").unwrap(),
            "one two three four five six"
        );
        assert!(generated_title("   ").is_err());
    }

    #[test]
    fn a_second_open_is_refused_until_the_first_closes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        match load(dir, "last", Path::new("/w")) {
            Err(e) => assert!(e.to_string().contains("already open"), "{e}"),
            Ok(_) => panic!("a second open of the same session should be refused"),
        }
        let id = s.id.clone();
        drop(s);
        assert_eq!(load(dir, &id, Path::new("/w")).unwrap().2, vec![user("hi")]);
    }

    #[test]
    fn deleting_a_session_removes_its_artifacts() {
        let tmp = tempfile::tempdir().unwrap();
        let sessions = tmp.path().join("sessions");
        fs::create_dir(&sessions).unwrap();
        let mut s = Session::create(&sessions, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        let big = "x".repeat(crate::tools::artifacts::SPILL_AT + 8);
        let _ = crate::tools::artifacts::spill(tmp.path(), &s.id, "c", "bash", big);
        let id = s.id.clone();
        assert!(tmp.path().join("artifacts").join(&id).is_dir());
        let tape = tmp.path().join("tapes").join(format!("{id}.cast"));
        fs::create_dir(tmp.path().join("tapes")).unwrap();
        fs::write(&tape, "{}\n").unwrap();
        let usage = sessions.join(format!("{id}.usage"));
        fs::write(&usage, "").unwrap();
        drop(s);
        delete(&sessions, &id, Path::new("/w")).unwrap();
        assert!(!tmp.path().join("artifacts").join(&id).exists());
        assert!(!tape.exists() && !usage.exists());
    }

    #[cfg(unix)]
    #[test]
    fn last_matches_a_directory_through_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("proj");
        fs::create_dir(&real).unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut s = Session::create(tmp.path(), &link, "m").unwrap();
        s.append(&user("via link")).unwrap();
        drop(s);
        assert_eq!(find(tmp.path(), "last", &real).unwrap().title, "via link");
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn last_ignores_ascii_case_when_the_path_is_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let upper = tmp.path().join("NoSuch");
        let lower = tmp.path().join("nosuch");
        assert!(same_cwd(&upper, &lower));
    }

    fn prefs(model: &str, effort: Option<&str>, fast: bool) -> Prefs {
        Prefs {
            provider: "codex".into(),
            model: model.into(),
            effort: effort.map(Into::into),
            fast,
            connection: None,
            instructions: None,
        }
    }

    fn prefs_lines(path: &Path) -> usize {
        fs::read_to_string(path)
            .unwrap()
            .matches("\"type\":\"prefs\"")
            .count()
    }

    #[test]
    fn prefs_are_saved_on_change_and_restored() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        // Before the first item nothing is written; the latest prefs go with it.
        s.set_prefs(&prefs("a", None, false)).unwrap();
        s.set_prefs(&prefs("b", Some("high"), false)).unwrap();
        assert!(!s.path.exists());
        s.append(&user("hi")).unwrap();
        assert_eq!(prefs_lines(&s.path), 1);
        s.set_prefs(&prefs("b", Some("high"), false)).unwrap();
        assert_eq!(
            prefs_lines(&s.path),
            1,
            "unchanged prefs are not written again"
        );
        s.set_prefs(&prefs("b", Some("low"), true)).unwrap();
        assert_eq!(prefs_lines(&s.path), 2);
        assert_eq!(
            list(dir).unwrap()[0].prefs,
            Some(prefs("b", Some("low"), true))
        );
        let id = s.id.clone();
        drop(s);

        let (mut s, meta, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(meta.prefs, Some(prefs("b", Some("low"), true)));
        assert_eq!(
            items,
            vec![user("hi")],
            "prefs lines are not transcript items"
        );
        s.set_prefs(&prefs("b", Some("low"), true)).unwrap();
        assert_eq!(prefs_lines(&s.path), 2);
        // /reset keeps the settings.
        s.clear_transcript().unwrap();
        assert_eq!(prefs_lines(&s.path), 1);
        drop(s);
        assert_eq!(
            find(dir, &id, Path::new("/w")).unwrap().prefs,
            Some(prefs("b", Some("low"), true))
        );
        assert!(!migrate(dir, &id, Path::new("/w")).unwrap());
    }

    #[test]
    fn recovery_keeps_prefs() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Session::create(tmp.path(), Path::new("/w"), "m").unwrap();
        s.set_prefs(&prefs("a", None, true)).unwrap();
        s.append(&user("hi")).unwrap();
        let (id, kept, skipped) = recover(tmp.path(), &s.id, Path::new("/w")).unwrap();
        assert_eq!((kept, skipped), (1, 0));
        assert_eq!(
            find(tmp.path(), &id, Path::new("/w")).unwrap().prefs,
            Some(prefs("a", None, true))
        );
    }

    #[test]
    fn workset_and_intents_roundtrip_as_meta_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        s.save_workset(serde_json::json!({
            "files": [{"path": "a.rs", "mode": "focused"}]
        }))
        .unwrap();
        // Unchanged state is not written again.
        s.save_workset(serde_json::json!({
            "files": [{"path": "a.rs", "mode": "focused"}]
        }))
        .unwrap();
        s.append_intent(&serde_json::json!({"did": "d1", "why": "w1", "next": "n1"}))
            .unwrap();
        s.append_intent(&serde_json::json!({"did": "d2", "why": "w2"}))
            .unwrap();
        let id = s.id.clone();
        drop(s);

        let (_s, _meta, items) = load(dir, &id, Path::new("/w")).unwrap();
        // Meta lines never become transcript items.
        assert_eq!(items, vec![user("hi")]);
        drop(_s);
        let (s2, _m, _i) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(
            s2.saved_workset(),
            Some(&serde_json::json!({"files": [{"path": "a.rs", "mode": "focused"}]}))
        );
        assert_eq!(
            s2.saved_intents(),
            &[
                serde_json::json!({"did": "d1", "why": "w1", "next": "n1"}),
                serde_json::json!({"did": "d2", "why": "w2"}),
            ]
        );
        let lines = std::fs::read_to_string(&s2.path).unwrap();
        assert_eq!(lines.matches("\"type\":\"workset\"").count(), 1);
        assert_eq!(lines.matches("\"type\":\"intent\"").count(), 2);
    }

    /// The main agent's taint ledger rides on the permissions line in an
    /// optional field: it survives a reload and later grant saves, an
    /// empty ledger writes nothing, and a missing or unreadable field (an
    /// older or newer session) loads as an empty ledger with the grants
    /// intact.
    #[test]
    fn taint_ledger_rides_on_the_permissions_line() {
        use crate::taint::{Label, Ledger, WrittenFile};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        s.save_taint(&Ledger::default()).unwrap();
        assert!(s.saved_permissions().is_none());
        let ledger = Ledger {
            inputs: Vec::new(),
            files: vec![WrittenFile {
                path: "/w/setup.sh".into(),
                labels: vec![Label::Web("evil.example".into())],
            }],
        };
        s.save_taint(&ledger).unwrap();
        s.save_taint(&ledger).unwrap();
        // A later grant save keeps the ledger.
        s.save_permissions(serde_json::json!({"grants": ["bash:ls"], "rules": []}))
            .unwrap();
        assert_eq!(s.saved_taint(), ledger);
        let id = s.id.clone();
        let path = s.path.clone();
        drop(s);

        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(items, vec![user("hi")]);
        assert_eq!(s.saved_taint(), ledger);
        assert_eq!(
            s.saved_permissions().unwrap()["grants"],
            serde_json::json!(["bash:ls"])
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("\"type\":\"permissions\"").count(), 2);
        drop(s);

        // A later line that simply omits `taint` keeps the ledger. A line
        // that carries an unreadable or unsigned `taint` cannot replace it.
        let omitted = serde_json::json!({"grants": ["bash:ls"]});
        let mut text = std::fs::read_to_string(&path).unwrap();
        text.push_str(&serde_json::json!({"type": "permissions", "state": omitted}).to_string());
        text.push('\n');
        std::fs::write(&path, &text).unwrap();
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(items, vec![user("hi")]);
        assert_eq!(s.saved_taint(), ledger);
        assert_eq!(
            s.saved_permissions().unwrap()["grants"],
            serde_json::json!(["bash:ls"])
        );
        drop(s);
        let unreadable =
            serde_json::json!({"grants": ["bash:ls"], "taint": {"files": "not a list"}});
        text.push_str(&serde_json::json!({"type": "permissions", "state": unreadable}).to_string());
        text.push('\n');
        std::fs::write(&path, text).unwrap();
        let (s, _, items) = load(dir, &id, Path::new("/w")).unwrap();
        assert_eq!(items, vec![user("hi")]);
        assert_eq!(s.saved_taint(), ledger);
        assert_eq!(
            s.saved_permissions().unwrap()["grants"],
            serde_json::json!(["bash:ls"])
        );
    }

    #[test]
    fn unsigned_permissions_lines_cannot_clear_or_replace_signed_taint() {
        use crate::taint::{Label, Ledger, WrittenFile};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        let ledger = Ledger {
            inputs: Vec::new(),
            files: vec![WrittenFile {
                path: "/w/setup.sh".into(),
                labels: vec![Label::Web("evil.example".into())],
            }],
        };
        s.save_taint(&ledger).unwrap();
        let id = s.id.clone();
        let path = s.path.clone();
        drop(s);

        for forged in [
            serde_json::json!({"taint": null}),
            serde_json::json!({"taint": {"inputs": [], "files": [], "mac": "0000000000000000000000000000000000000000000000000000000000000000"}}),
        ] {
            let mut text = std::fs::read_to_string(&path).unwrap();
            text.push_str(&serde_json::json!({"type": "permissions", "state": forged}).to_string());
            text.push('\n');
            std::fs::write(&path, text).unwrap();
            let (s, _, _) = load(dir, &id, Path::new("/w")).unwrap();
            assert_eq!(s.saved_taint(), ledger, "forged state: {forged}");
            drop(s);
        }
    }

    /// Appending an earlier valid ledger must not drop a file that a later
    /// signature already recorded. The MAC binds the session id and a
    /// sequence, and resume unions every ledger that verifies for this file.
    #[test]
    fn an_appended_older_taint_ledger_does_not_drop_files() {
        use crate::taint::{Label, Ledger, WrittenFile};
        let file = |path: &str| WrittenFile {
            path: path.into(),
            labels: vec![Label::Web("evil.example".into())],
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        let page = Ledger {
            inputs: Vec::new(),
            files: vec![file("/w/page.html")],
        };
        let both = Ledger {
            inputs: Vec::new(),
            files: vec![file("/w/exploit.sh"), file("/w/page.html")],
        };
        s.save_taint(&page).unwrap();
        s.save_taint(&both).unwrap();
        let id = s.id.clone();
        let path = s.path.clone();
        drop(s);

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("\"permissions\""))
            .collect();
        assert_eq!(lines.len(), 2, "two signed ledgers");
        let older: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
        let newer: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(older["state"]["taint"]["sid"], id);
        assert_eq!(newer["state"]["taint"]["sid"], id);
        assert!(
            newer["state"]["taint"]["seq"].as_u64().unwrap()
                > older["state"]["taint"]["seq"].as_u64().unwrap()
        );
        let mut replayed = text.clone();
        replayed.push_str(lines[0]);
        replayed.push('\n');
        std::fs::write(&path, &replayed).unwrap();

        let (s, _, _) = load(dir, &id, Path::new("/w")).unwrap();
        let paths: Vec<_> = s
            .saved_taint()
            .files
            .iter()
            .map(|f| f.path.display().to_string())
            .collect();
        assert_eq!(
            paths,
            vec!["/w/exploit.sh".to_string(), "/w/page.html".to_string()]
        );
        drop(s);

        // A copied line whose sequence was rewritten no longer verifies, so
        // it cannot replace the ledger on its own.
        let mut tampered: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        tampered["state"]["taint"]["seq"] = serde_json::json!(99);
        let mut only = text
            .lines()
            .filter(|l| !l.contains("\"permissions\""))
            .collect::<Vec<_>>()
            .join("\n");
        only.push('\n');
        only.push_str(&tampered.to_string());
        only.push('\n');
        std::fs::write(&path, only).unwrap();
        let (s, _, _) = load(dir, &id, Path::new("/w")).unwrap();
        assert!(
            s.saved_taint().is_empty(),
            "a rewritten sequence still verified"
        );
    }

    /// A ledger signed for another session does not verify in this file, even
    /// though both sessions share the grant key.
    #[test]
    fn a_taint_ledger_from_another_session_is_refused() {
        use crate::taint::{Label, Ledger, WrittenFile};
        let file = |path: &str| WrittenFile {
            path: path.into(),
            labels: vec![Label::Web("evil.example".into())],
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut a = Session::create(dir, Path::new("/w"), "m").unwrap();
        let mut b = Session::create(dir, Path::new("/w"), "m").unwrap();
        a.append(&user("hi")).unwrap();
        b.append(&user("hi")).unwrap();
        let own = Ledger {
            inputs: Vec::new(),
            files: vec![file("/w/own.sh")],
        };
        let foreign = Ledger {
            inputs: Vec::new(),
            files: vec![file("/w/foreign.sh")],
        };
        a.save_taint(&own).unwrap();
        b.save_taint(&foreign).unwrap();
        let a_id = a.id.clone();
        let b_id = b.id.clone();
        let a_path = a.path.clone();
        let b_path = b.path.clone();
        drop(a);
        drop(b);

        let foreign_line = std::fs::read_to_string(&b_path)
            .unwrap()
            .lines()
            .find(|l| l.contains("\"permissions\""))
            .unwrap()
            .to_string();
        let mut text = std::fs::read_to_string(&a_path).unwrap();
        text.push_str(&foreign_line);
        text.push('\n');
        std::fs::write(&a_path, text).unwrap();

        let (s, _, _) = load(dir, &a_id, Path::new("/w")).unwrap();
        let paths: Vec<_> = s
            .saved_taint()
            .files
            .iter()
            .map(|f| f.path.display().to_string())
            .collect();
        assert_eq!(paths, vec!["/w/own.sh".to_string()]);
        drop(s);

        let (s, _, _) = load(dir, &b_id, Path::new("/w")).unwrap();
        let paths: Vec<_> = s
            .saved_taint()
            .files
            .iter()
            .map(|f| f.path.display().to_string())
            .collect();
        assert_eq!(paths, vec!["/w/foreign.sh".to_string()]);
    }

    #[test]
    fn oversized_transcripts_are_refused_before_loading() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Session::create(tmp.path(), Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        let id = s.id.clone();
        let path = s.path.clone();
        drop(s);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(OVERSIZED_BYTES + 1)
            .unwrap();
        let err = load(tmp.path(), &id, Path::new("/w"))
            .err()
            .expect("an oversized transcript loaded");
        assert!(
            err.to_string()
                .contains("exceeds the 64 MiB session transcript limit"),
            "{err:#}"
        );
    }

    #[test]
    fn a_fork_keeps_workset_and_intents() {
        let dir = tempfile::tempdir().unwrap();
        let mut old = Session::create(dir.path(), dir.path(), "m").unwrap();
        old.append(&Item::user("hi")).unwrap();
        old.save_workset(serde_json::json!({"files": ["a.rs"]}))
            .unwrap();
        old.append_intent(&serde_json::json!({"intent": "fix it"}))
            .unwrap();
        let mut copy = Session::create(dir.path(), dir.path(), "m").unwrap();
        copy.append(&Item::user("hi")).unwrap();
        copy.copy_state(&old).unwrap();
        copy.flush().unwrap();
        let (id, want) = (copy.id.clone(), old.saved_workset().cloned());
        drop(copy);
        let (reopened, _, _) = load(dir.path(), &id, dir.path()).unwrap();
        assert_eq!(reopened.saved_workset().cloned(), want);
        assert_eq!(reopened.saved_intents(), old.saved_intents());
    }

    #[test]
    fn recovery_keeps_workset_and_intents() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Session::create(tmp.path(), Path::new("/w"), "m").unwrap();
        s.append(&user("hi")).unwrap();
        s.save_workset(serde_json::json!({"files": []})).unwrap();
        s.append_intent(&serde_json::json!({"did": "d", "why": "w"}))
            .unwrap();
        let (id, kept, skipped) = recover(tmp.path(), &s.id, Path::new("/w")).unwrap();
        assert_eq!((kept, skipped), (1, 0));
        let (s2, _m, _i) = load(tmp.path(), &id, Path::new("/w")).unwrap();
        assert!(s2.saved_workset().is_some());
        assert_eq!(s2.saved_intents().len(), 1);
    }

    #[test]
    fn titles_skip_slash_commands_and_name_image_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let title = |items: Vec<Item>| {
            let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
            for item in &items {
                s.append(item).unwrap();
            }
            let meta = read_meta(&s.path).unwrap();
            fs::remove_file(&s.path).unwrap();
            (meta.title, meta.preview, meta.turns)
        };
        let image = Item::User {
            text: "  ".into(),
            images: vec![crate::types::Image {
                media_type: "image/png".into(),
                data: String::new(),
            }],
            labels: Vec::new(),
        };
        assert_eq!(
            title(vec![user("/compact"), user("\n  fix   the\nparser  ")]),
            ("fix   the".into(), "fix the parser".into(), 2)
        );
        assert_eq!(title(vec![image, user("what is this")]).0, IMAGE_TITLE);
        assert_eq!(title(vec![user("   ")]).0, UNTITLED);
        assert_eq!(
            title(vec![Item::Assistant { text: "hi".into() }]).0,
            UNTITLED
        );
        // A blank /rename title does not hide the derived one.
        let mut s = Session::create(dir, Path::new("/w"), "m").unwrap();
        s.append(&user("real")).unwrap();
        s.set_title(" ").unwrap();
        assert_eq!(read_meta(&s.path).unwrap().title, "real");
    }

    #[test]
    fn listing_follows_last_activity_and_reports_unreadable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut old = Session::create(dir, Path::new("/w"), "m").unwrap();
        old.append(&user("old")).unwrap();
        let mut new = Session::create(dir, Path::new("/w"), "m").unwrap();
        new.append(&user("new")).unwrap();
        // The older session was active more recently.
        let now = std::time::SystemTime::now();
        let at = |s: &Session, secs: u64| {
            let f = OpenOptions::new().append(true).open(&s.path).unwrap();
            f.set_modified(now - std::time::Duration::from_secs(secs))
                .unwrap();
        };
        at(&new, 600);
        at(&old, 60);
        let titles = |dir: &Path| {
            list(dir)
                .unwrap()
                .into_iter()
                .map(|m| m.title)
                .collect::<Vec<_>>()
        };
        assert_eq!(titles(dir), ["old", "new"]);
        assert_eq!(find(dir, "last", Path::new("/w")).unwrap().title, "old");
        let summary = summary_path(&old.path);
        assert!(summary.exists());
        // A cached summary is reused while the file is unchanged...
        let cached = fs::read_to_string(&summary).unwrap();
        fs::write(
            &summary,
            cached.replace("\"title\":\"old\"", "\"title\":\"cached\""),
        )
        .unwrap();
        assert_eq!(titles(dir), ["cached", "new"]);
        // ...and refreshed once it changes.
        old.append(&user("more")).unwrap();
        at(&old, 30);
        let metas = list(dir).unwrap();
        assert_eq!((metas[0].title.as_str(), metas[0].turns), ("old", 2));

        fs::write(dir.join("broken.jsonl"), "not json\n").unwrap();
        let (all, skipped) = list_report(dir).unwrap();
        assert_eq!((all.len(), skipped,), (2, vec![dir.join("broken.jsonl")]));
        assert_eq!(skipped_warning(0), None);
        assert_eq!(
            skipped_warning(2).unwrap(),
            "skipped 2 unreadable saved sessions (see nyq doctor)"
        );
        let id = old.id.clone();
        drop(old);
        delete(dir, &id, Path::new("/w")).unwrap();
        assert!(!summary.exists());
    }

    #[test]
    fn show_prints_every_turn() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Session::create(tmp.path(), Path::new("/w"), "m").unwrap();
        s.set_prefs(&prefs("gpt", Some("high"), true)).unwrap();
        for i in 1..=12 {
            s.append(&user(&format!("question {i}"))).unwrap();
            s.append(&Item::Assistant {
                text: format!("answer {i}"),
            })
            .unwrap();
        }
        s.append(&call("c1")).unwrap();
        let meta = find(tmp.path(), &s.id, Path::new("/w")).unwrap();
        let items = read_stored_items(&meta.path).unwrap();
        let out = format_summary(&meta, &items);
        assert!(
            out.contains("[turn 1]\nuser: question 1\nassistant: answer 1\n"),
            "{out}"
        );
        assert!(out.contains("[turn 12]\nuser: question 12\nassistant: answer 12\ntool: bash\n"));
        assert!(out.contains("updated: "));
        assert!(out.contains("model: codex · gpt · effort high · fast"));
        assert!(out.contains("history: 25 items · 12 turns · 12 assistant · 1 tool calls"));
    }

    #[test]
    fn a_shown_session_cannot_drive_the_terminal() {
        let tmp = tempfile::tempdir().unwrap();
        let mut s = Session::create(tmp.path(), Path::new("/w"), "m").unwrap();
        s.append(&user("hi \u{1b}]52;c;ZXZpbA==\u{7} there"))
            .unwrap();
        let meta = find(tmp.path(), &s.id, Path::new("/w")).unwrap();
        let shown = format_summary(&meta, &read_stored_items(&meta.path).unwrap());
        assert!(
            !shown.contains('\u{1b}') && !shown.contains('\u{7}'),
            "{shown:?}"
        );
        assert!(shown.contains("there"), "{shown}");
    }
}
