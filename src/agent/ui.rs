//! What the loop needs from a frontend: the `Ui` trait and approvals.

use crate::tools::ToolOutput;
use crate::types::{Item, StreamEvent, Usage};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Yes,
    /// Approve calls matching this call's rule (see [`grant_rule`](super::grant_rule)) for the
    /// rest of the session; like `Yes` when the call can't be scoped.
    Always,
    /// Like `Always`, and also append the rule to permissions.json `allow`.
    /// Only offered when the request has a `save_rule`.
    AlwaysSave,
    /// Like `AlwaysSave`, for this workspace only.
    AlwaysSaveLocal,
    No,
}

/// What the UI is asked to approve.
pub struct ApprovalRequest<'a> {
    pub tool: &'a str,
    pub summary: &'a str,
    pub preview: Option<&'a str>,
    /// What "always" would allow, e.g. "`cargo test …`"; None when the call
    /// can't be scoped to a rule (then "always" approves just this once).
    pub rule: Option<String>,
    /// The raw rule "always, and save" would write to permissions.json
    /// (e.g. `bash:cargo test`); None when saving isn't offered.
    pub save_rule: Option<String>,
    /// Only a person may answer: a frontend that approves on its own (print
    /// mode with yolo, the `ci` profile) denies instead, and ACP must still
    /// send a permission request in yolo mode. Set for the untrusted-context
    /// boundary, a tainted call to an external agent, and their permission
    /// requests. Rule-saving options are not valid for these requests.
    pub needs_person: bool,
    /// `Always` means the explicit session-wide untrusted-context trust
    /// choice, not a durable or per-action grant. Frontends must label it as
    /// such rather than as "always allow" for the tool rule.
    pub trust_session: bool,
}

/// One tool call, as [`Ui::call_started`] and [`Ui::call_ended`] tell it.
#[derive(Clone, Copy)]
pub struct Call<'a> {
    /// The model's id for it (`ID.N` for a call a shell command made).
    pub id: &'a str,
    pub name: &'a str,
    pub args: &'a serde_json::Value,
    pub summary: &'a str,
    /// How long it ran, in milliseconds; None when it has not run.
    pub ms: Option<u64>,
    /// How its shell command ended, if it ran one.
    pub exit: Option<crate::tools::CommandExit>,
}

/// "✓ Context compacted (2m10s)".
pub(crate) fn compacted_line(took: std::time::Duration) -> String {
    format!("✓ Context compacted ({})", short_time(took))
}

/// A duration in whole seconds, e.g. `15s` or `2m10s`.
pub(crate) fn short_time(took: std::time::Duration) -> String {
    match took.as_secs() {
        s if s < 60 => format!("{s}s"),
        s => format!("{}m{:02}s", s / 60, s % 60),
    }
}

/// Everything the loop needs from a frontend.
#[async_trait::async_trait]
pub trait Ui: Send {
    fn stream(&mut self, event: &StreamEvent);
    /// Called once the model response is complete (flush partial lines).
    fn end_message(&mut self);
    /// Called instead when the output limit cut the response off: its text
    /// may continue in the next one.
    fn end_cut_message(&mut self) {
        self.end_message();
    }
    /// The user's message is saved; the model has not been asked yet.
    fn accepted(&mut self) {}
    /// The call [`Ui::tool_start`] is about to show: its id and arguments.
    fn tool_call(&mut self, _id: &str, _tool: &str, _args: &serde_json::Value) {}
    fn tool_start(&mut self, tool: &str, summary: &str);
    fn tool_end(&mut self, tool: &str, output: &ToolOutput);
    /// The model asked for this call; it has not been checked yet.
    fn call_requested(&mut self, _name: &str, _arguments: &str) {}
    /// The same calls as `tool_start` and `tool_end`, for programs: every
    /// call the model made gets one of each, a refused one too, and calls
    /// that run together all start before the first one ends.
    fn call_started(&mut self, _call: &Call<'_>) {}
    fn call_ended(&mut self, _call: &Call<'_>, _output: &ToolOutput) {}
    async fn approve(&mut self, req: &ApprovalRequest<'_>) -> Approval;
    /// A note the user attached to their last approval answer, passed to the
    /// model with the call's result (or its denial).
    fn approval_note(&mut self) -> Option<String> {
        None
    }
    fn usage(&mut self, _usage: &Usage) {}
    /// A short status message from the loop (e.g. "Compacting…").
    fn notice(&mut self, _msg: &str) {}
    /// A compaction has written this percentage of its summary; None when it
    /// ended without one.
    fn compacting(&mut self, _percent: Option<u8>) {}
    /// A compaction succeeded after `took`.
    fn compacted(&mut self, took: std::time::Duration) {
        self.notice(&compacted_line(took));
    }
    /// Messages the user typed while the agent was working, delivered before
    /// the next model request ("steering").
    fn take_steering(&mut self) -> Vec<Item> {
        Vec::new()
    }
    /// How long the loop keeps trying to reach a provider.
    fn patience(&self) -> crate::provider::Patience {
        crate::provider::UNATTENDED
    }
    /// Tells when a steering message is waiting, so the loop can stop a
    /// response, or leave a running command to the background, for it.
    fn steering(&self) -> Option<std::sync::Arc<dyn Steering>> {
        None
    }
    /// A queued message needs a turn of its own (it brings an image or a
    /// skill): the running turn ends and leaves the queue to the frontend.
    fn next_turn_waits(&self) -> bool {
        false
    }
    /// A message queued to run once the agent would otherwise stop.
    fn take_follow_up(&mut self) -> Option<Item> {
        None
    }
    /// Whether this frontend starts a turn when a subagent reports, so that a
    /// turn may end while subagents still work.
    fn reports_start_turns(&self) -> bool {
        false
    }
    /// Put a question to the user; None if they skipped it or can't be asked.
    async fn ask(&mut self, _question: &str, _options: &[String]) -> Option<String> {
        None
    }
    /// A shell command failed in a way the sandbox likely caused. Return a
    /// looser policy to run it again under, and whether to keep that policy
    /// for the rest of the session; None leaves the failure as it is.
    /// `command` is the whole command, `summary` how its card is titled.
    async fn sandbox_retry(
        &mut self,
        _command: &str,
        _summary: &str,
        _policy: &crate::sandbox::Policy,
    ) -> Option<(crate::sandbox::Policy, bool)> {
        None
    }
    /// A shareable handle that asks the same person (or editor) for approval,
    /// for work that runs outside this loop — e.g. a subagent's tool calls.
    /// None means such calls cannot be approved and must be denied.
    fn approver(&self) -> Option<std::sync::Arc<dyn Approver>> {
        None
    }
}

/// See [`Ui::steering`].
#[async_trait::async_trait]
pub trait Steering: Send + Sync {
    /// Returns once a message is waiting; at once if one already is.
    async fn waiting(&self);
}

/// Asks for approval from outside the agent loop (see `Ui::approver`).
#[async_trait::async_trait]
pub trait Approver: Send + Sync {
    /// `origin` names who is asking, e.g. "subagent: Count Rust files".
    async fn approve(&self, origin: &str, req: &ApprovalRequest<'_>) -> Approval;
    /// Like `approve`, with the note the user attached to the answer.
    async fn approve_noted(
        &self,
        origin: &str,
        req: &ApprovalRequest<'_>,
    ) -> (Approval, Option<String>) {
        (self.approve(origin, req).await, None)
    }
}
