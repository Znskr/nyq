//! Asking a model for a compaction summary: which request to send, what to
//! try when it fails, and how much of the answer has been written.

use anyhow::Result;
use tokio_util::sync::CancellationToken;

use super::compact::{is_context_overflow, COMPACT_PROMPT};
use super::{Agent, Ui};
use crate::provider::anthropic::{binds_thinking, is_signed_thinking};
use crate::provider::Provider;
use crate::types::{Item, Request, StreamEvent, ToolSpec};
use crate::usage::tokens::Family;

/// A reply that is not a usable summary.
#[derive(Debug)]
struct Unusable(&'static str);

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unusable {}

/// Whether a different summary request may succeed where this one failed.
/// Not after a failure that leaves open whether the provider is still
/// working on (and billing) the request, nor when the account is the problem.
fn worth_another(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if cause.downcast_ref::<Unusable>().is_some() {
            return true;
        }
        cause
            .downcast_ref::<crate::provider::sse::HttpError>()
            .is_some_and(|e| {
                !e.plan_quota
                    && !matches!(e.status, 401..=403)
                    && (matches!(e.status, 502 | 503 | 504 | 529) || (400..500).contains(&e.status))
            })
    })
}

/// The share of a summary written so far, below 100. Each section the prompt
/// asks for counts the same; text moves the count within its section.
fn written(text: &str) -> u8 {
    let sections = COMPACT_PROMPT.matches("\n## ").count();
    let (mut seen, mut since) = (0usize, 0usize);
    for line in text.lines() {
        if line.starts_with("## ") {
            seen += 1;
            since = 0;
        } else {
            since += line.len();
        }
    }
    if seen == 0 {
        return 0;
    }
    let part = since as f64 / (since as f64 + 500.0);
    let done = (seen.min(sections) - 1) as f64 + part;
    ((done / sections as f64 * 100.0) as u8).min(99)
}

/// How a summary is asked for, in the order the ways are tried.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// The conversation's own request with the instruction at the end: the
    /// same model, tools and settings, so the prompt cache answers most of it.
    Cached,
    /// The same model without tools, reasoning as little as it can.
    Separate,
    /// A model of another family on the same connection.
    Other,
}

impl Agent {
    /// The session's model with the least reasoning it offers.
    fn plain_provider(&self) -> Box<dyn Provider> {
        let mut provider = self.provider.fork();
        if let Some(lowest) = provider.efforts().into_iter().next() {
            provider.set_effort(Some(lowest));
        }
        provider.set_fast(false);
        provider
    }

