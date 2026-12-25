//! The core loop: send the transcript, stream the reply, run any tool calls,
//! feed results back, repeat until the model answers without tools.

mod ask;
mod carry;
mod compact;
mod cutoff;
mod diligence;
mod dispatch;
mod drift;
mod images;
mod journal;
mod naming;
mod note;
mod notes;
mod permission_rules;
mod record;
mod records;
mod step;
mod summary;
mod task;
#[cfg(test)]
pub(crate) mod test_support;
mod ui;

// Every item that was public in the old single-file `agent.rs` keeps its
// `crate::agent::X` path. Some are only used by tests or by other
// workstreams' code, hence the `allow`.
pub use ask::{AskUserTool, ASK_USER};
pub(crate) use carry::prompt_text;
pub(crate) use compact::is_context_overflow;
pub use compact::{set_auto_compact_percent, start_auto_compact};
pub(crate) use cutoff::final_answer;
pub use cutoff::OutputLimit;
pub use diligence::{describe_effort, effort_setting};
pub(crate) use journal::is_pure_read;
#[allow(unused_imports)]
pub use permission_rules::{
    bash_exact_binding, bash_exact_matches, bash_exact_matches_in, bash_exact_rule,
    bash_exact_rule_in, bash_exact_words, bash_matches, bash_matches_in, bash_prefix,
    exact_action_matches, exact_action_rule, exact_shell_rule, git_push_matches, git_push_rule,
    git_push_rule_ok, grant_rule, grant_rule_in, is_allowed, is_allowed_in, rule_label,
    GIT_PUSH_RULE_PREFIX,
};
#[allow(unused_imports)]
pub(crate) use permission_rules::{
    builtin_tool, canonical_json, file_grant_ok, file_grant_ok_in, inside, inside_any,
    is_file_tool, json_value_digest, lexical, normalize_url, path_under_git, paths_under_git,
    paths_under_sink, program_base, resolved, sha256_hex, subagent_mode, McpGrantContext,
};
pub use step::{describe_step_limit, describe_time_limit, step_limit, time_limit};
pub use task::TaskRuntime;
#[cfg(test)]
pub(crate) use test_support::test_agent;
pub(crate) use ui::{compacted_line, short_time};
pub use ui::{Approval, ApprovalRequest, Approver, Call, Steering, Ui};

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use crate::provider::Provider;
use crate::session::Session;
use crate::tools::Registry;
use crate::types::{Item, Request, StreamEvent, Usage};

/// The result of a call the user interrupted before it was handed to its tool.
pub(crate) const NOT_DISPATCHED: &str =
    "Not run: the user interrupted the turn before this call started.";
/// The results of a call cut off while its tool was running.
pub(crate) const READ_CUT: &str =
    "Interrupted by the user before this read finished (no side effects).";
pub(crate) const OUTCOME_LOST: &str =
    "Interrupted by the user while this call was running, before it reported a result: \
     whether it took effect is unknown. Check before repeating it.";

/// The result of a call that came after a command the user's message moved to
/// the background.
pub(crate) const STEERED_PAST: &str =
    "Not run: the user sent a message while an earlier command of this reply was running. \
     Read it first, then decide whether this call is still needed.";

const TITLE_PROMPT: &str = "\
Write a 3 to 6 word title for this conversation. Reply with the title only: \
no quotes, no trailing punctuation, and no explanation. Do not call tools.";

pub enum TurnEnd {
    Done,
    Cancelled,
}

