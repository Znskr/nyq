//! What `nyq ask` tells a program about a run: the object `--json` prints
//! and the lines `--stream-events` writes while it runs.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::agent::Call;
use crate::tools::{redact, ToolOutput};
use crate::types::{StreamEvent, Usage};

/// How the run is reported on stdout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Format {
    /// The answer as text.
    #[default]
    Text = 0,
    /// One object at the end.
    Json = 1,
    /// One object per event, the result last.
    Events = 2,
}

/// The format asked for, so that a failure before the run starts is reported
/// in it too.
static FORMAT: AtomicU8 = AtomicU8::new(Format::Text as u8);

pub fn set_format(format: Format) {
    FORMAT.store(format as u8, Ordering::Relaxed);
}

pub fn format() -> Format {
    match FORMAT.load(Ordering::Relaxed) {
        1 => Format::Json,
        2 => Format::Events,
        _ => Format::Text,
    }
}

/// One line of JSON on stdout, at once. A reader that went away is not an
/// error: the run goes on.
fn print_line(value: &Value) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{value}").and_then(|()| out.flush());
}

/// Print the result: the last line of `--stream-events`, all of `--json`.
pub fn print_result(format: Format, result: Value) {
    if format != Format::Events {
        return print_line(&result);
    }
    let mut line = json!({"type": "result"});
    if let (Some(line), Value::Object(fields)) = (line.as_object_mut(), result) {
        line.extend(fields);
    }
    print_line(&line);
}

/// `--stream-events`: the first model turn is about to start.
pub fn print_turn_start(session_id: Option<&str>, provider: &str, model: &str) {
    print_line(&json!({
        "type": "turn_start",
        "session_id": session_id,
        "model": model,
        "provider": provider,
    }));
}

/// Longest `target` of a `tool_start` line, in bytes.
const TARGET_BYTES: usize = 120;
/// Longest tool output, argument or command shown, in bytes.
const TEXT_BYTES: usize = 4000;

/// What `ask --json` reports about a run.
#[derive(Default, Debug)]
pub struct RunRecord {
    /// All assistant text.
    pub output: String,
    /// Assistant text after the last tool call: the final answer.
    pub final_output: String,
    pub tool_calls: Vec<Value>,
    /// Notices from the loop (e.g. reaching the step limit).
    pub notices: Vec<String>,
    /// Write a line for each call as it starts and ends.
    events: bool,
    retries: Retries,
}

/// How often the last model request was sent again, and why.
#[derive(Default, Debug)]
struct Retries {
    count: u32,
    cause: Option<&'static str>,
    /// The request is over: the next event belongs to another one.
    over: bool,
}

impl RunRecord {
    pub fn new(format: Format) -> Self {
        Self {
            events: format == Format::Events,
            ..Self::default()
        }
    }

    pub fn stream(&mut self, event: &StreamEvent) {
        if std::mem::take(&mut self.retries.over) {
            self.retries = Retries::default();
        }
        match event {
            StreamEvent::RetryCause(cause) => {
                self.retries.count += 1;
                self.retries.cause = Some(cause);
            }
            StreamEvent::Text(t) => {
                self.output.push_str(t);
                self.final_output.push_str(t);
            }
            _ => {}
        }
    }

    pub fn end_message(&mut self) {
        self.retries.over = true;
        if !self.output.is_empty() && !self.output.ends_with('\n') {
            self.output.push('\n');
        }
    }

    /// The reply was cut off and may go on in the next one.
    pub fn end_cut_message(&mut self) {
        self.retries.over = true;
    }

    pub fn call_started(&mut self, call: &Call<'_>) {
        self.final_output.clear();
        if self.events {
            print_line(&json!({
                "type": "tool_start", "call_id": call.id, "name": call.name,
                "target": target(call.summary),
            }));
        }
        self.tool_calls.push(json!({
            "name": call.name, "summary": call.summary, "status": "running",
            "call_id": call.id,
            "arguments": redact::arguments(call.args, TEXT_BYTES),
            "started_at": time(Utc::now()),
        }));
    }

