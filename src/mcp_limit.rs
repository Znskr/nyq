//! Size and time limits for MCP HTTP bodies.
//!
//! Legacy SSE and streamable HTTP used to buffer a response with
//! `eventsource()`, `.text()` or `.bytes()`. Those reads go through the same
//! capped helpers as provider responses.

use futures::stream::{BoxStream, StreamExt};
use reqwest::header::{HeaderName, HeaderValue, WWW_AUTHENTICATE};
use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, ErrorData, JsonRpcMessage, ServerJsonRpcMessage,
};
use rmcp::transport::common::http_header::{
    EVENT_STREAM_MIME_TYPE, HEADER_LAST_EVENT_ID, HEADER_MCP_PROTOCOL_VERSION, HEADER_SESSION_ID,
    JSON_MIME_TYPE,
};
use rmcp::transport::streamable_http_client::{
    AuthRequiredError, InsufficientScopeError, StreamableHttpClient, StreamableHttpError,
    StreamableHttpPostResponse,
};
use sse_stream::Sse;
use std::borrow::Cow;
use std::collections::HashMap;
use std::pin::Pin;
use std::sync::Arc;

use crate::http::{BODY_IDLE_TIMEOUT, BODY_TOTAL_TIMEOUT, JSON_BODY_CAP};
use crate::settings::ProviderStreamLimits;

/// One SSE event on an MCP stream. Smaller than rmcp's 16 MiB default.
pub const MCP_EVENT_CAP: usize = 1024 * 1024;
/// All SSE bytes on one MCP response.
pub const MCP_SSE_TOTAL_CAP: u64 = 64 * 1024 * 1024;

const RESERVED_HEADERS: &[&str] = &[
    "accept",
    HEADER_SESSION_ID,
    HEADER_MCP_PROTOCOL_VERSION,
    HEADER_LAST_EVENT_ID,
];

/// Caps for an MCP event stream: per event, total bytes, idle and total time.
pub fn mcp_stream_limits() -> ProviderStreamLimits {
    ProviderStreamLimits {
        max_total_bytes: MCP_SSE_TOTAL_CAP,
        max_event_bytes: MCP_EVENT_CAP as u64,
        max_line_bytes: MCP_EVENT_CAP as u64,
        // A quiet server may sit between tool calls. The cap is still finite
        // so a drip of one unfinished event cannot run forever.
        idle_timeout_secs: 15 * 60,
        total_timeout_secs: 24 * 60 * 60,
        ..ProviderStreamLimits::default()
    }
}

fn limits_for(max_event: usize) -> ProviderStreamLimits {
    let cap = (max_event as u64).clamp(1, MCP_EVENT_CAP as u64);
    let mut limits = mcp_stream_limits();
    limits.max_event_bytes = cap;
    limits.max_line_bytes = cap;
    limits
}

/// Legacy SSE and streamable-HTTP event streams, bounded before the parser
/// can append `data:` lines without a limit.
pub fn bounded_events(
    response: reqwest::Response,
    max_event: usize,
) -> Pin<Box<dyn futures::Stream<Item = Result<eventsource_stream::Event, String>> + Send>> {
    let events = crate::provider::sse::events_with_limits(response, limits_for(max_event));
    Box::pin(events.map(|item| item.map_err(|e| e.to_string())))
}

fn to_sse(event: eventsource_stream::Event) -> Sse {
    Sse {
        event: (!event.event.is_empty()).then_some(event.event),
        data: Some(event.data),
        id: (!event.id.is_empty()).then_some(event.id),
        retry: event.retry.map(|d| d.as_millis() as u64),
    }
}

fn boxed_sse(
    response: reqwest::Response,
    max_event: usize,
) -> BoxStream<'static, Result<Sse, sse_stream::Error>> {
    bounded_events(response, max_event)
        .map(|item| match item {
            Ok(event) => Ok(to_sse(event)),
            Err(error) => Err(sse_stream::Error::Body(Box::new(std::io::Error::other(
                error,
            )))),
        })
        .boxed()
}

