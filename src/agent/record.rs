//! The diagnostic records the loop writes (see `crate::events`): how each
//! turn, model request and tool call went, and, when asked for, the full
//! model requests.

use std::path::Path;

use anyhow::Result;
use serde_json::{json, Value};

use super::{Agent, TurnEnd};
use crate::events::{self, Trace};
use crate::tools::ToolOutput;
use crate::types::{Item, Request, Response};

impl Agent {
    /// Where this agent's records go: its own session's log, or for a
    /// subagent its parent's. None without a saved session.
    pub(crate) fn trace(&self) -> Option<Trace> {
        match &self.session {
            Some(s) => Some(Trace {
                path: events::path_for(&s.path),
                agent: "root".into(),
                parent_call: None,
            }),
            None => self.events.trace.clone(),
        }
    }

    /// The transcript's length: what is saved next begins there.
    fn saved_length(&self) -> u64 {
        self.session
            .as_ref()
            .and_then(|s| std::fs::metadata(&s.path).ok())
            .map_or(0, |m| m.len())
    }

    /// Append one record; `fields` gets the running turn.
    fn event(&self, kind: &str, mut fields: Value) {
        if let Some(trace) = self.trace() {
            fields["turn"] = json!(self.events.turn);
            if self.session.is_some() {
                crate::ui::model_call(kind, &fields);
            }
            events::record(&trace, kind, fields);
        }
    }

    /// The same for something that happened in the running step.
    fn step_event(&self, kind: &str, mut fields: Value) {
        fields["step"] = json!(self.events.step);
        self.event(kind, fields);
    }

    pub(super) fn record_turn_start(&mut self, continued: bool) {
        self.events.turn = uuid::Uuid::new_v4().simple().to_string()[..8].to_string();
        self.events.step = 0;
        self.events.limit = None;
        self.event(
            "turn_start",
            json!({"continue": continued, "items": self.items.len(), "at": self.saved_length()}),
        );
    }

