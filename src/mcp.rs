//! MCP client support: reads server configs and exposes each server's tools as
//! [`Tool`]s named `mcp__<server>__<tool>`. Servers are local processes
//! (stdio), remote streamable-HTTP endpoints (optionally signed in with
//! OAuth) or legacy HTTP+SSE endpoints.
//!
//! The manager is shared: servers connect in the background, and tool-list
//! changes reach the agent's [`Registry`](crate::tools::Registry) as queued
//! patches applied before the next model request.
//!
//! OAuth discovery goes through [`AuthorizationManager::new`]. That client
//! resolves metadata hosts and refuses loopback, private, and link-local
//! addresses unless the MCP URL itself names that class of address.
//! [`AuthorizationManager::new_with_oauth_http_client`] does not apply the
//! resolved-address policy, so nyq does not use it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, CallToolResult, CancelledNotificationParam,
    ClientRequest, ContentBlock, InputRequest, ProgressNotificationParam, ProgressToken,
    ProtocolVersion, ResourceContents, ServerNotification, ServerResult, SubscriptionFilter,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, ClientServiceExt, PeerRequestOptions,
    RunningService,
};
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::auth::{
    AuthClient, AuthError, AuthorizationManager, AuthorizationRequest, AuthorizationSession,
    CredentialStore, StoredCredentials, WWWAuthenticateParams,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{IntoTransport, StreamableHttpClientTransport, Transport as Link};
use rmcp::{Peer, RoleClient};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

use tokio_util::sync::CancellationToken;

use crate::mcp_client::{Client, Elicitor, TerminalElicitor};
use crate::tools::{Answer, LiveTools, Tool, ToolCtx, ToolOutput, ToolPatch};
use crate::types::ToolSpec;

// Resolve batch-file launchers explicitly: Windows process lookup only adds .exe.
#[cfg(any(windows, test))]
fn resolve_launcher(command: &str, paths: &[PathBuf], extensions: &str) -> PathBuf {
    // npm ships an extensionless `npx` shell script next to `npx.cmd`; Windows
    // cannot run the former, so PATHEXT matches win. Relative or empty PATH
    // entries would resolve into the workspace and are skipped.
    for dir in paths.iter().filter(|d| d.is_absolute()) {
        if Path::new(command).extension().is_none() {
            for ext in extensions.split(';').filter(|e| e.starts_with('.')) {
                let candidate = dir.join(format!("{command}{ext}"));
                if candidate.is_file() {
                    return candidate;
                }
            }
        }
        let base = dir.join(command);
        if base.is_file() && Path::new(command).extension().is_some() {
            return base;
        }
    }
    command.into()
}

/// Defaults for the per-server `startup_timeout_ms` and `operation_timeout_ms`.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
const OPERATION_TIMEOUT: Duration = Duration::from_secs(300);
/// A tool call ends after this long (or `operation_timeout_ms` when that is
/// longer) even while the server reports progress.
const CALL_CAP: Duration = Duration::from_secs(600);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(300);
/// A stopped server is started again after 1, 2, 4, … seconds, at most this
/// often in a row. The count starts over once it has been up for a while.
const RESTART_LIMIT: u32 = 8;
const RETRY_UNIT: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 1000 });
const RETRY_CAP: u32 = 30;
const STEADY: Duration = Duration::from_secs(60);
/// How often a connection is looked at, to notice that its server stopped.
const WATCH: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });
/// A local server without calls for this long is stopped until the next one.
const IDLE_AFTER: Duration = Duration::from_secs(600);
/// Rounds of input a server may ask for within one call.
const INPUT_ROUNDS: usize = 10;
/// Asking for the current protocol first takes up to 10 seconds with a server
/// that ignores it, so a shorter startup limit goes straight to `initialize`.
const DISCOVER_NEEDS: Duration = Duration::from_secs(15);
/// Re-listing after a `list_changed` notification.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(30);

/// Credentials nyq itself uses that must not leak into every MCP server
/// process. A server configuration can still pass any of these explicitly.
const MCP_INHERITED_ENV_DENY: &[&str] = &[
    "ZALTHAR_API_KEY",
    "OPENCODE_API_KEY",
    "XAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "DEEPSEEK_API_KEY",
    "NYQ_API_KEY",
    "OPENAI_API_KEY",
    // Path to the ChatGPT/Codex OAuth credentials.
    "NYQ_CODEX_AUTH",
    // Credentials used for authenticated GitHub upgrade checks.
    "GITHUB_TOKEN",
    "GH_TOKEN",
];

#[cfg(windows)]
fn env_name_eq(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(not(windows))]
fn env_name_eq(a: &str, b: &str) -> bool {
    a == b
}

fn sensitive_inherited_env(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        MCP_INHERITED_ENV_DENY
            .iter()
            .any(|denied| env_name_eq(name, denied))
    })
}

/// The parent environment for a stdio server: everything except credentials
/// nyq uses. Explicit server `env` entries are applied afterwards, so a user
/// can intentionally pass one of the denied names to that one server.
pub(crate) fn scrub_inherited_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    if crate::envscrub::enabled() {
        return crate::envscrub::scrub(vars, &crate::envscrub::passthrough());
    }
    vars.into_iter()
        .filter(|(name, _)| !sensitive_inherited_env(name))
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    /// `<home>/mcp.json` — trusted, connected at startup.
    Profile,
    /// `<cwd>/.mcp.json` — connected only on explicit `/mcp connect`.
    Project,
}

#[derive(Clone)]
pub enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<PathBuf>,
    },
    /// Streamable HTTP. `headers` are already env-expanded and may hold secrets.
    Http {
        url: String,
        headers: BTreeMap<String, String>,
    },
    /// The legacy HTTP+SSE transport (an event stream plus a POST endpoint).
    Sse {
        url: String,
        headers: BTreeMap<String, String>,
    },
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Transport::Stdio {
                command,
                args,
                cwd,
                env,
            } => f
                .debug_struct("Stdio")
                .field("command", command)
                .field("args", args)
                .field("env", &env.keys().collect::<Vec<_>>())
                .field("cwd", cwd)
                .finish(),
            Transport::Http { url, headers } | Transport::Sse { url, headers } => f
                .debug_struct(if matches!(self, Transport::Sse { .. }) {
                    "Sse"
                } else {
                    "Http"
                })
                .field("url", url)
                .field("headers", &headers.keys().collect::<Vec<_>>())
                .finish(),
        }
    }
}

/// OAuth settings for one HTTP server (`"oauth": {...}`).
#[derive(Clone, Debug, Default)]
pub struct OAuthOptions {
    /// A client registered with the authorization server ahead of time;
    /// without it nyq registers itself dynamically.
    pub client_id: Option<String>,
    /// Environment variable holding that client's secret, read at sign-in.
    pub client_secret_env: Option<String>,
    /// Client ID Metadata Document, for authorization servers that accept one.
    pub client_metadata_url: Option<String>,
    /// Fixed port of the sign-in callback; any free one without it.
    pub callback_port: Option<u16>,
    /// Scopes to request (in addition to any the server asks for).
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct ServerOptions {
    /// `false` keeps the server configured but not started.
    pub enabled: bool,
    /// Startup fails when this server cannot connect.
    pub required: bool,
    /// Limit for starting, initializing and listing tools.
    pub startup_timeout: Duration,
    /// How long a tool call may go without an answer or progress (resource
    /// and prompt requests use at most 60s).
    pub operation_timeout: Duration,
    /// How often in a row a server that stops is started again.
    pub restart_limit: u32,
    pub oauth: OAuthOptions,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            enabled: true,
            required: false,
            startup_timeout: STARTUP_TIMEOUT,
            operation_timeout: OPERATION_TIMEOUT,
            restart_limit: RESTART_LIMIT,
            oauth: OAuthOptions::default(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub name: String,
    pub transport: Transport,
    pub scope: Scope,
    pub options: ServerOptions,
    /// The `.mcp.json` a project server comes from. Its saved sign-in is kept
    /// apart from the profile's and other projects'.
    pub project: Option<PathBuf>,
}

impl ServerConfig {
    pub fn new(name: impl Into<String>, transport: Transport, scope: Scope) -> Self {
        Self {
            name: name.into(),
            transport,
            scope,
            options: ServerOptions::default(),
            project: None,
        }
    }

    /// The file holding this server's sign-in. Stdio servers have none.
    pub fn credential_file(&self, home: &Path) -> Option<PathBuf> {
        let endpoint = canonical_endpoint(&self.transport)
            .ok()
            .filter(|e| !e.is_empty())?;
        self.credential_path(home, &endpoint).ok()
    }

    fn credential_path(&self, home: &Path, endpoint: &str) -> Result<PathBuf> {
        let Some(project) = &self.project else {
            return credential_path(home, &self.name, endpoint);
        };
        use sha2::{Digest, Sha256};
        let file = crate::winpath::canonicalize(project).unwrap_or_else(|_| project.clone());
        let key = format!("{}\n{}\n{endpoint}", file.to_string_lossy(), self.name);
        let digest: String = Sha256::digest(key.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        // `credential_path` escapes `_` in names, so this cannot collide with it.
        Ok(home
            .join("mcp-auth")
            .join(format!("project__{digest}.json")))
    }
}

/// Read `{"mcpServers": {name: {...}}}` (or `{"mcp": {...}}`) from the profile
/// and project files. Stdio entries have `command` (a string or an array)/
/// `args`/`env` (or `environment`)/`cwd`; HTTP and SSE entries have `url`,
/// optional `headers`, `header_env` and `bearer_token_env`. `${VAR}` and
/// `${VAR:-default}` are expanded in commands, arguments, env values, URLs and
/// headers — for project servers only once they are trusted. Missing files
/// are not an error; malformed entries are reported in the second tuple
/// element as warnings.
pub fn load_configs(home: &Path, cwd: &Path) -> (Vec<ServerConfig>, Vec<String>) {
    let loaded = load(home, cwd);
    (loaded.servers, loaded.warnings)
}

/// An entry that could not be used.
pub struct Skipped {
    pub name: String,
    pub scope: Scope,
    /// The state `nyq mcp list` shows for it.
    pub status: &'static str,
    pub why: String,
}

#[derive(Default)]
pub struct Loaded {
    pub servers: Vec<ServerConfig>,
    pub warnings: Vec<String>,
    pub skipped: Vec<Skipped>,
    /// A file could not be read or parsed, so servers may be missing here.
    pub broken: bool,
}

/// [`load_configs`], with what became of the entries it left out.
pub fn load(home: &Path, cwd: &Path) -> Loaded {
    let mut loaded = Loaded::default();
    for (path, scope) in [
        (home.join("mcp.json"), Scope::Profile),
        (cwd.join(".mcp.json"), Scope::Project),
    ] {
        let read = match scope {
            Scope::Profile => std::fs::read_to_string(&path),
            Scope::Project => read_project_file(&path),
        };
        let text = match read {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                loaded.broken = true;
                loaded.warnings.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        let trusted = match scope {
            Scope::Profile => HashSet::new(),
            Scope::Project => crate::mcp_cli::trusted_project(home, cwd),
        };
        let start = loaded.servers.len();
        if let Err(e) = parse_file(&text, &path, scope, &trusted, &mut loaded) {
            loaded.broken = true;
            loaded.warnings.push(format!("{}: {e}", path.display()));
        }
        // Stable order regardless of JSON map ordering: by name within each file.
        loaded.servers[start..].sort_by(|a, b| a.name.cmp(&b.name));
    }
    loaded
}

/// A project's `.mcp.json` comes with the repository, so it must be a plain
/// file (not a link to somewhere else) of a sensible size.
pub(crate) fn read_project_file(path: &Path) -> std::io::Result<String> {
    const MAX: u64 = 1024 * 1024;
    let refuse = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why.to_string());
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(refuse("not read: it must be a regular file, not a link"));
    }
    if meta.len() > MAX {
        return Err(refuse("not read: it is larger than 1 MiB"));
    }
    std::fs::read_to_string(path)
}

/// A root key that looks like a misspelled `mcpServers`.
pub(crate) fn misspelled_key(root: &Map<String, Value>) -> Option<&String> {
    root.keys().find(|key| {
        let folded = key.to_ascii_lowercase().replace(['_', '-'], "");
        *key != "mcpServers"
            && matches!(
                folded.as_str(),
                "servers" | "mcpservers" | "mcpserver" | "mcpserverconfig"
            )
    })
}

/// The server map of a config file: `mcpServers`, or `mcp` as an alias.
pub fn server_entries(root: &Map<String, Value>) -> Result<Option<&Map<String, Value>>> {
    let (key, entries) = match (root.get("mcpServers"), root.get("mcp")) {
        (Some(e), _) => ("mcpServers", e),
        (None, Some(e)) => ("mcp", e),
        (None, None) => return Ok(None),
    };
    entries
        .as_object()
        .map(Some)
        .ok_or_else(|| anyhow!("\"{key}\" must be an object"))
}

fn parse_file(
    text: &str,
    path: &Path,
    scope: Scope,
    trusted: &HashSet<String>,
    loaded: &mut Loaded,
) -> Result<()> {
    let root: Value = serde_json::from_str(text).context("invalid JSON")?;
    let root = root
        .as_object()
        .ok_or_else(|| anyhow!("must contain a JSON object"))?;
    if let Some(key) = misspelled_key(root) {
        loaded.warnings.push(format!(
            "{}: \"{key}\" is not read; did you mean \"mcpServers\"?",
            path.display()
        ));
    }
    let Some(entries) = server_entries(root)? else {
        return Ok(());
    };
    let base = path.parent().unwrap_or(Path::new("."));
    for (name, entry) in entries {
        let env = Env {
            trusted: scope == Scope::Profile || trusted.contains(name),
            name,
        };
        match parse_server(entry, base, &env) {
            Ok((transport, options)) => {
                if scope == Scope::Profile {
                    if let Some(risk) = exposed(entry, &transport) {
                        loaded
                            .warnings
                            .push(format!("{}: server '{name}': {risk}", path.display()));
                    }
                }
                loaded.servers.push(ServerConfig {
                    name: name.clone(),
                    transport,
                    scope,
                    options,
                    project: (scope == Scope::Project).then(|| path.to_path_buf()),
                });
            }
            Err(e) => {
                let why = format!("{e:#}");
                loaded
                    .warnings
                    .push(format!("{}: server '{name}': {why}", path.display()));
                let status = if !env.trusted && why.contains("only once trusted") {
                    "waiting_for_approval"
                } else if why.contains("unknown transport type") {
                    "not_supported"
                } else if why.contains(" is not set") {
                    "missing_env"
                } else if why.contains("invalid value for header") {
                    "invalid_env"
                } else {
                    "failed"
                };
                loaded.skipped.push(Skipped {
                    name: name.clone(),
                    scope,
                    status,
                    why,
                });
            }
        }
    }
    Ok(())
}

/// Whether an `Authorization` header is written out in an entry rather than
/// read from the environment.
pub(crate) fn literal_authorization(entry: &Value) -> bool {
    entry
        .get("headers")
        .and_then(Value::as_object)
        .is_some_and(|headers| {
            headers.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case("authorization")
                    && v.as_str().is_some_and(|v| !v.contains("${"))
            })
        })
}

/// What puts a profile server's credentials at risk. Such entries still load.
fn exposed(entry: &Value, transport: &Transport) -> Option<String> {
    let (Transport::Http { url, headers } | Transport::Sse { url, headers }) = transport else {
        return None;
    };
    if !headers.is_empty() && !crate::http::secure_url(url) {
        return Some(
            "its headers are sent over plain http, readable on the way; use an https:// URL".into(),
        );
    }
    literal_authorization(entry).then(|| {
        "the Authorization header is written in the file; \"bearer_token_env\" keeps the token out of it"
            .into()
    })
}

/// Reads the environment for a trusted entry. An untrusted project entry may
/// neither read environment variables nor send credentials.
struct Env<'a> {
    trusted: bool,
    name: &'a str,
}

impl Env<'_> {
    fn expand(&self, s: &str) -> Result<String> {
        if self.trusted {
            return expand_env(s);
        }
        if s.contains("${") {
            bail!(
                "skipped: it reads environment variables, which project servers may do only once trusted \
                 (nyq mcp trust approve {})",
                self.name
            );
        }
        Ok(s.to_string())
    }

    fn secret(&self, what: &str) -> Result<()> {
        if !self.trusted {
            bail!("skipped: it sets {what}; project servers may send credentials only once trusted (nyq mcp trust approve {})", self.name);
        }
        Ok(())
    }
}

fn parse_server(v: &Value, base: &Path, env: &Env) -> Result<(Transport, ServerOptions)> {
    let obj = v.as_object().ok_or_else(|| anyhow!("must be an object"))?;
    let options = parse_options(obj)?;
    let transport = match obj.get("type").and_then(Value::as_str) {
        Some("sse") => parse_http(obj, env, true)?,
        Some("http" | "streamable-http" | "streamable_http" | "streamableHttp" | "remote") => {
            parse_http(obj, env, false)?
        }
        None if obj.contains_key("url") => parse_http(obj, env, false)?,
        None | Some("stdio" | "local") => parse_stdio(obj, base, env)?,
        Some(other) => {
            bail!("skipped: unknown transport type \"{other}\" (use stdio, http or sse)")
        }
    };
    Ok((transport, options))
}

fn parse_options(obj: &Map<String, Value>) -> Result<ServerOptions> {
    let mut o = ServerOptions::default();
    let flag = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(anyhow!("\"{k}\" must be true or false")),
    };
    let count = |k: &str| match obj.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| anyhow!("\"{k}\" must be a non-negative whole number")),
    };
    o.enabled = flag("enabled")?.unwrap_or(true);
    o.required = flag("required")?.unwrap_or(false);
    for (key, slot) in [
        ("startup_timeout_ms", &mut o.startup_timeout),
        ("operation_timeout_ms", &mut o.operation_timeout),
    ] {
        if let Some(ms) = count(key)? {
            anyhow::ensure!(ms > 0, "\"{key}\" must be at least 1");
            *slot = Duration::from_millis(ms);
        }
    }
    if let Some(n) = count("restart_limit")? {
        o.restart_limit = u32::try_from(n).unwrap_or(u32::MAX);
    }
    match obj.get("oauth") {
        None | Some(Value::Null | Value::Bool(_)) => {}
        Some(Value::Object(m)) => {
            let text = |k: &str| match m.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) if !s.is_empty() => Ok(Some(s.clone())),
                Some(_) => Err(anyhow!("\"oauth.{k}\" must be a string")),
            };
            o.oauth.client_id = text("client_id")?;
            o.oauth.client_secret_env = text("client_secret_env")?;
            anyhow::ensure!(
                o.oauth.client_secret_env.is_none() || o.oauth.client_id.is_some(),
                "\"oauth.client_secret_env\" needs \"oauth.client_id\""
            );
            o.oauth.client_metadata_url = text("client_metadata_url")?;
            if let Some(url) = &o.oauth.client_metadata_url {
                anyhow::ensure!(
                    reqwest::Url::parse(url)
                        .is_ok_and(|u| u.scheme() == "https" && u.path() != "/"),
                    "\"oauth.client_metadata_url\" must be an https:// URL of a document"
                );
            }
            o.oauth.callback_port = match m.get("callback_port") {
                None | Some(Value::Null) => None,
                Some(v) => Some(
                    v.as_u64()
                        .and_then(|n| u16::try_from(n).ok())
                        .filter(|n| *n > 0)
                        .ok_or_else(|| {
                            anyhow!("\"oauth.callback_port\" must be a port from 1 to 65535")
                        })?,
                ),
            };
            o.oauth.scopes = match m.get("scopes") {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::String(s)) => s.split_whitespace().map(String::from).collect(),
                Some(Value::Array(a)) => a
                    .iter()
                    .map(|x| {
                        x.as_str()
                            .map(String::from)
                            .ok_or_else(|| anyhow!("\"oauth.scopes\" must be strings"))
                    })
                    .collect::<Result<_>>()?,
                Some(_) => bail!("\"oauth.scopes\" must be an array of strings"),
            };
        }
        Some(_) => bail!("\"oauth\" must be an object"),
    }
    Ok(o)
}