async fn capped_bytes(
    response: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, StreamableHttpError<BoundError>> {
    crate::http::bytes_body(response, max_bytes)
        .await
        .map_err(|e| StreamableHttpError::UnexpectedServerResponse(Cow::Owned(e.to_string())))
}

/// reqwest client whose POST and GET bodies cannot grow without a cap.
#[derive(Clone)]
pub struct BoundedHttp {
    client: reqwest::Client,
    header_timeout: std::time::Duration,
}

impl BoundedHttp {
    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client,
            header_timeout: crate::http::HEADER_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_header_timeout(client: reqwest::Client, header_timeout: std::time::Duration) -> Self {
        Self {
            client,
            header_timeout,
        }
    }

    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, StreamableHttpError<BoundError>> {
        crate::http::send_with_header_timeout(request, self.header_timeout)
            .await
            .map_err(|e| StreamableHttpError::Client(BoundError::from(e)))
    }
}

#[derive(Debug)]
pub struct BoundError {
    message: String,
    source: Option<reqwest::Error>,
}

impl std::fmt::Display for BoundError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for BoundError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}

impl From<reqwest::Error> for BoundError {
    fn from(error: reqwest::Error) -> Self {
        // Keep the cause chain in the message. rmcp's client-error wrapper
        // displays this string and does not always expose `source()`.
        let mut message = error.to_string();
        let mut next = std::error::Error::source(&error);
        while let Some(cause) = next {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            next = cause.source();
        }
        Self {
            message,
            source: Some(error),
        }
    }
}

impl From<anyhow::Error> for BoundError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            message: format!("{error:#}"),
            source: None,
        }
    }
}

fn header_allowed(name: &HeaderName) -> Result<(), StreamableHttpError<BoundError>> {
    if RESERVED_HEADERS
        .iter()
        .any(|reserved| name.as_str().eq_ignore_ascii_case(reserved))
        && !name
            .as_str()
            .eq_ignore_ascii_case(HEADER_MCP_PROTOCOL_VERSION)
    {
        return Err(StreamableHttpError::ReservedHeaderConflict(
            name.to_string(),
        ));
    }
    Ok(())
}

fn apply_headers(
    mut builder: reqwest::RequestBuilder,
    headers: HashMap<HeaderName, HeaderValue>,
) -> Result<reqwest::RequestBuilder, StreamableHttpError<BoundError>> {
    for (name, value) in headers {
        header_allowed(&name)?;
        builder = builder.header(name, value);
    }
    Ok(builder)
}

fn scope_from_header(header: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let key = "scope=";
    let pos = lower.find(key)?;
    let value = &header[pos + key.len()..];
    if let Some(stripped) = value.strip_prefix('"') {
        return stripped.find('"').map(|end| stripped[..end].to_string());
    }
    let end = value
        .find(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .unwrap_or(value.len());
    (end > 0).then(|| value[..end].to_string())
}

fn parse_json_rpc_error(body: &str) -> Option<ServerJsonRpcMessage> {
    match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(message @ JsonRpcMessage::Error(_)) => Some(message),
        _ => None,
    }
}

fn legacy_discover(
    message: &ClientJsonRpcMessage,
    session_was_attached: bool,
    status: reqwest::StatusCode,
    body: &str,
) -> Option<StreamableHttpPostResponse> {
    if session_was_attached
        || !status.is_client_error()
        || matches!(
            status,
            reqwest::StatusCode::UNAUTHORIZED | reqwest::StatusCode::FORBIDDEN
        )
    {
        return None;
    }
    let ClientJsonRpcMessage::Request(request) = message else {
        return None;
    };
    if !matches!(request.request, ClientRequest::DiscoverRequest(_)) {
        return None;
    }
    let error = match serde_json::from_str::<ServerJsonRpcMessage>(body) {
        Ok(ServerJsonRpcMessage::Error(error)) => error.error,
        _ => ErrorData::invalid_request(
            format!("server/discover rejected with HTTP {status}: {body}"),
            None,
        ),
    };
    Some(StreamableHttpPostResponse::Json(
        ServerJsonRpcMessage::error(error, Some(request.id.clone())),
        None,
    ))
}

