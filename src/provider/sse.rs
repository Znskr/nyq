//! Shared server-sent-events helpers for streaming providers.

use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::Result;
use eventsource_stream::EventStream;
use futures::{Future, Stream, StreamExt};
use serde_json::Value;
use tokio::time::Instant;

// Test-only override so a provider stream can be exercised against small
// caps without changing the process-wide settings other tests read.
#[cfg(test)]
tokio::task_local! {
    pub static STREAM_LIMITS_OVERRIDE: crate::settings::ProviderStreamLimits;
}

/// A non-success HTTP reply from a model endpoint.
#[derive(Debug)]
pub struct HttpError {
    pub status: u16,
    /// The `Retry-After` header as a delay (delay-seconds or HTTP-date).
    pub retry_after: Option<std::time::Duration>,
    /// A subscription-plan quota window (Zalthar `plan_quota_exceeded`):
    /// retrying before the reset cannot help, whatever `Retry-After` says.
    pub plan_quota: bool,
    pub message: String,
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HttpError {}

/// A terminal provider reply carrying no usable content; retried like a 5xx.
#[derive(Debug)]
pub struct EmptyStream {
    pub message: String,
}

impl std::fmt::Display for EmptyStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EmptyStream {}

/// A provider closed a stream before its terminal event. Before any output
/// this is indistinguishable from a transient connection drop, so it is
/// retried like one.
#[derive(Debug)]
pub struct IncompleteStream {
    pub message: String,
}

impl std::fmt::Display for IncompleteStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for IncompleteStream {}

/// Marks an [`HttpError`] that arrived inside an accepted reply rather than
/// as the HTTP status: the request may have been processed.
#[derive(Clone, Copy, Debug)]
pub struct InReply;

impl std::fmt::Display for InReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the reply ended with an error")
    }
}

/// The provider refused to answer: its content filter stopped the reply, or
/// the model declined. The request was processed (and billed), so it is never
/// sent again by itself.
#[derive(Debug)]
pub struct Refused {
    pub message: String,
    /// What the refused request used, when the provider said.
    pub usage: Option<crate::types::Usage>,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}; rephrase your message, or switch to another model",
            self.message
        )
    }
}

impl std::error::Error for Refused {}

/// The configured provider stream limits, with zeroes treated as their
/// defaults so a partly populated settings table cannot disable a bound.
pub fn stream_limits() -> crate::settings::ProviderStreamLimits {
    #[cfg(test)]
    if let Ok(limits) = STREAM_LIMITS_OVERRIDE.try_with(|limits| *limits) {
        return effective_limits(limits);
    }
    effective_limits(crate::settings::current().provider_stream_limits)
}

/// Replace any zero field with its default. Zero never means "unlimited".
pub fn effective_limits(
    configured: crate::settings::ProviderStreamLimits,
) -> crate::settings::ProviderStreamLimits {
    let defaults = crate::settings::ProviderStreamLimits::default();
    crate::settings::ProviderStreamLimits {
        max_total_bytes: nonzero(configured.max_total_bytes, defaults.max_total_bytes),
        max_event_bytes: nonzero(configured.max_event_bytes, defaults.max_event_bytes),
        max_line_bytes: nonzero(configured.max_line_bytes, defaults.max_line_bytes),
        max_assistant_bytes: nonzero(configured.max_assistant_bytes, defaults.max_assistant_bytes),
        max_reasoning_bytes: nonzero(configured.max_reasoning_bytes, defaults.max_reasoning_bytes),
        max_tool_arguments_bytes: nonzero(
            configured.max_tool_arguments_bytes,
            defaults.max_tool_arguments_bytes,
        ),
        max_tool_arguments_total_bytes: nonzero(
            configured.max_tool_arguments_total_bytes,
            defaults.max_tool_arguments_total_bytes,
        ),
        max_items: nonzero(configured.max_items, defaults.max_items),
        idle_timeout_secs: nonzero(configured.idle_timeout_secs, defaults.idle_timeout_secs),
        total_timeout_secs: nonzero(configured.total_timeout_secs, defaults.total_timeout_secs),
    }
}

/// A provider kept sending model content after a terminal finish event.
pub fn after_terminal(label: &str) -> anyhow::Error {
    anyhow::anyhow!("{label} stream continued after a terminal event")
}

