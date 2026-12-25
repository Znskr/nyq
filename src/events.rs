//! Structured diagnostics: what happened in a session and why, as records
//! that tie turns, model attempts, tool calls and subagent work together.
//!
//! Every session keeps a small log next to its transcript,
//! `<id>.events`, JSON lines (mode 0600, removed with the session). Records hold
//! identifiers, timings, sizes and outcome categories, plus short redacted
//! summaries and error messages; never message text, tool output or
//! credentials. The log stops growing at [`MAX_BYTES`]. `/trace` attaches the
//! newest records, and `nyq session events ID` prints them.
//!
//! Request recording is separate and off by default: with
//! `NYQ_RECORD_REQUESTS=1`, the model request of each step (system prompt,
//! tool definitions, transcript, model settings) is written in full to
//! `<home>/requests/<session>/`, with credentials scrubbed, so the exact
//! context a model saw can be reconstructed. Those files contain your code
//! and conversation.
//!
//! Everything here is keyed by the session's own file: conversations that
//! share a process never share a log, and one without a session file writes
//! nothing.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::tools::ToolOutput;
use crate::types::{Item, Request};

/// The events log stops growing past this size (one final record says so).
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Characters kept from a summary or error message.
const TEXT: usize = 300;

/// Where an agent's records go and who it is.
#[derive(Clone, Debug, Default)]
pub struct Trace {
    /// The session's events log.
    pub path: PathBuf,
    /// `root`, or `subagent:<name or label>`.
    pub agent: String,
    /// The parent's `subagent` call this agent works for.
    pub parent_call: Option<String>,
}

/// What an agent keeps between records.
#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// Where a subagent writes (its parent's session log) and who it is. The
    /// root agent uses its own session's log.
    pub trace: Option<Trace>,
    /// The running turn and step.
    pub(crate) turn: String,
    pub(crate) step: usize,
    /// The cap that ended the turn, if one did.
    pub(crate) limit: Option<&'static str>,
}

/// `<id>.jsonl` → `<id>.events` (not `.jsonl`: every `*.jsonl` in the
/// sessions directory is a transcript to nyq, including older versions).
pub fn path_for(session: &Path) -> PathBuf {
    session.with_extension("events")
}

/// How a tool call ended, for diagnostics.
pub fn outcome(tool: &str, out: &ToolOutput) -> &'static str {
    if !out.is_error {
        // A command that ran and failed is not a tool error.
        // Its exit line comes last, before any notes nyq added.
        let failed =
            |line: &str| line.starts_with("exit code ") || line.starts_with("killed by signal ");
        return if tool == "bash" && out.content.lines().rev().take(8).any(failed) {
            "failed"
        } else {
            "ok"
        };
    }
    let text = out.content.as_str();
    let has = |s: &str| text.contains(s);
    if has("blocked by permissions.json rule")
        || has("permission classifier denied")
        || has("The user denied this tool call")
    {
        "denied"
    } else if has("blocked by a PreToolUse hook") || has("was blocked by extension") {
        "blocked"
    } else if has(crate::session::OUTCOME_UNKNOWN)
        || has(crate::session::UNRECORDED)
        || has("whether it took effect is unknown")
    {
        "unknown"
    } else if has("Interrupted by the user")
        || has("Cancelled by user.")
        || has("Cancelled waiting for workspace writer")
        || has(crate::agent::NOT_DISPATCHED)
    {
        "cancelled"
    } else if text.starts_with("Unknown tool `")
        || text.starts_with("Invalid JSON arguments")
        || text.starts_with("Invalid arguments for")
    {
        "invalid"
    } else {
        "tool_error"
    }
}

fn clip(text: &str) -> String {
    // Redact first: a credential cut in half would no longer be recognized.
    crate::ui::one_line(&crate::diagnostics::redact(text), TEXT)
}

/// Receives every record as it is made: the session's id and the record.
pub(crate) type Sink = std::sync::Arc<dyn Fn(&str, &Value) + Send + Sync>;

static SINK: std::sync::RwLock<Option<Sink>> = std::sync::RwLock::new(None);

/// Also hand records to an embedding program (None: stop).
pub(crate) fn set_sink(sink: Option<Sink>) {
    *SINK.write().unwrap_or_else(|e| e.into_inner()) = sink;
}

/// Tell an embedding program about a problem that is not part of a turn.
pub(crate) fn warning(message: &str) {
    let sink = SINK.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(sink) = sink {
        sink("", &json!({"kind": "warning", "error": clip(message)}));
    }
}

