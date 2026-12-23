//! Replies cut off at the output limit. The turn goes on: complete tool calls
//! run, a cut one never does, and a note tells the model what is missing.
//! After [`MAX_CUTS`] cut replies in a row the turn ends with [`OutputLimit`].

use super::Agent;
use crate::provider::Provider;
use crate::types::Item;

/// Cut replies in a row that end the turn.
pub(super) const MAX_CUTS: usize = 3;

/// Follows an answer cut in the middle; [`final_answer`] joins the text on
/// both sides of it.
const CONTINUE_TEXT: &str =
    "[Output limit] Your reply was cut off at the output limit. Continue from exactly \
     where it stopped: do not repeat or summarize what you already wrote.";
const SMALLER_CALLS: &str = "[Output limit] Your reply was cut off at the output limit. Only the tool calls that \
     were complete ran; anything after them did not. Do the rest in smaller steps, for example by writing a \
     large file in parts.";
const CUT_CALL: &str =
    "[Output limit] Your reply was cut off at the output limit in the middle of a tool call, \
     which was not run. Do it in smaller steps, for example by writing a large file in parts.";
const SMALLER_STEP: &str =
    "[Output limit] You used the whole output limit before writing any text or tool call. \
     Take a smaller step now: think briefly, then answer or make one tool call.";

/// The turn ended because its replies kept reaching the output limit.
#[derive(Debug)]
pub struct OutputLimit {
    limit: Option<u64>,
}

impl std::fmt::Display for OutputLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The reply reached {} {MAX_CUTS} times in a row before it was complete, so nyq stopped the turn. \
             Send a message to go on, or ask for a smaller step",
            describe(self.limit)
        )
    }
}

impl std::error::Error for OutputLimit {}

fn describe(limit: Option<u64>) -> String {
    match limit {
        Some(n) => format!("the output limit of {n} tokens"),
        None => "the output limit".into(),
    }
}

/// What was left of a cut reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cut {
    /// These tool calls were complete.
    Calls,
    /// A tool call was cut, and no other was complete.
    Call,
    /// The answer was being written.
    Text,
    Nothing,
}

impl Cut {
    pub(super) fn note(self) -> &'static str {
        match self {
            Cut::Calls => SMALLER_CALLS,
            Cut::Call => CUT_CALL,
            Cut::Text => CONTINUE_TEXT,
            Cut::Nothing => SMALLER_STEP,
        }
    }

    pub(super) fn notice(self, limit: Option<u64>) -> String {
        let asks = match self {
            Cut::Calls | Cut::Call => "to do the rest in smaller steps",
            Cut::Text => "to continue from where it stopped",
            Cut::Nothing => "to take a smaller step",
        };
        format!(
            "The reply reached {} and was cut off. Asking the model {asks}.",
            describe(limit)
        )
    }
}

/// Drop what cannot be used from a cut reply: incomplete tool calls, and
/// reasoning that nothing follows (providers reject it when it is sent back).
pub(super) fn trim(items: &mut Vec<Item>) -> Cut {
    let before = items.len();
    items.retain(|item| match item {
        Item::ToolCall {
            id,
            name,
            arguments,
        } => {
            !id.is_empty()
                && !name.is_empty()
                && serde_json::from_str::<serde_json::Value>(arguments).is_ok_and(|v| v.is_object())
        }
        _ => true,
    });
    let dropped = items.len() < before;
    while matches!(items.last(), Some(Item::Reasoning { .. }))
        || matches!(items.last(), Some(Item::Assistant { text }) if text.trim().is_empty())
    {
        items.pop();
    }
    if items.iter().any(|i| matches!(i, Item::ToolCall { .. })) {
        Cut::Calls
    } else if dropped {
        Cut::Call
    } else if items.is_empty() {
        Cut::Nothing
    } else {
        Cut::Text
    }
}

