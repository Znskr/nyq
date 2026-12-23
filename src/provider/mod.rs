//! Model providers. Each provider turns a [`Request`] into a streamed
//! [`Response`], reporting incremental [`StreamEvent`]s along the way.

pub mod anthropic;
mod binding;
pub mod connection;
pub mod custom;
pub mod deepseek;
pub mod hosted;
pub mod openai;
pub mod responses;
pub(crate) mod sse;
pub mod zalthar;

use std::time::Duration;

use crate::types::{Request, Response, StreamEvent};

pub type EventSink<'a> = &'a mut (dyn FnMut(StreamEvent) + Send);

#[async_trait::async_trait]
pub trait Provider: Send + Sync {
    /// Short provider label for the UI, e.g. "zalthar" or "openai".
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn endpoint(&self) -> Option<String> {
        None
    }
    fn pricing_provider(&self) -> &str {
        self.name()
    }

    fn set_model(&mut self, model: String);
    /// Reasoning effort, if the provider supports choosing one (None = auto).
    fn effort(&self) -> Option<&str> {
        None
    }
    fn set_effort(&mut self, _effort: Option<String>) {}
    /// Supported reasoning efforts for the current model, lowest first, when
    /// the provider knows them without listing models.
    fn efforts(&self) -> Vec<String> {
        Vec::new()
    }
    /// The current model's context window, when the provider knows it.
    fn context_window(&self) -> Option<u64> {
        None
    }
    /// The output cap a request reserves (`max_tokens`), when the provider
    /// sets one. Compaction keeps room for it.
    fn max_output_tokens(&self) -> Option<u64> {
        None
    }
    /// Ask for a larger output limit (`on`) after the provider's own default
    /// cut a reply short, or go back. Returns the limit now asked for; None
    /// when requests already carry one, or the provider cannot set it.
    fn raise_output_limit(&mut self, _on: bool) -> Option<u64> {
        None
    }
    /// Fast mode, where the model offers one.
    fn fast(&self) -> bool {
        false
    }
    fn set_fast(&mut self, _fast: bool) {}
    /// Whether the current model offers fast mode.
    fn supports_fast(&self) -> bool {
        false
    }
    /// A stable id for the current conversation, sent where the backend uses
    /// one for routing and prompt caching (OpenCode Go
    /// `x-opencode-session`, xAI `x-grok-conv-id`).
    fn set_conversation(&mut self, _id: &str) {}
    /// A small model for the auto-mode permission classifier when the
    /// `classifier_model` setting is unset (None: the session model).
    fn reviewer_model(&self) -> Option<String> {
        None
    }
    /// What a saved connection says about itself and the current model; None
    /// for every other provider.
    fn connection(&self) -> Option<connection::Info> {
        None
    }
    /// Something the user should know about how requests are sent, each
    /// thing once per session.
    fn take_notice(&self) -> Option<String> {
        None
    }
    /// A fresh provider with the same settings (for subagents).
    fn fork(&self) -> Box<dyn Provider>;
    /// Stream one response. Cancellation is done by dropping the future.
    async fn stream(&self, req: Request<'_>, on_event: EventSink<'_>) -> anyhow::Result<Response>;
}

/// The output limit to ask for when a listing or catalog says `limit`. A limit
/// as large as the whole context window only says there is none: asking for it
/// would leave no room for the prompt.
pub(crate) fn usable_output_limit(limit: u64, window: Option<u64>) -> u64 {
    match window {
        Some(window) if limit >= window => 65_536.min(window / 8).max(1),
        _ => limit,
    }
}

/// What a provider's live model listing said.
#[derive(Clone, Debug, Default)]
pub struct Listing {
    /// Listed model ids, in listing order.
    pub models: Vec<String>,
    /// Models offering fast mode.
    pub fast: Vec<String>,
}

/// Listings per provider id, absent until the provider was listed in this
/// process.
static LISTINGS: std::sync::Mutex<std::collections::BTreeMap<String, Listing>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Record (merge in) what `provider`'s model listing said.
pub fn remember_listing(provider: &str, models: Vec<String>, fast: Vec<String>) {
    let mut all = LISTINGS.lock().unwrap_or_else(|e| e.into_inner());
    let known = all.entry(provider.to_string()).or_default();
    for (list, new) in [(&mut known.models, models), (&mut known.fast, fast)] {
        for m in new {
            if !list.contains(&m) {
                list.push(m);
            }
        }
    }
}

/// `provider`'s listing, once it has been fetched.
pub fn listing(provider: &str) -> Option<Listing> {
    LISTINGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(provider)
        .cloned()
}

/// Whether `model` offers fast mode: known, or said by the listing once it
/// was fetched.
pub fn listed_fast(provider: &str, model: &str) -> bool {
    hosted::offers_fast(provider, model)
        || listing(provider).is_some_and(|l| l.fast.iter().any(|m| m == model))
}

// Test-only override so provider timeout integration tests can use
// millisecond deadlines without changing process-wide settings.
#[cfg(test)]
tokio::task_local! {
    pub static REQUEST_TIMEOUT_OVERRIDE: Duration;
    pub static REQUEST_RETRIES_AFTER_SEND_OVERRIDE: u32;
}

/// One extra second of header deadline per this many request bytes. At the
/// rough wire density of a few thousand tokens, this lets the deadline track
/// prefill cost without letting tiny control-shaped requests scale at all.
const REQUEST_TIMEOUT_SCALE_BYTES: u64 = 8 * 1024;