/// Append one record (with time and agent) to `trace`'s log. Failures are
/// ignored: diagnostics never get in the way of the work.
pub fn record(trace: &Trace, kind: &str, mut fields: Value) {
    if trace.path.as_os_str().is_empty() {
        return;
    }
    let Value::Object(map) = &mut fields else {
        return;
    };
    map.insert(
        "ts".into(),
        json!(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
    );
    map.insert("kind".into(), json!(kind));
    map.insert("agent".into(), json!(trace.agent));
    if let Some(call) = &trace.parent_call {
        map.insert("parent_call".into(), json!(call));
    }
    for key in ["summary", "error"] {
        if let Some(Value::String(s)) = map.get(key) {
            let clipped = clip(s);
            map.insert(key.into(), json!(clipped));
        }
    }
    let sink = SINK.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(sink) = sink {
        let session = trace.path.file_stem().unwrap_or_default();
        sink(&session.to_string_lossy(), &fields);
    }
    let _ = append(&trace.path, &fields);
}

fn append(path: &Path, value: &Value) -> std::io::Result<()> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if len >= MAX_BYTES {
        return Ok(());
    }
    let mut line = if len + 512 >= MAX_BYTES {
        json!({"ts": chrono::Utc::now().to_rfc3339(), "kind": "log_full", "max_bytes": MAX_BYTES})
            .to_string()
    } else {
        value.to_string()
    };
    line.push('\n');
    crate::tools::safeio::open_append_private(path, false)?.write_all(line.as_bytes())
}

/// The newest `n` records of a session's log, oldest first.
pub fn tail(session: &Path, n: usize) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(path_for(session)) else {
        return Vec::new();
    };
    let all: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    all[all.len().saturating_sub(n)..].to_vec()
}

/// Whether a session's log says a turn is running; None without a record.
pub fn turn_running(session: &Path) -> Option<bool> {
    tail(session, usize::MAX).iter().rev().find_map(|r| {
        match (r["agent"].as_str()?, r["kind"].as_str()?) {
            ("root", "turn_start") => Some(true),
            ("root", "turn_end") => Some(false),
            _ => None,
        }
    })
}

/// The transcript's length when the last turn began, for logs that say so.
pub fn turn_began_at(session: &Path) -> Option<u64> {
    let records = tail(session, usize::MAX);
    let last = records
        .iter()
        .rfind(|r| r["agent"] == "root" && r["kind"] == "turn_start")?;
    last["at"].as_u64()
}

/// When the session's last turn began, if it never ended: nyq stopped while
/// it ran. None as well when the log cannot tell.
pub fn interrupted_turn(session: &Path) -> Option<chrono::DateTime<chrono::Utc>> {
    let text = std::fs::read_to_string(path_for(session)).ok()?;
    let last = text
        .lines()
        .rev()
        .filter(|l| l.contains("\"turn_") || l.contains("\"log_full\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| match r["kind"].as_str() {
            Some("turn_start" | "turn_end") => r["agent"] == "root",
            kind => kind == Some("log_full"),
        })?;
    if last["kind"] != "turn_start" {
        return None;
    }
    last["ts"].as_str()?.parse().ok()
}