pub struct Agent {
    pub provider: Box<dyn Provider>,
    pub tools: Registry,
    pub system: String,
    pub items: Vec<Item>,
    pub session: Option<Session>,
    /// Session id usage rows should use when this agent has no session file
    /// (a subagent records against its parent's session).
    pub usage_session_id: Option<String>,
    pub cwd: PathBuf,
    /// How risky calls are decided. Deny rules still block in every mode.
    pub permission_mode: crate::permissions::Mode,
    /// Identical auto-mode decisions reused for the rest of this session,
    /// including a subagent's calls.
    pub review_cache: std::sync::Arc<std::sync::Mutex<HashMap<String, crate::classifier::Verdict>>>,
    /// Rules granted with "always" in this session (see [`grant_rule`]).
    pub allowed: HashSet<String>,
    /// Persistent allow/ask/deny rules (see `crate::permissions`).
    pub permissions: std::sync::Arc<crate::permissions::Permissions>,
    pub usage: Usage,
    pub stats: crate::usage::Stats,
    /// Model context window in tokens; drives automatic compaction.
    pub context_window: u64,
    /// Latest context size (input plus output), or an estimate after compaction.
    pub context_tokens: u64,
    /// `context_tokens` is an estimate (see `crate::usage::tokens`),
    /// refreshed from the transcript until a provider reports usage.
    pub context_estimated: bool,
    /// Tier-1 pruning overlay and the calibrated token estimator.
    pub(crate) compaction: compact::CompactState,
    /// How many leading transcript items have already been sent to the provider.
    /// Automatic compaction may summarize only that prefix, so a user message
    /// that has not been submitted yet is kept verbatim.
    pub(crate) submitted: usize,
    /// User-configured lifecycle hooks (see `crate::hooks`); empty by default.
    pub hooks: std::sync::Arc<crate::hooks::Hooks>,
    pub sandbox: std::sync::Arc<crate::sandbox::Policy>,
    /// File contents before each write/edit, for `/undo`.
    pub undo: crate::undo::UndoLog,
    /// Provenance of earlier tool results, for taint checks (see `crate::taint`).
    pub(crate) taint: crate::taint::Index,
    /// Nested instruction files already inserted in this conversation, keyed
    /// structurally by canonical path and content hash rather than by text in
    /// attacker-controlled tool output.
    pub(crate) nested_instructions: HashMap<String, NestedInstructions>,
    /// Shares the permission mode with this agent's subagents.
    pub(crate) mode_link: ModeLink,
    /// The session working set (`open`/`focus`/`close`, plus the intent log).
    /// Contents are rendered from disk into the trailing note; membership is
    /// saved with the session (`Session::save_workset`).
    pub workset: crate::tools::workset::Shared,
    /// The task engine: the active task, its budget and ladder, the
    /// background verifier (see `task.rs`). Default: plain chat.
    pub task: TaskRuntime,
    /// Diagnostic records: who this agent is in them (see `crate::events`).
    pub events: crate::events::Scope,
}

/// How subagents follow the permission mode of the agent that started them:
/// it may change while they work.
#[derive(Default)]
pub(crate) struct ModeLink {
    /// This agent's mode, as a [`Mode::code`](crate::permissions::Mode::code).
    own: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// The parent's mode, and the strictest mode asked for this agent.
    parent: Option<ParentMode>,
}

type ParentMode = (
    std::sync::Arc<std::sync::atomic::AtomicU8>,
    crate::permissions::Mode,
);

impl ModeLink {
    /// The link of a subagent whose mode is never looser than `cap`.
    pub(crate) fn child(
        parent: std::sync::Arc<std::sync::atomic::AtomicU8>,
        cap: crate::permissions::Mode,
    ) -> Self {
        Self {
            own: Default::default(),
            parent: Some((parent, cap)),
        }
    }
}

/// A folder's instruction file the model was given.
pub(crate) struct NestedInstructions {
    /// The turn it was last given or mentioned in.
    turn: String,
    /// Exactly what was added to a tool result.
    text: String,
}

impl Agent {
    /// Save the model settings in use with the session, so resuming restores
    /// them. Only changes are written.
    pub fn sync_prefs(&mut self) {
        let Some(s) = &mut self.session else { return };
        let prefs = crate::session::Prefs {
            provider: self.provider.name().into(),
            model: self.provider.model().into(),
            effort: self.provider.effort().map(Into::into),
            fast: self.provider.fast(),
            connection: self.provider.connection().map(|c| c.identity),
            instructions: s.instructions().map(Into::into),
        };
        if let Err(e) = s.set_prefs(&prefs) {
            crate::ui::error(&format!("could not save session settings: {e:#}"));
        }
    }