    pub fn call_ended(&mut self, call: &Call<'_>, output: &ToolOutput) {
        let running = |c: &&mut Value| c["call_id"] == call.id && c["status"] == "running";
        let Some(entry) = self.tool_calls.iter_mut().rev().find(running) else {
            return;
        };
        let status = match (
            output.is_error,
            output.content.starts_with("The user denied"),
        ) {
            (false, _) => "ok",
            (true, true) => "denied",
            (true, false) => "error",
        };
        entry["status"] = status.into();
        entry["output"] = clip(&output.content, TEXT_BYTES).into();
        // Calls that ran together are told in turn; each has its own time.
        let started = entry["started_at"]
            .as_str()
            .and_then(|t| t.parse::<DateTime<Utc>>().ok());
        let ended = match (started, call.ms) {
            (Some(started), Some(ms)) => {
                entry["duration_ms"] = ms.into();
                started + chrono::Duration::milliseconds(ms.min(i32::MAX as u64) as i64)
            }
            _ => Utc::now(),
        };
        entry["ended_at"] = time(ended).into();
        if let Some(exit) = call.exit {
            entry["command_result"] = json!({
                "command": clip(
                    &redact::scrub(call.args["command"].as_str().unwrap_or_default()),
                    TEXT_BYTES,
                ),
                "exit_code": exit.code,
                "timed_out": exit.timed_out,
            });
        }
        if self.events {
            let mut line = json!({
                "type": "tool_end", "call_id": call.id, "name": call.name,
                "status": match status {
                    "ok" => "completed",
                    "error" => "failed",
                    denied => denied,
                },
            });
            if output.is_error {
                line["error"] = crate::ui::one_line(&redact::scrub(&output.content), 500).into();
            }
            print_line(&line);
        }
    }

    /// `recovery`: how the last model request went when it was sent again or
    /// could not be answered; None when there is nothing to tell.
    fn recovery(&self, error: Option<&anyhow::Error>) -> Option<Value> {
        let attempt = self.retries.count + 1;
        let Some(error) = error else {
            let cause = self.retries.cause?;
            return Some(json!({"state": "recovered", "attempt": attempt, "cause": cause}));
        };
        let cause = crate::provider::failure_cause(error)?;
        Some(match crate::provider::need(error) {
            Some((need, message)) => json!({
                "state": "need_user", "attempt": attempt, "cause": cause,
                "need": need, "message": message,
            }),
            None => json!({"state": "failed", "attempt": attempt, "cause": cause}),
        })
    }
}

fn time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// A call's summary as one short line that is safe to print.
fn target(summary: &str) -> String {
    let line = crate::ui::one_line(&redact::scrub(summary), TARGET_BYTES);
    if line.len() <= TARGET_BYTES {
        return line;
    }
    clip(&line, TARGET_BYTES - '…'.len_utf8())
}

/// At most `max` bytes of `s`, cut on a character boundary and marked.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// A run as the result describes it.
#[derive(Default)]
pub struct Run<'a> {
    pub record: Option<&'a RunRecord>,
    pub exit_code: i32,
    pub model: Option<&'a str>,
    /// Where the provider's credential comes from.
    pub credential: Option<String>,
    pub session_id: Option<&'a str>,
    pub steps: u64,
    /// Token usage and cost; None for a run that never started.
    pub usage: Option<Usage>,
    pub cost_usd: Option<f64>,
    pub error: Option<&'a anyhow::Error>,
    /// It ended before the model was done.
    pub cancelled: bool,
    pub subagents: Vec<Value>,
}

/// The object `ask --json` prints. Programs read these fields: add to them,
/// never change what one means.
pub fn result(run: Run<'_>) -> Value {
    let record = run.record;
    let mut v = json!({
        "output": record.map_or("", |r| r.output.as_str()),
        "final_output": record.map_or("", |r| r.final_output.trim()),
        "exit_code": run.exit_code,
        "model": run.model,
        "session_id": run.session_id,
        "steps": run.steps,
        "tool_calls": record.map_or(&[][..], |r| r.tool_calls.as_slice()),
        "notices": record.map_or(&[][..], |r| r.notices.as_slice()),
        "usage": run.usage.map(usage),
        "cost_usd": run.cost_usd,
    });
    let unfinished = run.cancelled || run.error.is_some();
    if unfinished && record.is_some_and(|r| !r.output.trim().is_empty()) {
        v["partial"] = true.into();
    }
    if !run.subagents.is_empty() {
        v["subagents"] = run.subagents.into();
    }
    if let Some(e) = run.error {
        v["error"] = format!("{e:#}").into();
        if let Some(status) = crate::provider::refused_login(e) {
            v["auth_failure"] = json!({
                "source": run.credential,
                "reason": if status == 401 { "unauthorized" } else { "forbidden" },
                "http_status": status,
            });
        }
    }
    if let Some(recovery) = record
        .filter(|_| !run.cancelled)
        .and_then(|r| r.recovery(run.error))
    {
        v["recovery"] = recovery;
    }
    v
}

