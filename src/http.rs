//! HTTP clients.
//!
//! With `tls-rustls` (the default) rustls runs on the ring crypto provider with
//! post-quantum key exchange ([`crate::pq_tls`]), installed once before the first client is built. With `tls-native` the
//! platform TLS stack is used and there is no process-wide provider to install.

#[cfg(feature = "tls-rustls")]
use std::sync::Once;
use std::time::Duration;

use futures::StreamExt;

/// Install the process-wide rustls provider. Clients built by dependencies
/// (rmcp's OAuth and transports) rely on it too, so it runs before any of them.
/// A no-op with `tls-native`.
#[cfg(feature = "tls-rustls")]
pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        crate::pq_tls::install();
    });
}

#[cfg(not(feature = "tls-rustls"))]
pub fn init() {}

/// Report an `SSL_CERT_FILE` that cannot be used, which otherwise surfaces as
/// a panic or an unexplained TLS failure when the first client is built.
pub fn check_ca_file() -> anyhow::Result<()> {
    if cfg!(all(feature = "tls-rustls", unix, not(target_os = "macos"))) {
        if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
            check_ca(std::path::Path::new(&path))?;
        }
    }
    Ok(())
}

fn check_ca(path: &std::path::Path) -> anyhow::Result<()> {
    use anyhow::Context;
    let text = std::fs::read(path)
        .with_context(|| format!("SSL_CERT_FILE: cannot read {}", path.display()))?;
    anyhow::ensure!(
        text.windows(17).any(|w| w == b"BEGIN CERTIFICATE"),
        "SSL_CERT_FILE: {} has no PEM certificates",
        path.display()
    );
    Ok(())
}

/// The variables that name a proxy for `https://` requests.
const PROXY_VARS: [&str; 4] = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"];

/// Why nyq cannot use the proxy that the variable `name` sets.
pub fn proxy_problem(name: &str, value: &str) -> Option<String> {
    if !PROXY_VARS.contains(&name) && !matches!(name, "HTTP_PROXY" | "http_proxy") {
        return None;
    }
    let (scheme, _) = value.split_once("://")?;
    (!scheme.eq_ignore_ascii_case("http")).then(|| {
        format!("{name}: nyq cannot use a {scheme} proxy, only http://HOST:PORT (it carries https:// requests too)")
    })
}

/// [`proxy_problem`] for each proxy variable that is set.
pub fn proxy_problems() -> Vec<String> {
    PROXY_VARS
        .iter()
        .filter_map(|name| proxy_problem(name, std::env::var(name).ok()?.trim()))
        .collect()
}

fn refused_by_proxy(error: &reqwest::Error, what: &str) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(e) = source {
        if e.to_string().starts_with("tunnel error: ") && e.to_string().contains(what) {
            return true;
        }
        source = e.source();
    }
    false
}