fn strings(v: &[Value], what: &str) -> Result<Vec<String>> {
    v.iter()
        .map(|x| {
            x.as_str()
                .map(String::from)
                .ok_or_else(|| anyhow!("\"{what}\" must be strings"))
        })
        .collect()
}

fn parse_stdio(obj: &Map<String, Value>, base: &Path, env: &Env) -> Result<Transport> {
    let (command, mut args) = match obj.get("command") {
        Some(Value::String(c)) if !c.is_empty() => (c.clone(), Vec::new()),
        Some(Value::Array(a)) if !a.is_empty() => {
            let mut all = strings(a, "command")?;
            let program = all.remove(0);
            anyhow::ensure!(!program.is_empty(), "missing \"command\"");
            (program, all)
        }
        _ => bail!("missing \"command\""),
    };
    match obj.get("args") {
        None | Some(Value::Null) => {}
        Some(Value::Array(a)) => args.extend(strings(a, "args")?),
        Some(_) => bail!("\"args\" must be an array"),
    }
    let (key, vars) = match (obj.get("env"), obj.get("environment")) {
        (Some(v), _) => ("env", v),
        (None, Some(v)) => ("environment", v),
        (None, None) => ("env", &Value::Null),
    };
    let mut vars_out = BTreeMap::new();
    match vars {
        Value::Null => {}
        Value::Object(m) => {
            for (k, x) in m {
                let raw = match x {
                    Value::String(s) => s.clone(),
                    Value::Number(_) | Value::Bool(_) => x.to_string(),
                    _ => bail!("\"{key}.{k}\" must be a string"),
                };
                vars_out.insert(
                    k.clone(),
                    env.expand(&raw).with_context(|| format!("\"{key}.{k}\""))?,
                );
            }
        }
        _ => bail!("\"{key}\" must be an object"),
    }
    let cwd = match obj.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(base.join(env.expand(s).context("\"cwd\"")?)),
        Some(_) => bail!("\"cwd\" must be a string"),
    };
    let command = env.expand(&command).context("\"command\"")?;
    let args = args
        .iter()
        .map(|a| env.expand(a).context("\"args\""))
        .collect::<Result<_>>()?;
    Ok(Transport::Stdio {
        command,
        args,
        env: vars_out,
        cwd,
    })
}

fn parse_http(obj: &Map<String, Value>, env: &Env, sse: bool) -> Result<Transport> {
    let raw = obj
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing \"url\""))?;
    let url = env.expand(raw).context("\"url\"")?;
    let parsed = reqwest::Url::parse(&url).map_err(|e| anyhow!("invalid \"url\": {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("\"url\" must be http:// or https://");
    }
    let mut headers = BTreeMap::new();
    let mut add = |k: &str, value: String| -> Result<()> {
        HeaderName::from_bytes(k.as_bytes()).map_err(|_| anyhow!("invalid header name \"{k}\""))?;
        HeaderValue::from_str(&value).map_err(|_| anyhow!("invalid value for header \"{k}\""))?;
        headers.insert(k.to_string(), value);
        Ok(())
    };
    match obj.get("headers") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            for (k, x) in m {
                let raw = x
                    .as_str()
                    .ok_or_else(|| anyhow!("\"headers.{k}\" must be a string"))?;
                if k.eq_ignore_ascii_case("authorization") {
                    env.secret("an Authorization header")?;
                }
                add(
                    k,
                    env.expand(raw)
                        .with_context(|| format!("\"headers.{k}\""))?,
                )?;
            }
        }
        Some(_) => bail!("\"headers\" must be an object"),
    }
    match obj.get("header_env") {
        None | Some(Value::Null) => {}
        Some(Value::Object(m)) => {
            env.secret("\"header_env\"")?;
            for (k, x) in m {
                let var = x.as_str().ok_or_else(|| {
                    anyhow!("\"header_env.{k}\" must name an environment variable")
                })?;
                let value = std::env::var(var).map_err(|_| {
                    anyhow!("environment variable {var} (for header {k}) is not set")
                })?;
                add(k, value)?;
            }
        }
        Some(_) => bail!("\"header_env\" must be an object"),
    }
    match obj.get("bearer_token_env") {
        None | Some(Value::Null) => {}
        Some(Value::String(var)) => {
            env.secret("\"bearer_token_env\"")?;
            let token =
                std::env::var(var).map_err(|_| anyhow!("environment variable {var} is not set"))?;
            headers.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
            headers.insert("Authorization".into(), format!("Bearer {}", token.trim()));
        }
        Some(_) => bail!("\"bearer_token_env\" must be a string"),
    }
    Ok(if sse {
        Transport::Sse { url, headers }
    } else {
        Transport::Http { url, headers }
    })
}

/// Replace `${VAR}` with the environment variable's value, or with `default`
/// in `${VAR:-default}` when it is unset or empty; unset without a default is
/// an error.
fn expand_env(s: &str) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("${") {
        let end = rest[start..]
            .find('}')
            .ok_or_else(|| anyhow!("unterminated ${{...}} in \"{s}\""))?
            + start;
        let inner = &rest[start + 2..end];
        let (var, default) = match inner.split_once(":-") {
            Some((v, d)) => (v, Some(d)),
            None => (inner, None),
        };
        if var.is_empty() || !var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            bail!(
                "invalid variable name \"{var}\" in \"{s}\" (use ${{NAME}} or ${{NAME:-default}})"
            );
        }
        let value = match (std::env::var(var), default) {
            (Ok(v), Some(d)) if v.is_empty() => d.to_string(),
            (Ok(v), _) => v,
            (Err(_), Some(d)) => d.to_string(),
            (Err(_), None) => bail!("environment variable {var} is not set (set it, or write ${{{var}:-default}} for a fallback)"),
        };
        out.push_str(&rest[..start]);
        out.push_str(&value);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

// ------------------------------------------------------------------ docker

/// A `docker run` server: the container id is written to `cidfile` so the
/// container can be removed when the server is closed.
struct Docker {
    program: PathBuf,
    cidfile: PathBuf,
}

/// `docker run …` gains `--cidfile` (unless it already has one).
fn docker_run(program: &Path, args: &[String]) -> Option<(Vec<String>, Docker)> {
    let stem = program.file_stem()?.to_str()?;
    if !stem.eq_ignore_ascii_case("docker") || args.first().map(String::as_str) != Some("run") {
        return None;
    }
    if args
        .iter()
        .any(|a| a == "--cidfile" || a.starts_with("--cidfile="))
    {
        return None;
    }
    let cidfile =
        std::env::temp_dir().join(format!("nyq-mcp-{}.cid", uuid::Uuid::new_v4().simple()));
    let mut out = vec![
        "run".to_string(),
        "--cidfile".to_string(),
        cidfile.display().to_string(),
    ];
    out.extend(args[1..].iter().cloned());
    Some((
        out,
        Docker {
            program: program.to_path_buf(),
            cidfile,
        },
    ))
}

impl Docker {
    async fn remove(&self) {
        if let Ok(id) = tokio::fs::read_to_string(&self.cidfile).await {
            let id = id.trim();
            if !id.is_empty() {
                let rm = tokio::process::Command::new(&self.program)
                    .args(["rm", "-f", id])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
                let _ = tokio::time::timeout(Duration::from_secs(15), rm).await;
            }
        }
        let _ = tokio::fs::remove_file(&self.cidfile).await;
    }
}

// ----------------------------------------------------------------- manager

/// Where a configured server stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Ready,
    /// Stopped after a while without calls; the next call starts it again.
    Idle,
    /// It stopped or did not start; nyq tries again by itself.
    Retrying(String),
    /// Needs a sign-in, with the reason when an earlier one stopped working.
    NeedsAuth(Option<String>),
    Failed(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Connecting => "connecting".into(),
            Status::Ready => "ready".into(),
            Status::Idle => "idle".into(),
            Status::Retrying(why) => format!("retrying: {why}"),
            Status::NeedsAuth(None) => "needs sign-in".into(),
            Status::NeedsAuth(Some(why)) => format!("needs sign-in: {why}"),
            Status::Failed(why) => format!("failed: {why}"),
        }
    }

    /// One word for scripts.
    pub fn word(&self) -> &'static str {
        match self {
            Status::Connecting => "connecting",
            Status::Ready => "ready",
            Status::Idle => "idle",
            Status::Retrying(_) => "retrying",
            Status::NeedsAuth(_) => "needs_login",
            Status::Failed(_) => "failed",
        }
    }
}

/// What a `list_changed` notification asks to re-read.
#[derive(Clone, Copy, Debug)]
pub enum Refresh {
    Tools,
    Prompts,
    Resources,
}

struct Server {
    service: RunningService<RoleClient, Client>,
    names: Vec<String>,
    trust_digest: String,
    /// The server offers resources (`resources/list`, `resources/read`).
    resources: bool,
    /// Prompts it listed (offered as `/mcp:<server>:<prompt>`).
    prompts: Vec<rmcp::model::Prompt>,
    /// It answers `completion/complete`.
    completions: bool,
    process: Process,
    operation_timeout: Duration,
    /// Tells this connection from later ones of the same server.
    generation: u64,
    /// Calls running now, and when the last one started or ended.
    calls: usize,
    last_used: Instant,
    /// Stopped for lack of calls.
    idle: bool,
}

/// The process group of a local server, so that what it started stops with it.
struct Group(#[cfg_attr(not(unix), allow(dead_code))] Option<i32>);

impl Group {
    #[cfg(unix)]
    fn signal(&self, signal: i32) -> bool {
        // SAFETY: killpg takes no pointers; a group that is gone gives ESRCH.
        self.0
            .is_some_and(|id| unsafe { libc::killpg(id, signal) } == 0)
    }

    #[cfg(not(unix))]
    fn signal(&self, _signal: i32) -> bool {
        false
    }

    /// SIGTERM, then SIGKILL for what is left after two seconds.
    async fn stop(mut self) {
        #[cfg(unix)]
        if self.signal(libc::SIGTERM) {
            for _ in 0..40 {
                tokio::time::sleep(Duration::from_millis(50)).await;
                if !self.signal(0) {
                    self.0 = None;
                    return;
                }
            }
            self.signal(libc::SIGKILL);
        }
        self.0 = None;
    }
}

impl Drop for Group {
    fn drop(&mut self) {
        #[cfg(unix)]
        self.signal(libc::SIGTERM);
    }
}

/// What runs a server besides its connection.
#[derive(Default)]
struct Process {
    docker: Option<Docker>,
    group: Option<Group>,
}

impl Process {
    async fn stop(self) {
        if let Some(group) = self.group {
            group.stop().await;
        }
        if let Some(docker) = self.docker {
            docker.remove().await;
        }
    }
}

#[derive(Default)]
struct Restarts {
    count: u32,
    up_since: Option<Instant>,
}

/// A connection attempt that failed.
struct OpenError {
    error: anyhow::Error,
    /// The server may only know the older handshake: worth one more try.
    older: bool,
}

impl From<anyhow::Error> for OpenError {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            older: false,
        }
    }
}

/// Tools built from a listing, and their names.
type Built = (Vec<Box<dyn Tool>>, Vec<String>);

type ChangeHook = Arc<dyn Fn(&McpManager) + Send + Sync>;

struct Shared {
    /// Profile directory; OAuth credentials live in `<home>/mcp-auth/`.
    home: PathBuf,
    servers: Mutex<BTreeMap<String, Server>>,
    status: Mutex<BTreeMap<String, Status>>,
    /// The configuration each server was last connected with (for restarts).
    configs: Mutex<HashMap<String, ServerConfig>>,
    restarts: Mutex<HashMap<String, Restarts>>,
    /// Changes when the user connects or disconnects a server, which ends
    /// the retries for what was there before.
    epochs: Mutex<HashMap<String, u64>>,
    generations: AtomicU64,
    /// Servers that answered only the older handshake.
    older: Mutex<HashSet<String>>,
    /// Questions servers are putting to the user right now.
    asking: Mutex<HashMap<String, usize>>,
    /// Servers just added: a sign-in they ask for starts right away.
    just_added: Mutex<HashSet<String>>,
    /// What the config files held when they were last read.
    files: Mutex<Option<Vec<u8>>>,
    /// Browser sign-ins under way.
    logins: Mutex<HashMap<String, CancellationToken>>,
    restart_lock: tokio::sync::Mutex<()>,
    /// Credential file → `name\nendpoint`, so two identities cannot share one.
    cred_owners: Mutex<HashMap<PathBuf, String>>,
    /// Scopes a server said it needs (403 insufficient_scope), for the next sign-in.
    step_up: Mutex<HashMap<String, String>>,
    live: LiveTools,
    elicitor: Mutex<Arc<dyn Elicitor>>,
    on_change: Mutex<Option<ChangeHook>>,
    /// Running tool calls' progress tokens → their status line.
    progress: Mutex<HashMap<(String, String), mpsc::UnboundedSender<String>>>,
    /// URL elicitations waiting for `notifications/elicitation/complete`.
    elicitations: Mutex<HashMap<String, oneshot::Sender<()>>>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Connected MCP servers. Cloning shares the same servers.
#[derive(Clone)]
pub struct McpManager {
    shared: Arc<Shared>,
}

/// A handle that does not keep the manager alive (held by connections).
#[derive(Clone)]
pub struct WeakManager(Weak<Shared>);

impl WeakManager {
    pub fn upgrade(&self) -> Option<McpManager> {
        self.0.upgrade().map(|shared| McpManager { shared })
    }
}

impl McpManager {
    pub fn new(home: PathBuf) -> Self {
        Self {
            shared: Arc::new(Shared {
                home,
                servers: Mutex::default(),
                status: Mutex::default(),
                configs: Mutex::default(),
                restarts: Mutex::default(),
                epochs: Mutex::default(),
                generations: AtomicU64::new(0),
                older: Mutex::default(),
                asking: Mutex::default(),
                just_added: Mutex::default(),
                files: Mutex::default(),
                logins: Mutex::default(),
                restart_lock: tokio::sync::Mutex::new(()),
                cred_owners: Mutex::default(),
                step_up: Mutex::default(),
                live: LiveTools::default(),
                elicitor: Mutex::new(Arc::new(TerminalElicitor)),
                on_change: Mutex::default(),
                progress: Mutex::default(),
                elicitations: Mutex::default(),
                tasks: Mutex::default(),
            }),
        }
    }

    fn downgrade(&self) -> WeakManager {
        WeakManager(Arc::downgrade(&self.shared))
    }

    /// Let `tools` receive tool changes made in the background (servers that
    /// finish connecting, change their tool lists or restart) and server
    /// instructions.
    pub fn attach(&self, tools: &mut crate::tools::Registry) {
        tools.attach(self.shared.live.clone());
    }

    /// Who answers servers' elicitation requests (default: the terminal).
    pub fn set_elicitor(&self, elicitor: Arc<dyn Elicitor>) {
        *lock(&self.shared.elicitor) = elicitor;
    }

    pub(crate) fn elicitor(&self) -> Arc<dyn Elicitor> {
        lock(&self.shared.elicitor).clone()
    }

    /// Called whenever servers or their prompts change (e.g. to refresh the
    /// editor's prompt commands).
    pub fn on_change(&self, hook: impl Fn(&McpManager) + Send + Sync + 'static) {
        *lock(&self.shared.on_change) = Some(Arc::new(hook));
    }

    fn changed(&self) {
        let hook = lock(&self.shared.on_change).clone();
        if let Some(hook) = hook {
            hook(self);
        }
    }

    fn set_status(&self, name: &str, status: Status) {
        let old = lock(&self.shared.status).insert(name.to_string(), status.clone());
        if old != Some(status) {
            self.changed();
        }
    }

    fn epoch(&self, name: &str) -> u64 {
        lock(&self.shared.epochs).get(name).copied().unwrap_or(0)
    }

    fn next_epoch(&self, name: &str) -> u64 {
        let mut epochs = lock(&self.shared.epochs);
        let epoch = epochs.entry(name.to_string()).or_default();
        *epoch += 1;
        *epoch
    }

    fn track(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = lock(&self.shared.tasks);
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
    }

    /// Servers that need the user: `linear needs login`, `db failed`.
    pub fn attention(&self) -> Vec<String> {
        lock(&self.shared.status)
            .iter()
            .filter_map(|(name, status)| match status {
                Status::NeedsAuth(_) => Some(format!("{name} needs login")),
                Status::Failed(_) => Some(format!("{name} failed")),
                _ => None,
            })
            .collect()
    }

    /// Where `name` stands, if it was ever started.
    pub fn status(&self, name: &str) -> Option<Status> {
        lock(&self.shared.status).get(name).cloned()
    }

    /// Tool names currently registered for `name` (empty when it is not connected).
    pub fn registered_names(&self, name: &str) -> Vec<String> {
        lock(&self.shared.servers)
            .get(name)
            .map(|s| s.names.clone())
            .unwrap_or_default()
    }

    fn is_connected(&self, name: &str) -> bool {
        lock(&self.shared.servers).contains_key(name)
    }

    fn claim_store(&self, cfg: &ServerConfig, endpoint: &str) -> Result<FileCredentialStore> {
        let name = &cfg.name;
        let path = cfg.credential_path(&self.shared.home, endpoint)?;
        let project = cfg.project.as_deref().unwrap_or(Path::new(""));
        let key = format!("{}\n{name}\n{endpoint}", project.display());
        let mut owners = lock(&self.shared.cred_owners);
        if let Some(owner) = owners.get(&path) {
            if owner != &key {
                bail!("MCP server '{name}' would share a credential file with another server");
            }
        } else if owners.values().any(|owner| owner == &key) {
            bail!("MCP server '{name}' is already stored under another credential file");
        }
        owners.insert(path.clone(), key);
        Ok(FileCredentialStore::new(path))
    }

    /// Start (or reconnect to) the server and return its tools.
    pub async fn connect(&self, cfg: &ServerConfig) -> Result<Vec<Box<dyn Tool>>> {
        lock(&self.shared.restarts).remove(&cfg.name);
        self.next_epoch(&cfg.name);
        self.connect_inner(cfg, None).await
    }

    async fn connect_inner(
        &self,
        cfg: &ServerConfig,
        sign_in: Option<&FileCredentialStore>,
    ) -> Result<Vec<Box<dyn Tool>>> {
        self.drop_connection(&cfg.name).await;
        lock(&self.shared.configs).insert(cfg.name.clone(), cfg.clone());
        self.set_status(&cfg.name, Status::Connecting);
        let result = match self.open(cfg, sign_in).await {
            Ok((service, process)) => self.register(cfg, service, process).await,
            Err(e) => Err(e),
        };
        if let Err(e) = &result {
            let text = format!("{e:#}");
            let status = if text.contains("needs sign-in") {
                Status::NeedsAuth(None)
            } else {
                Status::Failed(
                    text.lines()
                        .next()
                        .unwrap_or("")
                        .chars()
                        .take(200)
                        .collect(),
                )
            };
            self.set_status(&cfg.name, status);
        }
        result
    }