/// One line per record, for `nyq session events`.
pub fn render(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .map(|r| {
            let ts = r["ts"].as_str().unwrap_or("").get(11..23).unwrap_or("");
            let mut extra = Vec::new();
            if let Value::Object(map) = r {
                for (k, v) in map {
                    if matches!(k.as_str(), "ts" | "kind" | "agent") {
                        continue;
                    }
                    let v = match v {
                        Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    extra.push(format!("{k}={v}"));
                }
            }
            let line = format!(
                "{ts} {:<14} {:<10} {}",
                r["kind"].as_str().unwrap_or("?"),
                r["agent"].as_str().unwrap_or(""),
                extra.join(" ")
            );
            crate::textsafe::escape_controls(line.trim_end())
        })
        .collect()
}

// ------------------------------------------------------------ request recording

/// Whether full model requests are recorded (`NYQ_RECORD_REQUESTS`).
pub fn recording_requests() -> bool {
    std::env::var("NYQ_RECORD_REQUESTS").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// Remove a session's log and recorded requests.
pub fn remove(home: &Path, session: &Path, id: &str) {
    let _ = std::fs::remove_file(path_for(session));
    let _ = std::fs::remove_dir_all(requests_dir(home, id));
}

/// Where a session's recorded requests go.
pub fn requests_dir(home: &Path, session: &str) -> PathBuf {
    home.join("requests").join(session)
}

/// What the model was sent, and with which settings.
pub struct Recorded<'a> {
    pub provider: &'a str,
    pub model: &'a str,
    pub effort: Option<&'a str>,
    pub fast: bool,
    pub permission_mode: &'a str,
    pub sandbox: &'a str,
    pub context_window: u64,
    pub turn: &'a str,
    pub step: usize,
    pub request: &'a Request<'a>,
}

/// The request as a JSON document: images and encrypted reasoning are
/// replaced by their sizes, and credentials are scrubbed.
pub fn request_document(r: &Recorded) -> Value {
    let items: Vec<Value> = r
        .request
        .items
        .iter()
        .map(|item| {
            let mut item = item.clone();
            match &mut item {
                Item::User { images, .. } => {
                    let sizes: Vec<usize> = images.iter().map(|i| i.data.len()).collect();
                    images.clear();
                    let mut v = serde_json::to_value(&item).unwrap_or(Value::Null);
                    if !sizes.is_empty() {
                        v["image_base64_bytes"] = json!(sizes);
                    }
                    return v;
                }
                Item::Reasoning {
                    encrypted: Some(blob),
                    ..
                } => {
                    *blob = format!("[encrypted, {} bytes]", blob.len());
                }
                _ => {}
            }
            serde_json::to_value(&item).unwrap_or(Value::Null)
        })
        .collect();
    let doc = json!({
        "nyq": env!("CARGO_PKG_VERSION"),
        "recorded": chrono::Utc::now().to_rfc3339(),
        "turn": r.turn,
        "step": r.step,
        "provider": r.provider,
        "model": r.model,
        "effort": r.effort,
        "fast": r.fast,
        "permission_mode": r.permission_mode,
        "sandbox": r.sandbox,
        "context_window": r.context_window,
        "system": r.request.system,
        "tools": r.request.tools,
        "items": items,
    });
    let mut doc = doc;
    scrub_strings(&mut doc);
    doc
}

/// Scrub credentials from every string in `v`: the token shapes tool results
/// are scrubbed of, plus `name=value` assignments whose name says secret.
fn scrub_strings(v: &mut Value) {
    use std::sync::LazyLock;
    // The value is a run of token characters not followed by `(`, so code
    // such as `let token = next();` is left alone.
    static ASSIGNMENT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)\b([a-z0-9_]*(?:api[_-]?key|token|secret|password|passwd)[a-z0-9_]*\s*[:=]\s*["']?)[A-Za-z0-9._~+/=-]{6,}([^A-Za-z0-9._~+/=(-]|$)"#,
        )
        .expect("valid pattern")
    });
    match v {
        Value::String(s) => {
            let clean = crate::tools::redact::scrub(s).into_owned();
            *s = ASSIGNMENT
                .replace_all(&clean, "${1}[redacted]${2}")
                .into_owned();
        }
        Value::Array(a) => a.iter_mut().for_each(scrub_strings),
        Value::Object(m) => m.values_mut().for_each(scrub_strings),
        _ => {}
    }
}