/// A failed request, saying so when the proxy is what failed.
pub fn explain(error: reqwest::Error) -> anyhow::Error {
    let var = PROXY_VARS
        .into_iter()
        .find(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
        .unwrap_or("HTTPS_PROXY");
    let why = if refused_by_proxy(&error, "authorization required") {
        format!("the proxy in {var} wants a name and password: http://USER:PASSWORD@HOST:PORT")
    } else if refused_by_proxy(&error, "underlying connection") {
        format!("cannot connect to the proxy in {var}")
    } else if refused_by_proxy(&error, "") {
        format!("the proxy in {var} refused the connection to this address")
    } else {
        return error.into();
    };
    anyhow::Error::new(error).context(why)
}

pub fn builder() -> reqwest::ClientBuilder {
    init();
    // Probe a silent connection every 5 seconds: one that died with the
    // network is noticed soon after it returns, and after 45 seconds without
    // an answer at the latest. A server that is only thinking still answers.
    reqwest::Client::builder()
        .tcp_keepalive(Duration::from_secs(15))
        .tcp_keepalive_interval(Duration::from_secs(5))
        .tcp_keepalive_retries(6)
}

#[cfg(test)]
pub fn client() -> reqwest::Client {
    init();
    reqwest::Client::new()
}

/// A client builder that never follows redirects, for requests that carry
/// a key or token: reqwest forwards custom headers such as `x-api-key`
/// across a redirect, even to another host.
pub fn no_redirect_builder() -> reqwest::ClientBuilder {
    builder().redirect(reqwest::redirect::Policy::none())
}

/// A [`no_redirect_builder`] client, for one-shot authenticated requests.
pub fn authed_client() -> reqwest::Client {
    no_redirect_builder()
        .build()
        .expect("failed to build the HTTP client")
}

/// One response body read to a byte cap. `truncated` means the cap was hit
/// and the rest of the body was abandoned rather than buffered.
#[derive(Debug)]
pub struct ReadBody {
    pub bytes: Vec<u8>,
    pub truncated: bool,
}

pub const ERROR_BODY_CAP: usize = 64 * 1024;
pub const JSON_BODY_CAP: usize = 8 * 1024 * 1024;
pub const TEXT_BODY_CAP: usize = 8 * 1024 * 1024;
pub const BODY_IDLE_TIMEOUT: Duration = Duration::from_secs(10);
pub const BODY_TOTAL_TIMEOUT: Duration = Duration::from_secs(30);
pub const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// Read a response body without ever materializing more than `max_bytes`.
/// Idle and total deadlines are independent of any request timeout, so a peer
/// cannot keep a one-shot body open indefinitely after sending its headers.
pub async fn read_body(
    response: reqwest::Response,
    max_bytes: usize,
    idle_timeout: Duration,
    total_timeout: Duration,
) -> anyhow::Result<ReadBody> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    let mut truncated = false;
    let total = tokio::time::sleep(total_timeout);
    tokio::pin!(total);
    loop {
        let chunk = tokio::select! {
            _ = &mut total => {
                anyhow::bail!(
                    "response body exceeded its total read timeout of {} seconds",
                    total_timeout.as_secs()
                )
            }
            item = tokio::time::timeout(idle_timeout, stream.next()) => {
                match item {
                    Ok(Some(chunk)) => chunk?,
                    Ok(None) => break,
                    Err(_) => anyhow::bail!(
                        "response body received no bytes for {} seconds",
                        idle_timeout.as_secs()
                    ),
                }
            }
        };
        if chunk.is_empty() {
            continue;
        }
        let room = max_bytes.saturating_sub(bytes.len());
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            truncated = true;
            break;
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(ReadBody { bytes, truncated })
}

/// Text for formatting an error response: capped and truncated, with read
/// failures represented in the string so the original status is not lost.
pub async fn error_text(
    response: reqwest::Response,
    idle_timeout: Duration,
    total_timeout: Duration,
) -> String {
    match read_body(response, ERROR_BODY_CAP, idle_timeout, total_timeout).await {
        Ok(read) => {
            let mut text = String::from_utf8_lossy(&read.bytes).into_owned();
            if read.truncated {
                text.insert_str(0, "[error body truncated] … ");
            }
            text
        }
        Err(error) => format!("[error body unreadable: {error}]"),
    }
}

/// Read a complete body, failing clearly when the cap is exceeded.
pub async fn bytes_body(response: reqwest::Response, max_bytes: usize) -> anyhow::Result<Vec<u8>> {
    let body = read_body(response, max_bytes, BODY_IDLE_TIMEOUT, BODY_TOTAL_TIMEOUT).await?;
    anyhow::ensure!(
        !body.truncated,
        "response body exceeded its cap of {max_bytes} bytes"
    );
    Ok(body.bytes)
}

/// Read a complete UTF-8-ish body, failing clearly when the cap is exceeded.
pub async fn text_body(response: reqwest::Response, max_bytes: usize) -> anyhow::Result<String> {
    let bytes = bytes_body(response, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Read and parse a JSON body, failing clearly when the cap is exceeded.
pub async fn json_body<T: serde::de::DeserializeOwned>(
    response: reqwest::Response,
    max_bytes: usize,
) -> anyhow::Result<T> {
    let bytes = bytes_body(response, max_bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// A request did not receive response headers before its deadline. Kept as a
/// typed error so provider retries can tell it apart from a final HTTP reply.
#[derive(Clone, Copy, Debug)]
pub struct HeaderTimeout {
    pub timeout: Duration,
}

impl std::fmt::Display for HeaderTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.timeout.subsec_nanos() == 0 {
            write!(
                f,
                "timed out waiting for response headers after {} seconds",
                self.timeout.as_secs()
            )
        } else {
            write!(
                f,
                "timed out waiting for response headers after {} milliseconds",
                self.timeout.as_millis()
            )
        }
    }
}

impl std::error::Error for HeaderTimeout {}

/// Whether a transport failure happened before the request could be sent, or
/// only after it may have reached the server. reqwest cannot always tell an
/// upload-side reset apart from a server-side one, so ambiguous errors are
/// deliberately conservative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendFailureStage {
    /// DNS resolution, connection setup or TLS failed before the request was
    /// written. Retrying cannot duplicate server-side processing.
    BeforeSend,
    /// The request body may already have been submitted. A retry can duplicate
    /// server-side processing and billing.
    AfterSend,
}

/// Classify a reqwest submission error for retry accounting. `is_connect`
/// must win first: reqwest wraps connect and request failures in the same
/// top-level `is_request` kind. A timeout or request/body error that is not
/// also a connect error is ambiguous and therefore treated as after-send.
/// A proxy that wants a password will not change its mind: None.
pub fn send_failure_stage(error: &reqwest::Error) -> Option<SendFailureStage> {
    if refused_by_proxy(error, "authorization required") {
        return None;
    }
    if error.is_connect() {
        return Some(SendFailureStage::BeforeSend);
    }
    if error.is_timeout() || error.is_request() || error.is_body() {
        return Some(SendFailureStage::AfterSend);
    }
    None
}

/// Send a request with a deadline for the response headers alone. Request
/// timeouts cover the body too, which makes them wrong for long-lived SSE.
pub async fn send_with_header_timeout(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> anyhow::Result<reqwest::Response> {
    match tokio::time::timeout(timeout, request.send()).await {
        Ok(response) => response.map_err(explain),
        Err(_) => Err(HeaderTimeout { timeout }.into()),
    }
}

pub(crate) const MCP_REDIRECT_MESSAGE: &str =
    "redirects are disabled for MCP servers so credential headers cannot be replayed";

/// Whether `err` is the MCP redirect policy's rejection, however deeply it
/// was wrapped by the transport stack.
pub(crate) fn is_mcp_redirect(mut err: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if err.to_string().contains(MCP_REDIRECT_MESSAGE) {
            return true;
        }
        match err.source() {
            Some(source) => err = source,
            None => return false,
        }
    }
}

/// The client MCP HTTP transports use. It keeps rmcp's idle-pool workaround,
/// and turns every redirect into an error rather than merely returning it:
/// custom credential headers must never be replayed to a redirect target.
pub fn mcp_client() -> reqwest::Client {
    builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            attempt.error(MCP_REDIRECT_MESSAGE)
        }))
        .build()
        .expect("failed to build the MCP HTTP client")
}