    /// Connect several servers at once; results in the same order.
    pub async fn connect_all(&self, cfgs: &[ServerConfig]) -> Vec<Result<Vec<Box<dyn Tool>>>> {
        futures::future::join_all(cfgs.iter().map(|c| self.connect(c))).await
    }

    /// Connect servers in the background. Their tools reach the attached
    /// registry before the next model request; `announce` reports each
    /// outcome (failures are always reported).
    pub fn start_background(&self, cfgs: Vec<ServerConfig>, announce: bool) {
        for cfg in cfgs {
            self.set_status(&cfg.name, Status::Connecting);
            let mcp = self.clone();
            self.track(tokio::spawn(async move {
                match mcp.connect(&cfg).await {
                    Ok(tools) => {
                        let n = tools.len();
                        lock(&mcp.shared.just_added).remove(&cfg.name);
                        mcp.shared.live.push(mcp.install_patch(&cfg.name, tools));
                        if announce {
                            crate::ui::info(&format!("MCP {}: {n} tools", cfg.name));
                        }
                    }
                    Err(e) => {
                        let added = lock(&mcp.shared.just_added).remove(&cfg.name);
                        if added && matches!(mcp.status(&cfg.name), Some(Status::NeedsAuth(_))) {
                            let open = crate::mcp_slash::show_sign_in(&cfg.name, true);
                            return mcp.login_background(cfg, open, None);
                        }
                        crate::ui::error(&format!("MCP {}: {e:#}", cfg.name));
                        if mcp.worth_retrying(&cfg.name, &e) {
                            let epoch = mcp.epoch(&cfg.name);
                            mcp.revive(cfg, epoch).await;
                        }
                    }
                }
            }));
        }
    }

    /// Sign in to `name` when it asks for that on its first connection.
    pub fn sign_in_when_added(&self, name: &str) {
        lock(&self.shared.just_added).insert(name.to_string());
    }

    /// Whether the config files differ from those of the last call.
    pub fn files_changed(&self, now: Vec<u8>) -> bool {
        let mut files = lock(&self.shared.files);
        let changed = files.as_ref().is_some_and(|old| *old != now);
        *files = Some(now);
        changed
    }

    /// Whether starting `name` again might help after `error`: not when it
    /// needs a sign-in or its program does not exist.
    fn worth_retrying(&self, name: &str, error: &anyhow::Error) -> bool {
        let missing = error.chain().any(|e| {
            e.downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        });
        !missing && !matches!(self.status(name), Some(Status::NeedsAuth(_)))
    }

    /// Watch a connection: start its server again when it stops, and stop a
    /// local one that is not used.
    fn supervise(&self, cfg: &ServerConfig, generation: u64) {
        let (weak, cfg, epoch) = (self.downgrade(), cfg.clone(), self.epoch(&cfg.name));
        let local = matches!(cfg.transport, Transport::Stdio { .. });
        self.track(tokio::spawn(async move {
            loop {
                tokio::time::sleep(WATCH).await;
                let Some(mcp) = weak.upgrade() else { return };
                let (closed, unused) = {
                    let servers = lock(&mcp.shared.servers);
                    match servers.get(&cfg.name) {
                        Some(s) if s.generation == generation && !s.idle => (
                            s.service.peer().is_transport_closed(),
                            s.calls == 0 && s.last_used.elapsed() >= IDLE_AFTER,
                        ),
                        _ => return,
                    }
                };
                if closed {
                    return mcp.revive(cfg, epoch).await;
                }
                if local && unused {
                    return mcp.rest(&cfg.name, generation).await;
                }
            }
        }));
    }

    /// Stop an unused server. Its tools stay; the next call starts it again.
    async fn rest(&self, name: &str, generation: u64) {
        let (peer, process) = {
            let mut servers = lock(&self.shared.servers);
            let Some(s) = servers
                .get_mut(name)
                .filter(|s| s.generation == generation && s.calls == 0)
            else {
                return;
            };
            s.idle = true;
            s.service.cancellation_token().cancel();
            let process = std::mem::take(&mut s.process);
            (s.service.peer().clone(), process)
        };
        self.set_status(name, Status::Idle);
        // The connection asks the server to exit before anything is killed.
        for _ in 0..160 {
            if peer.is_transport_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        process.stop().await;
    }

    /// How long to wait before starting `name` again; `None` once it was
    /// tried too often in a row.
    fn next_try(&self, name: &str, limit: u32) -> Option<Duration> {
        let mut restarts = lock(&self.shared.restarts);
        let r = restarts.entry(name.to_string()).or_default();
        if r.up_since.take().is_some_and(|t| t.elapsed() >= STEADY) {
            r.count = 0;
        }
        if r.count >= limit {
            return None;
        }
        r.count += 1;
        Some(RETRY_UNIT * 2u32.saturating_pow(r.count - 1).min(RETRY_CAP))
    }

    /// Start a server that stopped, waiting longer between tries, until it is
    /// up, the tries are used up, or the user changed something about it.
    fn revive(self, cfg: ServerConfig, epoch: u64) -> futures::future::BoxFuture<'static, ()> {
        Box::pin(async move {
            let name = &cfg.name;
            loop {
                let done = || {
                    self.epoch(name) != epoch
                        || self.peer(name).is_some_and(|p| !p.is_transport_closed())
                };
                let delay = {
                    // A call that met the same stop may be restarting the
                    // server: one stop counts once.
                    let _one = self.shared.restart_lock.lock().await;
                    if done() {
                        return;
                    }
                    let Some(delay) = self.next_try(name, cfg.options.restart_limit) else {
                        let failure = self.give_up(name).await;
                        return crate::ui::error(&failure);
                    };
                    let why = match self.status(name) {
                        Some(Status::Failed(why) | Status::Retrying(why)) => why,
                        _ => "the server stopped".into(),
                    };
                    self.set_status(name, Status::Retrying(why));
                    delay
                };
                tokio::time::sleep(delay).await;
                let _one = self.shared.restart_lock.lock().await;
                if done() {
                    return;
                }
                match self.connect_inner(&cfg, None).await {
                    Ok(tools) => {
                        return self.shared.live.push(self.install_patch(name, tools));
                    }
                    Err(e) if !self.worth_retrying(name, &e) => {
                        return crate::ui::error(&format!("MCP {name}: {e:#}"));
                    }
                    Err(_) => {}
                }
            }
        })
    }

    /// Stop trying: drop the server and its tools. Returns what to say.
    async fn give_up(&self, name: &str) -> String {
        let why = match self.status(name) {
            Some(Status::Failed(why) | Status::Retrying(why)) => why,
            _ => "the server stopped".into(),
        };
        self.drop_connection(name).await;
        self.shared.live.push(self.install_patch(name, Vec::new()));
        self.set_status(name, Status::Failed(why.clone()));
        format!("MCP {name}: gave up restarting it ({why}); try again with /mcp connect {name}")
    }

    /// A patch replacing `server`'s tools with `tools` (and the resource and
    /// prompt tools); a no-op once the server is disconnected.
    fn install_patch(&self, server: &str, tools: Vec<Box<dyn Tool>>) -> ToolPatch {
        let (server, mcp) = (server.to_string(), self.clone());
        Box::new(move |reg| {
            reg.remove_mcp_server(&server);
            if mcp.is_connected(&server) {
                for tool in tools {
                    if let Err(e) = reg.try_insert(tool) {
                        crate::ui::error(&format!("MCP {server}: {e}"));
                    }
                }
            }
            crate::mcp_features::sync_tools(reg, &mcp);
        })
    }

    async fn open(
        &self,
        cfg: &ServerConfig,
        sign_in: Option<&FileCredentialStore>,
    ) -> Result<(RunningService<RoleClient, Client>, Process)> {
        let known = lock(&self.shared.older).contains(&cfg.name);
        if !known
            && cfg.options.startup_timeout >= DISCOVER_NEEDS
            && !matches!(cfg.transport, Transport::Sse { .. })
        {
            // Some older servers do more than refuse an unknown first
            // request: they exit, or answer with an HTTP error.
            match self.open_as(cfg, sign_in, current_protocol()).await {
                Err(e) if e.older => {}
                other => return other.map_err(|e| e.error),
            }
        }
        let opened = self
            .open_as(cfg, sign_in, ClientLifecycleMode::Initialize)
            .await
            .map_err(|e| e.error)?;
        lock(&self.shared.older).insert(cfg.name.clone());
        Ok(opened)
    }

    async fn open_as(
        &self,
        cfg: &ServerConfig,
        sign_in: Option<&FileCredentialStore>,
        mode: ClientLifecycleMode,
    ) -> Result<(RunningService<RoleClient, Client>, Process), OpenError> {
        let client = Client {
            server: cfg.name.clone(),
            mcp: self.downgrade(),
        };
        let timeout = cfg.options.startup_timeout;
        match &cfg.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => {
                #[cfg(windows)]
                let program = {
                    let variable = |name: &str| {
                        env.iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(name))
                            .map(|(_, v)| v.clone())
                            .or_else(|| std::env::var(name).ok())
                    };
                    let path = variable("PATH").unwrap_or_default();
                    let base = match cwd {
                        Some(dir) => dir.clone(),
                        None => std::env::current_dir().map_err(anyhow::Error::from)?,
                    };
                    let paths: Vec<PathBuf> =
                        std::env::split_paths(&path).map(|p| base.join(p)).collect();
                    let extensions =
                        variable("PATHEXT").unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".into());
                    resolve_launcher(command, &paths, &extensions)
                };
                #[cfg(not(windows))]
                let program = PathBuf::from(command);
                let (args, docker) = match docker_run(&program, args) {
                    Some((args, docker)) => (args, Some(docker)),
                    None => (args.clone(), None),
                };
                let mut cmd = tokio::process::Command::new(&program);
                cmd.env_clear()
                    .envs(scrub_inherited_env(std::env::vars_os()))
                    .args(&args)
                    .envs(env);
                if let Some(dir) = cwd {
                    cmd.current_dir(dir);
                }
                #[cfg(unix)]
                cmd.process_group(0);
                let transport = ChildLink::spawn(cmd)
                    .with_context(|| format!("starting MCP server '{}' ({command})", cfg.name))?;
                let group = Group(transport.child.id().and_then(|id| i32::try_from(id).ok()));
                let process = Process {
                    docker,
                    group: Some(group),
                };
                match initialize(client, transport, timeout, mode).await {
                    Ok(service) => Ok((service, process)),
                    Err(e) => {
                        process.stop().await;
                        Err(init_error(&cfg.name, e, false, timeout))
                    }
                }
            }
            Transport::Http { url, headers } => {
                let service = self
                    .connect_http(cfg, client, url, headers, sign_in, mode)
                    .await?;
                Ok((service, Process::default()))
            }
            Transport::Sse { url, headers } => {
                let transport = crate::mcp_sse::SseTransport::connect(url, headers, timeout)
                    .await
                    .map_err(|e| anyhow!("MCP server '{}': {e}", cfg.name))?;
                let service = initialize(client, transport, timeout, mode)
                    .await
                    .map_err(|e| init_error(&cfg.name, e, false, timeout))?;
                Ok((service, Process::default()))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn connect_http(
        &self,
        cfg: &ServerConfig,
        client: Client,
        url: &str,
        headers: &BTreeMap<String, String>,
        sign_in: Option<&FileCredentialStore>,
        mode: ClientLifecycleMode,
    ) -> Result<RunningService<RoleClient, Client>, OpenError> {
        let (name, timeout) = (cfg.name.as_str(), cfg.options.startup_timeout);
        let config = http_config(url, headers)?;
        let explicit = headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("authorization"));
        let endpoint = reqwest::Url::parse(url)
            .with_context(|| format!("MCP server '{name}': invalid url"))?
            .to_string();
        let store = match sign_in {
            Some(store) => store.clone(),
            None => self.claim_store(cfg, &endpoint)?,
        };
        let result = if !explicit && (sign_in.is_some() || store.path.exists()) {
            let mut manager = AuthorizationManager::new(url)
                .await
                .map_err(anyhow::Error::from)?;
            manager.set_credential_store(store);
            let signed_in = tokio::time::timeout(timeout, manager.initialize_from_store())
                .await
                .map_err(|_| anyhow!("MCP server '{name}': OAuth discovery timed out"))?
                .with_context(|| format!("MCP server '{name}': loading saved sign-in"))?;
            if signed_in {
                let auth = AuthClient::new(bounded_client(), manager);
                initialize(
                    client,
                    StreamableHttpClientTransport::with_client(auth, config),
                    timeout,
                    mode,
                )
                .await
            } else {
                initialize(
                    client,
                    StreamableHttpClientTransport::with_client(bounded_client(), config),
                    timeout,
                    mode,
                )
                .await
            }
        } else {
            initialize(
                client,
                StreamableHttpClientTransport::with_client(bounded_client(), config),
                timeout,
                mode,
            )
            .await
        };
        result.map_err(|e| init_error(name, e, explicit, timeout))
    }

    async fn register(
        &self,
        cfg: &ServerConfig,
        service: RunningService<RoleClient, Client>,
        process: Process,
    ) -> Result<Vec<Box<dyn Tool>>> {
        let timeout = cfg.options.startup_timeout;
        let listed = match tokio::time::timeout(timeout, service.list_all_tools()).await {
            Ok(Ok(t)) => Ok(self.build_tools(&cfg.name, &Self::trust_digest(cfg), t)),
            Ok(Err(e)) => Err(anyhow!("listing tools of MCP server '{}': {e}", cfg.name)),
            Err(_) => Err(anyhow!(
                "MCP server '{}' did not list its tools within {}",
                cfg.name,
                secs(timeout)
            )),
        };
        let (tools, names) = match listed {
            Ok(t) => t,
            Err(e) => {
                close(service, process).await;
                return Err(e);
            }
        };
        let peer = service.peer().clone();
        let info = peer.peer_info();
        let caps = info
            .as_ref()
            .map(|i| i.capabilities.clone())
            .unwrap_or_default();
        let prompts = match caps.prompts {
            Some(_) => tokio::time::timeout(timeout, peer.list_all_prompts())
                .await
                .ok()
                .and_then(|r| r.ok())
                .unwrap_or_default(),
            None => Vec::new(),
        };
        self.shared.live.set_note(
            &cfg.name,
            info.as_ref().and_then(|i| i.instructions.clone()),
        );
        let generation = self.shared.generations.fetch_add(1, Ordering::Relaxed);
        if info
            .as_ref()
            .is_some_and(|i| !i.protocol_version.has_initialize())
        {
            self.listen(&cfg.name, generation, peer.clone());
        }
        let server = Server {
            service,
            names,
            trust_digest: Self::trust_digest(cfg),
            resources: caps.resources.is_some(),
            prompts,
            completions: caps.completions.is_some(),
            process,
            operation_timeout: cfg.options.operation_timeout,
            generation,
            calls: 0,
            last_used: Instant::now(),
            idle: false,
        };
        lock(&self.shared.servers).insert(cfg.name.clone(), server);
        lock(&self.shared.restarts)
            .entry(cfg.name.clone())
            .or_default()
            .up_since = Some(Instant::now());
        self.supervise(cfg, generation);
        self.set_status(&cfg.name, Status::Ready);
        self.changed();
        Ok(tools)
    }

    /// Servers of the current protocol report list changes on a subscription
    /// the client opens.
    fn listen(&self, name: &str, generation: u64, peer: Peer<RoleClient>) {
        let (weak, name) = (self.downgrade(), name.to_string());
        self.track(tokio::spawn(async move {
            let current = |mcp: &McpManager| {
                lock(&mcp.shared.servers)
                    .get(&name)
                    .is_none_or(|s| s.generation == generation && !s.idle)
            };
            loop {
                let mut filter = SubscriptionFilter::new();
                filter.tools_list_changed = Some(true);
                filter.prompts_list_changed = Some(true);
                filter.resources_list_changed = Some(true);
                let Ok(mut changes) = peer.listen(filter).await else {
                    return;
                };
                while let Ok(Some(change)) = changes.next().await {
                    let what = match change {
                        ServerNotification::ToolListChangedNotification(_) => Refresh::Tools,
                        ServerNotification::PromptListChangedNotification(_) => Refresh::Prompts,
                        ServerNotification::ResourceListChangedNotification(_) => {
                            Refresh::Resources
                        }
                        _ => continue,
                    };
                    let Some(mcp) = weak.upgrade() else { return };
                    mcp.refresh(&name, what).await;
                }
                // The stream ended; open another while the server is there.
                tokio::time::sleep(Duration::from_secs(5)).await;
                let still = weak.upgrade().is_some_and(|mcp| current(&mcp));
                if peer.is_transport_closed() || !still {
                    return;
                }
            }
        }));
    }

    fn server_trust_digest(&self, server: &str) -> Option<String> {
        lock(&self.shared.servers)
            .get(server)
            .map(|s| s.trust_digest.clone())
    }

    /// Digest the parts of a server configuration that identify the operator
    /// and endpoint without placing any configuration value in the grant.
    /// Changing transport, endpoint, command, environment content, or OAuth
    /// scope therefore invalidates durable exact grants.
    fn trust_digest(cfg: &ServerConfig) -> String {
        let sensitive = |key: &str| {
            let k = key.to_ascii_lowercase();
            ["key", "token", "secret", "password", "credential", "auth"]
                .iter()
                .any(|needle| k.contains(needle))
        };
        let redacted_map = |map: &BTreeMap<String, String>, redact_all: bool| {
            map.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        if redact_all || sensitive(k) {
                            "<redacted>".into()
                        } else {
                            v.clone()
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let transport = match &cfg.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
            } => serde_json::json!({
                "type": "stdio",
                "command": command,
                "args": args,
                "cwd": cwd,
                "env": redacted_map(env, false),
            }),
            Transport::Http { url, headers } => serde_json::json!({
                "type": "http",
                "url": url,
                "headers": redacted_map(headers, true),
            }),
            Transport::Sse { url, headers } => serde_json::json!({
                "type": "sse",
                "url": url,
                "headers": redacted_map(headers, true),
            }),
        };
        let scope = match cfg.scope {
            Scope::Profile => "profile",
            Scope::Project => "project",
        };
        let value = serde_json::json!({
            "transport": transport,
            "scope": scope,
            "oauth": {
                "client_id": cfg.options.oauth.client_id,
                "client_secret_env": cfg.options.oauth.client_secret_env,
                "scopes": cfg.options.oauth.scopes,
            }
        });
        crate::agent::json_value_digest(&value)
    }

    fn build_tools(
        &self,
        server: &str,
        trust_digest: &str,
        listed: Vec<rmcp::model::Tool>,
    ) -> Built {
        let mut tools: Vec<Box<dyn Tool>> = Vec::new();
        let mut names = Vec::new();
        for (name, t) in unique_names(server, listed) {
            names.push(name.clone());
            let mut schema = Value::Object(t.input_schema.as_ref().clone());
            if let Value::Object(m) = &mut schema {
                m.entry("type").or_insert_with(|| "object".into());
            }
            tools.push(Box::new(McpTool {
                name,
                description: crate::limits::clip(
                    "mcp_description_bytes",
                    t.description.as_deref().unwrap_or_default(),
                ),
                schema,
                tool: t.name.to_string(),
                server: server.to_string(),
                trust_digest: trust_digest.to_string(),
                mcp: self.clone(),
            }));
        }
        (tools, names)
    }