fn nonzero(value: u64, default: u64) -> u64 {
    if value == 0 {
        default
    } else {
        value
    }
}

/// Error produced by the bounded byte layer underneath the SSE parser.
#[derive(Debug)]
pub enum StreamError {
    Transport(reqwest::Error),
    /// No wire bytes arrived for this many seconds.
    Idle {
        seconds: u64,
    },
    /// The whole stream exceeded its duration cap.
    Total {
        seconds: u64,
    },
    Limit(String),
}

impl std::fmt::Display for StreamError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StreamError::Transport(e) => write!(f, "{e}"),
            StreamError::Idle { seconds } => write!(
                f,
                "provider stream limit exceeded: SSE stream received no bytes for {seconds} seconds"
            ),
            StreamError::Total { seconds } => write!(
                f,
                "provider stream limit exceeded: SSE stream exceeded its total duration cap of {seconds} seconds"
            ),
            StreamError::Limit(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for StreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StreamError::Transport(e) => Some(e),
            _ => None,
        }
    }
}

type BoxedBytes = Pin<Box<dyn Stream<Item = std::result::Result<Vec<u8>, StreamError>> + Send>>;

/// A byte stream that enforces limits before `eventsource-stream` can buffer
/// an unbounded event. Timeouts are measured at wire activity, not parsed
/// events, so a drip-fed partial event cannot keep a response alive.
pub struct BoundedByteStream {
    inner: BoxedBytes,
    limits: crate::settings::ProviderStreamLimits,
    total_bytes: u64,
    event_bytes: u64,
    line_bytes: u64,
    skip_lf: bool,
    idle_deadline: Instant,
    total_deadline: Instant,
    idle: std::time::Duration,
    timer: Pin<Box<tokio::time::Sleep>>,
    failed: bool,
}

impl BoundedByteStream {
    fn new(inner: BoxedBytes, limits: crate::settings::ProviderStreamLimits) -> Self {
        let limits = effective_limits(limits);
        let started = Instant::now();
        let idle = std::time::Duration::from_secs(limits.idle_timeout_secs.max(1));
        let total = std::time::Duration::from_secs(limits.total_timeout_secs.max(1));
        let idle_deadline = started + idle;
        let total_deadline = started + total;
        let timer = Box::pin(tokio::time::sleep_until(idle_deadline.min(total_deadline)));
        Self {
            inner,
            limits,
            total_bytes: 0,
            event_bytes: 0,
            line_bytes: 0,
            skip_lf: false,
            idle_deadline,
            total_deadline,
            idle,
            timer,
            failed: false,
        }
    }

    fn set_idle(&mut self, idle: std::time::Duration) {
        self.idle = idle;
        // Only shown in the error, rounded up.
        self.limits.idle_timeout_secs = idle.as_millis().div_ceil(1000) as u64;
        self.idle_deadline = Instant::now() + idle;
        self.reset_timer();
    }

    fn reset_timer(&mut self) {
        let next = self.idle_deadline.min(self.total_deadline);
        self.timer.as_mut().reset(next);
    }