/// Whether `url` may carry credentials: `https://`, or plain `http://` only
/// to a loopback host (local development). Anything else would send
/// credentials in cleartext or to a non-URL.
pub fn secure_url(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return false;
    };
    match parsed.scheme() {
        "https" => true,
        "http" => {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            host.eq_ignore_ascii_case("localhost")
                || bare
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// A URL override from environment variable `name`; a value that is not a
/// [`secure_url`] is ignored with a warning so the caller falls back to its
/// default.
pub fn secure_env(name: &str) -> Option<String> {
    let value = std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())?;
    if secure_url(&value) {
        Some(value)
    } else {
        eprintln!("nyq: ignoring {name}: not a secure URL (https, or http to a loopback host)");
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secure_urls_only() {
        for ok in [
            "https://api.zalthar.com",
            "https://api.zalthar.com/v1",
            "http://127.0.0.1:8080",
            "http://localhost:3000/v1",
            "http://[::1]:9000",
        ] {
            assert!(secure_url(ok), "{ok}");
        }
        for bad in [
            "http://evil.example",
            "http://10.0.0.1",
            "http://localhost.evil.example",
            "ftp://api.zalthar.com",
            "javascript:alert(1)",
            "api.zalthar.com",
            "",
        ] {
            assert!(!secure_url(bad), "{bad}");
        }
    }

    #[test]
    fn proxies_nyq_cannot_use_are_named_without_their_password() {
        let p = proxy_problem("https_proxy", "socks5://me:secret@127.0.0.1:1").unwrap();
        assert!(
            p.starts_with("https_proxy: nyq cannot use a socks5 proxy"),
            "{p}"
        );
        assert!(!p.contains("secret"));
        assert!(proxy_problem("HTTPS_PROXY", "http://127.0.0.1:1").is_none());
        assert!(proxy_problem("HTTPS_PROXY", "127.0.0.1:1").is_none());
        assert!(proxy_problem("NO_PROXY", "a://b").is_none());
    }

    #[tokio::test]
    async fn a_proxy_that_refuses_is_named() {
        for (status, says, retry) in [
            (
                "407 Proxy Authentication Required",
                "wants a name and password",
                false,
            ),
            ("403 Forbidden", "refused the connection", true),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy = format!("http://{}", listener.local_addr().unwrap());
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 1024]).await.unwrap();
                let reply = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
                socket.write_all(reply.as_bytes()).await.unwrap();
            });
            let client = builder()
                .proxy(reqwest::Proxy::https(proxy).unwrap())
                .build()
                .unwrap();
            let error = client.get("https://nyq.invalid/").send().await.unwrap_err();
            assert_eq!(send_failure_stage(&error).is_some(), retry);
            let text = format!("{:#}", explain(error));
            assert!(
                text.starts_with("the proxy in ") && text.contains(says),
                "{text}"
            );
        }
    }

    async fn one_response(
        head: String,
        body: Vec<u8>,
        hold_open: bool,
    ) -> (String, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(b"\r\n\r\n") {
                assert_eq!(socket.read(&mut byte).await.unwrap(), 1);
                request.push(byte[0]);
            }
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n{head}\r\n",
                        body.len() + usize::from(hold_open)
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
            socket.write_all(&body).await.unwrap();
            if hold_open {
                std::future::pending::<()>().await;
            }
        });
        (url, task)
    }

    #[tokio::test]
    async fn read_body_stops_at_the_cap() {
        let (url, task) = one_response(String::new(), vec![b'x'; 4096], false).await;
        let response = client().get(url).send().await.unwrap();
        let started = std::time::Instant::now();
        let body = read_body(
            response,
            128,
            Duration::from_secs(1),
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        assert_eq!(body.bytes, vec![b'x'; 128]);
        assert!(body.truncated);
        assert!(started.elapsed() < Duration::from_secs(1));
        task.abort();
    }

    #[tokio::test]
    async fn read_body_times_out_when_the_body_stalls() {
        let (url, task) = one_response(String::new(), b"x".to_vec(), true).await;
        let response = client().get(url).send().await.unwrap();
        let err = read_body(
            response,
            128,
            Duration::from_millis(30),
            Duration::from_secs(2),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("received no bytes"), "{err}");
        task.abort();
    }

    #[tokio::test]
    async fn read_body_has_a_total_deadline() {
        let (url, task) = one_response(String::new(), b"x".to_vec(), true).await;
        let response = client().get(url).send().await.unwrap();
        let err = read_body(
            response,
            128,
            Duration::from_secs(2),
            Duration::from_millis(30),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("total read timeout"), "{err}");
        task.abort();
    }

    #[tokio::test]
    async fn json_body_rejects_overlong_json() {
        let (url, task) = one_response(String::new(), vec![b'x'; 64], false).await;
        let response = client().get(url).send().await.unwrap();
        let err = json_body::<serde_json::Value>(response, 16)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeded its cap of 16 bytes"), "{err}");
        task.abort();
    }

    #[tokio::test]
    async fn send_with_header_timeout_does_not_wait_for_a_silent_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let err = send_with_header_timeout(client().get(url), Duration::from_millis(30))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("response headers"), "{err}");
        task.abort();
    }

    #[test]
    fn secure_env_requires_a_secure_url() {
        const VAR: &str = "NYQ_TEST_SECURE_ENV_URL";
        std::env::remove_var(VAR);
        assert_eq!(secure_env(VAR), None);
        for bad in ["http://evil.example", "not a url", "  "] {
            std::env::set_var(VAR, bad);
            assert_eq!(secure_env(VAR), None, "{bad}");
        }
        std::env::set_var(VAR, "https://api.example/v1");
        assert_eq!(secure_env(VAR).as_deref(), Some("https://api.example/v1"));
        std::env::set_var(VAR, " http://localhost:3000 ");
        assert_eq!(secure_env(VAR).as_deref(), Some("http://localhost:3000"));
        std::env::remove_var(VAR);
    }

    #[test]
    fn an_unusable_ca_file_is_an_error_that_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.pem");
        let err = format!("{:#}", check_ca(&missing).unwrap_err());
        assert!(
            err.contains("SSL_CERT_FILE") && err.contains("missing.pem"),
            "{err}"
        );
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "nothing here").unwrap();
        assert!(check_ca(&empty).is_err());
        let pem = dir.path().join("ca.pem");
        std::fs::write(&pem, "-----BEGIN CERTIFICATE-----\nAA==\n").unwrap();
        check_ca(&pem).unwrap();
    }
}