/// The last answer in `items`, with the parts of a cut one joined.
pub(crate) fn final_answer(items: &[Item]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    // Whether the newest part continues an earlier one.
    let mut joined = true;
    for item in items.iter().rev() {
        match item {
            Item::Assistant { text } if text.trim().is_empty() => {}
            Item::Assistant { text } if joined => {
                parts.push(text);
                joined = false;
            }
            Item::Assistant { .. } => break,
            Item::User { text, .. } if text == CONTINUE_TEXT => joined = true,
            Item::Reasoning { .. } => {}
            _ if parts.is_empty() => {}
            _ => break,
        }
    }
    parts.reverse();
    parts.concat()
}

impl Agent {
    pub(super) fn output_limit(&self) -> OutputLimit {
        OutputLimit {
            limit: self.provider.max_output_tokens(),
        }
    }

    /// The provider at `low` effort, for one smaller step. None when the
    /// model has no `low`, or already runs at it or below.
    pub(super) fn low_effort_provider(&self) -> Option<Box<dyn Provider>> {
        let efforts = self.provider.efforts();
        let low = efforts.iter().position(|e| e == "low")?;
        let current = self
            .provider
            .effort()
            .and_then(|e| efforts.iter().position(|x| x == e));
        if current.is_some_and(|c| c <= low) {
            return None;
        }
        let mut provider = self.provider.fork();
        if let Some(s) = &self.session {
            provider.set_conversation(&s.id);
        }
        provider.set_effort(Some("low".into()));
        Some(provider)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use anyhow::Result;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::agent::test_support::*;
    use crate::provider::EventSink;
    use crate::types::{Request, Response};

    fn cut(items: Vec<Item>) -> Response {
        Response {
            truncated: true,
            ..reply(items)
        }
    }

    fn text(t: &str) -> Item {
        Item::Assistant { text: t.into() }
    }

    fn partial_call() -> Item {
        Item::ToolCall {
            id: "cut".into(),
            name: "mcp__x__go".into(),
            arguments: r#"{"n": 1, "text": "half"#.into(),
        }
    }

    async fn run(agent: &mut Agent) -> (Result<crate::agent::TurnEnd>, Vec<String>) {
        let mut ui = NoticeCatch(Vec::new());
        let end = agent
            .turn(Item::user("go"), &mut ui, CancellationToken::new())
            .await;
        (end, ui.0)
    }

    #[tokio::test]
    async fn a_cut_answer_continues_in_the_same_turn_and_is_joined() {
        let mut agent = scripted(vec![
            cut(vec![text("The answer is for")]),
            reply(vec![text("ty-two.")]),
        ]);
        let (end, notices) = run(&mut agent).await;
        end.unwrap();
        assert!(
            notices[0].contains("cut off. Asking the model to continue"),
            "{notices:?}"
        );
        assert_eq!(final_answer(&agent.items), "The answer is forty-two.");
    }

    #[tokio::test]
    async fn complete_calls_of_a_cut_reply_run_and_cut_ones_do_not() {
        let (tool, _) = probe("mcp__x__go", unknown_effects, false);
        let mut agent = scripted(vec![
            cut(vec![
                call("whole", "mcp__x__go", json!({"n": 7})),
                partial_call(),
            ]),
            cut(vec![partial_call()]),
            reply(vec![text("done")]),
        ]);
        agent.tools.add(Box::new(tool));
        run(&mut agent).await.0.unwrap();
        let calls: Vec<_> = agent
            .items
            .iter()
            .filter_map(|i| match i {
                Item::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, ["whole"]);
        assert_eq!(results(&agent).len(), 1);
        for note in [SMALLER_CALLS, CUT_CALL] {
            assert!(agent.items.contains(&Item::user(note)), "{note}");
        }
    }

    #[tokio::test]
    async fn three_cut_replies_in_a_row_end_the_turn_with_an_error() {
        // A complete reply in between starts the count again.
        let (tool, _) = probe("mcp__x__go", unknown_effects, false);
        let mut agent = scripted(vec![
            cut(vec![text("a")]),
            cut(vec![text("b")]),
            reply(vec![call("1", "mcp__x__go", json!({}))]),
            cut(vec![text("c")]),
            cut(vec![text("d")]),
            cut(vec![text("e"), call("2", "mcp__x__go", json!({}))]),
        ]);
        agent.tools.add(Box::new(tool));
        let (end, _) = run(&mut agent).await;
        assert_eq!(agent.stop_reason(&end), "output_limit");
        let error = end.err().unwrap().to_string();
        assert!(error.contains("3 times in a row"), "{error}");
        assert_eq!(final_answer(&agent.items), "cde");
        assert_eq!(results(&agent).len(), 1);
    }

    /// The effort and raised limit of a request.
    type Sent = (Option<String>, Option<u64>);

    /// Records what each request asks for.
    struct Knobs {
        script: Arc<Mutex<Vec<Response>>>,
        effort: Option<String>,
        limit: Option<u64>,
        seen: Arc<Mutex<Vec<Sent>>>,
        /// Refuse requests that carry a limit.
        strict: bool,
    }

    #[async_trait::async_trait]
    impl Provider for Knobs {
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "fake"
        }
        fn set_model(&mut self, _: String) {}
        fn effort(&self) -> Option<&str> {
            self.effort.as_deref()
        }
        fn set_effort(&mut self, effort: Option<String>) {
            self.effort = effort;
        }
        fn efforts(&self) -> Vec<String> {
            ["minimal", "low", "high"].map(String::from).to_vec()
        }
        fn raise_output_limit(&mut self, on: bool) -> Option<u64> {
            self.limit = on.then_some(65_536);
            self.limit
        }
        fn fork(&self) -> Box<dyn Provider> {
            Box::new(Knobs {
                script: self.script.clone(),
                effort: self.effort.clone(),
                limit: self.limit,
                seen: self.seen.clone(),
                strict: self.strict,
            })
        }
        async fn stream(&self, _: Request<'_>, _: EventSink<'_>) -> Result<Response> {
            self.seen
                .lock()
                .unwrap()
                .push((self.effort.clone(), self.limit));
            if self.strict && self.limit.is_some() {
                return Err(crate::provider::sse::HttpError {
                    status: 400,
                    retry_after: None,
                    plan_quota: false,
                    message: "unknown field".into(),
                }
                .into());
            }
            Ok(self.script.lock().unwrap().remove(0))
        }
    }

    async fn knobs(script: Vec<Response>, effort: &str, strict: bool) -> Vec<Sent> {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut agent = scripted(Vec::new());
        agent.provider = Box::new(Knobs {
            script: Arc::new(Mutex::new(script)),
            effort: Some(effort.into()),
            limit: None,
            seen: seen.clone(),
            strict,
        });
        run(&mut agent).await.0.unwrap();
        assert_eq!(agent.provider.effort(), Some(effort));
        assert_eq!(agent.provider.max_output_tokens(), None);
        let seen = seen.lock().unwrap().clone();
        seen
    }

    #[tokio::test]
    async fn a_reply_cut_before_any_output_gets_one_step_at_low_effort_and_more_room() {
        let thought = Item::Reasoning {
            id: None,
            summary: "hm".into(),
            encrypted: None,
        };
        let script = || {
            vec![
                cut(vec![thought.clone()]),
                reply(vec![call("1", "nope", json!({}))]),
                reply(vec![text("done")]),
            ]
        };
        let some = |e: &str, l| (Some(e.to_string()), l);
        let raised = Some(65_536);
        assert_eq!(
            knobs(script(), "high", false).await,
            [
                some("high", None),
                some("low", raised),
                some("high", raised)
            ]
        );
        // Already below low: the effort stays.
        assert_eq!(
            knobs(script(), "minimal", false).await[1].0,
            some("minimal", None).0
        );
        // A server that refuses the limit gets the request without it.
        assert_eq!(
            knobs(script(), "high", true).await,
            [
                some("high", None),
                some("low", raised),
                some("low", None),
                some("high", None)
            ]
        );
    }

    #[test]
    fn trimming_leaves_no_dangling_reasoning() {
        let thought = Item::Reasoning {
            id: None,
            summary: "hm".into(),
            encrypted: None,
        };
        let mut items = vec![thought.clone(), partial_call()];
        assert_eq!(trim(&mut items), Cut::Call);
        assert!(items.is_empty());
        let mut items = vec![thought.clone(), text("so"), thought.clone()];
        assert_eq!(trim(&mut items), Cut::Text);
        assert_eq!(items, [thought, text("so")]);
    }
}
