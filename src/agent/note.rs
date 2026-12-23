//! Notes on the session's state: permission mode, working set, task, MCP
//! instructions. They go at the end of a request, on its newest item, not in
//! the system prompt.
//!
//! A note stays on its item in every later request, so requests only ever add
//! to the one before: the provider's prompt cache holds, and so does thinking
//! that is signed over everything before it. The first note says everything;
//! after it a note is sent only when something changed, and says only what.
//! Compaction and pruning take notes out, and the next one starts afresh.
//!
//! Notes are kept beside the transcript, not in it or in the session file.

use std::borrow::Cow;
use std::collections::BTreeMap;

use super::{Agent, ASK_USER};
use crate::tools::workset::View;
use crate::types::Item;

/// The first request of a continued turn.
const CONTINUE_NOTE: &str = "The previous response was interrupted or cut off. Continue from where you stopped. Do not repeat text you already wrote.";

/// The notes in the conversation and what they told the model.
#[derive(Clone, Debug, Default)]
pub(super) struct Notes {
    sent: Vec<Sent>,
    /// The state the model knows; None before the first note, and whenever
    /// one it was built on is gone.
    told: Option<Told>,
    /// Servers whose instructions a note in the conversation shows.
    pub(super) mcp: BTreeMap<String, String>,
}

#[derive(Clone, Debug)]
struct Sent {
    /// The item it belongs to, and that item's fingerprint: a transcript
    /// replaced behind the agent's back no longer matches.
    at: usize,
    mark: u64,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct Told {
    task: String,
    verify: String,
    files: View,
    /// Tokens updates to `files` may still use.
    files_room: u64,
    /// Intents recorded when the note was written.
    intents: u64,
    mcp: BTreeMap<String, String>,
    session: String,
}

fn carries(item: &Item) -> bool {
    matches!(item, Item::User { .. } | Item::ToolResult { .. })
}

impl Notes {
    /// Forget the notes on items from `from` on; the next one says everything.
    pub(super) fn cut(&mut self, from: usize) {
        self.sent.retain(|n| n.at < from);
        self.told = None;
    }

    /// Forget notes whose item is gone or was replaced.
    fn follow(&mut self, items: &[Item]) {
        let before = self.sent.len();
        self.sent.retain(|n| {
            items
                .get(n.at)
                .is_some_and(|i| super::compact::mark(i) == n.mark)
        });
        if self.sent.len() != before {
            self.told = None;
        }
    }

    /// `items` (the start of the transcript, as projected) with their notes.
    fn apply<'a>(&self, items: Cow<'a, [Item]>) -> Cow<'a, [Item]> {
        if !self.sent.iter().any(|n| n.at < items.len()) {
            return items;
        }
        let mut out = items.into_owned();
        // Backwards: a note that is an item of its own moves those after it.
        let mut at = self.sent.len();
        while at > 0 {
            let index = self.sent[at - 1].at;
            let first = self.sent[..at]
                .iter()
                .rposition(|n| n.at != index)
                .map_or(0, |i| i + 1);
            let text: Vec<&str> = self.sent[first..at]
                .iter()
                .map(|n| n.text.as_str())
                .collect();
            at = first;
            let text = text.join("\n\n");
            match out.get_mut(index) {
                Some(Item::User { text: own, .. } | Item::ToolResult { output: own, .. }) => {
                    own.push_str("\n\n");
                    own.push_str(&text);
                }
                Some(_) => out.insert(index + 1, Item::user(text)),
                None => {}
            }
        }
        Cow::Owned(out)
    }

    fn texts(&self) -> impl Iterator<Item = &str> {
        self.sent.iter().map(|n| n.text.as_str())
    }
}

/// `now` when it differs from `was`; a line saying so when it is gone.
fn changed(heading: &str, was: &str, now: &str) -> String {
    match now {
        _ if was == now => String::new(),
        "" => format!("{heading}\nWhat was said about this before no longer applies."),
        _ => now.to_string(),
    }
}