    /// How the last turn ended, in one word for scripts and records: `done`,
    /// `cancelled`, `step_limit`, `time_limit`, `cost_limit`, `output_limit`,
    /// `refused` or `error`.
    pub fn stop_reason(&self, result: &Result<TurnEnd>) -> &'static str {
        match result {
            Ok(TurnEnd::Done) => self.events.limit.unwrap_or("done"),
            Ok(TurnEnd::Cancelled) => "cancelled",
            Err(e) if e.is::<super::OutputLimit>() => "output_limit",
            Err(e) if e.is::<crate::provider::sse::Refused>() => "refused",
            Err(_) => "error",
        }
    }

    pub(super) fn record_turn_end(&self, result: &Result<TurnEnd>, ms: u64) {
        let outcome = self.stop_reason(result);
        let mut fields = json!({"outcome": outcome, "ms": ms});
        if let Err(e) = result {
            fields["error"] = format!("{e:#}").into();
        }
        self.event("turn_end", fields);
    }

    pub(super) fn record_model_request(&self, req: &Request<'_>) {
        self.step_event(
            "model_request",
            json!({
                "provider": self.provider.name(), "model": self.provider.model(),
                "items": req.items.len(), "tools": req.tools.len(),
            }),
        );
        self.save_request(req);
    }

    /// How the request ended: `retries` are the reasons it was sent again,
    /// and None is a request the user cancelled.
    pub(super) fn record_model_result(
        &self,
        result: Option<&Result<Response>>,
        retries: &[String],
        ms: u64,
    ) {
        let at = self.saved_length();
        for why in retries {
            self.step_event("model_retry", json!({"at": at, "error": why}));
        }
        let attempts = retries.len() + 1;
        match result {
            None => self.step_event("model_cancelled", json!({"at": at, "ms": ms})),
            Some(Err(e)) => self.step_event(
                "model_error",
                json!({"at": at, "ms": ms, "attempts": attempts, "error": format!("{e:#}")}),
            ),
            Some(Ok(r)) => self.step_event(
                "model_response",
                json!({
                    "at": at, "model": self.provider.model(),
                    "ms": ms, "attempts": attempts, "truncated": r.truncated,
                    "calls": r.items.iter().filter(|i| matches!(i, Item::ToolCall { .. })).count(),
                    "input_tokens": r.usage.map(|u| u.input_tokens),
                    "cached_tokens": r.usage.map(|u| u.cached_tokens),
                    "output_tokens": r.usage.map(|u| u.output_tokens),
                }),
            ),
        }
    }

    /// What the safety reviewer of auto mode decided about a call.
    pub(super) fn record_auto_review(
        &self,
        id: &str,
        name: &str,
        summary: &str,
        review: &crate::classifier::ReviewResult,
        ms: u64,
    ) {
        use crate::classifier::Verdict;
        let decision = match &review.verdict {
            _ if review.cancelled => "cancelled",
            Verdict::Allow { .. } => "allow",
            Verdict::Ask { .. } => "ask",
            Verdict::Deny { .. } => "deny",
        };
        self.step_event(
            "auto_review",
            json!({
                "call_id": id, "tool": name, "summary": summary, "decision": decision,
                "reason": crate::diagnostics::redact(review.verdict.reason()),
                "reviewer_failed": review.fallback, "ms": ms,
            }),
        );
    }

    /// How a compaction ended; `before` is the context's size before it.
    pub(super) fn record_compaction(&self, result: &Result<bool>, before: u64, ms: u64) {
        let outcome = match result {
            Ok(true) => "ok",
            Ok(false) => "cancelled",
            Err(_) => "error",
        };
        let mut fields = json!({
            "outcome": outcome, "tokens_before": before, "tokens_after": self.context_tokens,
            "ms": ms,
        });
        if let Err(e) = result {
            fields["error"] = format!("{e:#}").into();
        }
        self.event("compaction", fields);
    }

    /// One answered call. `ran` is what ran and for how long; None for a call
    /// answered without running (denied, blocked, invalid, interrupted).
    pub(super) fn record_tool_end(
        &self,
        id: &str,
        name: &str,
        arguments: &str,
        ran: Option<(&str, u64)>,
        out: &ToolOutput,
    ) {
        if self.trace().is_none() {
            return;
        }
        let summary = match ran {
            Some((summary, _)) => summary.to_string(),
            None => {
                let args: Value = serde_json::from_str(arguments).unwrap_or_default();
                self.tools
                    .get(name)
                    .map(|t| t.summary(&args))
                    .unwrap_or_default()
            }
        };
        self.step_event(
            "tool_end",
            json!({
                "call_id": id, "tool": name, "summary": summary,
                "outcome": events::outcome(name, out), "ms": ran.map(|(_, ms)| ms),
            }),
        );
    }

    /// With `NYQ_RECORD_REQUESTS`, save the full request for diagnosis.
    fn save_request(&self, req: &Request<'_>) {
        if !events::recording_requests() {
            return;
        }
        let Some(trace) = self.trace() else { return };
        // `<home>/sessions/<id>.events`: the log names both.
        let (Some(home), Some(session)) = (
            trace.path.parent().and_then(Path::parent),
            trace.path.file_stem().and_then(|s| s.to_str()),
        ) else {
            return;
        };
        let turn = if self.session.is_some() {
            self.events.turn.clone()
        } else {
            let agent = trace
                .agent
                .replace(|c: char| !c.is_ascii_alphanumeric(), "_");
            let agent: String = agent.chars().take(60).collect();
            format!("{}-{agent}", self.events.turn)
        };
        let recorded = events::Recorded {
            provider: self.provider.name(),
            model: self.provider.model(),
            effort: self.provider.effort(),
            fast: self.provider.fast(),
            permission_mode: self.permission_mode.as_str(),
            sandbox: self.sandbox.mode.as_str(),
            context_window: self.context_window,
            turn: &turn,
            step: self.events.step,
            request: req,
        };
        if let Err(e) = events::record_request(home, session, &recorded) {
            crate::ui::error(&format!("could not record the request: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent::test_support::*;
    use crate::session::Session;

    fn kinds(records: &[Value]) -> Vec<&str> {
        records.iter().filter_map(|r| r["kind"].as_str()).collect()
    }

    /// A turn, its requests and its calls share one turn id, and a denied
    /// call is told apart from one that ran.
    #[tokio::test]
    async fn a_turn_is_recorded_with_its_requests_and_calls() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = test_agent();
        agent.provider = scripted(vec![
            reply(vec![
                call("c1", "read_file", json!({"path": "a.txt"})),
                call("c2", "nope", json!({})),
            ]),
            reply(vec![Item::Assistant { text: "ok".into() }]),
        ])
        .provider;
        agent.context_window = 0;
        agent.cwd = dir.path().to_path_buf();
        std::fs::write(dir.path().join("a.txt"), "very private text").unwrap();
        let sessions = dir.path().join("sessions");
        agent.session = Some(Session::create(&sessions, &agent.cwd, "fake").unwrap());
        agent
            .turn(Item::user("go"), &mut QuietUi, CancellationToken::new())
            .await
            .unwrap();

        let path = agent.session.as_ref().unwrap().path.clone();
        let records = events::tail(&path, 100);
        assert_eq!(
            kinds(&records),
            [
                "turn_start",
                "model_request",
                "model_response",
                "tool_end",
                "tool_end",
                "model_request",
                "model_response",
                "turn_end"
            ]
        );
        let turn = records[0]["turn"].as_str().unwrap();
        assert!(!turn.is_empty() && records.iter().all(|r| r["turn"] == turn));
        assert_eq!(records[3]["outcome"], "ok");
        assert_eq!(records[3]["call_id"], "c1");
        assert!(records[3]["ms"].is_u64());
        assert_eq!(records[4]["outcome"], "invalid");
        assert!(records[4]["ms"].is_null());
        assert_eq!(records[5]["step"], 1);
        assert_eq!(records[7]["outcome"], "done");
        // Records never hold what was said or read.
        let log = std::fs::read_to_string(events::path_for(&path)).unwrap();
        assert!(!log.contains("very private text"), "{log}");

        // Deleting the session takes its log and recorded requests along.
        let id = agent.session.as_ref().unwrap().id.clone();
        let requests = events::requests_dir(dir.path(), &id);
        std::fs::create_dir_all(&requests).unwrap();
        drop(agent.session.take());
        crate::session::delete(&sessions, &id, &agent.cwd).unwrap();
        assert!(!events::path_for(&path).exists() && !requests.exists());

        // Without a session there is nowhere to record, and nothing is.
        assert!(agent.trace().is_none());
    }

    /// Hitting a cap is not recorded as a finished turn, and an error names
    /// its reason.
    #[tokio::test]
    async fn caps_and_errors_are_told_apart_from_done() {
        let dir = tempfile::tempdir().unwrap();
        let steps = (0..6)
            .map(|i| {
                reply(vec![call(
                    &format!("c{i}"),
                    "read_file",
                    json!({"path": format!("missing{i}.txt")}),
                )])
            })
            .collect();
        let mut agent = scripted(steps);
        agent.cwd = dir.path().to_path_buf();
        agent.session = Some(Session::create(dir.path(), &agent.cwd, "fake").unwrap());
        agent.task.step_cap = Some(Some(1));
        agent
            .turn(Item::user("go"), &mut QuietUi, CancellationToken::new())
            .await
            .unwrap();
        let path = agent.session.as_ref().unwrap().path.clone();
        assert_eq!(events::tail(&path, 1)[0]["outcome"], "step_limit");

        agent.provider = scripted(Vec::new()).provider;
        let failed = agent
            .turn(Item::user("again"), &mut QuietUi, CancellationToken::new())
            .await;
        assert!(failed.is_err());
        let end = &events::tail(&path, 1)[0];
        assert_eq!(end["outcome"], "error");
        assert!(end["error"].as_str().unwrap().contains("script exhausted"));
    }
}