    /// Flush working-set/intent changes the tools made since the last item.
    /// Saved only when a session exists (and only what changed).
    fn sync_workset(&mut self) {
        let (state, intents) = {
            let mut ws = crate::tools::workset::lock(&self.workset);
            (ws.take_files_dirty(), ws.take_pending_intents())
        };
        let Some(s) = &mut self.session else { return };
        if let Some(state) = state {
            if let Err(e) = s.save_workset(state) {
                crate::ui::error(&format!("could not save the working set: {e:#}"));
            }
        }
        for intent in intents {
            let record = serde_json::to_value(&intent).unwrap_or_default();
            if let Err(e) = s.append_intent(&record) {
                crate::ui::error(&format!("could not save an intent: {e:#}"));
            }
        }
    }

    /// Save the taint ledger with the session when it changed, so a resumed
    /// session still knows the files written from untrusted content.
    fn sync_taint(&mut self) {
        let Some(s) = &mut self.session else { return };
        if let Err(e) = s.save_taint(&self.taint.ledger()) {
            crate::ui::error(&format!("could not save the taint ledger: {e:#}"));
        }
    }

    pub fn push(&mut self, mut item: Item) {
        // Secrets never reach the session file or a later provider request.
        crate::tools::redact::scrub_item(&mut item);
        self.stats.item(&item);
        self.sync_prefs();
        if let Some(s) = &mut self.session {
            if let Err(e) = s.append(&item) {
                crate::ui::error(&format!("could not save session: {e:#}"));
            }
        }
        self.sync_workset();
        self.sync_taint();
        self.items.push(item);
        if let Err(e) = crate::subagents::checkpoint(&self.items) {
            crate::ui::error(&format!("Child checkpoint failed: {e:#}"));
        }
    }

    /// Run AttentionRequired hooks (in the background): nyq waits for the user.
    fn attention(&self, kind: &str, message: &str) {
        let session = self
            .session
            .as_ref()
            .map(|s| s.id.as_str())
            .or(self.usage_session_id.as_deref());
        self.hooks.attention(kind, message, &self.cwd, session);
    }

    fn bind_conversation(&mut self) {
        if let Some(s) = &self.session {
            self.provider.set_conversation(&s.id);
        }
    }

    /// Take over a change of the parent's permission mode, and pass this
    /// agent's on to its own subagents.
    pub(crate) fn sync_mode(&mut self) {
        use std::sync::atomic::Ordering::SeqCst;
        if let Some((parent, cap)) = &self.mode_link.parent {
            let parent = crate::permissions::Mode::from_code(parent.load(SeqCst));
            self.permission_mode = parent.stricter(*cap);
        }
        self.mode_link
            .own
            .store(self.permission_mode.code(), SeqCst);
    }

    /// A turn without a new message, for what subagents reported since the
    /// last one: the step loop puts that into the conversation first.
    pub async fn report_turn(
        &mut self,
        ui: &mut dyn Ui,
        cancel: CancellationToken,
    ) -> Result<TurnEnd> {
        self.bind_conversation();
        self.drive(ui, cancel, false).await
    }

    /// Run one user turn to completion (or cancellation).
    pub async fn turn(
        &mut self,
        input: Item,
        ui: &mut dyn Ui,
        cancel: CancellationToken,
    ) -> Result<TurnEnd> {
        self.bind_conversation();
        self.taint.begin_user_turn();
        if crate::profiles::is_ci() {
            // A CI checkout is attacker-controlled by contract. Latch before
            // the first tool or instruction file is read; an empty ingest
            // still records the label in the provenance index.
            let checkout = self.cwd.to_string_lossy().into_owned();
            self.taint.ingest(
                "[untrusted-checkout]",
                vec![crate::taint::Label::File(checkout)],
                "",
            );
        }
        let Some(input) = self.extension_prompt(input, ui).await else {
            return Ok(TurnEnd::Done);
        };
        self.push_counted(input);
        ui.accepted();
        let naming = self.start_naming();
        let end = self.drive(ui, cancel, false).await;
        self.finish_naming(naming, matches!(end, Ok(TurnEnd::Done)))
            .await;
        end
    }