/// The configured base response-header deadline for model requests. Tests
/// override the task-local value; users override the setting with
/// `NYQ_REQUEST_TIMEOUT_SECS` (or the shorter alias `NYQ_REQUEST_TIMEOUT`).
fn configured_request_timeout() -> Duration {
    #[cfg(test)]
    if let Ok(timeout) = REQUEST_TIMEOUT_OVERRIDE.try_with(|timeout| *timeout) {
        return timeout;
    }
    for name in ["NYQ_REQUEST_TIMEOUT_SECS", "NYQ_REQUEST_TIMEOUT"] {
        if let Some(secs) = std::env::var(name)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
        {
            return Duration::from_secs(secs);
        }
    }
    let configured = crate::settings::current().request_timeout_secs;
    Duration::from_secs(if configured == 0 {
        crate::settings::DEFAULT_REQUEST_TIMEOUT_SECS
    } else {
        configured
    })
}

/// `base` plus a bounded prompt-size allowance. The addition is capped at
/// three times the base (a default maximum of twenty minutes) so malformed or
/// image-heavy requests cannot keep a turn waiting for days; raising the base
/// raises that ceiling too.
fn scaled_request_timeout(base: Duration, body_bytes: usize) -> Duration {
    let bytes = u64::try_from(body_bytes).unwrap_or(u64::MAX);
    let extra = (bytes / REQUEST_TIMEOUT_SCALE_BYTES).min(base.as_secs().saturating_mul(3));
    base.saturating_add(Duration::from_secs(extra))
}

/// The response-header deadline for one serialized model request body.
pub(crate) fn model_request_timeout(body_bytes: usize) -> Duration {
    scaled_request_timeout(configured_request_timeout(), body_bytes)
}

/// Put a JSON model request body on `request` once, returning its scaled
/// header deadline with it. Serializing here lets every provider size the
/// deadline from the exact bytes sent rather than estimating prompt tokens.
pub(crate) fn json_request(
    request: reqwest::RequestBuilder,
    body: &serde_json::Value,
) -> anyhow::Result<(reqwest::RequestBuilder, Duration)> {
    let bytes = serde_json::to_vec(body)?;
    let timeout = model_request_timeout(bytes.len());
    Ok((
        request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(bytes),
        timeout,
    ))
}

/// Retries after the first attempt.
const RETRIES: u32 = 3;
/// Longest exponential backoff wait between attempts. A server's
/// `Retry-After` is separate and is honored up to [`GIVE_UP_AFTER`].
const MAX_DELAY: Duration = Duration::from_secs(8);
/// A `Retry-After` longer than this is a quota window, not a blip: no retry.
const GIVE_UP_AFTER: Duration = Duration::from_secs(60);
const BACKOFF: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 1_000 });

/// Equal jitter: half to all of the nominal backoff. It keeps benchmark or
/// multi-agent fleets from retrying a busy endpoint in lockstep while keeping
/// a useful minimum spacing; an explicit `Retry-After` is left exact.
fn jittered(delay: Duration) -> Duration {
    if delay.is_zero() {
        return delay;
    }
    let fraction = 0.5 + (uuid::Uuid::new_v4().as_u128() % 512) as f64 / 1024.0;
    delay.mul_f64(fraction)
}

fn backoff(attempt: u32) -> Duration {
    jittered((BACKOFF * 2u32.pow(attempt)).min(MAX_DELAY))
}

/// How long to keep sending a request that no server has accepted: it could
/// not connect, or the server turned it away (429, 503, 529). Every other
/// failure keeps to [`RETRIES`], since it may already have been processed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Patience {
    /// At most [`RETRIES`] times (titles, reviews, compaction).
    Brief,
    /// For this long after the first failure.
    For(Duration),
    /// Until it works; the user can stop it.
    Forever,
}

/// How long unattended runs and editors wait for a provider to come back.
pub const UNATTENDED: Patience = Patience::For(Duration::from_secs(5 * 60));

/// How much of the total retry budget a failure may use. `NotAccepted` and
/// `Full` are for failures that should not duplicate provider-side work, and
/// only the first is certain not to (see [`Patience`]); `AfterSend` is bounded
/// separately because the request may already be processed and billed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RetryBudget {
    NotAccepted,
    Full,
    AfterSend,
}

#[derive(Clone, Copy, Debug)]
struct RetryDecision {
    delay: Duration,
    budget: RetryBudget,
}

/// The configured retry budget for failures after a request may have been
/// submitted. Zero disables these retries; values above the overall retry
/// budget are clamped by it.
fn configured_request_retries_after_send() -> u32 {
    #[cfg(test)]
    if let Ok(retries) = REQUEST_RETRIES_AFTER_SEND_OVERRIDE.try_with(|retries| *retries) {
        return retries.min(RETRIES);
    }
    if let Some(retries) = std::env::var("NYQ_REQUEST_RETRIES_AFTER_SEND")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
    {
        return retries.min(RETRIES);
    }
    crate::settings::current()
        .request_retries_after_send
        .min(RETRIES)
}