    /// A model of another family that this connection has listed, can hold
    /// `tokens`, and costs no more than the session's model.
    fn other_family(&self, tokens: u64) -> Option<Box<dyn Provider>> {
        let listed = crate::provider::listing(self.provider.name())?.models;
        let known = crate::catalog::load(&crate::config::home(), self.provider.pricing_provider());
        let price = |model: &str| {
            known
                .get(model)
                .and_then(|m| m.cost)
                .map(|(input, output)| input + output)
        };
        let own = Family::detect(self.provider.name(), self.provider.model());
        let limit = price(self.provider.model());
        let preferred = if own == Family::Anthropic {
            Family::OpenAi
        } else {
            Family::Anthropic
        };
        let model = listed
            .into_iter()
            .filter_map(|model| {
                let family = Family::detect("", &model);
                let meta = known.get(&model)?;
                let cost = price(&model);
                let fits = meta.text_output && meta.context.is_some_and(|c| c > tokens);
                let affordable = match (cost, limit) {
                    (Some(cost), Some(limit)) => cost <= limit,
                    (None, None) => true,
                    _ => false,
                };
                (family != own && family != Family::Other && fits && affordable)
                    .then(|| (family == preferred, cost.unwrap_or(0.0), model))
            })
            .max_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)))?
            .2;
        let mut provider = self.provider.fork();
        provider.set_model(model);
        if let Some(lowest) = provider.efforts().into_iter().next() {
            provider.set_effort(Some(lowest));
        } else {
            provider.set_effort(None);
        }
        provider.set_fast(false);
        Some(provider)
    }

    /// The model's summary of `items`, whose last one asks for it. `cached`
    /// starts with the request the provider has most of in its prompt cache.
    /// None when cancelled.
    pub(super) async fn write_summary(
        &mut self,
        items: &[Item],
        cached: bool,
        ui: &mut dyn Ui,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let ways: &[Way] = if cached {
            &[Way::Cached, Way::Separate, Way::Other]
        } else {
            &[Way::Separate, Way::Other]
        };
        let mut failed = None;
        for &way in ways {
            let (provider, tools) = match way {
                Way::Cached => {
                    let mut tools = self.advertised();
                    self.task_specs(&mut tools);
                    // Fast mode costs more and nobody reads along.
                    let slow = self.provider.fast().then(|| {
                        let mut provider = self.provider.fork();
                        provider.set_fast(false);
                        provider
                    });
                    (slow, tools)
                }
                Way::Separate => (Some(self.plain_provider()), Vec::new()),
                Way::Other => {
                    let raw = self.raw_request(&self.request_system(false), items, &[]);
                    let Some(other) = self.other_family(self.estimator().tokens(raw)) else {
                        break;
                    };
                    ui.notice(&format!(
                        "Asking {} for the summary instead.",
                        other.model()
                    ));
                    (Some(other), Vec::new())
                }
            };
            // Another family can't use this one's opaque reasoning, and signed
            // thinking can be bound to the tools this request leaves out.
            let bound = way == Way::Separate && binds_thinking(self.provider.model());
            let plain: Vec<Item>;
            let items = if way == Way::Other || bound {
                plain = items
                    .iter()
                    .filter(|i| match way {
                        Way::Other => !matches!(i, Item::Reasoning { .. }),
                        _ => !is_signed_thinking(i),
                    })
                    .cloned()
                    .collect();
                &plain
            } else {
                items
            };
            match self.ask_summary(provider, items, &tools, ui, cancel).await {
                Err(e) if !is_context_overflow(&e) && worth_another(&e) => {
                    crate::trace::log("compaction", || format!("no summary: {e:#}"));
                    failed = Some(e);
                }
                done => return done,
            }
        }
        Err(failed.unwrap_or_else(|| Unusable("no model could write a summary").into()))
    }

    /// Send one summary request, to `provider` or the session's own.
    async fn ask_summary(
        &mut self,
        provider: Option<Box<dyn Provider>>,
        items: &[Item],
        tools: &[ToolSpec],
        ui: &mut dyn Ui,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let system = self.request_system(false);
        let raw = self.raw_request(&system, items, tools);
        let own_model = provider
            .as_ref()
            .is_none_or(|p| p.model() == self.provider.model());
        let req = Request {
            system: &system,
            items,
            tools,
        };
        ui.compacting(Some(0));
        let started = std::time::Instant::now();
        let response = {
            let asked = provider.as_deref().unwrap_or(self.provider.as_ref());
            let mut text = String::new();
            let mut shown = 0;
            let mut sink = |event: StreamEvent| {
                if let StreamEvent::Text(delta) = event {
                    text.push_str(&delta);
                    let now = written(&text);
                    if now > shown {
                        shown = now;
                        ui.compacting(Some(now));
                    }
                }
            };
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(None),
                r = crate::provider::stream_with_retry(asked, req, &mut sink) => r?,
            }
        };
        self.stats.api_time += started.elapsed();
        match provider {
            // Usage is recorded under the model that was asked.
            Some(provider) => {
                let own = std::mem::replace(&mut self.provider, provider);
                self.account_usage(response.usage, ui);
                self.provider = own;
            }
            None => self.account_usage(response.usage, ui),
        }
        if let Some(u) = response.usage.filter(|_| own_model) {
            self.calibrate(raw, u.input_tokens);
        }
        if cancel.is_cancelled() {
            return Ok(None);
        }
        if response.truncated {
            return Err(Unusable("the summary was cut off at the output limit").into());
        }
        let mut summary = String::new();
        for item in &response.items {
            match item {
                Item::ToolCall { .. } => {
                    return Err(Unusable("the model called a tool instead of summarizing").into())
                }
                Item::Assistant { text } => summary.push_str(text),
                _ => {}
            }
        }
        if summary.trim().is_empty() {
            return Err(Unusable("the model returned an empty summary").into());
        }
        Ok(Some(summary))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::agent::test_support::*;
    use crate::provider::EventSink;
    use crate::types::Response;

    #[test]
    fn progress_follows_the_sections_and_stays_below_100() {
        assert_eq!(written(""), 0);
        assert_eq!(written("thinking about it"), 0);
        let mut text = String::new();
        let mut last = 0;
        for section in COMPACT_PROMPT.lines().filter(|l| l.starts_with("## ")) {
            text.push_str(&format!("{section}\n{}\n", "- a fact\n".repeat(60)));
            let now = written(&text);
            assert!(now > last && now < 100, "{now} after {last}");
            last = now;
        }
        assert!(last > 85, "{last}");
        assert!(written(&format!("{text}{}", "## More\nx\n".repeat(20))) < 100);
    }

    #[test]
    fn a_request_that_may_have_been_billed_is_not_followed_by_another() {
        let http = |status, plan_quota| -> anyhow::Error {
            crate::provider::sse::HttpError {
                status,
                retry_after: None,
                plan_quota,
                message: "no".into(),
            }
            .into()
        };
        assert!(worth_another(&Unusable("empty").into()));
        assert!(worth_another(&http(400, false)) && worth_another(&http(529, false)));
        for no in [http(500, false), http(401, false), http(429, true)] {
            assert!(!worth_another(&no));
        }
        assert!(!worth_another(&anyhow::anyhow!("connection reset")));
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Asked {
        model: String,
        effort: Option<String>,
        fast: bool,
        tools: usize,
        reasoning: bool,
    }

    /// Answers with a summary only when `good` is the model and effort asked.
    #[derive(Clone)]
    struct Fussy {
        name: &'static str,
        model: String,
        effort: Option<String>,
        fast: bool,
        good: (&'static str, &'static str),
        log: Arc<Mutex<Vec<Asked>>>,
    }

    #[async_trait::async_trait]
    impl Provider for Fussy {
        fn name(&self) -> &str {
            self.name
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn set_model(&mut self, model: String) {
            self.model = model;
        }
        fn effort(&self) -> Option<&str> {
            self.effort.as_deref()
        }
        fn set_effort(&mut self, effort: Option<String>) {
            self.effort = effort;
        }
        fn efforts(&self) -> Vec<String> {
            vec!["off".into(), "high".into()]
        }
        fn fast(&self) -> bool {
            self.fast
        }
        fn set_fast(&mut self, fast: bool) {
            self.fast = fast;
        }
        fn fork(&self) -> Box<dyn Provider> {
            Box::new(self.clone())
        }
        async fn stream(&self, req: Request<'_>, _: EventSink<'_>) -> Result<Response> {
            self.log.lock().unwrap().push(Asked {
                model: self.model.clone(),
                effort: self.effort.clone(),
                fast: self.fast,
                tools: req.tools.len(),
                reasoning: req
                    .items
                    .iter()
                    .any(|i| matches!(i, Item::Reasoning { .. })),
            });
            let good = (self.model.as_str(), self.effort.as_deref().unwrap_or(""));
            Ok(reply(if good == self.good {
                vec![Item::Assistant {
                    text: "SUMMARY".into(),
                }]
            } else {
                vec![call("x", "bash", serde_json::json!({}))]
            }))
        }
    }

    fn fussy(name: &'static str, good: (&'static str, &'static str)) -> (Agent, Fussy) {
        let provider = Fussy {
            name,
            model: "claude-x".into(),
            effort: Some("high".into()),
            fast: true,
            good,
            log: Default::default(),
        };
        let mut agent = agent(Response::default(), None);
        agent.provider = Box::new(provider.clone());
        agent.tools = crate::tools::Registry::builtin();
        agent.items = vec![
            Item::user("go"),
            Item::Reasoning {
                id: None,
                summary: "hm".into(),
                encrypted: None,
            },
            Item::Assistant {
                text: "done".into(),
            },
            Item::user("more"),
        ];
        agent.submitted = 3;
        (agent, provider)
    }

    #[tokio::test]
    async fn the_cached_request_comes_first_then_a_plain_one() {
        let live = CancellationToken::new();
        // Automatic: the turn's own tools and effort, only never fast mode.
        let (mut agent, provider) = fussy("fussy-a", ("claude-x", "high"));
        assert!(agent.auto_compact(&mut QuietUi, &live).await.unwrap());
        assert!(matches!(&agent.items[0], Item::Compaction { .. }));
        let log = provider.log.lock().unwrap().clone();
        assert_eq!(log.len(), 1);
        assert!(log[0].tools > 0 && !log[0].fast);

        // It answers with a call: ask again without tools or reasoning.
        let (mut agent, provider) = fussy("fussy-a", ("claude-x", "off"));
        assert!(agent.auto_compact(&mut QuietUi, &live).await.unwrap());
        assert!(matches!(&agent.items[0], Item::Compaction { .. }));
        let asked = |effort: &str, tools, reasoning| Asked {
            model: "claude-x".into(),
            effort: Some(effort.into()),
            fast: false,
            tools,
            reasoning,
        };
        let log = provider.log.lock().unwrap().clone();
        assert_eq!(
            log,
            [asked("high", log[0].tools, false), asked("off", 0, false)]
        );

        // `/compact` goes straight to the plain request.
        let (mut agent, provider) = fussy("fussy-a", ("claude-x", "off"));
        assert!(agent.compact(&mut QuietUi, &live).await.unwrap());
        assert_eq!(*provider.log.lock().unwrap(), [asked("off", 0, true)]);
        // The session's own settings are as they were.
        assert_eq!(agent.provider.effort(), Some("high"));
        assert!(agent.provider.fast());
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // Serializes NYQ_HOME with other env-mutating tests.
    async fn another_family_on_the_same_connection_is_tried_once() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let model = |context: u64, cost: f64| serde_json::json!({"limit": {"context": context}, "cost": {"input": cost, "output": cost}});
        let doc = serde_json::json!({"fussy-b": {"models": {
            "claude-x": model(200_000, 5.0),
            "claude-y": model(200_000, 5.0),
            "gpt-dear": model(200_000, 9.0),
            "gpt-good": model(200_000, 4.0),
            "gpt-mini": model(200_000, 1.0),
            "gpt-tiny": model(1, 5.0),
            "gemini-z": model(200_000, 5.0),
        }}});
        std::fs::write(home.path().join("models.json"), doc.to_string()).unwrap();
        let old = std::env::var_os("NYQ_HOME");
        std::env::set_var("NYQ_HOME", home.path());
        crate::provider::remember_listing(
            "fussy-b",
            [
                "claude-x",
                "claude-y",
                "gpt-dear",
                "gpt-good",
                "gpt-mini",
                "gpt-tiny",
                "gemini-z",
                "gpt-unknown",
            ]
            .map(String::from)
            .to_vec(),
            Vec::new(),
        );
        let (mut agent, provider) = fussy("fussy-b", ("gpt-good", "off"));
        let done = agent.compact(&mut QuietUi, &CancellationToken::new()).await;
        match old {
            Some(v) => std::env::set_var("NYQ_HOME", v),
            None => std::env::remove_var("NYQ_HOME"),
        }
        assert!(done.unwrap());
        let log = provider.log.lock().unwrap().clone();
        let models: Vec<&str> = log.iter().map(|a| a.model.as_str()).collect();
        assert_eq!(models, ["claude-x", "gpt-good"]);
        assert!(log[0].reasoning && !log[1].reasoning);
        assert_eq!(agent.provider.model(), "claude-x");
    }
}