    fn scan(&mut self, chunk: &[u8]) -> std::result::Result<(), StreamError> {
        for &byte in chunk {
            self.total_bytes += 1;
            if self.total_bytes > self.limits.max_total_bytes {
                return Err(limit(format!(
                    "SSE stream exceeded its total byte cap of {} bytes",
                    self.limits.max_total_bytes
                )));
            }
            if self.skip_lf && byte == b'\n' {
                self.skip_lf = false;
                continue;
            }
            self.skip_lf = false;
            self.event_bytes += 1;
            if self.event_bytes > self.limits.max_event_bytes {
                return Err(limit(format!(
                    "SSE stream exceeded its per-event byte cap of {} bytes",
                    self.limits.max_event_bytes
                )));
            }
            match byte {
                b'\r' | b'\n' => {
                    if byte == b'\r' {
                        self.skip_lf = true;
                    }
                    let blank = self.line_bytes == 0;
                    self.line_bytes = 0;
                    if blank {
                        self.event_bytes = 0;
                    }
                }
                _ => {
                    self.line_bytes += 1;
                    if self.line_bytes > self.limits.max_line_bytes {
                        return Err(limit(format!(
                            "SSE stream exceeded its per-line byte cap of {} bytes",
                            self.limits.max_line_bytes
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

fn limit(message: String) -> StreamError {
    StreamError::Limit(format!("provider stream limit exceeded: {message}"))
}

impl Stream for BoundedByteStream {
    type Item = std::result::Result<Vec<u8>, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.failed {
            return Poll::Ready(None);
        }
        let now = Instant::now();
        if now >= self.total_deadline {
            self.failed = true;
            return Poll::Ready(Some(Err(StreamError::Total {
                seconds: self.limits.total_timeout_secs,
            })));
        }
        if now >= self.idle_deadline {
            self.failed = true;
            return Poll::Ready(Some(Err(StreamError::Idle {
                seconds: self.limits.idle_timeout_secs,
            })));
        }
        match self.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let Err(error) = BoundedByteStream::scan(self.as_mut().get_mut(), &chunk) {
                    self.failed = true;
                    return Poll::Ready(Some(Err(error)));
                }
                self.idle_deadline = Instant::now() + self.idle;
                self.reset_timer();
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(error))) => {
                self.failed = true;
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => match self.timer.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    self.failed = true;
                    let now = Instant::now();
                    let error = if now >= self.total_deadline {
                        StreamError::Total {
                            seconds: self.limits.total_timeout_secs,
                        }
                    } else {
                        StreamError::Idle {
                            seconds: self.limits.idle_timeout_secs,
                        }
                    };
                    Poll::Ready(Some(Err(error)))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// A connection's own limit on silence within a response, attached to the
/// response as an extension. Replaces `idle_timeout_secs`.
#[derive(Clone, Copy, Debug)]
pub struct StallLimit(pub std::time::Duration);

/// Events from a response body, bounded at the wire layer. Every streaming
/// provider enters through here so compatible gateways inherit the same caps.
pub fn events(response: reqwest::Response) -> EventStream<BoundedByteStream> {
    events_with_limits(response, stream_limits())
}

pub fn events_with_limits(
    response: reqwest::Response,
    limits: crate::settings::ProviderStreamLimits,
) -> EventStream<BoundedByteStream> {
    let stall = response.extensions().get::<StallLimit>().copied();
    let bytes = response.bytes_stream().map(|chunk| {
        chunk
            .map(|bytes| bytes.to_vec())
            .map_err(StreamError::Transport)
    });
    let mut bytes = BoundedByteStream::new(Box::pin(bytes), limits);
    if let Some(StallLimit(limit)) = stall {
        bytes.set_idle(limit);
    }
    EventStream::new(bytes)
}

/// Wrap an already-decoded byte stream of in-memory frames, as `events` does
/// for a response body.
#[cfg(test)]
pub fn bounded<S>(
    stream: S,
    limits: crate::settings::ProviderStreamLimits,
) -> EventStream<BoundedByteStream>
where
    S: Stream<Item = std::result::Result<Vec<u8>, StreamError>> + Send + 'static,
{
    EventStream::new(BoundedByteStream::new(Box::pin(stream), limits))
}

/// Convert an SSE parser error while preserving the typed transport causes
/// retries classify. `eventsource-stream` does not expose its inner error as
/// an error chain source, so leaving conversion to `?` would hide a connection
/// reset or an idle-timeout marker inside an opaque wrapper.
pub fn event_error(error: eventsource_stream::EventStreamError<StreamError>) -> anyhow::Error {
    match error {
        eventsource_stream::EventStreamError::Transport(StreamError::Transport(error)) => {
            error.into()
        }
        eventsource_stream::EventStreamError::Transport(error) => error.into(),
        error => error.into(),
    }
}

/// Semantic accumulation budgets for one response. These complement the wire
/// caps: text and JSON strings are counted as they are concatenated, so a
/// provider cannot use many small well-formed events to grow one value without
/// bound. Counting is response-wide for text and per-call plus response-wide
/// for tool arguments.
pub struct Budget {
    limits: crate::settings::ProviderStreamLimits,
    assistant_bytes: u64,
    reasoning_bytes: u64,
    /// Text forwarded to the live UI before a provider stores the final item
    /// (Responses deltas). Capped separately so the stored copy can use the
    /// full budget too.
    live_assistant_bytes: u64,
    live_reasoning_bytes: u64,
    tool_arguments_total_bytes: u64,
    items: u64,
}

impl Budget {
    pub fn new(limits: crate::settings::ProviderStreamLimits) -> Self {
        Self {
            limits: effective_limits(limits),
            assistant_bytes: 0,
            reasoning_bytes: 0,
            live_assistant_bytes: 0,
            live_reasoning_bytes: 0,
            tool_arguments_total_bytes: 0,
            items: 0,
        }
    }

    /// `index` must address one of the allowed blocks. Callers that accept a
    /// non-protocol sentinel (legacy OpenAI `function_call`) skip this.
    pub fn check_index(&self, label: &str, what: &str, index: u64) -> Result<()> {
        anyhow::ensure!(
            index < self.limits.max_items,
            "provider stream limit exceeded: {label} stream {what} index {index} is outside the cap of {}",
            self.limits.max_items
        );
        Ok(())
    }

    pub fn item(&mut self, label: &str) -> Result<()> {
        anyhow::ensure!(
            self.items < self.limits.max_items,
            "provider stream limit exceeded: {label} stream exceeded its content block and tool call cap of {}",
            self.limits.max_items
        );
        self.items += 1;
        Ok(())
    }

    /// Count text that is stored on the response.
    pub fn text(&mut self, label: &str, reasoning: bool, bytes: usize) -> Result<()> {
        self.account(label, reasoning, false, bytes)
    }

    /// Count text handed to the live event sink before the final item exists.
    pub fn live_text(&mut self, label: &str, reasoning: bool, bytes: usize) -> Result<()> {
        self.account(label, reasoning, true, bytes)
    }

    fn account(&mut self, label: &str, reasoning: bool, live: bool, bytes: usize) -> Result<()> {
        let (used, cap, what) = match (live, reasoning) {
            (false, false) => (
                &mut self.assistant_bytes,
                self.limits.max_assistant_bytes,
                "assistant text",
            ),
            (false, true) => (
                &mut self.reasoning_bytes,
                self.limits.max_reasoning_bytes,
                "reasoning text",
            ),
            (true, false) => (
                &mut self.live_assistant_bytes,
                self.limits.max_assistant_bytes,
                "assistant text",
            ),
            (true, true) => (
                &mut self.live_reasoning_bytes,
                self.limits.max_reasoning_bytes,
                "reasoning text",
            ),
        };
        add_cap(used, bytes as u64, cap, label, what)
    }

    /// Check an arguments fragment before appending it to a call whose current
    /// length is `current`.
    pub fn tool_arguments(&mut self, label: &str, current: usize, added: usize) -> Result<()> {
        let next = (current as u64).saturating_add(added as u64);
        anyhow::ensure!(
            next <= self.limits.max_tool_arguments_bytes,
            "provider stream limit exceeded: {label} stream exceeded its per-tool-call argument cap of {} bytes",
            self.limits.max_tool_arguments_bytes
        );
        add_cap(
            &mut self.tool_arguments_total_bytes,
            added as u64,
            self.limits.max_tool_arguments_total_bytes,
            label,
            "total tool-call arguments",
        )
    }
}

fn add_cap(used: &mut u64, added: u64, cap: u64, label: &str, what: &str) -> Result<()> {
    let next = used.saturating_add(added);
    anyhow::ensure!(
        next <= cap,
        "provider stream limit exceeded: {label} stream exceeded its {what} cap of {cap} bytes"
    );
    *used = next;
    Ok(())
}

/// Parse `Retry-After`: delay-seconds, or the HTTP-date form (the IMF-fixdate
/// shape endpoints actually send). A past or invalid date carries no guidance.
fn parse_retry_after(value: &str) -> Option<std::time::Duration> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(std::time::Duration::from_secs(seconds));
    }
    let date = chrono::NaiveDateTime::parse_from_str(value, "%a, %d %b %Y %H:%M:%S GMT").ok()?;
    let at = chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(date, chrono::Utc);
    at.signed_duration_since(chrono::Utc::now()).to_std().ok()
}

pub async fn checked(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if !status.is_success() {
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_retry_after);
        let quota_reset = response
            .headers()
            .get("x-zalthar-quota-reset")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let limits = stream_limits();
        let idle = std::time::Duration::from_secs(limits.idle_timeout_secs.max(1));
        let total = std::time::Duration::from_secs(limits.total_timeout_secs.max(1));
        let body = crate::http::error_text(response, idle, total).await;
        let (plan_quota, message) =
            match quota_message(status, &body, quota_reset.as_deref(), retry_after) {
                Some(message) => (true, message),
                None => (false, http_error(status, &body)),
            };
        return Err(HttpError {
            status: status.as_u16(),
            retry_after,
            plan_quota,
            message,
        }
        .into());
    }
    Ok(response)
}

/// The reset time of a `plan_quota_exceeded` reply: the
/// `x-zalthar-quota-reset` header (epoch seconds or RFC 3339) or
/// `Retry-After`, phrased relative to now.
fn quota_reset(reset: Option<&str>, retry_after: Option<std::time::Duration>) -> Option<String> {
    let at = reset.and_then(|v| {
        let v = v.trim();
        v.parse::<i64>()
            .ok()
            .and_then(|s| chrono::DateTime::from_timestamp(s, 0))
            .map(|d| d.with_timezone(&chrono::Utc))
            .or_else(|| {
                chrono::DateTime::parse_from_rfc3339(v)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc))
            })
    });
    if let Some(at) = at {
        let now = chrono::Utc::now();
        return Some(if at > now {
            format!(
                "in {}",
                crate::provider::zalthar::describe_duration(
                    (at - now).to_std().unwrap_or_default()
                )
            )
        } else {
            format!("at {}", at.format("%Y-%m-%d %H:%M UTC"))
        });
    }
    retry_after.map(|d| format!("in {}", crate::provider::zalthar::describe_duration(d)))
}

/// "… · plan quota resets in 4h 12m" for a `plan_quota_exceeded` body; None
/// for any other error.
fn quota_message(
    status: reqwest::StatusCode,
    body: &str,
    reset: Option<&str>,
    retry_after: Option<std::time::Duration>,
) -> Option<String> {
    let parsed = serde_json::from_str::<Value>(body).ok()?;
    if parsed["error"]["code"].as_str() != Some("plan_quota_exceeded") {
        return None;
    }
    Some(match quota_reset(reset, retry_after) {
        Some(at) => format!("{} · plan quota resets {at}", http_error(status, body)),
        None => format!(
            "{} · plan quota resets at an unknown time",
            http_error(status, body)
        ),
    })
}

/// The platform's verified-email gate (whoami, token exchange, and the
/// gateway) answers 403 with one of these phrases. nyq Pro should say where
/// to fix it instead of a generic "API access denied".
pub(crate) const VERIFY_EMAIL_MESSAGE: &str = "verify your email at app.zalthar.com";

pub(crate) fn email_verification_denied(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("verify your email first")
        || lower.contains("verify your email before using")
        || lower.contains("verified organization owner or admin")
}

/// "API access denied · HTTP 403 · Provider: X · code: message" from a JSON
/// error body; other bodies are shown as an excerpt after the status.
/// A 403 from the platform's verified-email gate is
/// [`VERIFY_EMAIL_MESSAGE`].
pub fn http_error(status: reqwest::StatusCode, body: &str) -> String {
    let code = status.as_u16();
    if code == 403 && email_verification_denied(body) {
        return VERIFY_EMAIL_MESSAGE.to_string();
    }
    let parsed = serde_json::from_str::<Value>(body).ok();
    let Some(error) = parsed
        .as_ref()
        .map(|v| &v["error"])
        .filter(|e| e.is_object() || e.is_string())
    else {
        let excerpt: String = body.trim().chars().take(4096).collect();
        return if excerpt.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {excerpt}")
        };
    };
    let text = |v: &Value| {
        v.as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let message = text(error).or_else(|| text(&error["message"]));
    let kind = text(&error["code"]).or_else(|| text(&error["type"]));
    let provider = text(&error["provider"]);
    let title = if matches!(code, 401 | 403) {
        "API access denied"
    } else {
        "API request failed"
    };
    let mut out = format!("{title} · HTTP {code}");
    if let Some(p) = provider {
        out.push_str(&format!(" · Provider: {p}"));
    }
    let subscription = matches!(
        kind.as_deref(),
        Some(
            "subscription_inactive"
                | "subscription_expired"
                | "inactive_subscription"
                | "expired_subscription"
                | "plan_inactive"
        )
    );
    match (kind, message) {
        (Some(k), Some(m)) if k != m => out.push_str(&format!(" · {k}: {m}")),
        (Some(t), _) | (None, Some(t)) => out.push_str(&format!(" · {t}")),
        (None, None) => {}
    }
    if subscription {
        out.push_str(&format!(
            " · manage or renew nyq Pro at {}",
            crate::provider::zalthar::billing_url()
        ));
    }
    out.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(1024)
        .collect()
}

pub fn string(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

pub fn failure(value: &Value) -> String {
    value
        .pointer("/response/error/message")
        .or_else(|| value.pointer("/error/message"))
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("provider returned an error")
        .to_owned()
}

#[cfg(test)]
pub mod tests {
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc,
    };

    pub static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub fn events(values: &[serde_json::Value]) -> String {
        values
            .iter()
            .map(|v| format!("data: {v}\r\n\r\n"))
            .collect()
    }

    pub async fn server(
        replies: Vec<(u16, String)>,
    ) -> (
        String,
        mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        server_with_headers(
            replies
                .into_iter()
                .map(|(s, b)| (s, String::new(), b))
                .collect(),
        )
        .await
    }

    /// An address that refuses connections while the socket is kept. Freeing
    /// the port instead would let another test's server take it.
    pub fn refusing() -> (tokio::net::TcpSocket, String) {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        (socket, url)
    }

    /// Like [`server`], with extra raw header lines (`"Name: value\r\n"`) per reply.
    pub async fn server_with_headers(
        replies: Vec<(u16, String, String)>,
    ) -> (
        String,
        mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for (status, headers, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 2048];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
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
                            break;
                        }
                    }
                }
                tx.send(String::from_utf8(bytes).unwrap()).unwrap();
                socket.write_all(format!("HTTP/1.1 {status} Test\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\n{headers}Connection: close\r\n\r\n", body.len()).as_bytes()).await.unwrap();
                // Split through SSE framing and UTF-8 boundaries, as real transports can.
                // A client that hits a stream cap drops the socket; that is not a test failure.
                for chunk in body.as_bytes().chunks(7) {
                    if socket.write_all(chunk).await.is_err() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
        });
        (url, rx, task)
    }
}