/// How long to wait before retrying after `error` (attempt 0 = first retry),
/// and which duplicate-submission budget it may use. Failures before the
/// request was sent and explicit server refusals (429/503/529, plus the
/// standard proxy retryables 502/504) use the full budget. Header timeouts,
/// post-submission resets, pre-output stream stalls or truncation, empty
/// replies and 500 use the after-send budget: the original request may still
/// be processed. Everything else is final.
fn retry_decision(error: &anyhow::Error, attempt: u32) -> Option<RetryDecision> {
    let backoff = backoff(attempt);
    error.chain().find_map(|cause| {
        if cause.downcast_ref::<sse::EmptyStream>().is_some()
            || cause.downcast_ref::<sse::IncompleteStream>().is_some()
            || cause.downcast_ref::<crate::http::HeaderTimeout>().is_some()
        {
            return Some(Some(RetryDecision {
                delay: backoff,
                budget: RetryBudget::AfterSend,
            }));
        }
        if let Some(e) = cause.downcast_ref::<sse::StreamError>() {
            return match e {
                sse::StreamError::Idle { .. } => Some(Some(RetryDecision {
                    delay: backoff,
                    budget: RetryBudget::AfterSend,
                })),
                // The reqwest error is this error's source; classify it there.
                sse::StreamError::Transport(_) => None,
                _ => Some(None),
            };
        }
        if let Some(e) = cause.downcast_ref::<sse::HttpError>() {
            // A plan quota window's reset is known: do not retry into it.
            if e.plan_quota {
                return Some(None);
            }
            let budget = match e.status {
                // Explicit refusals mean the request was not processed. The
                // proxy statuses can in rare cases have reached an upstream,
                // but they are the standard retryable proxy failures.
                429 | 503 | 529 if !error.is::<sse::InReply>() => RetryBudget::NotAccepted,
                429 | 502 | 503 | 504 | 529 => RetryBudget::Full,
                // A 500 can be emitted after model processing started.
                500 => RetryBudget::AfterSend,
                _ => return Some(None),
            };
            return Some(match e.retry_after {
                Some(after) if after > GIVE_UP_AFTER => None,
                Some(after) => Some(RetryDecision {
                    delay: after,
                    budget,
                }),
                None => Some(RetryDecision {
                    delay: backoff,
                    budget,
                }),
            });
        }
        if let Some(e) = cause.downcast_ref::<reqwest::Error>() {
            return Some(match crate::http::send_failure_stage(e) {
                Some(crate::http::SendFailureStage::BeforeSend) => Some(RetryDecision {
                    delay: backoff,
                    budget: RetryBudget::NotAccepted,
                }),
                Some(crate::http::SendFailureStage::AfterSend) => Some(RetryDecision {
                    delay: backoff,
                    budget: RetryBudget::AfterSend,
                }),
                None => None,
            });
        }
        None
    })?
}

/// Whether nothing listens at an address on this computer: a server that was
/// not started or a wrong port, rather than a lost network.
fn no_local_server(error: &anyhow::Error) -> bool {
    let local = error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .and_then(|e| e.url()?.host_str())
            .is_some_and(|host| {
                let host = host.trim_matches(['[', ']']);
                host == "localhost"
                    || host
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            })
    });
    local
        && error.chain().any(|cause| {
            cause
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused)
        })
}

/// Whether the server turned the request down as malformed (HTTP 400 or 422).
pub(crate) fn bad_request(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<sse::HttpError>()
            .is_some_and(|e| matches!(e.status, 400 | 422))
    })
}

/// Whether the failure never received an HTTP response (DNS, connect, TLS or
/// a broken connection), as opposed to an endpoint answering with an error.
fn transport_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.status().is_none())
    })
}

/// The attempt count and user action for an exhausted retry chain.
fn retry_failure_parts(error: &anyhow::Error, retries: u32) -> (String, &'static str) {
    let retry_word = if retries == 1 { "retry" } else { "retries" };
    let advice = if transport_failure(error) {
        "check your network or endpoint"
    } else {
        "try again later"
    };
    (
        format!(
            "model request failed after {} attempts ({retries} {retry_word})",
            retries + 1
        ),
        advice,
    )
}

/// The first, actionable sentence of an exhausted retry chain.
fn retry_failure_context(error: &anyhow::Error, retries: u32) -> String {
    let (failure, advice) = retry_failure_parts(error, retries);
    format!("{failure}; {advice}")
}

/// [`Provider::stream`], retried with backoff on transient failures as long
/// as nothing has been streamed yet. Each retry is announced to `on_event`
/// as [`StreamEvent::Retrying`].
pub async fn stream_with_retry(
    provider: &dyn Provider,
    req: Request<'_>,
    on_event: EventSink<'_>,
) -> anyhow::Result<Response> {
    stream_patiently(provider, req, Patience::Brief, on_event).await
}