    /// Run extensions' `user_prompt` handlers: they may block the prompt
    /// (None), rewrite its text, or add context before it.
    async fn extension_prompt(&mut self, mut input: Item, ui: &mut dyn Ui) -> Option<Item> {
        let Some(ext) = self.hooks.extensions().cloned() else {
            return Some(input);
        };
        let Item::User { text, .. } = &mut input else {
            return Some(input);
        };
        let edit = ext.user_prompt(text).await;
        if let Some(msg) = edit.blocked {
            ui.notice(&msg);
            return None;
        }
        if let Some(prompt) = edit.prompt {
            *text = prompt;
        }
        for context in edit.context {
            ui.notice(context.lines().next().unwrap_or(""));
            self.push_counted(Item::user(context));
        }
        Some(input)
    }

    /// Continue an interrupted or cut-off response. No user message is added.
    pub async fn continue_turn(
        &mut self,
        ui: &mut dyn Ui,
        cancel: CancellationToken,
    ) -> Result<TurnEnd> {
        anyhow::ensure!(!self.items.is_empty(), "Nothing to continue.");
        self.bind_conversation();
        self.drive(ui, cancel, true).await
    }

    /// Go on with a turn that stopped at a safe point for its frontend
    /// ([`Ui::next_turn_waits`]). The model is not told.
    pub(crate) async fn pick_up_turn(
        &mut self,
        ui: &mut dyn Ui,
        cancel: CancellationToken,
    ) -> Result<TurnEnd> {
        self.bind_conversation();
        self.drive(ui, cancel, false).await
    }

    /// Whether the session model cannot read images (see `tools::image::VISION`).
    fn text_only(&self) -> bool {
        !crate::tools::image::reads_images(self.provider.as_ref())
    }

    /// The tools offered on the next request: `vision` replaces `view_image`
    /// for a text-only model.
    fn advertised(&self) -> Vec<crate::types::ToolSpec> {
        let hidden = if self.text_only() {
            "view_image"
        } else {
            crate::tools::image::VISION
        };
        let mut specs = self.tools.advertised();
        specs.retain(|s| s.name != hidden);
        specs
    }

    /// Follow the provider's context window once it knows more (a listing
    /// fetched during a request); `NYQ_CONTEXT_WINDOW` still wins.
    pub(crate) fn refresh_context_window(&mut self) {
        if self.context_window == 0 {
            return; // compaction off (tests, or NYQ_CONTEXT_WINDOW=0)
        }
        // Only a window the provider reports: no report keeps what was set.
        let Some(reported) = self.provider.context_window() else {
            return;
        };
        let w = crate::config::context_window_for(self.provider.name(), Some(reported));
        if w > 0 && w != self.context_window {
            crate::trace::log("provider", || {
                format!("context window {} -> {w}", self.context_window)
            });
            self.set_context_window(w);
        }
    }

    /// Start a fresh conversation (keeps provider, tools and grants).
    pub fn reset(&mut self, session: Option<Session>) {
        self.items.clear();
        self.session = session;
        self.usage = Usage::default();
        self.stats = Default::default();
        self.context_tokens = 0;
        self.context_estimated = false;
        self.compaction.clear();
        self.compaction.image_limits.clear();
        self.submitted = 0;
        self.undo = Default::default();
        crate::tools::workset::lock(&self.workset).clear();
        self.tools.file_ledger().clear();
    }