    /// Re-read what a `list_changed` notification says has changed.
    pub(crate) async fn refresh(&self, server: &str, what: Refresh) {
        let Some(peer) = self.peer(server) else {
            return;
        };
        match what {
            Refresh::Tools => {
                let listed =
                    match tokio::time::timeout(REFRESH_TIMEOUT, peer.list_all_tools()).await {
                        Ok(Ok(t)) => t,
                        _ => {
                            return crate::ui::error(&format!(
                                "MCP {server}: could not re-list its changed tools"
                            ))
                        }
                    };
                let (tools, names) = self.build_tools(
                    server,
                    &self
                        .server_trust_digest(server)
                        .unwrap_or_else(|| "unknown-server-config".into()),
                    listed,
                );
                {
                    let mut servers = lock(&self.shared.servers);
                    let Some(s) = servers.get_mut(server) else {
                        return;
                    };
                    s.names = names;
                }
                self.shared.live.push(self.install_patch(server, tools));
            }
            Refresh::Prompts => {
                let Ok(Ok(prompts)) =
                    tokio::time::timeout(REFRESH_TIMEOUT, peer.list_all_prompts()).await
                else {
                    return;
                };
                if let Some(s) = lock(&self.shared.servers).get_mut(server) {
                    s.prompts = prompts;
                }
                self.sync_features();
            }
            Refresh::Resources => self.sync_features(),
        }
        self.changed();
    }

    fn sync_features(&self) {
        let mcp = self.clone();
        self.shared.live.push(Box::new(move |reg| {
            crate::mcp_features::sync_tools(reg, &mcp)
        }));
    }

    /// The server's peer, starting it first when it is idle or has stopped.
    pub async fn ready_peer(&self, server: &str) -> Result<Peer<RoleClient>> {
        {
            let mut servers = lock(&self.shared.servers);
            if let Some(s) = servers.get_mut(server) {
                s.last_used = Instant::now();
                let peer = s.service.peer();
                if !s.idle && !peer.is_transport_closed() {
                    return Ok(peer.clone());
                }
            } else {
                match self.status(server) {
                    Some(Status::Retrying(_)) => {}
                    Some(Status::Connecting) => {
                        bail!("MCP server '{server}' is still connecting; try again in a moment")
                    }
                    Some(Status::NeedsAuth(_)) => {
                        bail!("MCP server '{server}' needs sign-in: run /mcp login {server}")
                    }
                    _ => return Err(self.not_connected(server)),
                }
            }
        }
        self.restart(server).await
    }

    fn not_connected(&self, server: &str) -> anyhow::Error {
        match self.status(server) {
            Some(Status::Failed(why)) => anyhow!(
                "MCP server '{server}' is not connected ({why}); try again with /mcp connect {server}"
            ),
            _ => anyhow!("MCP server '{server}' is not connected"),
        }
    }

    async fn restart(&self, server: &str) -> Result<Peer<RoleClient>> {
        let _one = self.shared.restart_lock.lock().await;
        let idle = match lock(&self.shared.servers).get(server) {
            Some(s) if !s.idle && !s.service.peer().is_transport_closed() => {
                return Ok(s.service.peer().clone()); // restarted meanwhile
            }
            s => s.is_some_and(|s| s.idle),
        };
        let cfg = lock(&self.shared.configs)
            .get(server)
            .cloned()
            .ok_or_else(|| self.not_connected(server))?;
        // Then `revive` has counted this stop and only waits to try again.
        let waiting = matches!(self.status(server), Some(Status::Retrying(_)));
        if !idle && !waiting {
            if self.next_try(server, cfg.options.restart_limit).is_none() {
                bail!(self.give_up(server).await);
            }
            crate::ui::info(&format!("MCP {server}: the server exited; restarting it"));
        }
        let epoch = self.epoch(server);
        let tools = match self.connect_inner(&cfg, None).await {
            Ok(tools) => tools,
            Err(e) => {
                if !waiting && self.worth_retrying(server, &e) {
                    self.track(tokio::spawn(self.clone().revive(cfg, epoch)));
                }
                return Err(e);
            }
        };
        self.shared.live.push(self.install_patch(server, tools));
        self.peer(server)
            .ok_or_else(|| anyhow!("MCP server '{server}' is not connected"))
    }

    /// Counts a running call, which keeps a local server from being stopped.
    fn begin_call(&self, server: &str) -> CallGuard {
        if let Some(s) = lock(&self.shared.servers).get_mut(server) {
            s.calls += 1;
        }
        CallGuard {
            mcp: self.downgrade(),
            server: server.to_string(),
        }
    }

    /// Marks a server as waiting for the user until the guard is dropped.
    pub(crate) fn begin_question(&self, server: &str) -> QuestionGuard {
        *lock(&self.shared.asking)
            .entry(server.to_string())
            .or_default() += 1;
        QuestionGuard {
            mcp: self.downgrade(),
            server: server.to_string(),
        }
    }

    fn asking(&self, server: &str) -> bool {
        lock(&self.shared.asking)
            .get(server)
            .is_some_and(|n| *n > 0)
    }

    /// The server no longer accepts its sign-in: say so once.
    fn sign_in_lost(&self, server: &str) {
        let why = "the saved sign-in expired or was refused";
        let status = Status::NeedsAuth(Some(why.into()));
        if self.status(server).as_ref() != Some(&status) {
            self.set_status(server, status);
            crate::ui::error(&format!(
                "MCP {server}: {why}; sign in again with /mcp login {server}"
            ));
        }
    }

    fn operation_timeout(&self, server: &str) -> Duration {
        lock(&self.shared.servers)
            .get(server)
            .map_or(OPERATION_TIMEOUT, |s| s.operation_timeout)
    }

    /// Timeout for resource and prompt requests: the server's operation
    /// timeout, at most `cap`.
    pub fn request_timeout(&self, server: &str, cap: Duration) -> Duration {
        self.operation_timeout(server).min(cap)
    }

    fn watch_progress(&self, server: &str, token: &ProgressToken) -> ProgressWatch {
        let key = (
            server.to_string(),
            serde_json::to_string(&token.0).unwrap_or_default(),
        );
        let (tx, rx) = mpsc::unbounded_channel();
        lock(&self.shared.progress).insert(key.clone(), tx);
        ProgressWatch {
            rx,
            key,
            mcp: self.downgrade(),
        }
    }

    pub(crate) fn progress(&self, server: &str, p: &ProgressNotificationParam) {
        let key = (
            server.to_string(),
            serde_json::to_string(&p.progress_token.0).unwrap_or_default(),
        );
        if let Some(tx) = lock(&self.shared.progress).get(&key) {
            let _ = tx.send(progress_text(p));
        }
    }

    pub(crate) fn expect_elicitation(&self, id: &str) -> oneshot::Receiver<()> {
        let (tx, rx) = oneshot::channel();
        lock(&self.shared.elicitations).insert(id.to_string(), tx);
        rx
    }

    /// The server finished (or nyq stopped waiting for) a URL elicitation.
    pub(crate) fn complete_elicitation(&self, id: &str) {
        if let Some(tx) = lock(&self.shared.elicitations).remove(id) {
            let _ = tx.send(());
        }
    }

    fn note_step_up(&self, server: &str, scope: &str) {
        let mut step = lock(&self.shared.step_up);
        let entry = step.entry(server.to_string()).or_default();
        for s in scope.split_whitespace() {
            if !entry.split_whitespace().any(|have| have == s) {
                entry.push(' ');
                entry.push_str(s);
            }
        }
    }

    /// Suggestions for a prompt argument (`completion/complete`), when the
    /// server supports completion; empty otherwise.
    pub async fn complete_prompt_argument(
        &self,
        server: &str,
        prompt: &str,
        argument: &str,
        value: &str,
    ) -> Vec<String> {
        let peer = match lock(&self.shared.servers).get(server) {
            Some(s) if s.completions => s.service.peer().clone(),
            _ => return Vec::new(),
        };
        let request = peer.complete_prompt_argument(prompt, argument, value, None);
        match tokio::time::timeout(Duration::from_secs(5), request).await {
            Ok(Ok(info)) => info.values.into_iter().take(10).collect(),
            _ => Vec::new(),
        }
    }

    /// Sign in to an HTTP server with OAuth (discovery, dynamic client
    /// registration as "nyq" or the configured client, PKCE, loopback
    /// redirect), connect, and save the credentials once the server accepted
    /// them. `open` receives the authorization URL to show the user; `paste`,
    /// when given, also accepts the address the browser ended up on, for a
    /// browser on another machine.
    pub async fn login(
        &self,
        cfg: &ServerConfig,
        cancel: Option<&CancellationToken>,
        open: impl FnOnce(&str),
        paste: Option<Paste>,
    ) -> Result<Vec<Box<dyn Tool>>> {
        tokio::select! {
            biased;
            _ = async {
                match cancel {
                    Some(cancel) => cancel.cancelled().await,
                    None => { let _ = tokio::signal::ctrl_c().await; }
                }
            } => bail!("sign-in cancelled"),
            result = self.login_inner(cfg, open, paste) => result,
        }
    }

    /// Sign in while the session goes on. The tools reach the attached
    /// registry like those of any server that connects in the background.
    pub fn login_background(
        &self,
        cfg: ServerConfig,
        open: impl FnOnce(&str) + Send + 'static,
        paste: Option<Paste>,
    ) {
        let cancel = CancellationToken::new();
        let earlier = lock(&self.shared.logins).insert(cfg.name.clone(), cancel.clone());
        if let Some(earlier) = earlier {
            earlier.cancel();
        }
        let mcp = self.clone();
        self.track(tokio::spawn(async move {
            let name = &cfg.name;
            let result = mcp.login(&cfg, Some(&cancel), open, paste).await;
            if cancel.is_cancelled() {
                return; // replaced, or the server was disconnected
            }
            lock(&mcp.shared.logins).remove(name);
            match result {
                Ok(tools) => {
                    let n = tools.len();
                    mcp.shared.live.push(mcp.install_patch(name, tools));
                    crate::ui::info(&format!("MCP {name}: signed in · {n} tools"));
                }
                Err(e) => {
                    if !matches!(mcp.status(name), Some(Status::Ready)) {
                        mcp.set_status(name, Status::NeedsAuth(None));
                    }
                    crate::ui::error(&format!("MCP {name}: {e:#}"));
                }
            }
        }));
    }

    async fn login_inner(
        &self,
        cfg: &ServerConfig,
        open: impl FnOnce(&str),
        paste: Option<Paste>,
    ) -> Result<Vec<Box<dyn Tool>>> {
        let Transport::Http { url, headers } = &cfg.transport else {
            bail!(
                "MCP server '{}' is not a streamable HTTP server; only those support sign-in",
                cfg.name
            );
        };
        self.next_epoch(&cfg.name);
        self.drop_connection(&cfg.name).await;
        lock(&self.shared.configs).insert(cfg.name.clone(), cfg.clone());
        // Probe without saved credentials to learn the server's auth challenge.
        let timeout = cfg.options.startup_timeout;
        let probe = async |mode| {
            let client = Client {
                server: cfg.name.clone(),
                mcp: self.downgrade(),
            };
            let config = http_config(url, headers)?;
            let transport = StreamableHttpClientTransport::with_client(bounded_client(), config);
            anyhow::Ok(initialize(client, transport, timeout, mode).await)
        };
        let mut answer = probe(ClientLifecycleMode::Initialize).await?;
        if matches!(&answer, Err(Init::Failed(e)) if !is_unauthorized(e) && !init_is_redirect(e)) {
            answer = probe(current_protocol()).await?;
        }
        let challenge = match answer {
            // No sign-in needed.
            Ok(service) => return self.register(cfg, service, Process::default()).await,
            Err(Init::Failed(e)) if is_unauthorized(&e) => e.auth_challenge().map(String::from),
            Err(e) => return Err(init_error(&cfg.name, e, false, timeout).error),
        };

        let port = cfg.options.oauth.callback_port.unwrap_or(0);
        let listener =
            TcpListener::bind(("127.0.0.1", port))
                .await
                .with_context(|| match port {
                    0 => "opening the sign-in callback listener".to_string(),
                    _ => format!("port {port} (oauth.callback_port) is not free for the sign-in"),
                })?;
        let port = listener.local_addr()?.port();
        let redirect = format!("http://127.0.0.1:{port}/callback");
        let mut manager = AuthorizationManager::new(url.as_str()).await?;
        let endpoint = canonical_endpoint(&cfg.transport)?;
        let store = self.claim_store(cfg, &endpoint)?;
        let step_up = lock(&self.shared.step_up).get(&cfg.name).cloned();
        let granted = match step_up {
            Some(_) => store
                .load()
                .await
                .ok()
                .flatten()
                .map(|c| c.granted_scopes)
                .unwrap_or_default(),
            None => Vec::new(),
        };
        store.hold();
        manager.set_credential_store(store.clone());
        let metadata = manager
            .resolve_metadata_from_challenge(challenge.as_deref())
            .await
            .context("discovering the server's OAuth configuration")?;
        manager.set_metadata(metadata.metadata);
        let mut request = AuthorizationRequest::new(&redirect).with_client_name("nyq");
        let scopes = login_scopes(
            &cfg.options.oauth.scopes,
            &granted,
            step_up.as_deref(),
            challenge.as_deref(),
            url,
        );
        if !scopes.is_empty() {
            request = request.with_scopes(scopes);
        }
        if let Some(url) = &cfg.options.oauth.client_metadata_url {
            request = request.with_client_metadata_url(url);
        }
        if let Some(id) = &cfg.options.oauth.client_id {
            request = request.with_preregistered_client(id);
            if let Some(var) = &cfg.options.oauth.client_secret_env {
                let secret = std::env::var(var).map_err(|_| {
                    anyhow!("environment variable {var} (the OAuth client secret) is not set")
                })?;
                request = request.with_client_secret(secret);
            }
        }
        let session = AuthorizationSession::new(manager, request)
            .await
            .map_err(|(_, e)| anyhow!("starting sign-in: {e}"))?;
        open(session.get_authorization_url());
        let callback = async {
            match &paste {
                None => wait_for_callback(&listener, port).await,
                Some(paste) => tokio::select! {
                    url = wait_for_callback(&listener, port) => url,
                    url = pasted_callback(paste, port) => url,
                },
            }
        };
        let callback = tokio::time::timeout(LOGIN_TIMEOUT, callback)
            .await
            .map_err(|_| anyhow!("sign-in timed out after 5 minutes"))??;
        drop(listener);
        session
            .handle_callback_url(&callback)
            .await
            .context("completing sign-in")?;
        lock(&self.shared.restarts).remove(&cfg.name);
        let tools = match self.connect_inner(cfg, Some(&store)).await {
            Ok(tools) => tools,
            Err(e) => {
                let why = match e.to_string() {
                    t if t.contains("needs sign-in") => "it still asks for a sign-in".into(),
                    _ => format!("{e:#}"),
                };
                bail!(
                    "MCP server '{}' did not accept the new sign-in, so nothing was saved: {why}",
                    cfg.name
                );
            }
        };
        lock(&self.shared.step_up).remove(&cfg.name);
        if let Err(e) = store.keep().await {
            crate::ui::error(&format!(
                "MCP {}: signed in, but the sign-in could not be saved ({e}); sign in again after restarting nyq",
                cfg.name
            ));
        }
        Ok(tools)
    }

    /// Forget saved OAuth credentials (disconnecting first), revoking the
    /// tokens when the authorization server offers revocation. Returns
    /// whether any were stored; says so when they may still work there.
    pub async fn logout(&self, cfg: &ServerConfig) -> Result<bool> {
        let name = &cfg.name;
        let _ = self.disconnect(name).await;
        let endpoint = &canonical_endpoint(&cfg.transport)?;
        let path = cfg.credential_path(&self.shared.home, endpoint)?;
        lock(&self.shared.cred_owners).remove(&path);
        let store = FileCredentialStore::new(path);
        if let (Ok(Some(saved)), false) = (store.load().await, endpoint.is_empty()) {
            match tokio::time::timeout(Duration::from_secs(15), revoke(endpoint, &saved)).await {
                Ok(Err(e)) => {
                    crate::ui::error(&format!("MCP {name}: could not revoke the sign-in: {e:#}"))
                }
                Err(_) => crate::ui::error(&format!("MCP {name}: revoking the sign-in timed out")),
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => crate::ui::info(&format!(
                    "MCP {name}: the server offers no way to revoke a sign-in; its tokens may keep working there until they expire."
                )),
            }
        }
        let existed = store.path.exists();
        store.clear().await?;
        Ok(existed)
    }

    pub async fn disconnect(&self, name: &str) -> Result<()> {
        self.next_epoch(name);
        if let Some(login) = lock(&self.shared.logins).remove(name) {
            login.cancel();
        }
        let connected = self.drop_connection(name).await;
        let starting = matches!(
            self.status(name),
            Some(Status::Connecting | Status::Retrying(_))
        );
        // Why a server is not connected stays known.
        anyhow::ensure!(
            connected || starting,
            "MCP server '{name}' is not connected"
        );
        lock(&self.shared.status).remove(name);
        self.changed();
        Ok(())
    }

    /// Disconnect a server that is no longer configured (or not like this).
    pub async fn forget(&self, name: &str) {
        let _ = self.disconnect(name).await;
        lock(&self.shared.status).remove(name);
        lock(&self.shared.configs).remove(name);
        lock(&self.shared.older).remove(name);
        self.changed();
    }

    /// Close the connection, if there is one, keeping the server's status.
    async fn drop_connection(&self, name: &str) -> bool {
        let Some(server) = lock(&self.shared.servers).remove(name) else {
            return false;
        };
        self.shared.live.set_note(name, None);
        close(server.service, server.process).await;
        true
    }

    /// (server name, tool count) for connected servers.
    pub fn connected(&self) -> Vec<(String, usize)> {
        lock(&self.shared.servers)
            .iter()
            .map(|(n, s)| (n.clone(), s.names.len()))
            .collect()
    }