/// [`stream_with_retry`], going on for as long as `patience` says while no
/// server accepts the request. The wait is counted down through
/// [`StreamEvent::RetryStatus`].
pub async fn stream_patiently(
    provider: &dyn Provider,
    req: Request<'_>,
    patience: Patience,
    on_event: EventSink<'_>,
) -> anyhow::Result<Response> {
    let mut first_failure: Option<std::time::Instant> = None;
    // Retries that count against RETRIES: all of them when brief, otherwise
    // only those of requests that may have been accepted.
    let mut counted = 0;
    let mut retries = 0;
    let mut after_send_retries = 0;
    let after_send_limit = configured_request_retries_after_send();
    loop {
        let mut produced = false;
        let result = {
            let mut sink = |event: StreamEvent| {
                produced = true;
                on_event(event)
            };
            provider.stream(req, &mut sink).await
        };
        let error = match result {
            Err(e) if !produced => e,
            result => return result,
        };
        let give_up = |error: anyhow::Error| {
            Err(if retries > 0 {
                let context = retry_failure_context(&error, retries);
                error.context(context)
            } else {
                error
            })
        };
        let Some(decision) = retry_decision(&error, retries.min(RETRIES)) else {
            // Only a chain that ran out is explained; other errors are final.
            return if counted >= RETRIES {
                give_up(error)
            } else {
                Err(error)
            };
        };
        let since = first_failure.get_or_insert_with(std::time::Instant::now);
        let patient = decision.budget == RetryBudget::NotAccepted
            && match patience {
                Patience::Brief => false,
                // Nobody is there to start it.
                Patience::For(_) => !no_local_server(&error),
                Patience::Forever => true,
            };
        let stop = match patience {
            Patience::For(limit) if patient => since.elapsed() + decision.delay > limit,
            Patience::Forever if patient => false,
            _ => counted >= RETRIES,
        };
        if stop {
            return give_up(error);
        }
        if decision.budget == RetryBudget::AfterSend && after_send_retries >= after_send_limit {
            let (failure, advice) = retry_failure_parts(&error, retries);
            let context = format!(
                "{failure}; the request may have been submitted, so nyq stopped rather than duplicating it (request_retries_after_send={after_send_limit}); {advice}"
            );
            return Err(error.context(context));
        }
        retries += 1;
        if !patient {
            counted += 1;
        }
        if decision.budget == RetryBudget::AfterSend {
            after_send_retries += 1;
        }
        let reason: String = format!("{error:#}")
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect();
        let progress = match decision.budget {
            _ if patient => format!("try {}", retries + 1),
            RetryBudget::AfterSend => format!(
                "after send {after_send_retries}/{after_send_limit}; may duplicate the request"
            ),
            _ => format!("{counted}/{RETRIES}"),
        };
        let status = |left: Duration| {
            format!(
                "Retrying in {:.0}s ({progress}) · {reason}",
                left.as_secs_f64().ceil()
            )
        };
        on_event(StreamEvent::Retrying(status(decision.delay)));
        if let Some(cause) = failure_cause(&error) {
            on_event(StreamEvent::RetryCause(cause));
        }
        let mut left = decision.delay;
        while left > Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_secs(1)).await;
            left -= Duration::from_secs(1);
            on_event(StreamEvent::RetryStatus(status(left)));
        }
        tokio::time::sleep(left).await;
        on_event(StreamEvent::RetryStatus(format!(
            "Retrying now ({progress}) · {reason}"
        )));
    }
}

/// A question for the user when only they can make the request work: no
/// credit, a spent plan, or a login the provider no longer takes. The provider
/// did nothing for it, so sending it again is safe.
pub(crate) fn needs_user(error: &anyhow::Error) -> Option<&'static str> {
    let e = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sse::HttpError>())?;
    match e.status {
        _ if e.plan_quota => Some("The plan's usage limit is reached."),
        401 => Some("The provider refused the login."),
        402 => Some("The provider says the account is out of credits."),
        429 if e.retry_after.is_some_and(|after| after > GIVE_UP_AFTER) => {
            Some("A usage limit is reached.")
        }
        _ => None,
    }
}

/// Why a model request failed, in one word for programs: `offline`,
/// `dropped`, `server`, `rate_limited`, `too_long`, `rejected`, `sign_in`,
/// `quota` or `content_filter`. None for an error of nyq's own.
pub(crate) fn failure_cause(error: &anyhow::Error) -> Option<&'static str> {
    if crate::agent::is_context_overflow(error) {
        return Some("too_long");
    }
    error.chain().find_map(|cause| {
        if cause.is::<sse::Refused>() {
            return Some("content_filter");
        }
        if let Some(e) = cause.downcast_ref::<sse::HttpError>() {
            return Some(match e.status {
                _ if e.plan_quota => "quota",
                401 | 403 => "sign_in",
                402 => "quota",
                429 if e.retry_after.is_some_and(|after| after > GIVE_UP_AFTER) => "quota",
                429 => "rate_limited",
                500.. => "server",
                _ => "rejected",
            });
        }
        if cause.is::<sse::EmptyStream>() {
            return Some("server");
        }
        if cause.is::<sse::IncompleteStream>()
            || cause.is::<sse::StreamError>()
            || cause.is::<crate::http::HeaderTimeout>()
        {
            return Some("dropped");
        }
        let sent = crate::http::send_failure_stage(cause.downcast_ref::<reqwest::Error>()?);
        Some(match sent {
            Some(crate::http::SendFailureStage::BeforeSend) => "offline",
            _ => "dropped",
        })
    })
}

/// What only the user can do about a failed request, and how to say it. None
/// when trying again later may be enough.
pub(crate) fn need(error: &anyhow::Error) -> Option<(&'static str, &'static str)> {
    let cause = failure_cause(error)?;
    let message = match cause {
        "sign_in" => "The provider refused the login.",
        "quota" => "The account is out of credits or its usage limit is reached.",
        "content_filter" => "The provider refused to answer.",
        "rejected" => "The provider rejected the request.",
        "too_long" => "The conversation is too long for the model.",
        _ => return None,
    };
    Some((cause, needs_user(error).unwrap_or(message)))
}