    /// Drop the transcript in place: same session id, model, sandbox and rules.
    pub fn clear_context(&mut self) -> Result<()> {
        let artifact = self.session.as_ref().and_then(|session| {
            session
                .path
                .parent()
                .and_then(|dir| dir.parent())
                .map(|home| (home.to_path_buf(), session.id.clone()))
        });
        if let Some(session) = &mut self.session {
            session.clear_transcript()?;
        }
        if let Some((home, id)) = artifact {
            crate::tools::artifacts::remove_session(&home, &id);
        }
        self.items.clear();
        self.usage = Usage::default();
        let stats_id = std::mem::take(&mut self.stats.id);
        self.stats = Default::default();
        self.stats.id = stats_id;
        self.context_tokens = 0;
        self.context_estimated = false;
        self.compaction.clear();
        self.compaction.image_limits.clear();
        self.submitted = 0;
        self.undo = Default::default();
        self.tools.file_ledger().clear();
        self.allowed.clear();
        crate::tools::workset::lock(&self.workset).clear();
        Ok(())
    }

    /// Ask the model for a short title. The request is not stored in the transcript.
    pub async fn suggest_title(&mut self, cancel: &CancellationToken) -> Result<String> {
        anyhow::ensure!(!self.items.is_empty(), "Nothing to name yet.");
        if cancel.is_cancelled() {
            anyhow::bail!("Interrupted.");
        }
        self.bind_conversation();
        let items = [Item::user(format!(
            "{}\n\n{TITLE_PROMPT}",
            title_source(&self.items)
        ))];
        // The connection's own model for titles, when it names one.
        let small = self.provider.connection().and_then(|c| c.title_model);
        let titles = small.map(|model| {
            let mut provider = self.provider.fork();
            provider.set_model(model);
            provider.set_effort(None);
            provider
        });
        let asked = titles.as_deref().unwrap_or(self.provider.as_ref());
        let specs = [];
        let req = Request {
            system: "",
            items: &items,
            tools: &specs,
        };
        let mut ignore = |_: StreamEvent| {};
        let started = std::time::Instant::now();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => anyhow::bail!("Interrupted."),
            r = crate::provider::stream_with_retry(asked, req, &mut ignore) => r?,
        };
        self.stats.api_time += started.elapsed();
        // Usage is recorded under the model that was asked.
        let own = titles.map(|t| std::mem::replace(&mut self.provider, t));
        self.record_usage(response.usage);
        if let Some(own) = own {
            self.provider = own;
        }
        let raw: String = response
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Assistant { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        crate::session::generated_title(&raw)
    }

    /// After loading a transcript, estimate its size until the provider reports usage.
    pub(crate) fn adopt_transcript(&mut self) {
        if let Some(session) = &self.session {
            match self.stats.restore(session, self.permissions.path.parent()) {
                Ok(usage) => self.usage = usage,
                Err(e) => crate::ui::error(&format!("could not restore session stats: {e:#}")),
            }
        }

        self.compaction.clear();
        self.context_estimated = true;
        self.context_tokens = self.estimate_request();
        self.submitted = self.items.len();
        self.restore_workset();
        // Results come back from the transcript with their labels; files
        // written from untrusted content come from the saved ledger.
        if let Some(s) = &self.session {
            self.taint.restore(&s.saved_taint());
        }
        // Resume is not complete until the visible transcript has been
        // ingested and reconciled. Tool dispatch does this before each
        // decision, but compaction can run before the first tool call, so it
        // must already see the restored provenance here.
        {
            let projected = compact::project(&self.items, &self.compaction);
            self.taint
                .sync_with_mcp(projected.as_ref(), &self.cwd, self.tools.mcp_origins());
            self.taint.reconcile_context(projected.as_ref());
        }
    }

    /// Restore the working set and intent log saved with the session.
    fn restore_workset(&mut self) {
        let Some(s) = &self.session else { return };
        let mut ws = crate::tools::workset::lock(&self.workset);
        if let Some(state) = s.saved_workset() {
            ws.restore_files(state, &self.cwd);
        }
        let intents = s
            .saved_intents()
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
        ws.restore_intents(intents);
    }