fn auth_challenge(
    response: &reqwest::Response,
) -> Result<Option<StreamableHttpError<BoundError>>, StreamableHttpError<BoundError>> {
    let status = response.status();
    let Some(header) = response.headers().get(WWW_AUTHENTICATE) else {
        return Ok(None);
    };
    let text = header.to_str().map_err(|_| {
        StreamableHttpError::UnexpectedServerResponse(Cow::Borrowed(
            "invalid www-authenticate header value",
        ))
    })?;
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Ok(Some(StreamableHttpError::AuthRequired(
            AuthRequiredError::new(text.to_string()),
        )));
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Ok(Some(StreamableHttpError::InsufficientScope(
            InsufficientScopeError::new(text.to_string(), scope_from_header(text)),
        )));
    }
    Ok(None)
}

impl StreamableHttpClient for BoundedHttp {
    type Error = BoundError;

    async fn post_message(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        self.post_message_with_max_sse_event_size(
            uri,
            message,
            session_id,
            auth_header,
            custom_headers,
            MCP_EVENT_CAP,
        )
        .await
    }

    async fn post_message_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        message: ClientJsonRpcMessage,
        session_id: Option<Arc<str>>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<StreamableHttpPostResponse, StreamableHttpError<Self::Error>> {
        let mut request = self.client.post(uri.as_ref()).header(
            reqwest::header::ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
        );
        if let Some(token) = auth_token {
            request = request.bearer_auth(token);
        }
        request = apply_headers(request, custom_headers)?;
        let session_was_attached = session_id.is_some();
        if let Some(session_id) = session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        let response = self.send(request.json(&message)).await?;
        if let Some(error) = auth_challenge(&response)? {
            return Err(error);
        }
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::ACCEPTED | reqwest::StatusCode::NO_CONTENT
        ) {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if status == reqwest::StatusCode::NOT_FOUND && session_was_attached {
            return Err(StreamableHttpError::SessionExpired);
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .map(|ct| String::from_utf8_lossy(ct.as_bytes()).into_owned());
        let content_length = response.content_length();
        let returned_session = response
            .headers()
            .get(HEADER_SESSION_ID)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        if status.is_success()
            && content_length == Some(0)
            && matches!(
                message,
                ClientJsonRpcMessage::Notification(_)
                    | ClientJsonRpcMessage::Response(_)
                    | ClientJsonRpcMessage::Error(_)
            )
        {
            return Ok(StreamableHttpPostResponse::Accepted);
        }
        if !status.is_success() {
            let body =
                crate::http::error_text(response, BODY_IDLE_TIMEOUT, BODY_TOTAL_TIMEOUT).await;
            if let Some(response) = legacy_discover(&message, session_was_attached, status, &body) {
                return Ok(response);
            }
            if content_type
                .as_deref()
                .is_some_and(|ct| ct.as_bytes().starts_with(JSON_MIME_TYPE.as_bytes()))
            {
                if let Some(parsed) = parse_json_rpc_error(&body) {
                    return Ok(StreamableHttpPostResponse::Json(parsed, returned_session));
                }
            }
            return Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("HTTP {status}: {body}"),
            )));
        }
        match content_type.as_deref() {
            Some(ct) if ct.as_bytes().starts_with(EVENT_STREAM_MIME_TYPE.as_bytes()) => {
                Ok(StreamableHttpPostResponse::Sse(
                    boxed_sse(response, max_sse_event_size),
                    returned_session,
                ))
            }
            Some(ct) if ct.as_bytes().starts_with(JSON_MIME_TYPE.as_bytes()) => {
                let body = capped_bytes(response, JSON_BODY_CAP).await?;
                match serde_json::from_slice::<ServerJsonRpcMessage>(&body) {
                    Ok(parsed) => Ok(StreamableHttpPostResponse::Json(parsed, returned_session)),
                    Err(_)
                        if matches!(
                            message,
                            ClientJsonRpcMessage::Notification(_)
                                | ClientJsonRpcMessage::Response(_)
                                | ClientJsonRpcMessage::Error(_)
                        ) =>
                    {
                        Ok(StreamableHttpPostResponse::Accepted)
                    }
                    Err(error) => Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                        format!("could not parse JSON response as ServerJsonRpcMessage: {error}"),
                    ))),
                }
            }
            _ => Err(StreamableHttpError::UnexpectedContentType(content_type)),
        }
    }

    async fn delete_session(
        &self,
        uri: Arc<str>,
        session: Arc<str>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<(), StreamableHttpError<Self::Error>> {
        let mut request = self.client.delete(uri.as_ref());
        if let Some(token) = auth_token {
            request = request.bearer_auth(token);
        }
        request = request.header(HEADER_SESSION_ID, session.as_ref());
        request = apply_headers(request, custom_headers)?;
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Ok(());
        }
        // Read and discard a capped body so a huge error page is not buffered.
        let status = response.status();
        let _ = crate::http::error_text(response, BODY_IDLE_TIMEOUT, BODY_TOTAL_TIMEOUT).await;
        if status.is_success() {
            Ok(())
        } else {
            Err(StreamableHttpError::UnexpectedServerResponse(Cow::Owned(
                format!("HTTP {status}"),
            )))
        }
    }

    async fn get_stream(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_header: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
    ) -> Result<BoxStream<'static, Result<Sse, sse_stream::Error>>, StreamableHttpError<Self::Error>>
    {
        self.get_stream_with_max_sse_event_size(
            uri,
            session_id,
            last_event_id,
            auth_header,
            custom_headers,
            MCP_EVENT_CAP,
        )
        .await
    }

    async fn get_stream_with_max_sse_event_size(
        &self,
        uri: Arc<str>,
        session_id: Option<Arc<str>>,
        last_event_id: Option<String>,
        auth_token: Option<String>,
        custom_headers: HashMap<HeaderName, HeaderValue>,
        max_sse_event_size: usize,
    ) -> Result<BoxStream<'static, Result<Sse, sse_stream::Error>>, StreamableHttpError<Self::Error>>
    {
        let mut request = self.client.get(uri.as_ref()).header(
            reqwest::header::ACCEPT,
            [EVENT_STREAM_MIME_TYPE, JSON_MIME_TYPE].join(", "),
        );
        if let Some(session_id) = session_id {
            request = request.header(HEADER_SESSION_ID, session_id.as_ref());
        }
        if let Some(last_event_id) = last_event_id {
            request = request.header(HEADER_LAST_EVENT_ID, last_event_id);
        }
        if let Some(token) = auth_token {
            request = request.bearer_auth(token);
        }
        request = apply_headers(request, custom_headers)?;
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::METHOD_NOT_ALLOWED {
            return Err(StreamableHttpError::ServerDoesNotSupportSse);
        }
        if let Some(error) = auth_challenge(&response)? {
            return Err(error);
        }
        let response = response
            .error_for_status()
            .map_err(|e| StreamableHttpError::Client(BoundError::from(e)))?;
        match response.headers().get(reqwest::header::CONTENT_TYPE) {
            Some(ct)
                if ct.as_bytes().starts_with(EVENT_STREAM_MIME_TYPE.as_bytes())
                    || ct.as_bytes().starts_with(JSON_MIME_TYPE.as_bytes()) => {}
            Some(ct) => {
                return Err(StreamableHttpError::UnexpectedContentType(Some(
                    String::from_utf8_lossy(ct.as_bytes()).into_owned(),
                )));
            }
            None => return Err(StreamableHttpError::UnexpectedContentType(None)),
        }
        Ok(boxed_sse(response, max_sse_event_size))
    }
}