/// Write one recorded request (0600 under a 0700 directory); its path.
pub fn record_request(home: &Path, session: &str, r: &Recorded) -> std::io::Result<PathBuf> {
    let path = requests_dir(home, session).join(format!("{}-{:03}.json", r.turn, r.step));
    let bytes = serde_json::to_vec_pretty(&request_document(r)).unwrap_or_default();
    crate::session::write_private(&path, &bytes)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_says_whether_a_turn_runs() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("a.jsonl");
        assert_eq!(turn_running(&session), None);
        let line =
            |agent: &str, kind: &str| format!("{{\"agent\":\"{agent}\",\"kind\":\"{kind}\"}}\n");
        let mut log = line("root", "turn_start") + &line("scout", "turn_end");
        std::fs::write(path_for(&session), &log).unwrap();
        assert_eq!(turn_running(&session), Some(true));
        log += &line("root", "turn_end");
        std::fs::write(path_for(&session), &log).unwrap();
        assert_eq!(turn_running(&session), Some(false));
    }

    #[test]
    fn outcomes_name_the_kind_of_failure() {
        let err = |s: &str| ToolOutput::err(s);
        assert_eq!(outcome("t", &ToolOutput::ok("fine")), "ok");
        assert_eq!(
            outcome(
                "t",
                &err(
                    "This call was blocked by permissions.json rule `deny bash:x` and did not run."
                )
            ),
            "denied"
        );
        assert_eq!(
            outcome(
                "t",
                &err("The permission classifier denied this call (risky)")
            ),
            "denied"
        );
        assert_eq!(
            outcome(
                "t",
                &err("The user denied this tool call. Ask what they want instead.")
            ),
            "denied"
        );
        assert_eq!(
            outcome(
                "t",
                &err("This call was blocked by a PreToolUse hook and did not run: no")
            ),
            "blocked"
        );
        assert_eq!(
            outcome("t", &err("This call was blocked by extension guard: no")),
            "blocked"
        );
        assert_eq!(
            outcome(
                "t",
                &err("out\n[Interrupted by the user after 1.0s while this command was running]")
            ),
            "cancelled"
        );
        assert_eq!(
            outcome("t", &err(crate::agent::NOT_DISPATCHED)),
            "cancelled"
        );
        assert_eq!(
            outcome("t", &err(crate::session::OUTCOME_UNKNOWN)),
            "unknown"
        );
        assert_eq!(outcome("t", &err("Unknown tool `nope`.")), "invalid");
        assert_eq!(outcome("t", &err("exit code 2")), "tool_error");
        let ran = ToolOutput::ok("no such test\nexit code 101");
        assert_eq!(outcome("bash", &ran), "failed");
        assert_eq!(outcome("read_file", &ran), "ok");
    }

    #[test]
    fn records_are_redacted_capped_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("abc.jsonl");
        let trace = Trace {
            path: path_for(&session),
            agent: "subagent:scout".into(),
            parent_call: Some("call_7".into()),
        };
        record(
            &trace,
            "tool_end",
            json!({"call_id": "c1", "summary": "curl -H 'Authorization: Bearer abcdefghijklmnop' x", "outcome": "ok"}),
        );
        let records = tail(&session, 10);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["agent"], "subagent:scout");
        assert_eq!(records[0]["parent_call"], "call_7");
        assert!(
            !records[0]["summary"]
                .as_str()
                .unwrap()
                .contains("abcdefghijklmnop"),
            "{}",
            records[0]
        );
        assert!(
            render(&records)[0].contains("tool_end") && render(&records)[0].contains("call_id=c1")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path_for(&session))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Past the cap, one marker and then nothing.
        std::fs::write(path_for(&session), vec![b' '; (MAX_BYTES - 100) as usize]).unwrap();
        record(&trace, "a", json!({}));
        record(&trace, "b", json!({}));
        let text = std::fs::read_to_string(path_for(&session)).unwrap();
        assert!(text.contains("log_full") && !text.contains("\"kind\":\"b\""));
        // No session path: nothing is written anywhere.
        record(&Trace::default(), "x", json!({}));
    }

    #[test]
    fn recorded_requests_hold_the_context_without_secrets_or_blobs() {
        let items = vec![
            Item::User {
                text: "deploy with OPENAI_API_KEY=sk-proj-abcdefghijklmnop1234\nDB_PASSWORD=hunter2hunter2\nlet token = next();".into(),
                images: vec![crate::types::Image { media_type: "image/png".into(), data: "A".repeat(100) }],
                labels: Vec::new(),
            },
            Item::Reasoning { id: None, summary: "s".into(), encrypted: Some("B".repeat(50)) },
        ];
        let tools = vec![crate::types::ToolSpec {
            name: "bash".into(),
            description: "Run".into(),
            parameters: json!({}),
        }];
        let request = Request {
            system: "You are nyq.",
            items: &items,
            tools: &tools,
        };
        let r = Recorded {
            provider: "openai",
            model: "m",
            effort: Some("high"),
            fast: false,
            permission_mode: "ask",
            sandbox: "workspace-write",
            context_window: 1000,
            turn: "t1",
            step: 2,
            request: &request,
        };
        let home = tempfile::tempdir().unwrap();
        let path = record_request(home.path(), "sess", &r).unwrap();
        assert!(path.ends_with("requests/sess/t1-002.json"));
        let doc: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["system"], "You are nyq.");
        assert_eq!(doc["tools"][0]["name"], "bash");
        assert_eq!(doc["effort"], "high");
        let text = doc.to_string();
        assert!(
            !text.contains("sk-proj-abcdefghijklmnop1234") && !text.contains("hunter2hunter2"),
            "{text}"
        );
        // Ordinary code is left alone.
        assert!(text.contains("let token = next();"), "{text}");
        assert!(
            !text.contains(&"A".repeat(100))
                && doc["items"][0]["image_base64_bytes"] == json!([100])
        );
        assert!(text.contains("[encrypted, 50 bytes]"));
    }

    #[test]
    fn a_credential_at_the_cut_is_redacted_whole() {
        let key = format!("sk-proj-{}", "a1B2".repeat(12));
        for pad in TEXT - 30..TEXT {
            let shown = clip(&format!("{} {key}", "x".repeat(pad)));
            assert!(!shown.contains("a1B2"), "{pad}: {shown}");
        }
    }

    #[test]
    fn a_turn_without_an_end_was_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s.jsonl");
        assert!(interrupted_turn(&session).is_none());
        let root = Trace {
            path: path_for(&session),
            agent: "root".into(),
            parent_call: None,
        };
        let child = Trace {
            agent: "subagent:x".into(),
            ..root.clone()
        };
        record(&root, "turn_start", json!({"turn": "1"}));
        record(&child, "turn_start", json!({"turn": "2"}));
        record(&child, "turn_end", json!({"turn": "2"}));
        record(&root, "tool_end", json!({"summary": "\"turn_end\""}));
        let began = interrupted_turn(&session).unwrap();
        assert!((chrono::Utc::now() - began).num_seconds() < 60);
        record(&root, "turn_end", json!({"turn": "1"}));
        assert!(interrupted_turn(&session).is_none());
    }
}