/// The HTTP status with which the provider refused the credential.
pub(crate) fn refused_login(error: &anyhow::Error) -> Option<u16> {
    let e = error
        .chain()
        .find_map(|cause| cause.downcast_ref::<sse::HttpError>())?;
    (matches!(e.status, 401 | 403) && !e.plan_quota).then_some(e.status)
}

/// Where `provider`'s credential comes from: an environment variable, or how
/// it was stored. Never the credential.
pub(crate) fn credential_source(home: &std::path::Path, provider: &str) -> Option<String> {
    if let Some(service) = hosted::Service::parse(provider) {
        return hosted::key_source(home, service);
    }
    if provider == "openai" {
        let set = std::env::var("NYQ_API_KEY").is_ok_and(|v| !v.trim().is_empty());
        return Some(if set { "NYQ_API_KEY" } else { "model.json" }.into());
    }
    let definitions = custom::load(home).ok()?;
    let definition = definitions.iter().find(|d| d.id == provider)?;
    match definition.key_source() {
        custom::KeySource::Stored => Some("providers.json".into()),
        custom::KeySource::Env { name, .. } => Some(name.into()),
        custom::KeySource::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        provider::{openai::OpenAiProvider, sse::tests::server_with_headers},
        types::Item,
    };

    async fn run(
        replies: Vec<(u16, &str, &str)>,
    ) -> (anyhow::Result<Response>, Vec<StreamEvent>, usize) {
        let replies = replies
            .into_iter()
            .map(|(s, h, b)| (s, h.to_string(), b.to_string()))
            .collect();
        let (url, mut requests, task) = server_with_headers(replies).await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let mut sink = |e| {
            if !matches!(e, StreamEvent::RetryStatus(_) | StreamEvent::RetryCause(_)) {
                events.push(e)
            }
        };
        let call = stream_with_retry(
            &provider,
            Request {
                system: "",
                items: &[],
                tools: &[],
            },
            &mut sink,
        );
        // Not the variable, which another test sets.
        let retries = crate::settings::DEFAULT_REQUEST_RETRIES_AFTER_SEND;
        let result = REQUEST_RETRIES_AFTER_SEND_OVERRIDE
            .scope(retries, call)
            .await;
        task.await.unwrap();
        let mut seen = 0;
        while requests.try_recv().is_ok() {
            seen += 1;
        }
        (result, events, seen)
    }

    const OK: &str = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\n";

    #[tokio::test]
    async fn retries_transient_failures() {
        let (result, events, seen) = run(vec![
            (503, "", "busy"),
            (429, "Retry-After: 0\r\n", "slow down"),
            (200, "", OK),
        ])
        .await;
        assert_eq!(
            result.unwrap().items,
            vec![Item::Assistant { text: "hi".into() }]
        );
        assert_eq!(seen, 3);
        let StreamEvent::Retrying(first) = &events[0] else {
            panic!("{events:?}")
        };
        assert!(
            first.contains("(1/3)") && first.contains("HTTP 503"),
            "{first}"
        );
        assert!(
            matches!(&events[1], StreamEvent::Retrying(s) if s.starts_with("Retrying in 0s (2/3)")),
            "{events:?}"
        );
        assert_eq!(events[2], StreamEvent::Text("hi".into()));
    }

    #[tokio::test]
    async fn gives_up() {
        // Client errors are final.
        let (result, events, seen) =
            run(vec![(401, "", r#"{"error":{"message":"bad key"}}"#)]).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "API access denied · HTTP 401 · bad key"
        );
        assert!(events.is_empty() && seen == 1);
        // A long Retry-After is a quota window.
        let (result, events, _) = run(vec![(429, "Retry-After: 3600\r\n", "limit")]).await;
        assert!(result.unwrap_err().to_string().contains("429"));
        assert!(events.is_empty());
        // Zalthar's plan_quota_exceeded reports the reset and never retries,
        // even with a short Retry-After.
        let (result, events, seen) = run(vec![(
            429,
            "x-zalthar-quota-reset: 9999999999\r\nRetry-After: 1\r\n",
            r#"{"error":{"code":"plan_quota_exceeded","message":"five-hour window spent"}}"#,
        )])
        .await;
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("plan_quota_exceeded") && error.contains("plan quota resets in"),
            "{error}"
        );
        assert!(events.is_empty() && seen == 1);
        // Four attempts at most.
        let (result, events, seen) = run(vec![
            (500, "", "a"),
            (502, "", "b"),
            (504, "", "c"),
            (503, "", "d"),
        ])
        .await;
        let error = result.unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("after 4 attempts (3 retries); try again later")
                && text.contains("HTTP 503"),
            "{text}"
        );
        assert_eq!((events.len(), seen), (3, 4));
    }

    #[test]
    fn an_output_limit_as_large_as_the_window_is_not_a_limit() {
        assert_eq!(usable_output_limit(8_000, Some(100_000)), 8_000);
        assert_eq!(usable_output_limit(100_000, Some(100_000)), 12_500);
        assert_eq!(usable_output_limit(2_000_000, Some(1_000_000)), 65_536);
        assert_eq!(usable_output_limit(8_000, None), 8_000);
    }

    #[tokio::test]
    async fn a_filtered_reply_is_refused_and_never_sent_again() {
        let filtered = "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"content_filter\"}]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":9,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";
        let (result, events, seen) = run(vec![(200, "", filtered)]).await;
        let error = result.unwrap_err();
        let refused = error.downcast_ref::<sse::Refused>().unwrap();
        assert_eq!(refused.usage.unwrap().input_tokens, 9);
        assert!(events.is_empty() && seen == 1);
    }

    /// Fails with the scripted errors, then answers.
    struct Flaky(std::sync::Mutex<Vec<anyhow::Error>>);

    #[async_trait::async_trait]
    impl Provider for Flaky {
        fn name(&self) -> &str {
            "flaky"
        }
        fn model(&self) -> &str {
            "m"
        }
        fn set_model(&mut self, _: String) {}
        fn fork(&self) -> Box<dyn Provider> {
            unimplemented!()
        }
        async fn stream(&self, _: Request<'_>, _: EventSink<'_>) -> anyhow::Result<Response> {
            match self.0.lock().unwrap().pop() {
                Some(e) => Err(e),
                None => Ok(Response::default()),
            }
        }
    }

    fn http(status: u16) -> anyhow::Error {
        sse::HttpError {
            status,
            retry_after: Some(Duration::ZERO),
            plan_quota: false,
            message: format!("HTTP {status}"),
        }
        .into()
    }

    async fn patiently(
        errors: Vec<anyhow::Error>,
        patience: Patience,
    ) -> (anyhow::Result<Response>, Vec<String>) {
        let provider = Flaky(std::sync::Mutex::new(errors));
        let req = Request {
            system: "",
            items: &[],
            tools: &[],
        };
        let mut waits = Vec::new();
        let result = stream_patiently(&provider, req, patience, &mut |e| {
            if let StreamEvent::Retrying(s) = e {
                waits.push(s)
            }
        })
        .await;
        (result, waits)
    }

    #[tokio::test]
    async fn requests_no_server_accepted_are_retried_past_the_usual_limit() {
        let refused = || (0..9).map(|_| http(503)).collect::<Vec<_>>();
        for patience in [Patience::Forever, UNATTENDED] {
            let (result, waits) = patiently(refused(), patience).await;
            assert!(result.is_ok() && waits.len() == 9);
            assert!(waits[8].contains("(try 10) · HTTP 503"), "{waits:?}");
        }
        assert_eq!(patiently(refused(), Patience::Brief).await.1.len(), 3);
        let (result, waits) = patiently(refused(), Patience::For(Duration::ZERO)).await;
        assert!(result.is_err() && waits.len() <= 1, "{waits:?}");
    }

    #[tokio::test]
    async fn patience_never_extends_retries_of_requests_that_may_have_been_accepted() {
        // A proxy failure, and an overload reported inside an accepted reply.
        let in_reply = || http(529).context(sse::InReply);
        for error in [|| http(502), in_reply] {
            let errors = (0..9).map(|_| error()).collect();
            let (result, waits) = patiently(errors, Patience::Forever).await;
            assert!(result.is_err());
            assert_eq!(waits.len(), RETRIES as usize, "{waits:?}");
        }
        let (result, waits) = REQUEST_RETRIES_AFTER_SEND_OVERRIDE
            .scope(1, async {
                patiently((0..9).map(|_| http(500)).collect(), Patience::Forever).await
            })
            .await;
        assert!(result.is_err() && waits.len() == 1, "{waits:?}");
    }

    #[test]
    fn only_the_user_can_settle_credits_and_logins() {
        for status in [401, 402] {
            assert!(needs_user(&http(status)).is_some(), "{status}");
        }
        for status in [400, 403, 429, 500, 503] {
            assert!(needs_user(&http(status)).is_none(), "{status}");
        }
    }

    #[tokio::test]
    async fn no_retry_after_output() {
        // The stream broke after text was shown: retrying would repeat it.
        let partial = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\n";
        let (result, events, _) = run(vec![(200, "", partial)]).await;
        assert!(result.is_err());
        assert_eq!(events, vec![StreamEvent::Text("hi".into())]);
    }

    #[tokio::test]
    async fn retries_connection_failures() {
        let url = sse::tests::REFUSING.to_string();
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        // Unattended too: no one will start the missing local server.
        let result = stream_patiently(
            &provider,
            Request {
                system: "",
                items: &[],
                tools: &[],
            },
            UNATTENDED,
            &mut |e| events.push(e),
        )
        .await;
        let error = result.unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("after 4 attempts (3 retries); check your network or endpoint"),
            "{text}"
        );
        events.retain(|e| matches!(e, StreamEvent::Retrying(_)));
        assert_eq!(events.len(), 3, "{events:?}");
    }

    #[test]
    fn request_timeout_scales_with_the_wire_size_and_is_capped() {
        let base = Duration::from_secs(crate::settings::DEFAULT_REQUEST_TIMEOUT_SECS);
        assert_eq!(scaled_request_timeout(base, 0), base);
        assert_eq!(
            scaled_request_timeout(base, REQUEST_TIMEOUT_SCALE_BYTES as usize),
            base + Duration::from_secs(1)
        );
        // 2 MiB, roughly a half-million-token prompt, adds about four minutes.
        assert_eq!(
            scaled_request_timeout(base, 2 * 1024 * 1024),
            base + Duration::from_secs(256)
        );
        // The prompt-size allowance never exceeds three times the base.
        assert_eq!(scaled_request_timeout(base, 64 * 1024 * 1024), base * 4);
    }

    #[test]
    fn request_timeout_env_names_override_the_setting() {
        let _lock = sse::tests::ENV.lock().unwrap_or_else(|e| e.into_inner());
        let saved: Vec<_> = ["NYQ_REQUEST_TIMEOUT_SECS", "NYQ_REQUEST_TIMEOUT"]
            .iter()
            .map(|k| (*k, std::env::var_os(k)))
            .collect();
        std::env::remove_var("NYQ_REQUEST_TIMEOUT");
        std::env::set_var("NYQ_REQUEST_TIMEOUT_SECS", "7");
        assert_eq!(configured_request_timeout(), Duration::from_secs(7));
        std::env::remove_var("NYQ_REQUEST_TIMEOUT_SECS");
        std::env::set_var("NYQ_REQUEST_TIMEOUT", "9");
        assert_eq!(configured_request_timeout(), Duration::from_secs(9));
        std::env::set_var("NYQ_REQUEST_TIMEOUT", "not-a-number");
        assert_eq!(
            configured_request_timeout(),
            Duration::from_secs(crate::settings::DEFAULT_REQUEST_TIMEOUT_SECS)
        );
        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn request_retries_after_send_env_overrides_the_setting() {
        let _lock = sse::tests::ENV.lock().unwrap_or_else(|e| e.into_inner());
        let saved = std::env::var_os("NYQ_REQUEST_RETRIES_AFTER_SEND");
        std::env::set_var("NYQ_REQUEST_RETRIES_AFTER_SEND", "2");
        assert_eq!(configured_request_retries_after_send(), 2);
        std::env::set_var("NYQ_REQUEST_RETRIES_AFTER_SEND", "99");
        assert_eq!(configured_request_retries_after_send(), RETRIES);
        std::env::set_var("NYQ_REQUEST_RETRIES_AFTER_SEND", "not-a-number");
        assert_eq!(
            configured_request_retries_after_send(),
            crate::settings::DEFAULT_REQUEST_RETRIES_AFTER_SEND
        );
        match saved {
            Some(value) => std::env::set_var("NYQ_REQUEST_RETRIES_AFTER_SEND", value),
            None => std::env::remove_var("NYQ_REQUEST_RETRIES_AFTER_SEND"),
        }
    }

    enum Plan {
        Respond {
            status: u16,
            headers: String,
            body: String,
            header_delay: Duration,
        },
        Hold {
            send_headers: bool,
            hold: Duration,
        },
        CloseAfterRequest,
        CloseAfterHeaders,
    }

    async fn read_request(socket: &mut tokio::net::TcpStream) -> Option<String> {
        use tokio::io::AsyncReadExt;

        let mut bytes = Vec::new();
        let mut buf = [0; 4096];
        loop {
            if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                let header = String::from_utf8_lossy(&bytes[..end]);
                let length = header
                    .lines()
                    .find_map(|line| {
                        line.split_once(':')
                            .filter(|(key, _)| key.eq_ignore_ascii_case("content-length"))
                            .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if bytes.len() >= end + 4 + length {
                    return String::from_utf8(bytes).ok();
                }
            }
            let n = socket.read(&mut buf).await.ok()?;
            if n == 0 {
                return None;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
    }

    /// A scripted local server whose connections are handled concurrently: a
    /// first request may stay stuck while the retried second one is answered.
    async fn scripted_server(
        plans: Vec<Plan>,
    ) -> (
        String,
        tokio::sync::mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for plan in plans {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Some(request) = read_request(&mut socket).await else {
                        return;
                    };
                    let _ = tx.send(request);
                    match plan {
                        Plan::Respond {
                            status,
                            headers,
                            body,
                            header_delay,
                        } => {
                            tokio::time::sleep(header_delay).await;
                            let head = format!(
                                "HTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            let _ = socket.write_all(body.as_bytes()).await;
                        }
                        Plan::Hold { send_headers, hold } => {
                            if send_headers {
                                let _ = socket
                                    .write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                                    )
                                    .await;
                            }
                            tokio::time::sleep(hold).await;
                        }
                        Plan::CloseAfterRequest => {}
                        Plan::CloseAfterHeaders => {
                            let _ = socket
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                                )
                                .await;
                        }
                    }
                });
            }
            // Keep the listen socket open for the life of the test. Dropping
            // it as soon as the planned connections are accepted turns any
            // extra or delayed retry into a misleading connection-refused.
            std::future::pending::<()>().await;
        });
        (url, rx, task)
    }

    fn request<'a>() -> Request<'a> {
        Request {
            system: "",
            items: &[],
            tools: &[],
        }
    }

    fn request_count(rx: &mut tokio::sync::mpsc::UnboundedReceiver<String>) -> usize {
        let mut count = 0;
        while rx.try_recv().is_ok() {
            count += 1;
        }
        count
    }

    #[tokio::test(flavor = "current_thread")]
    async fn slow_headers_within_the_configured_limit_succeed() {
        let (url, mut requests, task) = scripted_server(vec![Plan::Respond {
            status: 200,
            headers: String::new(),
            body: OK.into(),
            header_delay: Duration::from_millis(80),
        }])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let call = stream_with_retry(&provider, request(), &mut sink);
        let result = REQUEST_TIMEOUT_OVERRIDE
            .scope(Duration::from_millis(250), call)
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(request_count(&mut requests), 1);
        assert_eq!(events, vec![StreamEvent::Text("hi".into())]);
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_header_timeout_is_retried() {
        let (url, mut requests, task) = scripted_server(vec![
            Plan::Hold {
                send_headers: false,
                hold: Duration::from_secs(30),
            },
            Plan::Respond {
                status: 200,
                headers: String::new(),
                body: OK.into(),
                header_delay: Duration::ZERO,
            },
        ])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let call = stream_with_retry(&provider, request(), &mut sink);
        let result = REQUEST_TIMEOUT_OVERRIDE
            .scope(Duration::from_millis(50), call)
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(request_count(&mut requests), 2);
        assert!(
            matches!(&events[0], StreamEvent::Retrying(reason) if reason.contains("response headers")
                && reason.contains("after send 1/1")
                && reason.contains("may duplicate the request")),
            "{events:?}"
        );
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn header_timeout_retries_are_bounded_and_reported_clearly() {
        let plans = (0..2)
            .map(|_| Plan::Hold {
                send_headers: false,
                hold: Duration::from_secs(30),
            })
            .collect();
        let (url, mut requests, task) = scripted_server(plans).await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let call = stream_with_retry(&provider, request(), &mut sink);
        let call = REQUEST_RETRIES_AFTER_SEND_OVERRIDE.scope(1, call);
        let result = REQUEST_TIMEOUT_OVERRIDE
            .scope(Duration::from_millis(50), call)
            .await;
        let text = format!("{:#}", result.unwrap_err());
        assert!(
            text.contains("after 2 attempts (1 retry); the request may have been submitted")
                && text.contains("rather than duplicating it")
                && text.contains("response headers")
                && text.contains("request_retries_after_send=1"),
            "{text}"
        );
        assert_eq!(request_count(&mut requests), 2);
        assert!(
            matches!(&events[0], StreamEvent::Retrying(reason) if reason.contains("after send 1/1")
                && reason.contains("may duplicate the request")),
            "{events:?}"
        );
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn zero_after_send_retries_disables_a_header_timeout_retry() {
        let (url, mut requests, task) = scripted_server(vec![Plan::Hold {
            send_headers: false,
            hold: Duration::from_secs(30),
        }])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let call = stream_with_retry(&provider, request(), &mut sink);
        let call = REQUEST_RETRIES_AFTER_SEND_OVERRIDE.scope(0, call);
        let result = REQUEST_TIMEOUT_OVERRIDE
            .scope(Duration::from_millis(50), call)
            .await;
        let text = format!("{:#}", result.unwrap_err());
        assert!(
            text.contains("response headers") && text.contains("request_retries_after_send=0"),
            "{text}"
        );
        assert_eq!(request_count(&mut requests), 1);
        assert!(events.is_empty(), "{events:?}");
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn retry_after_is_honored_exactly() {
        let (url, _requests, task) = server_with_headers(vec![
            (503, "Retry-After: 1\r\n".into(), "busy".into()),
            (200, String::new(), OK.into()),
        ])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let started = tokio::time::Instant::now();
        let result = stream_with_retry(&provider, request(), &mut |e| events.push(e)).await;
        assert!(result.is_ok(), "{result:?}");
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(
            matches!(&events[0], StreamEvent::Retrying(reason) if reason.starts_with("Retrying in 1s")),
            "{events:?}"
        );
        task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_stream_idle_before_output_is_retried() {
        let (url, mut requests, task) = scripted_server(vec![
            Plan::Hold {
                send_headers: true,
                hold: Duration::from_secs(3600),
            },
            Plan::Respond {
                status: 200,
                headers: String::new(),
                body: OK.into(),
                header_delay: Duration::ZERO,
            },
        ])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let limits = crate::settings::ProviderStreamLimits {
            idle_timeout_secs: 1,
            ..Default::default()
        };
        let mut events = Vec::new();
        let mut sink = |e| events.push(e);
        let call = stream_with_retry(&provider, request(), &mut sink);
        let call = sse::STREAM_LIMITS_OVERRIDE.scope(limits, call);
        let result = REQUEST_TIMEOUT_OVERRIDE
            .scope(Duration::from_millis(250), call)
            .await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(request_count(&mut requests), 2);
        assert!(
            matches!(&events[0], StreamEvent::Retrying(reason) if reason.contains("no bytes")),
            "{events:?}"
        );
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_closed_midstream_before_output_is_retried() {
        let (url, mut requests, task) = scripted_server(vec![
            Plan::CloseAfterHeaders,
            Plan::Respond {
                status: 200,
                headers: String::new(),
                body: OK.into(),
                header_delay: Duration::ZERO,
            },
        ])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let result = stream_with_retry(&provider, request(), &mut |e| events.push(e)).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(request_count(&mut requests), 2);
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::Retrying(_))),
            "{events:?}"
        );
        task.abort();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_connection_closed_before_headers_is_retried() {
        let (url, mut requests, task) = scripted_server(vec![
            Plan::CloseAfterRequest,
            Plan::Respond {
                status: 200,
                headers: String::new(),
                body: OK.into(),
                header_delay: Duration::ZERO,
            },
        ])
        .await;
        let provider = OpenAiProvider::new(url, None, "m".into());
        let mut events = Vec::new();
        let result = stream_with_retry(&provider, request(), &mut |e| events.push(e)).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(request_count(&mut requests), 2);
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::Retrying(_))),
            "{events:?}"
        );
        task.abort();
    }
}