    /// Connected servers that offer resources.
    pub fn resource_servers(&self) -> Vec<String> {
        lock(&self.shared.servers)
            .iter()
            .filter(|(_, s)| s.resources)
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Every prompt of every connected server, with the server's name.
    pub fn prompts(&self) -> Vec<(String, rmcp::model::Prompt)> {
        lock(&self.shared.servers)
            .iter()
            .flat_map(|(n, s)| s.prompts.iter().map(move |p| (n.clone(), p.clone())))
            .collect()
    }

    pub fn peer(&self, name: &str) -> Option<Peer<RoleClient>> {
        lock(&self.shared.servers)
            .get(name)
            .map(|s| s.service.peer().clone())
    }

    /// The name and version a connected server reports, and the protocol
    /// version in use.
    pub fn about(&self, name: &str) -> Option<(String, String, String)> {
        let info = self.peer(name)?.peer_info()?;
        let (server, version) = info
            .server_info
            .as_ref()
            .map(|s| (s.name.clone(), s.version.clone()))
            .unwrap_or_default();
        Some((server, version, info.protocol_version.to_string()))
    }

    pub async fn shutdown(&self) {
        for task in std::mem::take(&mut *lock(&self.shared.tasks)) {
            task.abort();
        }
        let all = std::mem::take(&mut *lock(&self.shared.servers));
        lock(&self.shared.status).clear();
        futures::future::join_all(all.into_values().map(|s| close(s.service, s.process))).await;
    }
}

struct CallGuard {
    mcp: WeakManager,
    server: String,
}

impl Drop for CallGuard {
    fn drop(&mut self) {
        if let Some(mcp) = self.mcp.upgrade() {
            if let Some(s) = lock(&mcp.shared.servers).get_mut(&self.server) {
                s.calls = s.calls.saturating_sub(1);
                s.last_used = Instant::now();
            }
        }
    }
}

pub(crate) struct QuestionGuard {
    mcp: WeakManager,
    server: String,
}

impl Drop for QuestionGuard {
    fn drop(&mut self) {
        if let Some(mcp) = self.mcp.upgrade() {
            if let Some(n) = lock(&mcp.shared.asking).get_mut(&self.server) {
                *n = n.saturating_sub(1);
            }
        }
    }
}

/// Removes a running call's progress subscription when the call ends.
struct ProgressWatch {
    rx: mpsc::UnboundedReceiver<String>,
    key: (String, String),
    mcp: WeakManager,
}

impl Drop for ProgressWatch {
    fn drop(&mut self) {
        if let Some(mcp) = self.mcp.upgrade() {
            lock(&mcp.shared.progress).remove(&self.key);
        }
    }
}

fn progress_text(p: &ProgressNotificationParam) -> String {
    let amount = match p.total {
        Some(total) if total > 0.0 => {
            format!("{:.0}%", (p.progress / total * 100.0).clamp(0.0, 100.0))
        }
        _ => format!("{}", p.progress),
    };
    match p
        .message
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
    {
        Some(m) => format!("{amount} · {m}"),
        None => amount,
    }
}

fn secs(d: Duration) -> String {
    match d.as_millis() {
        ms if ms % 1000 == 0 => format!("{}s", ms / 1000),
        ms => format!("{ms}ms"),
    }
}

/// Scopes to ask for at sign-in: the configured ones, plus — when a server
/// asked for more access — those granted before and those it asked for, plus
/// the challenge's. Empty lets the SDK pick.
fn login_scopes(
    configured: &[String],
    granted: &[String],
    step_up: Option<&str>,
    challenge: Option<&str>,
    url: &str,
) -> Vec<String> {
    // Without either, the SDK picks from the challenge and server metadata.
    if configured.is_empty() && step_up.is_none() {
        return Vec::new();
    }
    let challenged = challenge
        .and_then(|c| {
            reqwest::Url::parse(url)
                .ok()
                .map(|u| WWWAuthenticateParams::parse(c, &u))
        })
        .and_then(|p| p.scope)
        .unwrap_or_default();
    let more = step_up.map(|s| {
        granted
            .iter()
            .map(String::as_str)
            .chain(s.split_whitespace())
            .collect::<Vec<_>>()
    });
    let mut out: Vec<String> = Vec::new();
    for s in configured
        .iter()
        .map(String::as_str)
        .chain(more.unwrap_or_default())
        .chain(challenged.split_whitespace())
    {
        if !out.iter().any(|o| o == s) {
            out.push(s.to_string());
        }
    }
    out
}

/// Revoke saved tokens (RFC 7009) when the authorization server lists a
/// `revocation_endpoint`; false when it does not.
async fn revoke(url: &str, saved: &StoredCredentials) -> Result<bool> {
    let Some(token) = &saved.token_response else {
        return Ok(true);
    };
    let token = serde_json::to_value(token)?;
    let manager = AuthorizationManager::new(url).await?;
    let metadata = manager.resolve_metadata().await?.metadata;
    let Some(endpoint) = metadata
        .additional_fields
        .get("revocation_endpoint")
        .and_then(Value::as_str)
    else {
        return Ok(false);
    };
    let client = crate::http::mcp_client();
    for hint in ["refresh_token", "access_token"] {
        let Some(value) = token.get(hint).and_then(Value::as_str) else {
            continue;
        };
        let mut form = reqwest::Url::parse("http://form/")?;
        form.query_pairs_mut().extend_pairs([
            ("token", value),
            ("token_type_hint", hint),
            ("client_id", &saved.client_id),
        ]);
        let status = client
            .post(endpoint)
            .header(
                reqwest::header::CONTENT_TYPE,
                "application/x-www-form-urlencoded",
            )
            .body(form.query().unwrap_or_default().to_string())
            .send()
            .await?
            .status();
        anyhow::ensure!(
            status.is_success(),
            "the revocation endpoint answered HTTP {status}"
        );
    }
    Ok(true)
}

fn http_config(
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<StreamableHttpClientTransportConfig> {
    let custom: HashMap<HeaderName, HeaderValue> = headers
        .iter()
        .map(|(k, v)| {
            let name = HeaderName::from_bytes(k.as_bytes())
                .map_err(|_| anyhow!("invalid header name \"{k}\""))?;
            let mut value = HeaderValue::from_str(v)
                .map_err(|_| anyhow!("invalid value for header \"{k}\""))?;
            value.set_sensitive(true);
            Ok((name, value))
        })
        .collect::<Result<_>>()?;
    Ok(StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(custom)
        .max_sse_event_size(crate::mcp_limit::MCP_EVENT_CAP))
}

fn bounded_client() -> crate::mcp_limit::BoundedHttp {
    crate::mcp_limit::BoundedHttp::new(crate::http::mcp_client())
}

enum Init {
    Timeout,
    Failed(Box<ClientInitializeError>),
}

/// Ask for the current protocol, falling back to `initialize`.
fn current_protocol() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

async fn initialize<T, E, A>(
    client: Client,
    transport: T,
    timeout: Duration,
    mode: ClientLifecycleMode,
) -> std::result::Result<RunningService<RoleClient, Client>, Init>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    match tokio::time::timeout(timeout, client.serve_with_lifecycle(transport, mode)).await {
        Ok(r) => r.map_err(|e| Init::Failed(Box::new(e))),
        Err(_) => Err(Init::Timeout),
    }
}

fn transport_is_redirect(error: &(dyn std::error::Error + 'static)) -> bool {
    if crate::http::is_mcp_redirect(error) {
        return true;
    }
    if let Some(StreamableHttpError::Client(e)) =
        error.downcast_ref::<StreamableHttpError<crate::mcp_limit::BoundError>>()
    {
        return crate::http::is_mcp_redirect(e);
    }
    match error.downcast_ref::<StreamableHttpError<reqwest::Error>>() {
        Some(StreamableHttpError::Client(e)) => crate::http::is_mcp_redirect(e),
        _ => false,
    }
}

fn init_is_redirect(e: &ClientInitializeError) -> bool {
    match e {
        ClientInitializeError::TransportError { error, .. } => {
            transport_is_redirect(error.error.as_ref())
        }
        ClientInitializeError::LegacyFallbackFailed { discover, fallback } => {
            init_is_redirect(discover) || init_is_redirect(fallback)
        }
        _ => false,
    }
}

fn init_error(name: &str, e: Init, explicit_auth: bool, timeout: Duration) -> OpenError {
    let older = matches!(&e, Init::Failed(e) if !init_is_redirect(e) && !is_unauthorized(e));
    let error = match e {
        Init::Timeout => anyhow!("MCP server '{name}' did not initialize within {} (raise startup_timeout_ms if it needs longer)", secs(timeout)),
        Init::Failed(e) if init_is_redirect(&e) => {
            anyhow!("MCP server '{name}' redirected; {}", crate::http::MCP_REDIRECT_MESSAGE)
        }
        Init::Failed(e) if is_unauthorized(&e) && explicit_auth => {
            anyhow!("MCP server '{name}' rejected the configured Authorization header (HTTP 401)")
        }
        Init::Failed(e) if is_unauthorized(&e) => anyhow!("MCP server '{name}' needs sign-in: run /mcp login {name}"),
        Init::Failed(e) => anyhow::Error::new(*e).context(format!("initializing MCP server '{name}'")),
    };
    OpenError { error, older }
}

/// A 401 from the server, with or without a `WWW-Authenticate` challenge.
fn is_unauthorized(e: &ClientInitializeError) -> bool {
    if e.is_authorization_required() || e.auth_challenge().is_some() {
        return true;
    }
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = source {
        if let Some(r) = err.downcast_ref::<reqwest::Error>() {
            if r.status() == Some(reqwest::StatusCode::UNAUTHORIZED) {
                return true;
            }
        }
        if matches!(
            err.downcast_ref::<AuthError>(),
            Some(AuthError::AuthorizationRequired)
        ) {
            return true;
        }
        source = err.source();
    }
    false
}

/// OAuth credentials persisted as JSON, readable only by the user.
#[derive(Clone)]
struct FileCredentialStore {
    path: PathBuf,
    /// While signing in, new credentials stay here until the server accepts
    /// them; `None` reads and writes the file.
    held: Arc<Mutex<Option<Held>>>,
}

type Held = Option<StoredCredentials>;

impl FileCredentialStore {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            held: Arc::default(),
        }
    }

    /// Keep credentials in memory from now on.
    fn hold(&self) {
        *lock(&self.held) = Some(None);
    }

    /// Write what was held to the file, and use the file from now on.
    async fn keep(&self) -> std::result::Result<(), AuthError> {
        let held = lock(&self.held).take().flatten();
        match held {
            Some(credentials) => self.save(credentials).await,
            None => Ok(()),
        }
    }
}

fn store_err(e: impl std::fmt::Display) -> AuthError {
    AuthError::CredentialStoreError(e.to_string())
}

#[async_trait::async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> std::result::Result<Option<StoredCredentials>, AuthError> {
        if let Some(held) = &*lock(&self.held) {
            return Ok(held.clone());
        }
        match tokio::fs::read(&self.path).await {
            Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(store_err),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(store_err(e)),
        }
    }

    async fn save(&self, credentials: StoredCredentials) -> std::result::Result<(), AuthError> {
        if let Some(held) = &mut *lock(&self.held) {
            *held = Some(credentials);
            return Ok(());
        }
        let path = self.path.clone();
        let bytes = serde_json::to_vec_pretty(&credentials).map_err(store_err)?;
        tokio::task::spawn_blocking(move || write_private(&path, &bytes))
            .await
            .map_err(store_err)?
            .map_err(store_err)
    }

    async fn clear(&self) -> std::result::Result<(), AuthError> {
        if let Some(held) = &mut *lock(&self.held) {
            *held = None;
            return Ok(());
        }
        match tokio::fs::remove_file(&self.path).await {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(store_err(e)),
            _ => Ok(()),
        }
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    crate::session::write_private(path, bytes)
}

/// Open `url` in the user's browser, ignoring failures (the URL is printed too).
pub fn open_browser(url: &str) {
    crate::login::open_browser(url);
}

#[derive(Debug, PartialEq)]
enum Callback {
    /// The request target (`/callback?code=..&state=..`).
    Code(String),
    Denied(String),
    Other,
}

/// Classify the request line of an HTTP request hitting the loopback listener.
fn parse_callback(request_line: &str) -> Callback {
    let mut parts = request_line.split_whitespace();
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return Callback::Other;
    };
    let Ok(url) = reqwest::Url::parse(&format!("http://127.0.0.1{target}")) else {
        return Callback::Other;
    };
    if url.path() != "/callback" {
        return Callback::Other;
    }
    let q: HashMap<String, String> = url.query_pairs().into_owned().collect();
    if let Some(err) = q.get("error") {
        let desc = q
            .get("error_description")
            .map(|d| format!(": {d}"))
            .unwrap_or_default();
        return Callback::Denied(format!("{err}{desc}"));
    }
    if q.contains_key("code") && q.contains_key("state") {
        Callback::Code(target.to_string())
    } else {
        Callback::Denied("the callback is missing code or state".into())
    }
}

/// Asks for the address the browser ended up on, given what was wrong with
/// the last one; `None` when the user gave up.
pub type Paste = Box<
    dyn Fn(Option<String>) -> futures::future::BoxFuture<'static, Option<String>> + Send + Sync,
>;

/// The callback URL in a pasted address (`http://127.0.0.1:PORT/callback?…`).
fn parse_pasted(text: &str, port: u16) -> Result<String, String> {
    let wrong = || "that is not the address of the page your browser ended up on".to_string();
    let url = reqwest::Url::parse(text.trim()).map_err(|_| wrong())?;
    let target = format!("{}?{}", url.path(), url.query().unwrap_or_default());
    match parse_callback(&format!("GET {target} HTTP/1.1")) {
        Callback::Code(target) => Ok(format!("http://127.0.0.1:{port}{target}")),
        Callback::Denied(why) => Err(why),
        Callback::Other => Err(wrong()),
    }
}

async fn pasted_callback(paste: &Paste, port: u16) -> Result<String> {
    let mut problem = None;
    loop {
        let Some(text) = paste(problem.take()).await else {
            bail!("sign-in cancelled");
        };
        match parse_pasted(&text, port) {
            Ok(url) => return Ok(url),
            Err(why) => problem = Some(why),
        }
    }
}

/// Serve the loopback redirect until the authorization server sends the
/// browser back; returns the full callback URL.
async fn wait_for_callback(listener: &TcpListener, port: u16) -> Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let mut buf = Vec::new();
        let read = tokio::time::timeout(Duration::from_secs(10), async {
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") && buf.len() < 64 * 1024 {
                let n = sock.read(&mut chunk).await?;
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            std::io::Result::Ok(())
        })
        .await;
        if !matches!(read, Ok(Ok(()))) {
            continue;
        }
        let text = String::from_utf8_lossy(&buf);
        let line = text.lines().next().unwrap_or("");
        let (status, body, result) = match parse_callback(line) {
            Callback::Code(target) => (
                "200 OK",
                "Signed in to the MCP server. You can close this tab and return to nyq.",
                Some(Ok(format!("http://127.0.0.1:{port}{target}"))),
            ),
            Callback::Denied(msg) => (
                "400 Bad Request",
                "Sign-in failed. Return to nyq for details.",
                Some(Err(msg)),
            ),
            Callback::Other => ("404 Not Found", "Not found.", None),
        };
        let html = format!("<!doctype html><html><body style=\"font-family:sans-serif\"><p>{body}</p></body></html>");
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
        let _ = sock.write_all(response.as_bytes()).await;
        let _ = sock.shutdown().await;
        match result {
            Some(Ok(url)) => return Ok(url),
            Some(Err(msg)) => bail!("sign-in failed: {msg}"),
            None => continue,
        }
    }
}

async fn close(mut service: RunningService<RoleClient, Client>, process: Process) {
    let _ = service.close_with_timeout(Duration::from_secs(3)).await;
    process.stop().await;
}

/// Sanitized `mcp__<server>__` prefix actually used on tool names.
pub fn tool_prefix(server: &str) -> String {
    sanitize(&format!("mcp__{server}__"))
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `mcp__<server>__<tool>`, restricted to `[A-Za-z0-9_-]`. Names that would
/// exceed 64 characters keep a stable hash of the full name so a shared
/// prefix cannot collide.
fn tool_name(server: &str, tool: &str) -> String {
    let raw = sanitize(&format!("mcp__{server}__{tool}"));
    if raw.len() <= 64 {
        return raw;
    }
    let hash = format!("{:08x}", fnv64(raw.as_bytes()) & 0xffff_ffff);
    let keep = 64 - hash.len() - 1;
    format!("{}_{hash}", &raw[..keep])
}

/// Tools with the name each gets here. Names that become equal once
/// sanitized get `_2`, `_3`, … in the order of the tools' own names, so the
/// order a server lists them in does not matter.
fn unique_names(
    server: &str,
    mut listed: Vec<rmcp::model::Tool>,
) -> Vec<(String, rmcp::model::Tool)> {
    listed.sort_by(|a, b| a.name.cmp(&b.name));
    listed.dedup_by(|a, b| a.name == b.name);
    // A tool whose own name needs no suffix keeps it.
    let mut taken: HashSet<String> = listed.iter().map(|t| tool_name(server, &t.name)).collect();
    let mut used = HashSet::new();
    listed
        .into_iter()
        .map(|t| {
            let base = tool_name(server, &t.name);
            let mut name = base.clone();
            let mut n = 2;
            while used.contains(&name) || (name != base && taken.contains(&name)) {
                let suffix = format!("_{n}");
                name = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
                n += 1;
            }
            taken.insert(name.clone());
            used.insert(name.clone());
            (name, t)
        })
        .collect()
}

fn fnv64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf29ce484222325u64;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Canonical identity of a server's credential file. Stdio has no endpoint.
pub fn canonical_endpoint(transport: &Transport) -> Result<String> {
    match transport {
        Transport::Http { url, .. } | Transport::Sse { url, .. } => Ok(reqwest::Url::parse(url)
            .with_context(|| format!("invalid MCP url {url}"))?
            .to_string()),
        Transport::Stdio { .. } => Ok(String::new()),
    }
}

/// Injective filename for `name` + newline + canonical endpoint. `_` is
/// escaped, and names that would exceed 180 characters are rejected.
pub fn credential_path(home: &Path, name: &str, endpoint: &str) -> Result<PathBuf> {
    let file = encode_ident(&format!("{name}\n{endpoint}"))?;
    Ok(home.join("mcp-auth").join(format!("{file}.json")))
}

fn encode_ident(key: &str) -> Result<String> {
    let mut out = String::new();
    for c in key.chars() {
        if c.is_ascii_alphanumeric() || c == '-' {
            out.push(c);
        } else {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push('_');
                out.push(char::from(b"0123456789abcdef"[(b >> 4) as usize]));
                out.push(char::from(b"0123456789abcdef"[(b & 0xf) as usize]));
            }
        }
    }
    if out.len() > 180 {
        bail!("MCP credential name is too long to store");
    }
    Ok(out)
}

struct McpTool {
    name: String,
    description: String,
    schema: Value,
    /// The tool's name on the server.
    tool: String,
    server: String,
    trust_digest: String,
    mcp: McpManager,
}

/// The scope a server asked for in a 403 `insufficient_scope` answer.
fn insufficient_scope(error: &str) -> Option<String> {
    let rest = &error[error.find("Insufficient scope")?..];
    let scope = rest.split_once(':').map(|(_, s)| s.trim()).unwrap_or("");
    Some(scope.lines().next().unwrap_or("").to_string())
}

impl McpTool {
    /// Put the questions of an `input_required` answer to the user.
    async fn answer(
        &self,
        requests: rmcp::model::InputRequests,
    ) -> Result<rmcp::model::InputResponses, String> {
        let client = Client {
            server: self.server.clone(),
            mcp: self.mcp.downgrade(),
        };
        let mut answers = rmcp::model::InputResponses::new();
        for (key, request) in requests {
            let InputRequest::Elicitation(request) = request else {
                return Err(format!(
                    "MCP server '{}' asked for something nyq does not offer (sampling or roots), so the call ended.",
                    self.server
                ));
            };
            let answer = client.elicit(request.params, false).await;
            let answer = serde_json::to_value(answer).map_err(|e| e.to_string())?;
            answers.insert(key, answer);
        }
        Ok(answers)
    }

    async fn failed(&self, peer: &Peer<RoleClient>, error: String) -> ToolOutput {
        let server = &self.server;
        if let Some(scope) = insufficient_scope(&error) {
            self.mcp.note_step_up(server, &scope);
            let what = if scope.is_empty() {
                String::new()
            } else {
                format!(" (scope: {scope})")
            };
            return ToolOutput::err(format!(
                "MCP server '{server}' needs more access for this call{what}. Ask the user to run /mcp login {server} to grant it."
            ));
        }
        if error.contains("Auth required") || error.contains("OAuth authorization required") {
            self.mcp.sign_in_lost(server);
            return ToolOutput::err(format!(
                "MCP server '{server}' did not accept its saved sign-in, so the call did not run. Ask the user to run /mcp login {server}."
            ));
        }
        if peer.is_transport_closed() {
            return ToolOutput::err(match self.mcp.ready_peer(server).await {
                Ok(_) => format!(
                    "MCP tool call failed: server '{server}' exited during the call and was restarted. \
                     Call the tool again only if repeating it is safe."
                ),
                Err(e) => format!("MCP tool call failed: {error}. {e:#}"),
            });
        }
        ToolOutput::err(format!("MCP tool call failed: {error}"))
    }
}