#[cfg(test)]
mod parsing_tests {
    use eventsource_stream::Eventsource;
    use futures::StreamExt;
    use reqwest::StatusCode;

    #[test]
    fn http_errors() {
        let e = |status: u16, body: &str| {
            super::http_error(StatusCode::from_u16(status).unwrap(), body)
        };
        assert_eq!(
            e(403, r#"{"error":{"code":"model_not_allowed","message":"this key may not use the model","provider":"anthropic"}}"#),
            "API access denied · HTTP 403 · Provider: anthropic · model_not_allowed: this key may not use the model"
        );
        assert_eq!(
            e(
                403,
                r#"{"error":{"message":"A verified organization owner or admin is required to use this API key.","type":"permission_error","code":"permission_denied"}}"#
            ),
            super::VERIFY_EMAIL_MESSAGE
        );
        assert_eq!(
            e(
                403,
                r#"{"_tag":"Forbidden","message":"Verify your email first."}"#
            ),
            super::VERIFY_EMAIL_MESSAGE
        );
        assert_eq!(
            e(
                403,
                r#"{"error":{"message":"Verify your email before using the playground.","code":"permission_denied"}}"#
            ),
            super::VERIFY_EMAIL_MESSAGE
        );
        assert_eq!(
            e(
                403,
                r#"{"error":{"message":"This API key does not have the inference scope.","type":"permission_error","code":"permission_denied"}}"#
            ),
            "API access denied · HTTP 403 · permission_denied: This API key does not have the inference scope."
        );
        assert_eq!(
            e(401, r#"{"error":{"code":"api_key_required","message":"Set OPENCODE_API_KEY\n to use this endpoint."}}"#),
            "API access denied · HTTP 401 · api_key_required: Set OPENCODE_API_KEY to use this endpoint."
        );
        assert_eq!(
            e(
                529,
                r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            ),
            "API request failed · HTTP 529 · overloaded_error: Overloaded"
        );
        assert_eq!(
            e(400, r#"{"error":"bad model"}"#),
            "API request failed · HTTP 400 · bad model"
        );
        assert_eq!(
            e(502, "<html>bad gateway</html>"),
            "HTTP 502 Bad Gateway: <html>bad gateway</html>"
        );
        assert_eq!(
            e(403, r#"{"error":{"code":"subscription_inactive","message":"subscription inactive"}}"#),
            format!(
                "API access denied · HTTP 403 · subscription_inactive: subscription inactive · manage or renew nyq Pro at {}",
                crate::provider::zalthar::billing_url()
            )
        );
        assert_eq!(e(500, ""), "HTTP 500 Internal Server Error");
        assert_eq!(
            e(500, r#"{"detail":"x"}"#),
            r#"HTTP 500 Internal Server Error: {"detail":"x"}"#
        );
    }

    #[test]
    fn retry_after_accepts_delay_seconds_and_http_dates() {
        assert_eq!(
            super::parse_retry_after("0"),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(
            super::parse_retry_after("12"),
            Some(std::time::Duration::from_secs(12))
        );
        assert_eq!(super::parse_retry_after("not a date"), None);
        let at = chrono::Utc::now() + chrono::Duration::seconds(90);
        let value = at.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let parsed = super::parse_retry_after(&value).expect(&value);
        assert!(
            parsed > std::time::Duration::from_secs(60)
                && parsed <= std::time::Duration::from_secs(90),
            "{parsed:?}"
        );
    }

    #[tokio::test]
    async fn checked_caps_error_bodies() {
        let (url, _requests, task) =
            super::tests::server(vec![(500, "x".repeat(crate::http::ERROR_BODY_CAP + 4096))]).await;
        let response = crate::http::client().get(url).send().await.unwrap();
        let err = super::checked(response).await.unwrap_err();
        let http = err.downcast_ref::<super::HttpError>().unwrap();
        assert_eq!(http.status, 500);
        assert!(
            http.message.contains("[error body truncated]"),
            "{}",
            http.message
        );
        assert!(http.message.chars().count() <= 4096 + 64);
        task.abort();
    }

    #[tokio::test]
    async fn fragmented_sse() {
        let wire = ": keepalive\r\nevent: response.output_text.delta\r\ndata: {\"delta\":\"héllo\"}\r\n\r\ndata: [DONE]\n\n";
        let chunks = wire
            .as_bytes()
            .chunks(1)
            .map(|chunk| Ok::<_, std::io::Error>(chunk.to_vec()));
        let mut events = futures::stream::iter(chunks).eventsource();
        let event = events.next().await.unwrap().unwrap();
        assert_eq!(event.event, "response.output_text.delta");
        assert_eq!(event.data, "{\"delta\":\"héllo\"}");
        assert_eq!(events.next().await.unwrap().unwrap().data, "[DONE]");
        assert!(events.next().await.is_none());
    }
}

#[cfg(test)]
mod limit_tests {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use futures::{Stream, StreamExt};

    use super::StreamError;
    use crate::settings::ProviderStreamLimits;

    fn limits(
        max_total_bytes: u64,
        max_event_bytes: u64,
        max_line_bytes: u64,
    ) -> ProviderStreamLimits {
        ProviderStreamLimits {
            max_total_bytes,
            max_event_bytes,
            max_line_bytes,
            idle_timeout_secs: 60,
            total_timeout_secs: 60,
            ..ProviderStreamLimits::default()
        }
    }

    fn frame(
        body: Vec<u8>,
        caps: ProviderStreamLimits,
    ) -> eventsource_stream::EventStream<super::BoundedByteStream> {
        super::bounded(futures::stream::iter([Ok(body)]), caps)
    }

    #[test]
    fn zero_fields_keep_defaults() {
        let limits = super::effective_limits(ProviderStreamLimits {
            max_total_bytes: 0,
            max_items: 3,
            ..ProviderStreamLimits::default()
        });
        assert_eq!(
            limits.max_total_bytes,
            ProviderStreamLimits::default().max_total_bytes
        );
        assert_eq!(limits.max_items, 3);
        assert_eq!(limits.idle_timeout_secs, 180);
    }

    #[test]
    fn budget_rejects_text_arguments_and_item_count() {
        let mut budget = super::Budget::new(ProviderStreamLimits {
            max_assistant_bytes: 4,
            max_reasoning_bytes: 4,
            max_tool_arguments_bytes: 4,
            max_tool_arguments_total_bytes: 6,
            max_items: 2,
            ..ProviderStreamLimits::default()
        });
        budget.text("OpenAI", false, 4).unwrap();
        let err = budget.text("OpenAI", false, 1).unwrap_err().to_string();
        assert!(
            err.contains("assistant text") && err.contains("provider stream limit exceeded"),
            "{err}"
        );
        budget.live_text("Responses", true, 4).unwrap();
        let err = budget
            .live_text("Responses", true, 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("reasoning text"), "{err}");
        budget.tool_arguments("Anthropic", 0, 4).unwrap();
        let err = budget
            .tool_arguments("Anthropic", 4, 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("per-tool-call argument"), "{err}");
        let mut budget = super::Budget::new(ProviderStreamLimits {
            max_tool_arguments_bytes: 8,
            max_tool_arguments_total_bytes: 6,
            ..ProviderStreamLimits::default()
        });
        budget.tool_arguments("OpenAI", 0, 4).unwrap();
        let err = budget
            .tool_arguments("OpenAI", 0, 4)
            .unwrap_err()
            .to_string();
        assert!(err.contains("total tool-call arguments"), "{err}");
        let mut budget = super::Budget::new(ProviderStreamLimits {
            max_items: 1,
            ..ProviderStreamLimits::default()
        });
        budget.item("OpenAI").unwrap();
        let err = budget.item("OpenAI").unwrap_err().to_string();
        assert!(err.contains("content block and tool call"), "{err}");
        let err = budget
            .check_index("Anthropic", "content block", 1)
            .unwrap_err()
            .to_string();
        assert!(err.contains("index 1"), "{err}");
    }

    #[tokio::test]
    async fn split_frames_reset_the_event_cap() {
        let body = b"data: aaaa\n\ndata: bbbb\n\n".to_vec();
        let chunks = body
            .chunks(1)
            .map(|chunk| Ok(chunk.to_vec()))
            .collect::<Vec<_>>();
        let mut events = super::bounded(futures::stream::iter(chunks), limits(10_000, 12, 10_000));
        assert_eq!(events.next().await.unwrap().unwrap().data, "aaaa");
        assert_eq!(events.next().await.unwrap().unwrap().data, "bbbb");
        assert!(events.next().await.is_none());
    }

    #[tokio::test]
    async fn oversized_line_event_and_total_are_rejected() {
        let mut line = b"data: ".to_vec();
        line.extend(std::iter::repeat_n(b'a', 64));
        line.extend(b"\n\n");
        let err = frame(line, limits(10_000, 10_000, 32))
            .next()
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("per-line") && err.contains("provider stream limit exceeded"),
            "{err}"
        );

        let mut event = Vec::new();
        for _ in 0..20 {
            event.extend(b"data: hello\n");
        }
        event.extend(b"\n");
        let err = frame(event, limits(10_000, 40, 1_000))
            .next()
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(err.contains("per-event"), "{err}");

        let err = frame(b"data: hello\n\n".to_vec(), limits(8, 1_000, 1_000))
            .next()
            .await
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(err.contains("total byte"), "{err}");
    }

    struct OneThenHang {
        sent: bool,
    }

    impl Stream for OneThenHang {
        type Item = std::result::Result<Vec<u8>, StreamError>;

        fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            if self.sent {
                return Poll::Pending;
            }
            self.sent = true;
            Poll::Ready(Some(Ok(b"data: hi\n\n".to_vec())))
        }
    }

    #[tokio::test]
    async fn idle_and_total_timeouts_end_the_stream() {
        let idle = ProviderStreamLimits {
            idle_timeout_secs: 1,
            total_timeout_secs: 30,
            ..ProviderStreamLimits::default()
        };
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            super::bounded(futures::stream::pending(), idle).next(),
        )
        .await
        .expect("idle timeout hung")
        .unwrap()
        .unwrap_err()
        .to_string();
        assert!(err.contains("no bytes for 1 seconds"), "{err}");

        let total = ProviderStreamLimits {
            idle_timeout_secs: 30,
            total_timeout_secs: 1,
            ..ProviderStreamLimits::default()
        };
        let err = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let mut events = super::bounded(OneThenHang { sent: false }, total);
            assert_eq!(events.next().await.unwrap().unwrap().data, "hi");
            events.next().await
        })
        .await
        .expect("total timeout hung")
        .unwrap()
        .unwrap_err()
        .to_string();
        assert!(err.contains("total duration cap of 1 seconds"), "{err}");
    }
}