/// Token counts as reported. `cached_tokens` came first and stays; the cache
/// counts are left out when there are none.
fn usage(u: Usage) -> Value {
    let mut v = json!({
        "input_tokens": u.input_tokens,
        "output_tokens": u.output_tokens,
        "cached_tokens": u.cached_tokens,
        "reasoning_tokens": u.reasoning_tokens,
    });
    for (key, n) in [
        ("cache_read_tokens", u.cached_tokens),
        ("cache_write_tokens", u.cache_write_tokens),
    ] {
        if n > 0 {
            v[key] = n.into();
        }
    }
    v
}

/// What a session's subagents had used, to tell what one command adds.
pub struct SubagentUsage(BTreeMap<String, (DateTime<Utc>, u32, Usage)>);

impl SubagentUsage {
    pub fn before(session: Option<&Path>) -> Self {
        let saved = session.map(|p| crate::subagents::list(&crate::subagents::store_dir(p)));
        let used = |r: crate::subagents::Record| (r.name, (r.created, r.turns, r.usage));
        Self(saved.unwrap_or_default().into_iter().map(used).collect())
    }

    /// One entry per subagent that worked since then, oldest first.
    pub fn since(&self, session: Option<&Path>, session_id: Option<&str>) -> Vec<Value> {
        let (Some(path), Some(session_id)) = (session, session_id) else {
            return Vec::new();
        };
        crate::subagents::list(&crate::subagents::store_dir(path))
            .into_iter()
            .filter_map(|r| {
                // A deleted one's name can be taken again.
                let before = self.0.get(&r.name).filter(|(at, ..)| *at == r.created);
                let (turns, old) = before.map_or((0, Usage::default()), |(_, t, u)| (*t, *u));
                let spent = Usage {
                    input_tokens: r.usage.input_tokens.saturating_sub(old.input_tokens),
                    output_tokens: r.usage.output_tokens.saturating_sub(old.output_tokens),
                    cached_tokens: r.usage.cached_tokens.saturating_sub(old.cached_tokens),
                    reasoning_tokens: r
                        .usage
                        .reasoning_tokens
                        .saturating_sub(old.reasoning_tokens),
                    cache_write_tokens: r
                        .usage
                        .cache_write_tokens
                        .saturating_sub(old.cache_write_tokens),
                    fast: false,
                };
                (r.turns > turns).then(|| {
                    json!({
                        "name": r.name,
                        "id": format!("{session_id}/{}", r.name),
                        "usage": usage(spent),
                    })
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::sse::{HttpError, IncompleteStream, Refused};

    fn http(status: u16) -> anyhow::Error {
        HttpError {
            status,
            retry_after: None,
            plan_quota: false,
            message: format!("HTTP {status}"),
        }
        .into()
    }

    fn call<'a>(id: &'a str, args: &'a Value, ms: Option<u64>) -> Call<'a> {
        Call {
            id,
            name: "bash",
            args,
            summary: "ls",
            ms,
            exit: None,
        }
    }

    #[test]
    fn calls_are_matched_by_id_and_carry_times_and_masked_arguments() {
        let mut r = RunRecord::default();
        let args = json!({"command": "ls", "api_key": "abcdef123456", "n": 3});
        r.stream(&StreamEvent::Text("Looking.".into()));
        r.end_message();
        r.call_started(&call("a", &args, None));
        r.call_started(&call("b", &args, None));
        let exit = Some(crate::tools::CommandExit {
            code: Some(3),
            timed_out: false,
        });
        let ran = Call {
            exit,
            ..call("b", &args, Some(40))
        };
        r.call_ended(&ran, &ToolOutput::ok("x"));
        r.call_ended(
            &call("a", &args, None),
            &ToolOutput::err("The user denied this tool call."),
        );
        // A call that never started leaves no trace.
        r.call_ended(&call("c", &args, None), &ToolOutput::ok("x"));
        r.stream(&StreamEvent::Text("Done.".into()));
        r.end_message();
        assert_eq!(r.output, "Looking.\nDone.\n");
        assert_eq!(r.final_output, "Done.");
        let [a, b] = r.tool_calls.as_slice() else {
            panic!("{:?}", r.tool_calls)
        };
        assert_eq!(
            (&a["call_id"], &a["status"]),
            (&json!("a"), &json!("denied"))
        );
        assert_eq!(a["summary"], "ls");
        assert!(a["duration_ms"].is_null() && a["ended_at"].is_string());
        assert_eq!(
            (&b["status"], &b["duration_ms"]),
            (&json!("ok"), &json!(40))
        );
        assert_eq!(b["command_result"]["exit_code"], 3);
        assert_eq!(
            b["arguments"],
            json!({"command": "ls", "api_key": "[redacted]", "n": 3})
        );
    }

    #[test]
    fn recovery_tells_how_the_last_request_went() {
        let mut r = RunRecord::default();
        assert_eq!(r.recovery(None), None);
        r.stream(&StreamEvent::RetryCause("server"));
        r.stream(&StreamEvent::RetryCause("rate_limited"));
        r.stream(&StreamEvent::Text("ok".into()));
        r.end_message();
        assert_eq!(
            r.recovery(None).unwrap(),
            json!({"state": "recovered", "attempt": 3, "cause": "rate_limited"})
        );
        // The next request went through at once.
        r.stream(&StreamEvent::Text("ok".into()));
        r.end_message();
        assert_eq!(r.recovery(None), None);

        let state = |e: anyhow::Error| {
            let v = r.recovery(Some(&e)).unwrap_or_default();
            let text = |k: &str| v[k].as_str().unwrap_or("").to_string();
            (text("state"), text("cause"), text("need"))
        };
        let of = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(state(http(503)), of("failed", "server", ""));
        let cut = IncompleteStream {
            message: "cut".into(),
        };
        assert_eq!(state(cut.into()), of("failed", "dropped", ""));
        assert_eq!(state(http(401)), of("need_user", "sign_in", "sign_in"));
        assert_eq!(state(http(402)), of("need_user", "quota", "quota"));
        assert_eq!(state(http(400)), of("need_user", "rejected", "rejected"));
        let refused = Refused {
            message: "blocked".into(),
            usage: None,
        };
        assert_eq!(
            state(refused.into()),
            of("need_user", "content_filter", "content_filter")
        );
        // Not a model request at all.
        assert_eq!(state(anyhow::anyhow!("no such file")), of("", "", ""));
    }

    #[test]
    fn a_failure_keeps_the_text_and_names_the_credential() {
        let mut record = RunRecord::default();
        record.stream(&StreamEvent::Text("Half".into()));
        let error = http(401);
        let v = result(Run {
            record: Some(&record),
            exit_code: 1,
            credential: Some("NYQ_API_KEY".into()),
            error: Some(&error),
            ..Default::default()
        });
        assert_eq!(v["partial"], true);
        assert_eq!(
            v["auth_failure"],
            json!({"source": "NYQ_API_KEY", "reason": "unauthorized", "http_status": 401})
        );
        let done = result(Run {
            record: Some(&record),
            usage: Some(Usage {
                cached_tokens: 7,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(done.get("partial").is_none() && done.get("error").is_none());
        assert_eq!(done["usage"]["cached_tokens"], 7);
        assert_eq!(done["usage"]["cache_read_tokens"], 7);
        assert!(done["usage"].get("cache_write_tokens").is_none());
    }

    #[test]
    fn subagent_usage_counts_only_what_this_command_added() {
        let dir = tempfile::tempdir().unwrap();
        let session = dir.path().join("s1.jsonl");
        let store = crate::subagents::store_dir(&session);
        std::fs::create_dir_all(&store).unwrap();
        let mut old = crate::subagents::Record::new("old", "explore", "");
        old.turns = 1;
        old.usage.input_tokens = 100;
        crate::subagents::save(&store, &old).unwrap();
        let mut idle = crate::subagents::Record::new("idle", "explore", "");
        idle.turns = 2;
        crate::subagents::save(&store, &idle).unwrap();
        let before = SubagentUsage::before(Some(&session));
        assert!(before.since(Some(&session), Some("s1")).is_empty());
        old.turns = 2;
        old.usage.input_tokens = 130;
        crate::subagents::save(&store, &old).unwrap();
        let used = before.since(Some(&session), Some("s1"));
        assert_eq!(used.len(), 1, "{used:?}");
        assert_eq!(used[0]["id"], "s1/old");
        assert_eq!(used[0]["usage"]["input_tokens"], 30);
    }

    #[test]
    fn targets_are_short_and_printable() {
        assert_eq!(target("src/main.rs"), "src/main.rs");
        assert!(target(&"é".repeat(300)).len() <= TARGET_BYTES);
        assert!(!target("a\u{1b}[2Jb\nc").contains(['\u{1b}', '\n']));
        assert_eq!(clip("ééé", 3), "é…");
    }
}