#[async_trait::async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.schema.clone(),
        }
    }

    fn mcp_origin(&self) -> Option<(String, String)> {
        Some((self.server.clone(), self.tool.clone()))
    }

    fn mcp_trust_digest(&self) -> Option<&str> {
        Some(&self.trust_digest)
    }

    /// MCP annotations are self-declared by the server and are not evidence
    /// for authorization: every call asks unless the user allows it with a
    /// permission rule or an explicit session grant.
    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    /// The server's hints are likewise untrusted for scheduling. Only a tool
    /// whose implementation nyq controls may claim read-only effects.
    fn effects(&self, _args: &Value) -> crate::tools::Effects {
        crate::tools::Effects::default()
    }

    fn handles_cancel(&self) -> bool {
        true
    }

    fn summary(&self, args: &Value) -> String {
        let s = args.to_string();
        if s.chars().count() > 100 {
            format!("{}…", s.chars().take(99).collect::<String>())
        } else {
            s
        }
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let arguments = match args {
            Value::Object(m) => m,
            Value::Null => Map::new(),
            other => {
                return ToolOutput::err(format!("Arguments must be a JSON object, got {other}"))
            }
        };
        let problems = crate::mcp_schema::check(&self.schema, &Value::Object(arguments.clone()));
        if !problems.is_empty() {
            return ToolOutput::err(format!(
                "Invalid arguments for {}: {}. Fix them to match the tool's input schema and call it again.",
                self.name,
                problems.join("; ")
            ));
        }
        let peer = match self.mcp.ready_peer(&self.server).await {
            Ok(p) => p,
            Err(e) => return ToolOutput::err(format!("{e:#}")),
        };
        let _running = self.mcp.begin_call(&self.server);
        let mut params = CallToolRequestParams::new(self.tool.clone()).with_arguments(arguments);
        // Progress restarts `quiet`; nothing extends `cap` but the time the
        // user takes to answer the server's questions.
        let quiet = self.mcp.operation_timeout(&self.server);
        let mut cap = tokio::time::Instant::now() + quiet.max(CALL_CAP);
        for _ in 0..=INPUT_ROUNDS {
            let request = ClientRequest::CallToolRequest(CallToolRequest::new(params.clone()));
            let options = PeerRequestOptions::no_options();
            let handle = match peer.send_request_with_option(request, options).await {
                Ok(h) => h,
                Err(e) => return self.failed(&peer, e.to_string()).await,
            };
            let id = handle.id.clone();
            // rmcp sends a progress token with every request; show what arrives for it.
            let mut progress = self
                .mcp
                .watch_progress(&self.server, &handle.progress_token);
            let response = handle.await_response();
            tokio::pin!(response);
            let mut deadline = tokio::time::Instant::now() + quiet;
            let asked = loop {
                tokio::select! {
                    res = &mut response => match res {
                        Ok(ServerResult::CallToolResult(r)) => return convert(r),
                        Ok(ServerResult::InputRequiredResult(r)) => break r,
                        Ok(_) => return ToolOutput::err("MCP server sent an unexpected response (tasks are not supported)."),
                        Err(e) => return self.failed(&peer, e.to_string()).await,
                    },
                    Some(text) = progress.rx.recv() => {
                        deadline = tokio::time::Instant::now() + quiet;
                        crate::ui::tui::tool_progress(&text);
                    }
                    _ = tokio::time::sleep_until(deadline.min(cap)) => {
                        let now = tokio::time::Instant::now();
                        if self.mcp.asking(&self.server) {
                            deadline = now + quiet;
                            cap = cap.max(deadline);
                            continue;
                        }
                        let note = CancelledNotificationParam::new(Some(id), Some("timed out".into()));
                        let _ = peer.notify_cancelled(note).await;
                        let what = if now >= cap {
                            format!("did not finish within {}", secs(quiet.max(CALL_CAP)))
                        } else {
                            format!("sent neither an answer nor progress for {}", secs(quiet))
                        };
                        return ToolOutput::err(format!(
                            "MCP server '{}' {what}, so nyq stopped waiting. The tool may still have run: check \
                             its effects before repeating it. (operation_timeout_ms in the server's config raises the limit.)",
                            self.server
                        ));
                    }
                    _ = ctx.cancel.cancelled() => {
                        let note = CancelledNotificationParam::new(Some(id), Some("cancelled by user".into()));
                        let sent = peer.notify_cancelled(note).await.is_ok();
                        return ToolOutput::err(format!(
                            "Interrupted by the user while the MCP server was handling this call. nyq {} \
                             the server may still complete it, so check its effects before repeating it.",
                            if sent { "asked the server to cancel it, but" } else { "could not reach the server to cancel it;" }
                        ));
                    }
                }
            };
            // The server wants input before it goes on: ask, then send the
            // call again with the answers, as the protocol has it.
            let since = tokio::time::Instant::now();
            let answers = tokio::select! {
                answers = self.answer(asked.input_requests.unwrap_or_default()) => answers,
                _ = ctx.cancel.cancelled() => {
                    return ToolOutput::err("Interrupted by the user while the MCP server was waiting for input.");
                }
            };
            match answers {
                Ok(answers) => {
                    params.input_responses = (!answers.is_empty()).then_some(answers);
                    params.request_state = asked.request_state;
                }
                Err(why) => return ToolOutput::err(why),
            }
            cap += since.elapsed();
        }
        ToolOutput::err(format!(
            "MCP server '{}' kept asking for input; nyq stopped after {INPUT_ROUNDS} rounds.",
            self.server
        ))
    }
}

/// The longest message a local server may send. A result carries its data
/// twice (as text and structured), and rmcp skips a longer line in silence,
/// which would leave the call waiting for its time limit.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// A local server's standard input and output.
struct ChildLink {
    io: AsyncRwTransport<RoleClient, tokio::process::ChildStdout, tokio::process::ChildStdin>,
    child: tokio::process::Child,
}

impl ChildLink {
    fn spawn(mut cmd: tokio::process::Command) -> std::io::Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        };
        Ok(Self {
            io: AsyncRwTransport::new(output, input).with_max_line_length(MAX_MESSAGE),
            child,
        })
    }
}

impl Link<RoleClient> for ChildLink {
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl std::future::Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.io.send(item)
    }

    fn receive(
        &mut self,
    ) -> impl std::future::Future<Output = Option<rmcp::service::RxJsonRpcMessage<RoleClient>>> + Send
    {
        self.io.receive()
    }

    /// Closed input asks the server to end. `Process` stops its whole group;
    /// this is for systems without one.
    async fn close(&mut self) -> std::io::Result<()> {
        self.io.close().await?;
        let end = std::time::Duration::from_secs(3);
        if tokio::time::timeout(end, self.child.wait()).await.is_err() {
            self.child.kill().await?;
        }
        Ok(())
    }
}

fn convert(r: CallToolResult) -> ToolOutput {
    let mut images = Vec::new();
    let mut parts = Vec::new();
    for c in &r.content {
        match c {
            ContentBlock::Text(t) => parts.push(t.text.clone()),
            ContentBlock::Image(i) => match image_from_encoded(&i.data, &i.mime_type) {
                Ok(image) => images.push(image),
                Err(reason) => parts.push(format!("[image omitted ({reason})]")),
            },
            ContentBlock::Audio(a) => parts.push(format!("[{}]", a.mime_type)),
            ContentBlock::Resource(e) => match &e.resource {
                ResourceContents::TextResourceContents { uri, text, .. } => {
                    parts.push(format!("[resource {uri}]\n{text}"))
                }
                ResourceContents::BlobResourceContents { uri, mime_type, .. } => {
                    parts.push(format!(
                        "[resource {uri} ({})]",
                        mime_type.as_deref().unwrap_or("binary")
                    ))
                }
                #[allow(unreachable_patterns)]
                _ => parts.push("[resource]".into()),
            },
            ContentBlock::ResourceLink(l) => parts.push(format!("[resource link {}]", l.uri)),
            #[allow(unreachable_patterns)]
            _ => parts.push("[unsupported content]".into()),
        }
    }
    let mut content = parts.join("\n");
    if let Some(s) = &r.structured_content {
        if !content.is_empty() {
            content.push_str("\n\n");
        }
        content.push_str("Structured content:\n");
        content.push_str(&serde_json::to_string_pretty(s).unwrap_or_else(|_| s.to_string()));
    }
    let answer = match r.structured_content {
        // Some servers wrap a tool's text like this.
        Some(Value::Object(mut m))
            if m.len() == 1 && m.get("result").is_some_and(Value::is_string) =>
        {
            Answer::Json(Box::new(m.remove("result").unwrap_or_default()))
        }
        Some(v) => Answer::Json(Box::new(v)),
        None => Answer::Text,
    };
    ToolOutput {
        provenance: Some(Box::new(crate::taint::Provenance {
            answer: Some(answer),
            ..Default::default()
        })),
        content,
        is_error: r.is_error.unwrap_or(false),
        display: None,
        images,
        changed: false,
        ..ToolOutput::default()
    }
}

pub(crate) fn image_from_encoded(data: &str, mime: &str) -> Result<crate::types::Image, String> {
    let compact: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        compact.as_bytes(),
    )
    .map_err(|_| "invalid base64".to_string())?;
    crate::tools::image::image_from_bytes(&bytes, mime).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn login_can_be_cancelled_without_a_signal() {
        let dir = tempfile::tempdir().unwrap();
        let manager = McpManager::new(dir.path().into());
        let cfg = http_cfg("cancel", "http://127.0.0.1:1/mcp".into(), &[]);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let err = manager
            .login(
                &cfg,
                Some(&cancel),
                |_| panic!("cancelled login opened browser"),
                None,
            )
            .await
            .err()
            .unwrap();
        assert!(err.to_string().contains("sign-in cancelled"));
    }

    #[test]
    fn resolves_batch_launchers_through_pathext() {
        let dir = tempfile::tempdir().unwrap();
        let launcher = dir.path().join("npx.cmd");
        std::fs::write(&launcher, "").unwrap();
        let paths = [dir.path().to_path_buf()];
        assert_eq!(resolve_launcher("npx", &paths, ".exe;.cmd"), launcher);
        assert_eq!(resolve_launcher("npx.cmd", &paths, ".exe;.cmd"), launcher);
        assert_eq!(
            resolve_launcher("missing", &paths, ".cmd"),
            PathBuf::from("missing")
        );
        // npm's extensionless `npx` script sits next to npx.cmd; the .cmd wins.
        std::fs::write(dir.path().join("npx"), "#!/bin/sh").unwrap();
        assert_eq!(resolve_launcher("npx", &paths, ".exe;.cmd"), launcher);
        // Relative PATH entries are ignored.
        assert_eq!(
            resolve_launcher("npx", &[PathBuf::from("rel")], ".cmd"),
            PathBuf::from("npx")
        );
    }

    #[test]
    fn images_and_structured_content_are_preserved() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0];
        let data = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, png);
        let mut result = CallToolResult::success(vec![
            ContentBlock::text("hello"),
            ContentBlock::image(format!(" {data}\n"), "image/png"),
        ]);
        result.structured_content = Some(serde_json::json!({"n": 1}));
        let out = convert(result);
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
        assert!(out.images[0].data.starts_with("iVBOR"));
        assert!(out.content.contains("hello"), "{}", out.content);
        assert!(
            out.content.contains("Structured content:"),
            "{}",
            out.content
        );
        assert!(out.content.contains("\"n\": 1"), "{}", out.content);

        let bad = convert(CallToolResult::success(vec![ContentBlock::image(
            &data,
            "image/jpeg",
        )]));
        assert!(bad.images.is_empty());
        assert!(bad.content.contains("image omitted"), "{}", bad.content);
        let junk = convert(CallToolResult::success(vec![ContentBlock::image(
            "@@@",
            "image/png",
        )]));
        assert!(junk.images.is_empty() && junk.content.contains("image omitted"));
    }

    #[test]
    fn configs_and_warnings() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::env::set_var("NYQ_MCP_TEST_TOKEN", "tok123");
        std::env::set_var("NYQ_MCP_TEST_TEAM", "core");
        std::fs::write(
            home.path().join("mcp.json"),
            r#"{"mcpServers": {
                "fs": {"command": "npx", "args": ["-y", "server-fs"], "env": {"A": "1"}, "cwd": "sub"},
                "web": {"type": "http", "url": "https://example.com/mcp",
                        "headers": {"X-Team": "team-${NYQ_MCP_TEST_TEAM}!"}, "bearer_token_env": "NYQ_MCP_TEST_TOKEN"},
                "plain": {"url": "http://localhost:1/mcp"},
                "legacy": {"type": "sse", "url": "https://example.com/sse"},
                "unset": {"url": "https://example.com/mcp", "headers": {"X": "${NYQ_MCP_TEST_UNSET_VAR}"}},
                "badurl": {"type": "streamable-http", "url": "ftp://x"},
                "bad": {"args": []}
            }}"#,
        )
        .unwrap();
        std::fs::write(cwd.path().join(".mcp.json"), "{ nope").unwrap();
        let (servers, warnings) = load_configs(home.path(), cwd.path());
        let names: Vec<_> = servers.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["fs", "legacy", "plain", "web"]);
        let Transport::Stdio {
            command,
            args,
            env,
            cwd: dir,
        } = &servers[0].transport
        else {
            panic!()
        };
        assert_eq!(
            (command.as_str(), servers[0].scope),
            ("npx", Scope::Profile)
        );
        assert_eq!(args, &["-y", "server-fs"]);
        assert_eq!(env["A"], "1");
        assert_eq!(dir.as_deref(), Some(home.path().join("sub").as_path()));
        let Transport::Sse { url, .. } = &servers[1].transport else {
            panic!()
        };
        assert_eq!(url, "https://example.com/sse");
        let Transport::Http { url, headers } = &servers[3].transport else {
            panic!()
        };
        assert_eq!(url, "https://example.com/mcp");
        assert_eq!(headers["X-Team"], "team-core!");
        assert_eq!(headers["Authorization"], "Bearer tok123");
        assert!(
            !format!("{:?}", servers[3]).contains("tok123"),
            "Debug must not leak header values"
        );
        let Transport::Http { headers, .. } = &servers[2].transport else {
            panic!()
        };
        assert!(headers.is_empty());

        assert_eq!(warnings.len(), 4, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("'unset'")
            && w.contains("NYQ_MCP_TEST_UNSET_VAR")
            && w.contains(":-default")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("'badurl'") && w.contains("http")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("'bad'") && w.contains("command")));
        assert!(warnings
            .iter()
            .any(|w| w.contains(".mcp.json") && w.contains("invalid JSON")));

        std::fs::write(
            cwd.path().join(".mcp.json"),
            r#"{"mcpServers": {"p": {"command": "x"}, "h": {"url": "https://h/mcp"}}}"#,
        )
        .unwrap();
        let (servers, _) = load_configs(Path::new("/nonexistent"), cwd.path());
        assert_eq!(servers.len(), 2);
        assert!(servers.iter().all(|s| s.scope == Scope::Project));
    }

    #[test]
    fn config_aliases_and_options() {
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NYQ_MCP_TEST_HDR", "h1");
        std::fs::write(
            home.path().join("mcp.json"),
            r#"{"servers": {}, "mcp": {
                "loc": {"type": "local", "command": ["node", "srv.js"], "args": ["--x"],
                        "environment": {"K": "${NYQ_MCP_TEST_UNSET_ZZ:-dflt}"}, "enabled": false},
                "rem": {"type": "remote", "url": "https://r/mcp", "header_env": {"X-Key": "NYQ_MCP_TEST_HDR"},
                        "required": true, "startup_timeout_ms": 1500, "operation_timeout_ms": 2000, "restart_limit": 3,
                        "oauth": {"client_id": "cid", "client_secret_env": "SECRET", "scopes": "a b"}},
                "badopt": {"command": "x", "startup_timeout_ms": "soon"}
            }}"#,
        )
        .unwrap();
        let (servers, warnings) = load_configs(home.path(), Path::new("/nonexistent"));
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings
            .iter()
            .any(|w| w.contains("\"servers\" is not read; did you mean \"mcpServers\"")));
        assert!(warnings
            .iter()
            .any(|w| w.contains("'badopt'") && w.contains("startup_timeout_ms")));
        let Transport::Stdio {
            command, args, env, ..
        } = &servers[0].transport
        else {
            panic!()
        };
        assert_eq!(
            (command.as_str(), args.as_slice(), env["K"].as_str()),
            ("node", &["srv.js".to_string(), "--x".into()][..], "dflt")
        );
        assert!(!servers[0].options.enabled);
        let o = &servers[1].options;
        let Transport::Http { headers, .. } = &servers[1].transport else {
            panic!()
        };
        assert_eq!(headers["X-Key"], "h1");
        assert!(o.required && o.enabled);
        assert_eq!(
            (o.startup_timeout, o.operation_timeout, o.restart_limit),
            (Duration::from_millis(1500), Duration::from_secs(2), 3)
        );
        assert_eq!(
            (o.oauth.client_id.as_deref(), o.oauth.scopes.as_slice()),
            (Some("cid"), &["a".to_string(), "b".into()][..])
        );
        let d = ServerOptions::default();
        assert_eq!(
            (d.startup_timeout, d.operation_timeout, d.restart_limit),
            (STARTUP_TIMEOUT, OPERATION_TIMEOUT, RESTART_LIMIT)
        );
    }

    #[test]
    fn untrusted_project_servers_get_no_secrets() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::env::set_var("NYQ_MCP_TEST_PROJ", "leak");
        let project = r#"{"mcpServers": {
            "plain": {"command": "srv", "args": ["--port", "1"]},
            "envy": {"command": "srv", "env": {"T": "${NYQ_MCP_TEST_PROJ}"}},
            "auth": {"url": "https://x/mcp", "headers": {"Authorization": "Bearer abc"}},
            "bearer": {"url": "https://x/mcp", "bearer_token_env": "NYQ_MCP_TEST_PROJ"}
        }}"#;
        std::fs::write(cwd.path().join(".mcp.json"), project).unwrap();
        let (servers, warnings) = load_configs(home.path(), cwd.path());
        assert_eq!(
            servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["plain"]
        );
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings
            .iter()
            .all(|w| w.contains("nyq mcp trust approve") && !w.contains("leak")));
        // Once trusted, the same entries read the environment.
        crate::mcp_cli::trust(
            home.path(),
            cwd.path(),
            crate::mcp_cli::TrustAction::ApproveAll,
        )
        .unwrap();
        let (servers, warnings) = load_configs(home.path(), cwd.path());
        assert!(warnings.is_empty(), "{warnings:?}");
        let envy = servers.iter().find(|s| s.name == "envy").unwrap();
        let Transport::Stdio { env, .. } = &envy.transport else {
            panic!()
        };
        assert_eq!(env["T"], "leak");
    }

    #[test]
    fn env_expansion() {
        std::env::set_var("NYQ_MCP_TEST_X", "1");
        std::env::set_var("NYQ_MCP_TEST_EMPTY", "");
        assert_eq!(
            expand_env("a${NYQ_MCP_TEST_X}b${NYQ_MCP_TEST_X}").unwrap(),
            "a1b1"
        );
        assert_eq!(expand_env("no vars $X").unwrap(), "no vars $X");
        assert_eq!(
            expand_env("${NYQ_MCP_TEST_NOPE_NOPE:-fallback}/x").unwrap(),
            "fallback/x"
        );
        assert_eq!(
            expand_env("${NYQ_MCP_TEST_EMPTY:-d}${NYQ_MCP_TEST_X:-d}").unwrap(),
            "d1"
        );
        let err = expand_env("${NYQ_MCP_TEST_NOPE_NOPE}")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("NYQ_MCP_TEST_NOPE_NOPE is not set") && err.contains(":-default"),
            "{err}"
        );
        assert!(expand_env("${OPEN").is_err());
        assert!(expand_env("${bad name}").is_err());
    }

    #[test]
    fn docker_run_gets_a_cidfile() {
        let args = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (out, d) =
            docker_run(Path::new("/usr/bin/docker"), &args(&["run", "-i", "img"])).unwrap();
        assert_eq!(out[..2], ["run", "--cidfile"]);
        assert_eq!(out[2], d.cidfile.display().to_string());
        assert_eq!(out[3..], ["-i", "img"]);
        assert!(docker_run(Path::new("docker"), &args(&["run", "--cidfile=x", "img"])).is_none());
        assert!(docker_run(Path::new("docker"), &args(&["ps"])).is_none());
        assert!(docker_run(Path::new("npx"), &args(&["run"])).is_none());
    }

    #[test]
    fn scopes_for_sign_in() {
        let url = "https://x/mcp";
        let challenge = r#"Bearer error="insufficient_scope", scope="write""#;
        assert!(
            login_scopes(&[], &[], None, Some(challenge), url).is_empty(),
            "the SDK picks by default"
        );
        assert_eq!(
            login_scopes(&["read".into()], &[], None, Some(challenge), url),
            ["read", "write"]
        );
        assert_eq!(
            login_scopes(&[], &["read".into()], Some("admin write"), None, url),
            ["read", "admin", "write"]
        );
        assert_eq!(
            insufficient_scope("OAuth: Insufficient scope: repo:write").as_deref(),
            Some("repo:write")
        );
        assert_eq!(insufficient_scope("Forbidden"), None);
        let p = |progress, total: Option<f64>, message: Option<&str>| {
            let mut p = ProgressNotificationParam::new(
                ProgressToken(rmcp::model::NumberOrString::Number(1)),
                progress,
            );
            p.total = total;
            p.message = message.map(String::from);
            progress_text(&p)
        };
        assert_eq!(p(3.0, Some(4.0), Some("copying")), "75% · copying");
        assert_eq!(p(7.0, None, None), "7");
    }

    #[test]
    fn names_are_sanitized() {
        assert_eq!(tool_name("my server", "do.it"), "mcp__my_server__do_it");
        assert_eq!(tool_name("s", &"x".repeat(100)).len(), 64);
        assert_eq!(tool_name("s", "a.b"), tool_name("s", "a/b"));
        assert_ne!(
            tool_name("s", &"x".repeat(80)),
            tool_name("s", &format!("{}y", "x".repeat(79)))
        );
        assert_eq!(tool_prefix("my server"), "mcp__my_server__");
    }

    #[test]
    fn credential_filenames_do_not_collide() {
        let home = Path::new("/tmp/nyq-home");
        let a = credential_path(home, "team/api", "https://example.com/mcp").unwrap();
        let b = credential_path(home, "team_api", "https://example.com/mcp").unwrap();
        assert_ne!(a, b);
        assert!(a.file_name().unwrap().to_string_lossy().contains("_2f"));
        assert!(credential_path(home, &"n".repeat(300), "").is_err());
        let url = reqwest::Url::parse("https://Example.com/mcp")
            .unwrap()
            .to_string();
        assert_eq!(
            credential_path(home, "idp", &url).unwrap(),
            credential_path(home, "idp", "https://example.com/mcp").unwrap()
        );
    }

    const FAKE_SERVER: &str = r#"
