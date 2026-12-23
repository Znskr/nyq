//! `/feedback`, `/trace` and crash reports.
//!
//! A trace is a private JSON Lines file to attach to a report: one record per
//! line, whose `type` says what it holds, from an `nyq_trace` header to an
//! `end` record that counts the ones before it. A crash report has the same
//! form, starting with `nyq_crash`. Credentials are redacted in both.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::agent::Agent;
use crate::types::Item;

pub const FEEDBACK_URL: &str = "https://github.com/Znskr/nyq/issues/new";
/// Raised when a record changes in a way that breaks a reader.
const FORMAT: u32 = 1;
/// Failures of each kind a trace keeps, so later successes cannot push them out.
const FAILED: usize = 32;
/// Recent records of each kind.
const RECENT: usize = 50;
/// Bytes kept of a long text, half from its start and half from its end.
const TEXT: usize = 16 * 1024;
/// Transcript entries, the newest.
const TRANSCRIPT: usize = 400;
/// Lines of the trace log, and the bytes they are taken from.
const LOG_LINES: usize = 200;
const LOG_BYTES: u64 = 128 * 1024;
/// How long a crash report goes into traces.
const CRASH_AGE: chrono::TimeDelta = chrono::TimeDelta::hours(24);

/// Replace things that look like credentials with `[redacted]`, using the
/// shared credential scrubber plus diagnostic-only conservative token rules.
pub fn redact(text: &str) -> String {
    crate::tools::redact::scrub_diagnostic(text)
}

/// `text` without credentials, cut in the middle when it is long.
fn masked(text: &str) -> String {
    let clean = redact(text);
    if clean.len() <= TEXT {
        return clean;
    }
    let mut head = TEXT / 2;
    while !clean.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = clean.len() - TEXT / 2;
    while !clean.is_char_boundary(tail) {
        tail += 1;
    }
    format!(
        "{}\n[… {} bytes left out …]\n{}",
        &clean[..head],
        tail - head,
        &clean[tail..]
    )
}