    pub(crate) fn push_counted(&mut self, mut item: Item) {
        // A text-only model gets attached images as files for `vision`.
        if let Item::User { text, images, .. } = &mut item {
            if !images.is_empty() && self.text_only() {
                let key = crate::tools::artifacts::session_key(
                    self.session.as_ref().map(|s| s.id.as_str()),
                );
                let note = crate::tools::image::park_images(&crate::config::home(), &key, images);
                text.push_str(&format!("\n\n{note}"));
                images.clear();
            }
        }
        if !self.context_estimated {
            self.context_tokens = self.context_tokens.saturating_add(self.item_tokens(&item));
        }
        self.push(item);
    }
}

/// Messages a title is made from, and the most of them in bytes.
const TITLE_MESSAGES: usize = 12;
const TITLE_BYTES: usize = 4096;

/// The newest messages, oldest first; what does not fit is cut from the
/// older end.
fn title_source(items: &[Item]) -> String {
    let mut newest: Vec<String> = Vec::new();
    let mut room = TITLE_BYTES;
    let messages = items.iter().rev().filter_map(|item| match item {
        Item::Assistant { text } if !text.trim().is_empty() => Some(("Assistant", text.trim())),
        Item::Compaction { summary } => Some(("Summary of earlier messages", summary.trim())),
        item => carry::prompt_text(item).map(|text| ("User", text)),
    });
    for (who, text) in messages.take(TITLE_MESSAGES) {
        let mut line = format!("{who}: {text}");
        let mut end = line.len().min(room);
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        room -= end;
        newest.push(line);
        if room == 0 {
            break;
        }
    }
    newest.reverse();
    newest.join("\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::test_support::*;
    use crate::provider::EventSink;
    use crate::types::Response;

    #[test]
    fn sessions_save_and_restore_model_settings() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = agent(Response::default(), None);
        a.session = Some(Session::create(dir.path(), dir.path(), "fake").unwrap());
        a.push(Item::user("hi"));
        let id = a.session.as_ref().unwrap().id.clone();
        let meta = crate::session::find(dir.path(), &id, dir.path()).unwrap();
        let saved = meta.prefs.clone().unwrap();
        assert_eq!(
            (saved.provider.as_str(), saved.model.as_str(), saved.fast),
            ("fake", "fake", false)
        );

        let prefs = crate::session::Prefs {
            provider: "ollama".into(),
            model: "llama3".into(),
            ..Default::default()
        };
        crate::commands::restore_prefs(dir.path(), &mut a, Some(&prefs));
        assert_eq!(
            (a.provider.name(), a.provider.model()),
            ("ollama", "llama3")
        );
        a.sync_prefs();
        drop(a);
        let meta = crate::session::find(dir.path(), &id, dir.path()).unwrap();
        assert_eq!(meta.prefs, Some(prefs));
        // An unusable provider keeps the current model.
        let mut b = agent(Response::default(), None);
        let bad = crate::session::Prefs {
            provider: "nope".into(),
            model: "x".into(),
            ..Default::default()
        };
        crate::commands::restore_prefs(dir.path(), &mut b, Some(&bad));
        assert_eq!(b.provider.name(), "fake");
    }

    #[test]
    fn reset_drops_the_undo_log() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(Response::default(), None);
        agent.cwd = dir.path().to_path_buf();
        std::fs::write(dir.path().join("f.txt"), "a").unwrap();
        agent.undo.snapshot(
            &agent.cwd,
            crate::sandbox::Mode::WorkspaceWrite,
            &[std::path::PathBuf::from("f.txt")],
        );
        assert_eq!(agent.undo.len(), 1);
        agent.context_estimated = true;
        agent.context_tokens = 40;
        agent.reset(None);
        assert!(agent.undo.is_empty());
        assert!(!agent.context_estimated);
        assert_eq!(agent.context_tokens, 0);

        agent.system = "abcd".into();
        agent.items = vec![Item::user("abcd")];
        agent.adopt_transcript();
        assert!(agent.context_estimated);
        assert_eq!(agent.context_tokens, 2);
        agent.set_context_window(1000);
        assert_eq!(agent.context_window, 1000);
    }

    #[test]
    fn push_keeps_the_item_when_the_session_cannot_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("not-a-directory");
        std::fs::write(&blocker, "x").unwrap();
        let mut agent = agent(Response::default(), None);
        agent.session = Some(Session::create(&blocker, std::path::Path::new("."), "m").unwrap());
        agent.items.clear();
        agent.push(Item::user("hello"));
        assert_eq!(agent.items, vec![Item::user("hello")]);
    }

    #[tokio::test]
    async fn continue_and_rename_do_not_store_a_new_user_message() {
        struct Script {
            text: String,
            saw: std::sync::Arc<std::sync::Mutex<String>>,
        }
        #[async_trait::async_trait]
        impl Provider for Script {
            fn name(&self) -> &str {
                "fake"
            }
            fn model(&self) -> &str {
                "fake"
            }
            fn set_model(&mut self, _: String) {}
            fn fork(&self) -> Box<dyn Provider> {
                unimplemented!()
            }
            async fn stream(&self, req: Request<'_>, _: EventSink<'_>) -> Result<Response> {
                // The system prompt stays as it was: the note is a message.
                assert!(!req.system.contains("Continue from where"));
                if let Some(Item::User { text, .. }) = req.items.last() {
                    *self.saw.lock().unwrap() = text.clone();
                }
                Ok(Response {
                    truncated: false,
                    items: vec![Item::Assistant {
                        text: self.text.clone(),
                    }],
                    usage: None,
                })
            }
        }
        let saw = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let mut agent = agent(Response::default(), None);
        agent.provider = Box::new(Script {
            text: "rest of the answer".into(),
            saw: saw.clone(),
        });
        agent.items = vec![Item::Assistant {
            text: "partial".into(),
        }];
        agent.system = "system".into();
        agent
            .continue_turn(&mut QuietUi, CancellationToken::new())
            .await
            .unwrap();
        assert!(saw
            .lock()
            .unwrap()
            .contains("Continue from where you stopped"));
        assert_eq!(agent.items.len(), 2);
        assert!(matches!(&agent.items[0], Item::Assistant { text } if text == "partial"));
        assert!(agent
            .items
            .iter()
            .all(|item| !matches!(item, Item::User { .. })));

        agent.items.clear();
        assert!(agent
            .continue_turn(&mut QuietUi, CancellationToken::new())
            .await
            .is_err());

        agent.provider = Box::new(Script {
            text: "\"Fix the parser bug.\"".into(),
            saw,
        });
        agent.items = vec![Item::user("the parser fails on quotes")];
        let before = agent.items.clone();
        let source = title_source(&agent.items);
        assert_eq!(source, "User: the parser fails on quotes");
        let title = agent
            .suggest_title(&CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(title, "Fix the parser bug");
        assert_eq!(agent.items, before);
    }

    #[test]
    fn a_title_is_made_from_the_newest_messages() {
        let items: Vec<Item> = (0..20)
            .map(|i| Item::user(format!("message {i}")))
            .collect();
        let source = title_source(&items);
        assert!(source.starts_with("User: message 8\n\n"), "{source}");
        assert!(source.ends_with("User: message 19"));
        let long = [Item::user("old"), Item::user("é".repeat(5000))];
        let source = title_source(&long);
        assert!(source.len() <= TITLE_BYTES && !source.contains("old"));
    }

    #[tokio::test]
    async fn clear_context_keeps_the_session_and_drops_the_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let mut agent = agent(Response::default(), None);
        agent.cwd = dir.path().to_path_buf();
        agent.session = Some(Session::create(dir.path(), &agent.cwd, "m").unwrap());
        agent.items.clear();
        agent.push(Item::user("hello"));
        agent.allowed.insert("bash:ls".into());
        let id = agent.session.as_ref().unwrap().id.clone();
        agent.stats.turns = 4;
        agent.stats.tools.insert("bash".into(), 2);
        let stats_id = agent.stats.id.clone();
        agent.clear_context().unwrap();
        assert_eq!(agent.session.as_ref().unwrap().id, id);
        assert_eq!(agent.stats.id, stats_id);
        assert_eq!(agent.stats.turns, 0);
        assert!(agent.stats.tools.is_empty());
        assert!(agent.items.is_empty());
        assert!(agent.allowed.is_empty());
        assert!(agent.undo.is_empty());
        let cwd = agent.cwd.clone();
        drop(agent.session.take());
        let (_, _, items) = crate::session::load(dir.path(), &id, &cwd).unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn prompt_hooks_add_context_or_block() {
        let mut agent = calling_agent(
            &std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            0,
        );
        agent.hooks = hooks_with(crate::hooks::Event::UserPromptSubmit, "echo branch: main");
        let live = CancellationToken::new();
        assert_eq!(
            crate::hooks::prompt_submit(&mut agent, "hi", &live).await,
            None
        );
        assert!(
            matches!(agent.items.last(), Some(Item::User { text, .. }) if text.ends_with("branch: main"))
        );
        agent.hooks = hooks_with(
            crate::hooks::Event::UserPromptSubmit,
            r#"echo '{"decision":"block","reason":"no"}'"#,
        );
        let n = agent.items.len();
        let msg = crate::hooks::prompt_submit(&mut agent, "hi", &live)
            .await
            .unwrap();
        assert!(msg.contains("no"), "{msg}");
        assert_eq!(agent.items.len(), n);
    }

    #[test]
    fn a_text_only_model_gets_vision_and_parked_images() {
        struct TextOnly;
        #[async_trait::async_trait]
        impl Provider for TextOnly {
            fn name(&self) -> &str {
                "textonly-test"
            }
            fn model(&self) -> &str {
                "t1"
            }
            fn set_model(&mut self, _: String) {}
            fn fork(&self) -> Box<dyn Provider> {
                Box::new(TextOnly)
            }
            async fn stream(&self, _: Request<'_>, _: EventSink<'_>) -> Result<Response> {
                anyhow::bail!("unused")
            }
        }
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let doc = serde_json::json!({"textonly-test": {"models": {"t1": {"modalities": {"input": ["text"], "output": ["text"]}}}}});
        std::fs::write(home.path().join("models.json"), doc.to_string()).unwrap();
        let old = std::env::var_os("NYQ_HOME");
        std::env::set_var("NYQ_HOME", home.path());
        let mut subject = agent(Response::default(), None);
        subject.tools = Registry::builtin();
        let names: Vec<String> = subject.advertised().into_iter().map(|s| s.name).collect();
        assert!(
            !names.contains(&"vision".to_string()) && names.contains(&"view_image".to_string())
        );

        let mut agent = subject;
        agent.provider = Box::new(TextOnly);
        let names: Vec<String> = agent.advertised().into_iter().map(|s| s.name).collect();
        assert!(
            names.contains(&"vision".to_string()) && !names.contains(&"view_image".to_string())
        );
        let png = crate::types::Image {
            media_type: "image/png".into(),
            data: "iVBORw0KGgo=".into(),
        };
        agent.push_counted(Item::User {
            text: "look".into(),
            images: vec![png],
            labels: Vec::new(),
        });
        match old {
            Some(v) => std::env::set_var("NYQ_HOME", v),
            None => std::env::remove_var("NYQ_HOME"),
        }
        let Some(Item::User { text, images, .. }) = agent.items.last() else {
            panic!()
        };
        assert!(
            images.is_empty() && text.starts_with("look\n\n[Image(s) attached: "),
            "{text}"
        );
    }
}