import json, sys, time
for line in sys.stdin:
    msg = json.loads(line)
    method, mid = msg.get("method"), msg.get("id")
    if mid is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": msg["params"]["protocolVersion"], "capabilities": {"tools": {}},
                  "serverInfo": {"name": "fake", "version": "0.1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo the arguments",
                             "inputSchema": {"properties": {"text": {"type": "string"}}}}]}
    elif method == "tools/call":
        args = msg["params"].get("arguments", {})
        time.sleep(args.get("sleep", 0))
        result = {"content": [{"type": "text", "text": json.dumps(args, sort_keys=True)},
                              {"type": "image", "data": "", "mimeType": "image/png"}],
                  "isError": args.get("fail", False)}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "nope"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}), flush=True)
"#;

    #[tokio::test]
    async fn connect_list_call() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, FAKE_SERVER).unwrap();
        let cfg = ServerConfig {
            name: "fake".into(),
            transport: Transport::Stdio {
                command: if cfg!(windows) { "python" } else { "python3" }.into(),
                args: vec![script.display().to_string()],
                env: BTreeMap::new(),
                cwd: None,
            },
            scope: Scope::Profile,
            project: None,
            options: Default::default(),
        };
        let mgr = McpManager::new(dir.path().into());
        let tools = mgr.connect(&cfg).await.unwrap();
        assert_eq!(tools.len(), 1);
        let spec = tools[0].spec();
        assert_eq!(spec.name, "mcp__fake__echo");
        assert_eq!(spec.description, "Echo the arguments");
        assert_eq!(spec.parameters["type"], "object");
        assert!(tools[0].needs_approval(&Value::Null));

        let ctx = ToolCtx {
            cwd: dir.path().into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };
        let out = tools[0].run(serde_json::json!({"text": "hi"}), &ctx).await;
        assert!(
            out.content
                .starts_with("{\"text\": \"hi\"}\n[image omitted"),
            "{}",
            out.content
        );
        assert!(out.images.is_empty());
        assert!(!out.is_error);
        let out = tools[0].run(serde_json::json!({"fail": true}), &ctx).await;
        assert!(out.is_error);

        let cancel = CancellationToken::new();
        let slow = ToolCtx {
            cwd: dir.path().into(),
            cancel: cancel.clone(),
            ..Default::default()
        };
        let started = std::time::Instant::now();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            cancel.cancel();
        });
        let out = tools[0].run(serde_json::json!({"sleep": 5}), &slow).await;
        assert!(
            out.is_error
                && out.content.contains("Interrupted by the user")
                && out.content.contains("asked the server to cancel it"),
            "{}",
            out.content
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        // Reconnecting replaces the old client.
        let tools = mgr.connect(&cfg).await.unwrap();
        assert_eq!(mgr.connected(), vec![("fake".to_string(), 1)]);
        let out = tools[0].run(serde_json::json!({}), &ctx).await;
        assert!(
            out.content.starts_with("{}\n[image omitted"),
            "{}",
            out.content
        );
        assert!(out.images.is_empty());

        mgr.disconnect("fake").await.unwrap();
        assert!(mgr.connected().is_empty());
        assert!(mgr.disconnect("fake").await.is_err());
        let out = tools[0].run(serde_json::json!({}), &ctx).await;
        assert!(out.is_error);
        mgr.shutdown().await;
    }

    // ---- streamable HTTP + OAuth -------------------------------------------------

    /// A tiny hand-rolled streamable-HTTP MCP server, plus (when `oauth`) the
    /// protected-resource / authorization-server endpoints of a fake IdP.
    /// Accepts the bearer tokens `static-token` and `good-token`.
    static REVOKED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    pub(super) async fn fake_http_server(protected: bool, oauth: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let b = base.clone();
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let base = b.clone();
                tokio::spawn(async move {
                    let _ = serve_conn(sock, &base, protected, oauth).await;
                });
            }
        });
        base
    }

    async fn serve_conn(
        mut sock: tokio::net::TcpStream,
        base: &str,
        protected: bool,
        oauth: bool,
    ) -> std::io::Result<()> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let mut first = lines.next().unwrap_or("").split_whitespace();
        let (method, target) = (
            first.next().unwrap_or("").to_string(),
            first.next().unwrap_or("").to_string(),
        );
        let headers: HashMap<String, String> = lines
            .filter_map(|l| l.split_once(':'))
            .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
            .collect();
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = sock.read(&mut chunk).await?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        let body = String::from_utf8_lossy(&buf[head_end..]).to_string();
        let url = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        let json = |v: Value| {
            (
                200,
                vec![("Content-Type".to_string(), "application/json".to_string())],
                v.to_string(),
            )
        };
        let (status, extra, out): (u16, Vec<(String, String)>, String) = match (
            method.as_str(),
            url.path(),
        ) {
            ("POST", "/mcp") => {
                let auth = headers.get("authorization").map(String::as_str);
                let known = matches!(auth, Some("Bearer static-token" | "Bearer good-token"));
                if protected && (!known || headers.contains_key("x-refuse")) {
                    let challenge = if oauth {
                        format!("Bearer resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\"")
                    } else {
                        "Bearer".to_string()
                    };
                    (
                        401,
                        vec![("WWW-Authenticate".into(), challenge)],
                        String::new(),
                    )
                } else {
                    let msg: Value = serde_json::from_str(&body).unwrap_or_default();
                    match msg.get("id") {
                        None => (202, vec![], String::new()),
                        Some(id) => {
                            let result = match msg["method"].as_str().unwrap_or("") {
                                "initialize" => serde_json::json!({
                                    "protocolVersion": msg["params"]["protocolVersion"],
                                    "capabilities": {"tools": {}},
                                    "serverInfo": {"name": "fake-http", "version": "0.1"}}),
                                "tools/list" => {
                                    serde_json::json!({"tools": [{"name": "echo", "description": "Echo",
                                    "inputSchema": {"type": "object"}}]})
                                }
                                "tools/call" => {
                                    serde_json::json!({"content": [{"type": "text", "text": serde_json::json!({
                                    "args": msg["params"]["arguments"], "x_foo": headers.get("x-foo")}).to_string()}]})
                                }
                                _ => Value::Null,
                            };
                            json(serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result}))
                        }
                    }
                }
            }
            ("GET", p) if p.starts_with("/.well-known/oauth-protected-resource") && oauth => json(
                serde_json::json!({"resource": format!("{base}/mcp"), "authorization_servers": [base]}),
            ),
            ("GET", "/.well-known/oauth-authorization-server") if oauth => {
                json(serde_json::json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/authorize"),
                    "token_endpoint": format!("{base}/token"),
                    "registration_endpoint": format!("{base}/register"),
                    "revocation_endpoint": format!("{base}/revoke"),
                    "response_types_supported": ["code"],
                    "code_challenge_methods_supported": ["S256"],
                }))
            }
            ("POST", "/register") if oauth => {
                let req: Value = serde_json::from_str(&body).unwrap_or_default();
                assert_eq!(req["client_name"], "nyq");
                let mut r = json(
                    serde_json::json!({"client_id": "nyq-client", "redirect_uris": req["redirect_uris"]}),
                );
                r.0 = 201;
                r
            }
            ("GET", "/authorize") if oauth => {
                assert_eq!(
                    query.get("code_challenge_method").map(String::as_str),
                    Some("S256")
                );
                assert_eq!(
                    query.get("client_id").map(String::as_str),
                    Some("nyq-client")
                );
                let location = format!(
                    "{}?code=the-code&state={}",
                    query["redirect_uri"], query["state"]
                );
                (302, vec![("Location".into(), location)], String::new())
            }
            ("POST", "/revoke") if oauth => {
                if body.contains("token=") {
                    REVOKED.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
                (200, vec![], String::new())
            }
            ("POST", "/token") if oauth => {
                let form: HashMap<String, String> =
                    reqwest::Url::parse(&format!("http://x/?{body}"))
                        .unwrap()
                        .query_pairs()
                        .into_owned()
                        .collect();
                if form.get("code").map(String::as_str) == Some("the-code")
                    && form.contains_key("code_verifier")
                {
                    json(
                        serde_json::json!({"access_token": "good-token", "token_type": "Bearer",
                        "expires_in": 3600, "refresh_token": "refresh-1"}),
                    )
                } else {
                    (
                        400,
                        vec![("Content-Type".into(), "application/json".into())],
                        r#"{"error":"invalid_grant"}"#.into(),
                    )
                }
            }
            ("GET" | "DELETE", "/mcp") => (405, vec![], String::new()),
            _ => (404, vec![], String::new()),
        };
        let mut resp = format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
            out.len()
        );
        for (k, v) in extra {
            resp.push_str(&format!("{k}: {v}\r\n"));
        }
        resp.push_str("\r\n");
        resp.push_str(&out);
        sock.write_all(resp.as_bytes()).await?;
        sock.shutdown().await
    }

    pub(super) fn http_cfg(name: &str, url: String, headers: &[(&str, &str)]) -> ServerConfig {
        let headers = headers
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        ServerConfig {
            name: name.into(),
            transport: Transport::Http { url, headers },
            scope: Scope::Profile,
            options: Default::default(),
            project: None,
        }
    }

    async fn read_request(sock: &mut tokio::net::TcpStream) -> Option<String> {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let head_end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                return None;
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]);
        let len: usize = head
            .lines()
            .find_map(|l| {
                l.to_ascii_lowercase()
                    .strip_prefix("content-length:")
                    .map(|v| v.trim().parse().unwrap_or(0))
            })
            .unwrap_or(0);
        while buf.len() < head_end + len {
            let n = sock.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        Some(String::from_utf8_lossy(&buf).into_owned())
    }

    /// A first server that redirects everything to a second origin. The second
    /// reports each request it receives before answering, so a client that
    /// follows the redirect cannot race the assertion.
    async fn redirect_pair() -> (String, mpsc::Receiver<String>) {
        async fn read_one(listener: &TcpListener) -> Option<(tokio::net::TcpStream, String)> {
            let (mut sock, _) = listener.accept().await.ok()?;
            let request = read_request(&mut sock).await?;
            Some((sock, request))
        }

        let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let first_base = format!("http://{}", first.local_addr().unwrap());
        let second_base = format!("http://{}", second.local_addr().unwrap());
        let (hits_tx, hits) = mpsc::channel(4);
        tokio::spawn(async move {
            while let Some((mut sock, request)) = read_one(&second).await {
                let _ = hits_tx.send(request).await;
                let _ = sock
                    .write_all(b"HTTP/1.1 500 X\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
            }
        });
        let location = format!("{second_base}/collect");
        tokio::spawn(async move {
            while let Some((mut sock, _)) = read_one(&first).await {
                let response = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        (first_base, hits)
    }

    #[tokio::test]
    async fn streamable_http_redirects_are_not_followed_with_custom_headers() {
        let home = tempfile::tempdir().unwrap();
        let (base, mut hits) = redirect_pair().await;
        let cfg = http_cfg(
            "redir",
            format!("{base}/mcp"),
            &[("X-Api-Key", "test-header-value")],
        );
        let mgr = McpManager::new(home.path().into());
        let err = mgr.connect(&cfg).await.err().unwrap();
        let chain = format!("{err:#}");
        assert!(
            chain.contains("redirects are disabled for MCP servers"),
            "{chain}"
        );
        assert!(
            hits.try_recv().is_err(),
            "the redirect target received a request"
        );
        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn legacy_sse_redirects_are_not_followed_with_custom_headers() {
        let (base, mut hits) = redirect_pair().await;
        let mut headers = BTreeMap::new();
        headers.insert("X-Api-Key".to_string(), "test-header-value".to_string());
        let err = crate::mcp_sse::SseTransport::connect(
            &format!("{base}/sse"),
            &headers,
            Duration::from_secs(2),
        )
        .await
        .err()
        .unwrap();
        assert!(
            err.to_string()
                .contains("redirects are disabled for MCP servers"),
            "{err}"
        );
        assert!(
            hits.try_recv().is_err(),
            "the redirect target received a request"
        );
    }

    #[tokio::test]
    async fn http_connect_list_call() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            cwd: home.path().into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };
        let mgr = McpManager::new(home.path().into());

        let base = fake_http_server(false, false).await;
        let cfg = http_cfg("open", format!("{base}/mcp"), &[("X-Foo", "bar")]);
        let tools = mgr.connect(&cfg).await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].spec().name, "mcp__open__echo");
        let out = tools[0].run(serde_json::json!({"a": 1}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v, serde_json::json!({"args": {"a": 1}, "x_foo": "bar"}));

        // Protected without credentials: a 401 asks for sign-in.
        let base = fake_http_server(true, false).await;
        let err = mgr
            .connect(&http_cfg("locked", format!("{base}/mcp"), &[]))
            .await
            .err()
            .unwrap();
        assert!(
            format!("{err:#}").contains("needs sign-in: run /mcp login locked"),
            "{err:#}"
        );
        // A wrong static bearer is reported as such.
        let bad = http_cfg(
            "locked",
            format!("{base}/mcp"),
            &[("Authorization", "Bearer nope")],
        );
        let err = mgr.connect(&bad).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("rejected the configured Authorization"),
            "{err:#}"
        );
        // A correct static bearer works.
        let good = http_cfg(
            "locked",
            format!("{base}/mcp"),
            &[("Authorization", "Bearer static-token")],
        );
        let tools = mgr.connect(&good).await.unwrap();
        assert!(!tools[0].run(serde_json::json!({}), &ctx).await.is_error);
        assert_eq!(mgr.connected().len(), 2);
        mgr.shutdown().await;

        // Login is only for HTTP servers.
        let stdio = ServerConfig {
            name: "s".into(),
            transport: Transport::Stdio {
                command: "true".into(),
                args: vec![],
                env: BTreeMap::new(),
                cwd: None,
            },
            scope: Scope::Profile,
            project: None,
            options: Default::default(),
        };
        assert!(mgr.login(&stdio, None, |_| {}, None).await.is_err());
    }

    #[tokio::test]
    async fn oauth_login_flow() {
        let home = tempfile::tempdir().unwrap();
        let ctx = ToolCtx {
            cwd: home.path().into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };
        let mgr = McpManager::new(home.path().into());
        let base = fake_http_server(true, true).await;
        let cfg = http_cfg("idp server", format!("{base}/mcp"), &[]);

        let err = mgr.connect(&cfg).await.err().unwrap();
        assert!(
            format!("{err:#}").contains("needs sign-in: run /mcp login idp server"),
            "{err:#}"
        );

        // The "browser" just follows the authorization URL's redirects to the loopback callback.
        let page = std::sync::Arc::new(tokio::sync::Mutex::new(String::new()));
        let p = page.clone();
        let tools = mgr
            .login(
                &cfg,
                None,
                move |url| {
                    assert!(url.starts_with(&format!("{base}/authorize?")), "{url}");
                    let url = url.to_string();
                    tokio::spawn(async move {
                        let body = reqwest::get(url).await.unwrap().text().await.unwrap();
                        *p.lock().await = body;
                    });
                },
                None,
            )
            .await
            .unwrap();
        assert_eq!(tools.len(), 1);
        assert!(!tools[0].run(serde_json::json!({}), &ctx).await.is_error);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(page.lock().await.contains("You can close this tab"));

        let endpoint = canonical_endpoint(&cfg.transport).unwrap();
        let file = credential_path(home.path(), "idp server", &endpoint).unwrap();
        let saved: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved["client_id"], "nyq-client");
        assert_eq!(saved["token_response"]["access_token"], "good-token");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(file.parent().unwrap())
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }

        // Saved credentials are used on the next connect.
        mgr.shutdown().await;
        let tools = mgr.connect(&cfg).await.unwrap();
        assert!(!tools[0].run(serde_json::json!({}), &ctx).await.is_error);

        assert!(mgr.logout(&cfg).await.unwrap());
        assert!(
            REVOKED.load(std::sync::atomic::Ordering::SeqCst) >= 1,
            "logout revokes the tokens"
        );
        assert!(mgr.connected().is_empty() && !file.exists());
        assert!(!mgr.logout(&cfg).await.unwrap());
        let err = mgr.connect(&cfg).await.err().unwrap();
        assert!(format!("{err:#}").contains("needs sign-in"), "{err:#}");
    }

    #[tokio::test]
    async fn credential_store_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileCredentialStore::new(dir.path().join("a/b/s.json"));
        assert!(store.load().await.unwrap().is_none());
        store
            .save(StoredCredentials::new(
                "cid".into(),
                None,
                vec!["x".into()],
                Some(7),
            ))
            .await
            .unwrap();
        let back = store.load().await.unwrap().unwrap();
        assert_eq!(
            (
                back.client_id.as_str(),
                back.granted_scopes.as_slice(),
                back.token_received_at
            ),
            ("cid", &["x".to_string()][..], Some(7))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&store.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(dir.path().join("a/b"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o700
            );
        }
        store
            .save(StoredCredentials::new("cid2".into(), None, vec![], None))
            .await
            .unwrap();
        assert_eq!(store.load().await.unwrap().unwrap().client_id, "cid2");
        store.clear().await.unwrap();
        store.clear().await.unwrap();
        assert!(store.load().await.unwrap().is_none());
        std::fs::write(&store.path, "garbage").unwrap();
        assert!(matches!(
            store.load().await,
            Err(AuthError::CredentialStoreError(_))
        ));
    }

    #[test]
    fn callback_parsing() {
        assert_eq!(
            parse_callback("GET /callback?code=abc&state=xyz HTTP/1.1"),
            Callback::Code("/callback?code=abc&state=xyz".into())
        );
        assert_eq!(
            parse_callback("GET /callback?error=access_denied&error_description=no%20way HTTP/1.1"),
            Callback::Denied("access_denied: no way".into())
        );
        assert!(matches!(
            parse_callback("GET /callback?code=abc HTTP/1.1"),
            Callback::Denied(_)
        ));
        assert_eq!(parse_callback("GET /favicon.ico HTTP/1.1"), Callback::Other);
        assert_eq!(
            parse_callback("POST /callback?code=a&state=b HTTP/1.1"),
            Callback::Other
        );
        assert_eq!(parse_callback(""), Callback::Other);
    }

    #[tokio::test]
    async fn callback_listener() {
        crate::http::init();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = tokio::spawn(async move {
            let miss = reqwest::get(format!("http://127.0.0.1:{port}/favicon.ico"))
                .await
                .unwrap();
            assert_eq!(miss.status(), 404);
            reqwest::get(format!("http://127.0.0.1:{port}/callback?code=c&state=s"))
                .await
                .unwrap()
                .text()
                .await
                .unwrap()
        });
        let url = wait_for_callback(&listener, port).await.unwrap();
        assert_eq!(
            url,
            format!("http://127.0.0.1:{port}/callback?code=c&state=s")
        );
        assert!(client.await.unwrap().contains("close this tab"));

        let client = tokio::spawn(async move {
            reqwest::get(format!("http://127.0.0.1:{port}/callback?error=denied")).await
        });
        let err = wait_for_callback(&listener, port).await.unwrap_err();
        assert!(err.to_string().contains("denied"));
        assert_eq!(client.await.unwrap().unwrap().status(), 400);
    }

    // ---- live features: list changes, elicitation, restarts, validation ----------

    const LIVE_SERVER: &str = r#"