/// Settings with secret-looking values removed (e.g. an `api_key` someone
/// put in settings.toml).
fn scrub(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, v)| {
                    let secret = ["key", "token", "secret", "password", "auth"]
                        .iter()
                        .any(|s| k.to_ascii_lowercase().contains(s));
                    (
                        k.clone(),
                        if secret {
                            json!("[redacted]")
                        } else {
                            scrub(v)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(a) => Value::Array(a.iter().map(scrub).collect()),
        Value::String(s) => Value::String(redact(s)),
        other => other.clone(),
    }
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Things worth a trace that no session log holds, for the whole process.
static SEEN: Mutex<Vec<(&'static str, VecDeque<Value>)>> = Mutex::new(Vec::new());

fn note(kind: &'static str, mut record: Value) {
    record["ts"] = now().into();
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let at = seen
        .iter()
        .position(|(k, _)| *k == kind)
        .unwrap_or_else(|| {
            seen.push((kind, VecDeque::new()));
            seen.len() - 1
        });
    let records = &mut seen[at].1;
    records.push_back(record);
    if records.len() > FAILED {
        records.pop_front();
    }
}

pub(crate) fn noted(kind: &str) -> Vec<Value> {
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.iter()
        .find(|(k, _)| *k == kind)
        .map(|(_, r)| r.iter().cloned().collect())
        .unwrap_or_default()
}

/// A provider's model list could not be fetched.
pub fn catalog_failed(why: &str) {
    note("model_catalog", json!({"error": redact(why)}));
}

/// A key pressed in the composer stopped the running work of a conversation;
/// `gap` is the time between the two presses it took.
pub fn key_stop(conversation: crate::instance::Id, key: &str, gap: Option<Duration>) {
    note(
        "key_stop",
        json!({
            "conversation": format!("{conversation:?}"), "key": key,
            "gap_ms": gap.map(|g| g.as_millis() as u64),
        }),
    );
}

/// What a trace needs from outside the agent.
pub struct Surroundings<'a> {
    pub home: &'a Path,
    /// Each MCP server and its state.
    pub mcp: Vec<(String, crate::mcp::Status)>,
    /// The terminal UI's state.
    pub renderer: Value,
}

/// A trace being put together.
#[derive(Default)]
struct Records(Vec<Value>);

impl Records {
    /// One record: `fields` with its type. Empty fields are left out.
    fn add(&mut self, kind: &str, fields: Value) {
        let mut record = serde_json::Map::new();
        record.insert("type".into(), kind.into());
        if let Value::Object(map) = fields {
            record.extend(map.into_iter().filter(|(k, v)| k != "type" && !v.is_null()));
        }
        self.0.push(Value::Object(record));
    }

    fn all(&mut self, kind: &str, records: impl IntoIterator<Item = Value>) {
        for r in records {
            self.add(kind, r);
        }
    }

    fn end(mut self) -> Vec<Value> {
        let records = self.0.len();
        self.add("end", json!({ "records": records }));
        self.0
    }
}

/// The newest `n`, oldest first.
fn newest<T: Clone>(all: &[T], n: usize) -> Vec<T> {
    all[all.len().saturating_sub(n)..].to_vec()
}

fn problem(r: &Value) -> bool {
    match r["kind"].as_str() {
        Some("tool_end") => r["outcome"] != "ok",
        Some("compaction") => r["outcome"] == "error",
        Some("model_error" | "model_retry") => true,
        _ => false,
    }
}

/// Everything a report about this conversation needs, as records.
pub async fn trace(agent: &Agent, around: &Surroundings<'_>) -> Vec<Value> {
    let mut out = Records::default();
    out.add(
        "nyq_trace",
        json!({
            "format_version": FORMAT, "nyq_version": env!("CARGO_PKG_VERSION"),
            "written_at": now(),
        }),
    );
    describe(&mut out, agent, around).await;
    out.end()
}

async fn describe(out: &mut Records, agent: &Agent, around: &Surroundings<'_>) {
    let env = |name: &str| std::env::var(name).ok();
    out.add(
        "summary",
        json!({
            "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
            "provider": agent.provider.name(), "model": agent.provider.model(),
            "effort": agent.provider.effort(), "fast": agent.provider.fast(),
            "permission_mode": agent.permission_mode.as_str(),
            "sandbox": agent.sandbox.mode.as_str(), "network": agent.sandbox.network,
            "workspace": agent.cwd, "session": agent.session.as_ref().map(|s| &s.id),
            "context_tokens": agent.context_tokens, "context_window": agent.context_window,
            "usage": agent.usage, "items": agent.items.len(),
            "terminal": {
                "TERM": env("TERM"), "TERM_PROGRAM": env("TERM_PROGRAM"),
                "tmux": std::env::var_os("TMUX").is_some(),
            },
        }),
    );

    let session = agent.session.as_ref().map(|s| s.path.as_path());
    let log = session
        .map(|p| crate::events::tail(p, usize::MAX))
        .unwrap_or_default();
    let children = session
        .map(|p| crate::subagents::list(&crate::subagents::store_dir(p)))
        .unwrap_or_default();
    let of = |kinds: &[&str], failed: bool| -> Vec<Value> {
        log.iter()
            .filter(|r| r["kind"].as_str().is_some_and(|k| kinds.contains(&k)))
            .filter(|r| !failed || problem(r))
            .cloned()
            .collect()
    };
    let network = [
        "model_response",
        "model_error",
        "model_retry",
        "model_cancelled",
    ];
    let failed_tools = newest(&of(&["tool_end"], true), FAILED);
    let failed_network = newest(&of(&network, true), FAILED);
    let failed_compactions = newest(&of(&["compaction"], true), FAILED);
    let failed_catalog = noted("model_catalog");
    let stops = noted("key_stop");

    // The newest of each kind of failure, first: what a reader looks for.
    let limits: Vec<Value> = of(&["turn_end"], false)
        .into_iter()
        .filter(|r| r["outcome"] == "output_limit")
        .collect();
    let servers: Vec<Value> = around
        .mcp
        .iter()
        .filter(|(_, state)| {
            use crate::mcp::Status;
            matches!(
                state,
                Status::Failed(_) | Status::Retrying(_) | Status::NeedsAuth(_)
            )
        })
        .map(|(name, state)| json!({"server": name, "error": redact(&state.label())}))
        .collect();
    let problems: Vec<Value> = [
        ("tool_call", &failed_tools),
        ("network_call", &failed_network),
        ("compaction", &failed_compactions),
        ("model_catalog", &failed_catalog),
        ("output_limit", &limits),
        ("mcp_server", &servers),
    ]
    .into_iter()
    .flat_map(|(kind, all)| {
        newest(all, 3).into_iter().map(move |mut r| {
            r["kind"] = kind.into();
            r
        })
    })
    .collect();
    out.add("problems", json!({ "shown": problems.len() }));
    out.all("problem", problems);

    // Records name a call; the transcripts have what it was given and said.
    let mut said: HashMap<&str, (Option<&str>, Option<&str>)> = HashMap::new();
    for item in children.iter().flat_map(|c| &c.items).chain(&agent.items) {
        match item {
            Item::ToolCall { id, arguments, .. } => said.entry(id).or_default().0 = Some(arguments),
            Item::ToolResult { id, output, .. } => said.entry(id).or_default().1 = Some(output),
            _ => {}
        }
    }
    let call = |mut r: Value| {
        let id = r["call_id"].as_str().unwrap_or_default().to_string();
        let (arguments, result) = said.get(id.as_str()).copied().unwrap_or_default();
        r["arguments"] = json!(arguments.map(masked));
        r["result"] = json!(result.map(masked));
        r
    };
    let tools = of(&["tool_end"], false);
    out.add(
        "tool_calls",
        json!({"total": tools.len(), "failed": of(&["tool_end"], true).len()}),
    );
    out.all("tool_call", newest(&tools, RECENT).into_iter().map(call));
    out.all("failed_tool_call", failed_tools.into_iter().map(call));

    let calls = of(&network, false);
    out.add(
        "network",
        json!({"total": calls.len(), "failed": of(&network, true).len()}),
    );
    out.all("network_call", newest(&calls, RECENT));
    out.all("failed_network_call", failed_network);
    out.all(
        "model_catalog",
        (!failed_catalog.is_empty()).then(|| json!({"failed": failed_catalog.len()})),
    );
    out.all("failed_model_catalog_event", failed_catalog);
    let compactions = of(&["compaction"], false);
    out.add("compaction", json!({ "total": compactions.len() }));
    out.all("compaction_event", newest(&compactions, FAILED));
    out.all("failed_compaction_event", failed_compactions);

    let reviews = of(&["auto_review"], false);
    let count = |d: &str| reviews.iter().filter(|r| r["decision"] == d).count();
    out.add(
        "auto_reviews",
        json!({"allow": count("allow"), "ask": count("ask"), "deny": count("deny")}),
    );
    let held: Vec<Value> = reviews
        .iter()
        .filter(|r| r["decision"] != "allow")
        .cloned()
        .collect();
    out.all("held_auto_review", newest(&held, FAILED));
    out.all("auto_review", newest(&reviews, FAILED));

    let turns = of(&["turn_start", "turn_end"], false);
    out.all("turn", newest(&turns, FAILED));
    out.add("key_stops", json!({ "total": stops.len() }));
    out.all(
        "key_stop",
        stops.into_iter().map(|mut r| {
            // The turn that ran then: the last one to start before the key.
            let turn = turns.iter().rev().find(|t| {
                t["kind"] == "turn_start"
                    && t["agent"] == "root"
                    && t["ts"].as_str() <= r["ts"].as_str()
            });
            r["turn"] = turn.map_or(Value::Null, |t| t["turn"].clone());
            r
        }),
    );

    out.add("subagents", json!({ "total": children.len() }));
    out.all(
        "subagent",
        children.iter().map(|c| {
            json!({
                "name": c.name, "mode": c.mode, "status": c.status.label(),
                "description": masked(&c.description), "created": c.created, "updated": c.updated,
                "turns": c.turns, "tool_calls": c.tool_calls, "usage": c.usage,
            })
        }),
    );
    let mut granted: Vec<String> = agent.allowed.iter().map(|g| redact(g)).collect();
    granted.sort();
    out.add("permissions", json!({ "granted": granted }));

    last_crash(out, around.home);
    out.add("git", git(&agent.cwd).await);
    let settings = crate::config_cli::resolved();
    out.all(
        "setting",
        settings
            .iter()
            .filter(|(_, e)| e["source"] != "default")
            .map(|(key, e)| {
                let value = scrub(&json!({ key: e["value"] }));
                json!({"key": key, "value": value[key], "source": e["source"]})
            }),
    );
    let (skills, unloaded) = crate::skills::discover_report(around.home, &agent.cwd);
    out.all(
        "skill",
        skills.iter().map(|s| {
            json!({
                "name": s.id, "scope": s.scope, "location": s.location,
                "disabled": crate::skills::is_disabled(s),
            })
        }),
    );
    out.all(
        "skill_problem",
        unloaded.iter().map(|why| json!({"error": redact(why)})),
    );
    out.all(
        "mcp_server",
        around
            .mcp
            .iter()
            .map(|(name, state)| json!({"name": name, "state": redact(&state.label())})),
    );
    out.add("renderer_state", around.renderer.clone());

    let skipped = agent.items.len().saturating_sub(TRANSCRIPT);
    out.add(
        "transcript",
        json!({"entries": agent.items.len(), "left_out": skipped}),
    );
    out.all(
        "transcript_entry",
        agent.items[skipped..].iter().map(transcript_entry),
    );
    if let Some(path) = crate::trace::path() {
        let lines = log_tail(&path);
        out.add("trace_log", json!({"path": path, "lines": lines.len()}));
        out.all(
            "trace_log_line",
            lines.iter().map(|l| json!({ "text": redact(l) })),
        );
    }
}

fn transcript_entry(item: &Item) -> Value {
    match item {
        Item::User { text, images, .. } => {
            json!({"kind": "user", "text": masked(text), "images": images.len()})
        }
        Item::Assistant { text } => json!({"kind": "assistant", "text": masked(text)}),
        Item::Reasoning {
            summary, encrypted, ..
        } => json!({
            "kind": "reasoning", "text": masked(summary), "encrypted": encrypted.is_some(),
        }),
        Item::ToolCall {
            id,
            name,
            arguments,
        } => json!({"kind": "tool_call", "call_id": id, "name": name, "text": masked(arguments)}),
        Item::ToolResult {
            id,
            output,
            is_error,
            ..
        } => json!({
            "kind": "tool_result", "call_id": id, "is_error": is_error, "text": masked(output),
        }),
        Item::Compaction { summary } => json!({"kind": "compaction", "text": masked(summary)}),
    }
}

/// The workspace's branch and changed files, last commits and diff size.
async fn git(cwd: &Path) -> Value {
    let run = |args: &'static [&'static str]| async move {
        use crate::gitrun::{tokio_command, RepoPolicy};
        let mut cmd = tokio_command(cwd, RepoPolicy::Required).map_err(|e| format!("{e:#}"))?;
        cmd.args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        match tokio::time::timeout(Duration::from_secs(5), cmd.output()).await {
            Err(_) => Err("git took too long".to_string()),
            Ok(Err(e)) => Err(e.to_string()),
            Ok(Ok(out)) => Ok(masked(String::from_utf8_lossy(&out.stdout).trim_end())),
        }
    };
    let status = match run(&["status", "--short", "--branch"]).await {
        Ok(status) => status,
        Err(why) => return json!({"error": redact(&why)}),
    };
    json!({
        "status": status,
        "commits": run(&["log", "-5", "--format=%h %cI %s"]).await.ok(),
        "diff": run(&["diff", "HEAD", "--stat"]).await.ok(),
    })
}

fn log_tail(path: &Path) -> Vec<String> {
    use std::io::{Read, Seek, SeekFrom};
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = std::fs::File::open(path)?;
        let from = file.metadata()?.len().saturating_sub(LOG_BYTES);
        file.seek(SeekFrom::Start(from))?;
        let mut bytes = Vec::new();
        file.take(LOG_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    let bytes = read().unwrap_or_default();
    let lines: Vec<String> = String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_string)
        .collect();
    newest(&lines, LOG_LINES)
}

fn write(path: &Path, records: &[Value]) -> Result<()> {
    let text: String = records.iter().map(|r| format!("{r}\n")).collect();
    crate::session::write_private(path, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}

/// Write a trace to `<home>/traces/trace-<time>.jsonl` (0600).
pub fn write_trace(home: &Path, records: &[Value]) -> Result<PathBuf> {
    let name = format!(
        "trace-{}.jsonl",
        chrono::Local::now().format("%Y%m%d-%H%M%S")
    );
    let path = home.join("traces").join(name);
    write(&path, records)?;
    Ok(path)
}

/// The `osascript` arguments that put a file itself on the macOS clipboard.
/// The path is an argument, never part of the script.
fn copy_file_script(path: &Path) -> [std::ffi::OsString; 7] {
    [
        "-e".into(),
        "on run argv".into(),
        "-e".into(),
        "set the clipboard to (POSIX file (item 1 of argv))".into(),
        "-e".into(),
        "end run".into(),
        path.into(),
    ]
}

/// Put the file itself on the clipboard, where the system can (macOS).
pub fn copy_file(path: &Path) -> bool {
    cfg!(target_os = "macos")
        && std::process::Command::new("/usr/bin/osascript")
            .args(copy_file_script(path))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

// ---------------------------------------------------------------- crash reports

fn crash_path(home: &Path) -> PathBuf {
    home.join("diagnostics").join("last-crash.jsonl")
}

fn crash_header(kind: &str, message: &str, location: Option<String>) -> Value {
    json!({
        "format_version": FORMAT, "nyq_version": env!("CARGO_PKG_VERSION"),
        "os": std::env::consts::OS, "arch": std::env::consts::ARCH,
        "crashed_at": now(), "kind": kind, "message": redact(message), "location": location,
    })
}

/// Says where the report is, or why there is none.
fn saved_line(path: &Path, saved: Result<()>) -> String {
    match saved {
        Ok(()) => format!(
            "nyq saved a crash report to {}; /trace includes it for 24 hours.",
            path.display()
        ),
        Err(e) => format!("nyq could not save a crash report: {e:#}"),
    }
}

/// Save the report of a panic, from the panic hook: the message and where it
/// was, nothing that needs a lock the panicking thread may hold.
pub fn save_panic(home: &Path, info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".into());
    panic_report(home, &message, info.location().map(ToString::to_string))
}

fn panic_report(home: &Path, message: &str, at: Option<String>) -> String {
    let mut out = Records::default();
    out.add("nyq_crash", crash_header("panic", message, at));
    let trace = std::backtrace::Backtrace::force_capture().to_string();
    out.add("backtrace", json!({ "text": masked(&trace) }));
    let path = crash_path(home);
    saved_line(&path, write(&path, &out.end()))
}

/// Save the report of an error that ended the terminal UI.
pub async fn save_error(agent: &Agent, around: &Surroundings<'_>, error: &str) -> String {
    let mut out = Records::default();
    out.add("nyq_crash", crash_header("error", error, None));
    describe(&mut out, agent, around).await;
    let path = crash_path(around.home);
    saved_line(&path, write(&path, &out.end()))
}

/// The last crash, with its report while that is recent. True when it is.
fn last_crash(out: &mut Records, home: &Path) -> bool {
    let Ok(bytes) = crate::tools::safeio::read_capped(&crash_path(home), 16 * 1024 * 1024) else {
        return false;
    };
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok());
    let Some(first) = lines.next() else {
        return false;
    };
    let recent = first["crashed_at"]
        .as_str()
        .and_then(|t| t.parse::<chrono::DateTime<chrono::Utc>>().ok())
        .is_some_and(|t| chrono::Utc::now() - t < CRASH_AGE);
    if !recent {
        out.add("last_crash", json!({"crashed_at": first["crashed_at"]}));
        return false;
    }
    out.add("last_crash", scrub(&first));
    out.all(
        "last_crash_record",
        lines.map(|r| json!({"record": scrub(&r)})),
    );
    true
}

/// Whether a trace holds a crash report.
pub fn has_crash(records: &[Value]) -> bool {
    records.iter().any(|r| r["type"] == "last_crash_record")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_secrets() {
        let text = "export OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234 and Authorization: Bearer abc.def.ghijklmnop \
                    token: hunter2xyz ghp_abcdefghijklmnopqrstuvwx eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.sig AKIAABCDEFGHIJKLMNOP";
        let out = redact(text);
        for secret in [
            "sk-proj-abcdefghijklmnop1234",
            "abc.def.ghijklmnop",
            "hunter2xyz",
            "ghp_abcdefghijklmnopqrstuvwx",
            "eyJhbGciOiJIUzI1NiJ9",
            "AKIAABCDEFGHIJKLMNOP",
        ] {
            assert!(!out.contains(secret), "{secret} leaked: {out}");
        }
        assert!(out.contains("OPENAI_API_KEY=[redacted]"), "{out}");
        assert_eq!(
            redact("cargo test --release in src/main.rs"),
            "cargo test --release in src/main.rs"
        );
        // URL credentials go, the host stays; ports and hosts without
        // credentials are untouched.
        assert_eq!(
            redact("clone https://x-access-token:hunter2@github.com/o/r.git"),
            "clone https://[redacted]@github.com/o/r.git"
        );
        assert_eq!(
            redact("https://example.com:8443/v1"),
            "https://example.com:8443/v1"
        );
    }

    fn records(path: &Path) -> Vec<Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn of<'a>(all: &'a [Value], kind: &str) -> Vec<&'a Value> {
        all.iter().filter(|r| r["type"] == kind).collect()
    }

    fn around(home: &Path) -> Surroundings<'_> {
        Surroundings {
            home,
            mcp: vec![(
                "db".into(),
                crate::mcp::Status::Failed("token=hunter2xyz refused".into()),
            )],
            renderer: json!({"width": 80}),
        }
    }

    #[tokio::test]
    async fn a_trace_keeps_failures_and_leaves_secrets_out() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut agent = crate::agent::test_support::agent(Default::default(), None);
        agent.cwd = home.to_path_buf();
        let session = crate::session::Session::create(&home.join("sessions"), home, "m").unwrap();
        let log = crate::events::Trace {
            path: crate::events::path_for(&session.path),
            agent: "root".into(),
            parent_call: None,
        };
        agent.session = Some(session);
        let end = |id: &str, outcome: &str| {
            let r =
                json!({"call_id": id, "tool": "bash", "outcome": outcome, "ms": 7, "turn": "t1"});
            crate::events::record(&log, "tool_end", r);
        };
        crate::events::record(&log, "turn_start", json!({"turn": "t1"}));
        end("bad", "failed");
        for i in 0..60 {
            end(&format!("ok{i}"), "ok");
        }
        crate::events::record(&log, "model_error", json!({"error": "connection reset"}));
        crate::events::record(
            &log,
            "compaction",
            json!({"outcome": "error", "error": "empty"}),
        );
        crate::events::record(
            &log,
            "auto_review",
            json!({"call_id": "bad", "decision": "ask"}),
        );
        agent.items = vec![
            Item::user("my key is sk-abcdefghijklmnopqrstuv"),
            Item::ToolCall {
                id: "bad".into(),
                name: "bash".into(),
                arguments: r#"{"command":"curl -H 'Authorization: Bearer abcdefghijklmnop' x"}"#
                    .into(),
            },
            Item::ToolResult {
                id: "bad".into(),
                output: format!("first {} last", "x ".repeat(TEXT)),
                is_error: false,
                labels: Vec::new(),
            },
        ];
        let all = trace(&agent, &around(home)).await;
        let path = write_trace(home, &all).unwrap();
        assert!(path.starts_with(home.join("traces")));
        let all = records(&path);
        assert_eq!(all[0]["type"], "nyq_trace");
        let last = all.last().unwrap();
        assert_eq!(
            (&last["type"], last["records"].as_u64().unwrap() as usize),
            (&json!("end"), all.len() - 1)
        );

        // Newer successes did not push the failure out.
        assert_eq!(of(&all, "tool_call").len(), RECENT);
        let failed = of(&all, "failed_tool_call");
        assert_eq!(failed.len(), 1);
        assert_eq!(
            (&failed[0]["call_id"], &failed[0]["ms"]),
            (&json!("bad"), &json!(7))
        );
        let result = failed[0]["result"].as_str().unwrap();
        assert!(
            result.starts_with("first ") && result.ends_with(" last") && result.len() < TEXT + 100
        );
        assert_eq!(
            of(&all, "failed_network_call")[0]["error"],
            "connection reset"
        );
        assert_eq!(of(&all, "failed_compaction_event").len(), 1);
        assert_eq!(of(&all, "held_auto_review")[0]["decision"], "ask");
        let kinds: Vec<_> = of(&all, "problem")
            .iter()
            .map(|p| p["kind"].clone())
            .collect();
        for kind in ["tool_call", "network_call", "compaction", "mcp_server"] {
            assert!(
                kinds.contains(&json!(kind)),
                "{kind} missing from {kinds:?}"
            );
        }
        assert_eq!(of(&all, "transcript_entry").len(), 3);
        assert!(of(&all, "git")[0]["error"].is_string());

        let text = std::fs::read_to_string(&path).unwrap();
        for secret in [
            "sk-abcdefghijklmnopqrstuv",
            "abcdefghijklmnop'",
            "hunter2xyz",
        ] {
            assert!(!text.contains(secret), "{secret} leaked");
        }
        assert_eq!(
            scrub(&json!({"api_key": "x", "nested": {"Token": 1}, "ok": "fine"})),
            json!({"api_key": "[redacted]", "nested": {"Token": "[redacted]"}, "ok": "fine"})
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[tokio::test]
    async fn a_crash_report_is_in_traces_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let agent = crate::agent::test_support::agent(Default::default(), None);
        let said = save_error(&agent, &around(home), "lost it, token=hunter2xyz").await;
        let path = crash_path(home);
        assert!(said.contains(&path.display().to_string()), "{said}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let all = trace(&agent, &around(home)).await;
        assert!(has_crash(&all));
        let crash = of(&all, "last_crash")[0];
        assert_eq!(crash["kind"], "error");
        let whole = of(&all, "last_crash_record");
        assert!(whole.iter().any(|r| r["record"]["type"] == "summary"));
        assert!(crash["message"].as_str().unwrap().starts_with("lost it"));
        assert!(!json!(all).to_string().contains("hunter2xyz"));

        // The next crash replaces it.
        panic_report(home, "index out of bounds", Some("src/a.rs:1:2".into()));
        let all = trace(&agent, &around(home)).await;
        let crash = of(&all, "last_crash")[0];
        assert_eq!(
            (&crash["kind"], &crash["location"]),
            (&json!("panic"), &json!("src/a.rs:1:2"))
        );

        // An older one is only mentioned.
        let mut old = records(&path);
        old[0]["crashed_at"] = "2020-01-01T00:00:00Z".into();
        write(&path, &old).unwrap();
        let all = trace(&agent, &around(home)).await;
        assert!(!has_crash(&all));
        assert_eq!(
            *of(&all, "last_crash")[0],
            json!({"type": "last_crash", "crashed_at": "2020-01-01T00:00:00Z"})
        );
    }

    #[test]
    fn the_copied_path_is_an_argument_not_script() {
        let odd = Path::new("/tmp/a\" & (do shell script \"x\") & \"");
        let args = copy_file_script(odd);
        assert_eq!(args.last().unwrap(), odd.as_os_str());
        assert!(args[..6]
            .iter()
            .all(|a| !a.to_string_lossy().contains("shell")));
    }
}