/// Error bodies stay within the shared error-body cap.
#[cfg(test)]
async fn capped_error_text(response: reqwest::Response) -> String {
    crate::http::error_text(response, BODY_IDLE_TIMEOUT, BODY_TOTAL_TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::ERROR_BODY_CAP;
    use std::time::Duration;

    use futures::StreamExt;

    fn limits_small() -> ProviderStreamLimits {
        ProviderStreamLimits {
            idle_timeout_secs: 1,
            total_timeout_secs: 30,
            ..mcp_stream_limits()
        }
    }

    #[tokio::test]
    async fn sse_event_over_the_cap_fails() {
        let mut data = b"data: ".to_vec();
        data.extend(vec![b'x'; MCP_EVENT_CAP + 64]);
        data.extend_from_slice(b"\n\n");
        let stream = futures::stream::iter(vec![Ok::<_, crate::provider::sse::StreamError>(data)]);
        let mut events = crate::provider::sse::bounded(stream, mcp_stream_limits());
        let mut failed = false;
        while let Some(item) = events.next().await {
            if let Err(error) = item {
                assert!(
                    error.to_string().contains("per-event") || error.to_string().contains("cap"),
                    "{error}"
                );
                failed = true;
                break;
            }
        }
        assert!(failed, "an oversized SSE event was accepted");
    }

    #[tokio::test]
    async fn sse_idle_timeout_fires() {
        let stream =
            futures::stream::pending::<Result<Vec<u8>, crate::provider::sse::StreamError>>();
        let mut events = crate::provider::sse::bounded(stream, limits_small());
        let item = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .expect("idle timeout did not fire");
        let error = item
            .expect("stream ended")
            .expect_err("idle stream succeeded");
        assert!(
            error.to_string().contains("no bytes") || error.to_string().contains("idle"),
            "{error}"
        );
    }

    async fn serve(status: &str, headers: &str, body: &[u8]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let body = body.to_vec();
        let status = status.to_string();
        let headers = headers.to_string();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let head = format!(
                "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, head.as_bytes()).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, &body).await;
        });
        format!("http://{addr}/")
    }

    #[tokio::test]
    async fn streamable_requests_have_a_response_header_deadline() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let client = BoundedHttp::with_header_timeout(
            crate::http::client(),
            Duration::from_millis(30),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            client.delete_session(
                Arc::from(url.as_str()),
                Arc::from("session"),
                None,
                HashMap::new(),
            ),
        )
        .await
        .expect("the header deadline did not fire");
        let err = result.expect_err("a silent server produced a response");
        assert!(
            format!("{err:?}").contains("response headers"),
            "{err:?}"
        );
        task.abort();
    }

    #[tokio::test]
    async fn error_body_is_capped() {
        let url = serve(
            "500 Nope",
            "Content-Type: text/plain\r\n",
            &vec![b'z'; ERROR_BODY_CAP + 4096],
        )
        .await;
        let response = crate::http::client().get(url).send().await.unwrap();
        let text = capped_error_text(response).await;
        assert!(
            text.contains("truncated") || text.len() <= ERROR_BODY_CAP + 64,
            "{text}"
        );
        assert!(text.len() < ERROR_BODY_CAP + 4096);
    }

    #[tokio::test]
    async fn json_body_over_the_cap_fails() {
        let url = serve(
            "200 OK",
            "Content-Type: application/json\r\n",
            &vec![b'{'; JSON_BODY_CAP + 32],
        )
        .await;
        let response = crate::http::client().get(url).send().await.unwrap();
        let error = crate::http::bytes_body(response, JSON_BODY_CAP)
            .await
            .expect_err("oversized JSON body was accepted");
        assert!(error.to_string().contains("cap"), "{error}");
    }

    #[test]
    fn event_cap_is_tighter_than_the_rmcp_default() {
        let limits = mcp_stream_limits();
        assert!(limits.max_event_bytes < 16 * 1024 * 1024);
        assert_eq!(limits.max_event_bytes, MCP_EVENT_CAP as u64);
        assert!(mcp_stream_limits().max_total_bytes > 0);
        assert!(mcp_stream_limits().idle_timeout_secs > 0);
        assert!(mcp_stream_limits().total_timeout_secs > 0);
    }
}