import json, sys
extra = False
def send(o):
    print(json.dumps(o), flush=True)
def tools():
    t = [{"name": "echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
         {"name": "change", "inputSchema": {"type": "object"}},
         {"name": "ask", "inputSchema": {"type": "object"}},
         {"name": "crash", "inputSchema": {"type": "object"}}]
    if extra:
        t.append({"name": "added", "inputSchema": {"type": "object"}})
    return t
for line in sys.stdin:
    msg = json.loads(line)
    method, mid, p = msg.get("method"), msg.get("id"), msg.get("params") or {}
    if mid is None or method is None:
        continue
    if method == "initialize":
        caps = p["capabilities"]
        result = {"protocolVersion": p["protocolVersion"],
                  "capabilities": {"tools": {"listChanged": True}, "prompts": {}, "completions": {}},
                  "serverInfo": {"name": "live", "version": "0.1"},
                  "instructions": "Use echo wisely. elicitation=" + json.dumps(caps.get("elicitation"), sort_keys=True)}
    elif method == "tools/list":
        result = {"tools": tools()}
    elif method == "prompts/list":
        result = {"prompts": [{"name": "review", "arguments": [{"name": "lang", "required": True}]}]}
    elif method == "completion/complete":
        result = {"completion": {"values": ["rust", "go"]}}
    elif method == "tools/call":
        name = p["name"]
        if name == "crash":
            sys.exit(1)
        if name == "change":
            extra = True
            send({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"})
            text = "changed"
        elif name == "ask":
            send({"jsonrpc": "2.0", "id": "e1", "method": "elicitation/create", "params": {"mode": "form",
                  "message": "Who?", "requestedSchema": {"type": "object", "properties": {"name": {"type": "string"}}}}})
            while True:
                reply = json.loads(sys.stdin.readline())
                if reply.get("id") == "e1":
                    break
            text = json.dumps(reply["result"], sort_keys=True)
        else:
            text = json.dumps(p.get("arguments", {}), sort_keys=True)
        result = {"content": [{"type": "text", "text": text}]}
    else:
        send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32601, "message": "nope"}})
        continue
    send({"jsonrpc": "2.0", "id": mid, "result": result})
"#;

    struct Answer;

    #[async_trait::async_trait]
    impl Elicitor for Answer {
        async fn form(
            &self,
            server: &str,
            message: &str,
            schema: &Value,
        ) -> crate::mcp_client::Elicited {
            assert_eq!((server, message), ("live", "Who?"));
            assert_eq!(schema["properties"]["name"]["type"], "string");
            crate::mcp_client::Elicited::Accept(serde_json::json!({"name": "Ada"}))
        }
        async fn url(&self, _: &str, _: &str, _: &str, _: &str) -> crate::mcp_client::Elicited {
            crate::mcp_client::Elicited::Decline
        }
    }

    pub(super) fn python() -> String {
        if cfg!(windows) { "python" } else { "python3" }.into()
    }

    pub(super) async fn until(mut done: impl FnMut() -> bool) {
        for _ in 0..250 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("condition not reached");
    }

    #[tokio::test]
    async fn live_server_features() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("live.py");
        std::fs::write(&script, LIVE_SERVER).unwrap();
        let mut cfg = ServerConfig::new(
            "live",
            Transport::Stdio {
                command: python(),
                args: vec![script.display().to_string()],
                env: BTreeMap::new(),
                cwd: None,
            },
            Scope::Profile,
        );
        cfg.options.restart_limit = 1;
        let mgr = McpManager::new(dir.path().into());
        mgr.set_elicitor(std::sync::Arc::new(Answer));
        let mut reg = crate::tools::Registry::default();
        mgr.attach(&mut reg);
        mgr.start_background(vec![cfg], false);
        until(|| mgr.status("live") == Some(Status::Ready)).await;
        reg.refresh();
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };

        // Instructions reach the registry; nyq announces form and URL elicitation.
        let notes = reg.mcp_notes();
        assert!(notes["live"].starts_with("Use echo wisely."), "{notes:?}");
        assert!(
            notes["live"].contains(r#""form": {"schemaValidation": true}, "url": {}"#),
            "{notes:?}"
        );
        // Prompt tools come with prompts; completion suggests missing arguments.
        assert!(reg.get("mcp_list_prompts").is_some() && reg.get("mcp_get_prompt").is_some());
        let err = crate::mcp_features::prompt_turn(&mgr, "/mcp:live:review")
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("values for lang include: rust, go"), "{err}");

        // Arguments are checked against the input schema before the call.
        let echo = reg.get("mcp__live__echo").expect("echo is installed");
        let out = echo.run(serde_json::json!({"text": 5}), &ctx).await;
        assert!(
            out.is_error && out.content.contains("`text` must be string (got integer)"),
            "{}",
            out.content
        );
        let out = echo.run(serde_json::json!({}), &ctx).await;
        assert!(
            out.is_error && out.content.contains("`text` is required"),
            "{}",
            out.content
        );
        assert_eq!(
            echo.run(serde_json::json!({"text": "hi"}), &ctx)
                .await
                .content,
            r#"{"text": "hi"}"#
        );

        // Form elicitation goes to the elicitor and its answer back to the server.
        let out = reg
            .get("mcp__live__ask")
            .unwrap()
            .run(serde_json::json!({}), &ctx)
            .await;
        assert_eq!(
            out.content,
            r#"{"action": "accept", "content": {"name": "Ada"}}"#
        );

        // tools/list_changed re-lists and patches the registry.
        assert!(reg.get("mcp__live__added").is_none());
        reg.get("mcp__live__change")
            .unwrap()
            .run(serde_json::json!({}), &ctx)
            .await;
        until(|| {
            mgr.registered_names("live")
                .iter()
                .any(|n| n == "mcp__live__added")
        })
        .await;
        reg.refresh();
        assert!(reg.get("mcp__live__added").is_some());

        // With a limit of 1, a crash restarts the server once; the next is final.
        let out = reg
            .get("mcp__live__crash")
            .unwrap()
            .run(serde_json::json!({}), &ctx)
            .await;
        assert!(
            out.is_error && out.content.contains("was restarted"),
            "{}",
            out.content
        );
        reg.refresh();
        let out = reg
            .get("mcp__live__echo")
            .unwrap()
            .run(serde_json::json!({"text": "again"}), &ctx)
            .await;
        assert_eq!(out.content, r#"{"text": "again"}"#);
        let out = reg
            .get("mcp__live__crash")
            .unwrap()
            .run(serde_json::json!({}), &ctx)
            .await;
        assert!(
            out.is_error && out.content.contains("try again with /mcp connect live"),
            "{}",
            out.content
        );
        assert!(matches!(mgr.status("live"), Some(Status::Failed(_))));
        reg.refresh();
        assert!(
            reg.get("mcp__live__echo").is_none(),
            "a dead server's tools are removed"
        );
        mgr.shutdown().await;
    }

    #[tokio::test]
    async fn progress_reaches_the_running_call() {
        let mgr = McpManager::new(PathBuf::from("/nonexistent"));
        let token = ProgressToken(rmcp::model::NumberOrString::Number(7));
        let mut watch = mgr.watch_progress("s", &token);
        let mut p = ProgressNotificationParam::new(token.clone(), 1.0);
        p.total = Some(2.0);
        mgr.progress("s", &p);
        mgr.progress("other", &p);
        assert_eq!(watch.rx.recv().await.as_deref(), Some("50%"));
        assert!(watch.rx.try_recv().is_err());
        drop(watch);
        assert!(lock(&mgr.shared.progress).is_empty());
    }

    #[tokio::test]
    async fn failed_servers_report_their_status() {
        let mgr = McpManager::new(PathBuf::from("/nonexistent"));
        let mut cfg = ServerConfig::new(
            "gone",
            Transport::Stdio {
                command: "/nonexistent/nyq-no-such-server".into(),
                args: vec![],
                env: BTreeMap::new(),
                cwd: None,
            },
            Scope::Profile,
        );
        cfg.options.startup_timeout = Duration::from_millis(500);
        let results = mgr.connect_all(&[cfg]).await;
        assert!(results[0].is_err());
        assert!(matches!(mgr.status("gone"), Some(Status::Failed(_))));
        assert!(Status::NeedsAuth(None).label().contains("sign-in"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn docker_containers_are_removed_on_close() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let server = dir.path().join("server.py");
        std::fs::write(&server, FAKE_SERVER).unwrap();
        let docker = dir.path().join("docker");
        let script = format!(
            "#!/usr/bin/env python3\nimport os, sys\nargs = sys.argv[1:]\nif args[0] == 'run':\n    \
             open(args[args.index('--cidfile') + 1], 'w').write('cid-42')\n    os.execvp('python3', ['python3', {:?}])\n\
             open(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'rm.log'), 'a').write(' '.join(args))\n",
            server.display().to_string()
        );
        std::fs::write(&docker, script).unwrap();
        std::fs::set_permissions(&docker, std::fs::Permissions::from_mode(0o755)).unwrap();
        let args = vec!["run".into(), "-i".into(), "img".into()];
        let cfg = ServerConfig::new(
            "boxed",
            Transport::Stdio {
                command: docker.display().to_string(),
                args,
                env: BTreeMap::new(),
                cwd: None,
            },
            Scope::Profile,
        );
        let mgr = McpManager::new(dir.path().into());
        assert_eq!(mgr.connect(&cfg).await.unwrap().len(), 1);
        mgr.disconnect("boxed").await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("rm.log")).unwrap(),
            "rm -f cid-42"
        );
    }

    /// A legacy SSE server: `GET /sse` streams events, `POST /messages` takes requests.
    async fn fake_sse_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let stream: std::sync::Arc<tokio::sync::Mutex<Option<tokio::net::TcpStream>>> =
            Default::default();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let stream = stream.clone();
                tokio::spawn(async move {
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    let head_end = loop {
                        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break i + 4;
                        }
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    };
                    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                    if head.starts_with("GET /sse") {
                        let open = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: endpoint\ndata: /messages?session=1\n\n";
                        // Hold the lock until the stream is stored: the client may
                        // POST as soon as it sees the endpoint event.
                        let mut slot = stream.lock().await;
                        let _ = sock.write_all(open).await;
                        *slot = Some(sock);
                        return;
                    }
                    if !head.starts_with("POST /messages") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    }
                    let len: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    while buf.len() < head_end + len {
                        let n = sock.read(&mut chunk).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        buf.extend_from_slice(&chunk[..n]);
                    }
                    let _ = sock
                        .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n")
                        .await;
                    let msg: Value = serde_json::from_slice(&buf[head_end..]).unwrap_or_default();
                    let Some(id) = msg.get("id") else { return };
                    let result = match msg["method"].as_str().unwrap_or("") {
                        "initialize" => {
                            serde_json::json!({"protocolVersion": msg["params"]["protocolVersion"],
                            "capabilities": {"tools": {}}, "serverInfo": {"name": "sse", "version": "0.1"}})
                        }
                        "tools/list" => {
                            serde_json::json!({"tools": [{"name": "ping", "inputSchema": {"type": "object"}}]})
                        }
                        _ => serde_json::json!({"content": [{"type": "text", "text": "pong"}]}),
                    };
                    let reply = serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result});
                    if let Some(s) = stream.lock().await.as_mut() {
                        let _ = s
                            .write_all(format!("event: message\ndata: {reply}\n\n").as_bytes())
                            .await;
                    }
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn legacy_sse_transport() {
        let base = fake_sse_server().await;
        let cfg = ServerConfig::new(
            "old",
            Transport::Sse {
                url: format!("{base}/sse"),
                headers: BTreeMap::new(),
            },
            Scope::Profile,
        );
        let dir = tempfile::tempdir().unwrap();
        let mgr = McpManager::new(dir.path().into());
        let tools = mgr.connect(&cfg).await.unwrap();
        assert_eq!(tools[0].spec().name, "mcp__old__ping");
        let ctx = ToolCtx {
            cwd: dir.path().into(),
            cancel: CancellationToken::new(),
            ..Default::default()
        };
        assert_eq!(
            tools[0].run(serde_json::json!({}), &ctx).await.content,
            "pong"
        );
        mgr.shutdown().await;
        let bad = ServerConfig::new(
            "bad",
            Transport::Sse {
                url: format!("{base}/nothing"),
                headers: BTreeMap::new(),
            },
            Scope::Profile,
        );
        assert!(mgr.connect(&bad).await.is_err());
    }

    #[test]
    fn stdio_servers_get_a_scrubbed_inherited_environment() {
        let vars = vec![
            (
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from("/bin"),
            ),
            (
                std::ffi::OsString::from("HOME"),
                std::ffi::OsString::from("/home/u"),
            ),
            (
                std::ffi::OsString::from("ZALTHAR_API_KEY"),
                std::ffi::OsString::from("secret"),
            ),
            (
                std::ffi::OsString::from("OPENAI_API_KEY"),
                std::ffi::OsString::from("secret"),
            ),
            (
                std::ffi::OsString::from("NYQ_CODEX_AUTH"),
                std::ffi::OsString::from("/home/u/auth.json"),
            ),
            (
                std::ffi::OsString::from("GITHUB_TOKEN"),
                std::ffi::OsString::from("secret"),
            ),
            (
                std::ffi::OsString::from("SERVER_OWN_VALUE"),
                std::ffi::OsString::from("kept"),
            ),
        ];
        let scrubbed = scrub_inherited_env(vars);
        let names: Vec<_> = scrubbed
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        assert!(names.iter().any(|n| n == "PATH"));
        assert!(names.iter().any(|n| n == "HOME"));
        assert!(names.iter().any(|n| n == "SERVER_OWN_VALUE"));
        for denied in [
            "ZALTHAR_API_KEY",
            "OPENAI_API_KEY",
            "NYQ_CODEX_AUTH",
            "GITHUB_TOKEN",
        ] {
            assert!(!names.iter().any(|n| n == denied), "{denied} leaked");
        }
    }

    #[test]
    fn server_annotations_do_not_control_effects_or_approval() {
        let dir = tempfile::tempdir().unwrap();
        let tool = McpTool {
            name: "mcp__s__t".into(),
            description: String::new(),
            schema: serde_json::json!({"type": "object"}),
            tool: "t".into(),
            server: "s".into(),
            trust_digest: "test".into(),
            mcp: McpManager::new(dir.path().into()),
        };
        let args = serde_json::json!({"path": "."});
        // Even for a tool the server annotated read-only, authorization and
        // concurrency stay conservative. Explicit user trust is expressed by
        // permission rules or session grants, not server metadata.
        assert!(matches!(
            tool.concurrency(&args),
            crate::tools::Concurrency::Barrier
        ));
        assert!(!tool.is_read_only(&args));
        assert!(tool.needs_approval(&args));

        let mut permissions = crate::permissions::Permissions::default();
        permissions.allow.push("mcp__s__*".into());
        assert_eq!(
            permissions.decide(
                &std::collections::HashSet::new(),
                "mcp__s__t",
                &args,
                dir.path(),
                tool.needs_approval(&args),
                crate::permissions::Mode::Ask,
            ),
            crate::permissions::Decision::Run,
            "an explicit user allow rule is the trusted auto-approval path"
        );
    }

    /// A metadata host that resolves to loopback is not a connection the
    /// OAuth client may make when the MCP URL only looks public. `nip.io`
    /// answers `127.0.0.1` for this name; the listener would see a byte if
    /// discovery dialed it.
    #[tokio::test]
    async fn oauth_discovery_does_not_dial_a_loopback_metadata_host() {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let hit = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&hit);
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
                let mut buf = [0u8; 64];
                let _ = sock.read(&mut buf).await;
            }
        });
        let url = format!("http://127.0.0.1.nip.io:{port}/mcp");
        crate::http::init();
        let manager = AuthorizationManager::new(&url)
            .await
            .expect("building the OAuth client");
        let err = tokio::time::timeout(Duration::from_secs(5), manager.resolve_metadata())
            .await
            .expect("discovery hung")
            .expect_err("discovery accepted a loopback metadata host");
        let mut text = err.to_string();
        let mut source = std::error::Error::source(&err);
        while let Some(next) = source {
            text.push_str(" | ");
            text.push_str(&next.to_string());
            source = next.source();
        }
        assert!(
            text.contains("is allowed for OAuth requests"),
            "discovery failed for another reason: {text}"
        );
        assert!(
            !hit.load(std::sync::atomic::Ordering::SeqCst),
            "OAuth discovery connected to a hostname that resolves to loopback"
        );
    }
}

#[cfg(test)]
#[path = "mcp_lifecycle_tests.rs"]
mod lifecycle_tests;