/// Only the lines of `now` that `was` does not have, under its heading.
fn changed_lines(heading: &str, was: &str, now: &str) -> String {
    if was.is_empty() || now.is_empty() {
        return changed(heading, was, now);
    }
    let old: Vec<&str> = was.lines().collect();
    let new: Vec<&str> = now.lines().filter(|l| !old.contains(l)).collect();
    if new.is_empty() {
        return String::new();
    }
    format!("{heading}\n{}", new.join("\n"))
}

impl Agent {
    /// Put a note on the newest item if there is something to tell. It is
    /// part of every request from now on. `resuming`: the turn continues a
    /// reply that was cut off.
    pub(super) fn update_note(&mut self, resuming: bool) {
        self.compaction.notes.follow(&self.items);
        let Some(last) = self.items.last() else {
            return;
        };
        if !carries(last) && !resuming {
            return;
        }
        let mark = super::compact::mark(last);
        let (mut text, told) = self.compose_note(self.compaction.notes.told.as_ref());
        if resuming {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(CONTINUE_NOTE);
        }
        let notes = &mut self.compaction.notes;
        notes
            .mcp
            .extend(told.mcp.iter().map(|(k, v)| (k.clone(), v.clone())));
        notes.told = Some(told);
        if !text.is_empty() {
            let text = crate::tools::redact::scrub(&text).into_owned();
            let at = self.items.len() - 1;
            notes.sent.push(Sent { at, mark, text });
        }
    }

    /// `items`, the start of the projected transcript, as requests send them:
    /// with the notes written so far.
    pub(super) fn with_notes<'a>(&self, items: Cow<'a, [Item]>) -> Cow<'a, [Item]> {
        self.compaction.notes.apply(items)
    }

    /// Estimated size of the notes in the conversation.
    pub(super) fn note_tokens(&self) -> u64 {
        let e = self.estimator();
        self.compaction.notes.texts().map(|t| e.text(t)).sum()
    }

    /// Everything a first note says.
    #[cfg(test)]
    pub(super) fn trailing_note(&self) -> String {
        self.compose_note(None).0
    }

    /// The note for a model that knows `told`, and what it knows after it.
    /// Each section appears at most once, in this order: the task and its
    /// budget, the latest verify state, the working set, the recent intents,
    /// MCP server instructions, then the session state.
    fn compose_note(&self, told: Option<&Told>) -> (String, Told) {
        let settings = crate::settings::current();
        let (task, verify) = self.task_note_sections();
        let budgets = crate::tools::workset::Budgets::from_settings(self.context_window);
        // Rendered from disk now.
        let ws = crate::tools::workset::lock(&self.workset);
        let files = if settings.workset.enabled {
            ws.view(&budgets)
        } else {
            View::default()
        };
        let mcp = self.tools.mcp_notes();
        let mut now = Told {
            session: self.session_notes(!files.is_empty()),
            task,
            verify,
            files,
            files_room: budgets.max_tokens,
            intents: ws.intents_recorded(),
            mcp,
        };
        let show = settings.intents.show;
        let sections = match told {
            None => [
                now.task.clone(),
                now.verify.clone(),
                now.files.render(),
                ws.render_intents(show),
                crate::tools::mcp_search::notes_section(&now.mcp).unwrap_or_default(),
                now.session.clone(),
            ],
            Some(told) => {
                now.files_room = told.files_room;
                let new_intents = now.intents.saturating_sub(told.intents) as usize;
                [
                    changed_lines("[Task]", &told.task, &now.task),
                    changed("[Verify]", &told.verify, &now.verify),
                    now.files.update(&told.files, &mut now.files_room),
                    ws.render_intents(show.min(new_intents)),
                    mcp_changes(&told.mcp, &now.mcp),
                    changed("[Session state]", &told.session, &now.session),
                ]
            }
        };
        let text = sections
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        (text, now)
    }

    /// The session's current state: permission mode, question UI, background
    /// processes.
    fn session_notes(&self, workset_shown: bool) -> String {
        let mode = self.permission_mode;
        let mut notes = vec![format!(
            "- Permission mode: {} ({}). A call the user or a rule denies must not be retried as is.",
            mode.as_str(),
            mode.summary()
        )];
        // The root agent of a session without ask_user_question: print mode
        // or an editor. Subagents have their own instructions.
        if self.usage_session_id.is_none() && self.tools.get(ASK_USER).is_none() {
            notes.push(
                "- There is no question UI: do not stop mid-task to wait for answers. If you are blocked, \
                 finish with a short description of the blocker and the options."
                    .into(),
            );
        }
        if let Some(session) = &self.session {
            let roster = crate::subagents::roster(&crate::subagents::store_dir(&session.path));
            notes.extend((!roster.is_empty()).then_some(roster));
        }
        let procs = crate::tools::background::context_lines();
        if !procs.is_empty() {
            notes.push(format!(
                "- Background processes (reuse a matching running server instead of starting a duplicate; \
                 ended ones are no longer running):\n{}",
                procs.join("\n")
            ));
        }
        if workset_shown {
            notes.push(
                "- Working-set files are read from disk at request time. A file is shown again, or as a \
                 diff, only when it changed: the newest text is the current state, and earlier \
                 `read_file` output for these paths may be stale."
                    .into(),
            );
        }
        format!("[Session state]\n{}", notes.join("\n"))
    }
}

/// Instructions of servers that connected or changed them since `was`.
fn mcp_changes(was: &BTreeMap<String, String>, now: &BTreeMap<String, String>) -> String {
    let new = now
        .iter()
        .filter(|(server, note)| was.get(*server) != Some(*note))
        .map(|(server, note)| (server.clone(), note.clone()))
        .collect();
    let mut out = crate::tools::mcp_search::notes_section(&new).unwrap_or_default();
    let gone: Vec<&str> = was
        .keys()
        .filter(|server| !now.contains_key(*server))
        .map(String::as_str)
        .collect();
    if !gone.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(&format!(
            "[MCP] The instructions of these servers no longer apply: {}",
            gone.join(", ")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use crate::agent::test_support::*;
    use crate::agent::AskUserTool;
    use crate::types::Response;

    #[test]
    fn session_notes_describe_mode_and_question_ui() {
        let mut agent = agent(Response::default(), None);
        agent.permission_mode = crate::permissions::Mode::Ask;
        let notes = agent.trailing_note();
        assert!(notes.contains("Permission mode: ask"), "{notes}");
        assert!(notes.contains("no question UI"), "{notes}");
        agent.tools.add(Box::new(AskUserTool));
        assert!(!agent.trailing_note().contains("no question UI"));
    }

    #[test]
    fn note_renders_workset_from_disk_and_keeps_the_transcript() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.rs"), "fn a() { v1 }\n").unwrap();
        let mut agent = agent(Response::default(), None);
        agent.cwd = tmp.path().to_path_buf();
        {
            let mut ws = crate::tools::workset::lock(&agent.workset);
            ws.open(
                tmp.path(),
                tmp.path().join("a.rs"),
                crate::tools::workset::Mode::Focused,
            );
            ws.record_intent("opened a.rs", "to edit it", "make the change");
        }
        let stored = agent.items.clone();
        agent.update_note(false);
        let sent = agent.with_notes(agent.items.as_slice().into()).into_owned();
        // The stored transcript is untouched; the note is send-only.
        assert_eq!(agent.items, stored);
        let crate::types::Item::User { text, .. } = &sent[sent.len() - 1] else {
            panic!("last item should be a user message");
        };
        assert!(text.contains("[Working set]"), "{text}");
        assert!(text.contains("a.rs (focused)"), "{text}");
        assert!(text.contains("fn a() { v1 }"), "{text}");
        assert!(text.contains("[Recent intents]"), "{text}");
        assert!(text.contains("did: opened a.rs"), "{text}");
        assert!(text.contains("read from disk at request time"), "{text}");
        assert!(!serde_json::to_string(&stored)
            .unwrap()
            .contains("[Working set]"));

        // A later disk write shows up in the next note without any read call.
        std::fs::write(tmp.path().join("a.rs"), "fn a() { v2 }\n").unwrap();
        let note = agent.trailing_note();
        assert!(note.contains("fn a() { v2 }"), "{note}");
        assert!(!note.contains("v1"), "{note}");
    }

    // Requests as a provider that signs thinking over its prefix sees them:
    // a stub records each one, and `Provider` checks them on its own, from
    // the recorded JSON only.

    use serde_json::{json, Value};
    use tokio::sync::mpsc::UnboundedReceiver;
    use tokio_util::sync::CancellationToken;

    use crate::agent::{Agent, Ui};
    use crate::provider::anthropic::AnthropicProvider;
    use crate::provider::sse::tests::{events, server};
    use crate::types::{Item, StreamEvent};

    /// A reply: thinking signed `sign`, then a call of the `probe` tool or text.
    /// Without usage, so nothing looks up a price in the user's own files.
    fn answer(sign: &str, call: Option<&str>) -> (u16, String) {
        let block = match call {
            Some(id) => json!({"type": "tool_use", "id": id, "name": "probe", "input": {}}),
            None => json!({"type": "text", "text": ""}),
        };
        let delta = match call {
            Some(_) => json!({"type": "input_json_delta", "partial_json": "{}"}),
            None => json!({"type": "text_delta", "text": format!("answer {sign}")}),
        };
        let body = events(&[
            json!({"type": "message_start", "message": {}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": sign}}),
            json!({"type": "content_block_start", "index": 1, "content_block": block}),
            json!({"type": "content_block_delta", "index": 1, "delta": delta}),
            json!({"type": "message_delta", "delta": {"stop_reason": if call.is_some() { "tool_use" } else { "end_turn" }}}),
            json!({"type": "message_stop"}),
        ]);
        (200, body)
    }

    /// `(role, block)` for everything in a request, without cache markers.
    fn blocks(request: &Value) -> Vec<(String, Value)> {
        let mut out = Vec::new();
        for m in request["messages"].as_array().unwrap() {
            for block in m["content"].as_array().unwrap() {
                let mut block = block.clone();
                block.as_object_mut().unwrap().remove("cache_control");
                out.push((m["role"].as_str().unwrap().to_string(), block));
            }
        }
        out
    }

    fn signature(block: &Value) -> Option<&str> {
        block["signature"].as_str()
    }

    /// The requests so far, each with the signature its reply carried.
    struct Provider {
        requests: UnboundedReceiver<String>,
        seen: Vec<(Value, String)>,
    }

    impl Provider {
        /// The next request, answered with thinking signed `sign`. Every
        /// thinking block in it must follow exactly what it was produced after.
        fn next(&mut self, sign: &str) -> Value {
            let raw = self.requests.try_recv().expect("a request");
            let request: Value =
                serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap();
            let all = blocks(&request);
            let content = |of: &[(String, Value)]| -> Vec<(String, Value)> {
                let plain = of.iter().filter(|(_, b)| signature(b).is_none());
                plain.cloned().collect()
            };
            let mut previous: Option<&str> = None;
            for (i, (_, block)) in all.iter().enumerate() {
                let Some(sign) = signature(block) else {
                    continue;
                };
                let (origin, _) = self
                    .seen
                    .iter()
                    .find(|(_, s)| s == sign)
                    .unwrap_or_else(|| panic!("{sign} was never produced"));
                assert_eq!(origin["tools"], request["tools"], "tools before {sign}");
                assert_eq!(
                    origin["system"][0]["text"], request["system"][0]["text"],
                    "system prompt before {sign}"
                );
                let before = blocks(origin);
                assert_eq!(content(&before), content(&all[..i]), "before {sign}");
                if previous.is_some() {
                    let last = before.iter().rev().find_map(|(_, b)| signature(b));
                    assert_eq!(last, previous, "thinking before {sign}");
                }
                previous = Some(sign);
            }
            self.seen.push((request.clone(), sign.to_string()));
            request
        }

        /// The next request, which must only add to the one before it.
        fn extends(&mut self, sign: &str) -> Value {
            let before = self.seen.last().unwrap().0.clone();
            let request = self.next(sign);
            assert_eq!(before["system"], request["system"]);
            assert_eq!(before["tools"], request["tools"]);
            let (before, now) = (blocks(&before), blocks(&request));
            assert!(now.len() > before.len());
            assert_eq!(before, now[..before.len()], "an earlier message changed");
            request
        }
    }

    fn signs(request: &Value) -> Vec<String> {
        let all = blocks(request);
        let signs = all.iter().filter_map(|(_, b)| signature(b));
        signs.map(str::to_string).collect()
    }

    fn newest(request: &Value) -> String {
        blocks(request).last().unwrap().1.to_string()
    }

    /// Sends `message` after the first tool call.
    #[derive(Default)]
    struct Steers {
        message: Option<&'static str>,
        calls: usize,
    }

    #[async_trait::async_trait]
    impl Ui for Steers {
        fn stream(&mut self, _: &StreamEvent) {}
        fn end_message(&mut self) {}
        fn tool_start(&mut self, _: &str, _: &str) {
            self.calls += 1;
        }
        fn tool_end(&mut self, _: &str, _: &crate::tools::ToolOutput) {}
        async fn approve(
            &mut self,
            _: &crate::agent::ApprovalRequest<'_>,
        ) -> crate::agent::Approval {
            crate::agent::Approval::Yes
        }
        fn take_steering(&mut self) -> Vec<Item> {
            // After the first call, not with the prompt.
            let due = self.calls > 0;
            let message = due.then(|| self.message.take()).flatten();
            message.map(Item::user).into_iter().collect()
        }
    }

    async fn conversation(
        dir: &std::path::Path,
        model: &str,
        replies: Vec<(u16, String)>,
    ) -> (Agent, Provider, tokio::task::JoinHandle<()>) {
        own_instance();
        let (url, requests, task) = server(replies).await;
        let mut agent = agent(Response::default(), None);
        agent.items.clear();
        agent.submitted = 0;
        agent.context_window = 400_000;
        agent.context_tokens = 0;
        agent.cwd = dir.to_path_buf();
        agent.session =
            Some(crate::session::Session::create(&dir.join("sessions"), dir, model).unwrap());
        let mut provider =
            AnthropicProvider::new("stub".into(), url, Some("k".into()), model.into());
        provider.think_by_default = true;
        agent.provider = Box::new(provider);
        let (tool, _) = probe("probe", read_effects, false);
        agent.tools.add(Box::new(tool));
        let provider = Provider {
            requests,
            seen: Vec::new(),
        };
        (agent, provider, task)
    }

    async fn turn(agent: &mut Agent, text: &str, ui: &mut Steers) {
        agent
            .turn(Item::user(text), ui, CancellationToken::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn requests_only_add_to_the_ones_before_them() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, mut stub, task) = conversation(
            tmp.path(),
            "claude-opus-5-6",
            vec![
                answer("n1", Some("t1")),
                answer("n2", Some("t2")),
                answer("n3", None),
                answer("n4", None),
                answer("n5", Some("t5")),
                answer("n6", None),
                answer("n7", None),
                answer("n8", None),
                answer("n9", None),
                answer("n10", None),
            ],
        )
        .await;
        let quiet = &mut Steers::default();

        // Two rounds of tool calls, with a message from the user in between.
        let mut steers = Steers {
            message: Some("also check b"),
            calls: 0,
        };
        turn(&mut agent, "one", &mut steers).await;
        let first = stub.next("n1");
        assert!(newest(&first).contains("[Session state]"));
        let second = stub.extends("n2");
        assert_eq!(signs(&second), ["n1"]);
        assert!(newest(&second).contains("also check b"));
        // Nothing changed: no note.
        assert!(!newest(&second).contains("[Session state]"));
        assert_eq!(signs(&stub.extends("n3")), ["n1", "n2"]);

        // Another permission mode, told once.
        agent.permission_mode = crate::permissions::Mode::Ask;
        turn(&mut agent, "two", quiet).await;
        let request = stub.extends("n4");
        assert_eq!(signs(&request), ["n1", "n2", "n3"]);
        assert!(newest(&request).contains("Permission mode: ask"));

        // An MCP server connects: the tools differ, so its thinking is left
        // out once, and requests add to that one from there on.
        let live = crate::tools::LiveTools::default();
        agent.tools.attach(live.clone());
        live.set_note("wiki", Some("Search before asking.".into()));
        live.push(Box::new(|tools| {
            tools.add(Box::new(CountTool(Default::default())))
        }));
        turn(&mut agent, "three", quiet).await;
        let request = stub.next("n5");
        assert!(signs(&request).is_empty());
        assert_eq!(request["system"], first["system"]);
        assert!(newest(&request).contains("Search before asking."));
        let request = stub.extends("n6");
        assert_eq!(signs(&request), ["n5"]);
        assert_eq!(
            request.to_string().matches("Search before asking.").count(),
            1
        );

        // Compaction replaces what the thinking was about.
        assert!(agent
            .compact(&mut QuietUi, &CancellationToken::new())
            .await
            .unwrap());
        stub.next("n7");
        turn(&mut agent, "four", quiet).await;
        let request = stub.next("n8");
        assert!(signs(&request).is_empty(), "{request}");
        let all = request.to_string();
        assert_eq!(all.matches("[Session state]").count(), 1, "{all}");
        assert!(all.contains("Search before asking."), "{all}");
        turn(&mut agent, "five", quiet).await;
        assert_eq!(signs(&stub.extends("n9")), ["n8"]);

        // Resumed: the notes are not saved, so what followed them stays out.
        let id = agent.session.as_ref().unwrap().id.clone();
        agent.session = None;
        let (session, _, items) =
            crate::session::load(&tmp.path().join("sessions"), &id, tmp.path()).unwrap();
        agent.reset(Some(session));
        agent.items = items;
        agent.adopt_transcript();
        turn(&mut agent, "six", quiet).await;
        assert!(signs(&stub.next("n10")).is_empty());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn a_changed_file_is_sent_as_a_diff_and_pruning_keeps_what_came_before() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut agent, mut stub, task) = conversation(
            tmp.path(),
            "claude-fable-5-1",
            vec![
                answer("w1", None),
                answer("w2", None),
                answer("w3", None),
                answer("w4", None),
            ],
        )
        .await;
        let quiet = &mut Steers::default();
        let file = tmp.path().join("a.txt");
        let text: String = (1..200).map(|n| format!("line number {n}\n")).collect();
        std::fs::write(&file, &text).unwrap();
        turn(&mut agent, "one", quiet).await;
        stub.next("w1");
        crate::tools::workset::lock(&agent.workset).open(
            tmp.path(),
            file.clone(),
            crate::tools::workset::Mode::Focused,
        );
        turn(&mut agent, "two", quiet).await;
        assert!(newest(&stub.extends("w2")).contains("line number 150"));
        std::fs::write(&file, text.replace("line number 7\n", "seven\n")).unwrap();
        turn(&mut agent, "three", quiet).await;
        let request = stub.extends("w3");
        assert_eq!(signs(&request), ["w1", "w2"]);
        let note = newest(&request);
        assert!(note.contains("+seven"), "{note}");
        assert!(!note.contains("line number 150"), "{note}");

        // An older item changes in the request: thinking before it stays.
        agent.compaction.notes.cut(2);
        turn(&mut agent, "four", quiet).await;
        let request = stub.next("w4");
        assert_eq!(signs(&request), ["w1"]);
        assert!(newest(&request).contains("line number 150"));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn refused_thinking_is_left_out_and_the_request_sent_again() {
        let tmp = tempfile::tempdir().unwrap();
        let refusal = json!({"type": "error", "error": {"type": "invalid_request_error",
            "message": "messages.1.content.0: The block is bound to a different conversation"}});
        let (mut agent, mut stub, task) = conversation(
            tmp.path(),
            "claude-opus-5-9-refusing",
            vec![
                answer("r1", None),
                (400, refusal.to_string()),
                answer("r2", None),
                answer("r3", None),
            ],
        )
        .await;
        let quiet = &mut Steers::default();
        turn(&mut agent, "one", quiet).await;
        turn(&mut agent, "two", quiet).await;
        turn(&mut agent, "three", quiet).await;
        stub.next("r1");
        assert_eq!(signs(&stub.next("refused")), ["r1"]);
        assert!(signs(&stub.next("r2")).is_empty());
        // Its idea of the prefix is not nyq's: no more tries.
        assert!(signs(&stub.next("r3")).is_empty());
        task.await.unwrap();
    }
}
