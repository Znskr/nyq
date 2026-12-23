//! nyq inside another process: what `libnyq` (the C library behind the
//! Python, TypeScript, Swift and Kotlin packages) is built on.
//!
//! An [`Engine`] is the same agent `nyq acp` runs, with in-memory pipes in
//! place of stdin and stdout: the host sends and receives Agent Client
//! Protocol messages, one JSON object each. On top of ACP the host can offer
//! its own functions as tools (see [`HostTool`]), called with
//! [`TOOL_CALL_METHOD`] requests, and use the `_nyq/…` requests of
//! `acp::library`.

pub(crate) mod keys;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::provider::connection::FromEnv;
use crate::provider::custom::Definition;
use crate::skills::Skill;
use crate::{acp, config, http, limits, permissions, profiles, prompt, sandbox, settings, tools};

/// The request the engine sends the host to run one of its tools.
pub const TOOL_CALL_METHOD: &str = "_nyq/tool_call";
/// The request for a provider's key (`credentials: true`).
pub const CREDENTIALS_METHOD: &str = "_nyq/credentials";
/// The notification with one diagnostic event (`events: true`).
pub const EVENT_METHOD: &str = "_nyq/event";
/// Counts up when hosts get something new to rely on.
pub const API_REVISION: u32 = 2;
/// The largest message a host may send.
const MAX_MESSAGE: usize = 16 * 1024 * 1024;
const MAX_INSTRUCTIONS: usize = 64 * 1024;
const MAX_SKILLS: usize = 64;
const MAX_SKILL_FILE: usize = 64 * 1024;
/// How long `close` waits for running turns and commands to stop.
const CLOSE_GRACE: Duration = Duration::from_secs(3);
const PIPE_BYTES: usize = 256 * 1024;

/// Settings, home and sandbox helper are per process, so only one engine
/// runs at a time (it can hold any number of sessions).
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Options for [`Engine::start`], as JSON with camelCase keys.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct Config {
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Whose project settings apply [default: the process's directory].
    pub cwd: Option<PathBuf>,
    /// nyq's home directory [default: `NYQ_HOME`, else `~/.nyq`].
    pub home: Option<PathBuf>,
    /// Settings profile [default: sdk].
    pub profile: Option<String>,
    /// `ask` (default: the host answers each request), `auto` or `full-access`.
    pub permission_mode: Option<String>,
    /// `workspace-write`, `read-only` or `off` [default: the saved setting].
    pub sandbox: Option<String>,
    pub allow_network: bool,
    /// The nyq executable that confines commands on Linux. Must be the same
    /// version as this library. [default: `nyq` on PATH]
    pub helper_path: Option<PathBuf>,
    pub add_dirs: Vec<PathBuf>,
    /// Overrides for single settings, like `--set key=value`.
    pub settings: serde_json::Map<String, Value>,
    /// Replaces the built-in base system prompt.
    pub system_prompt: Option<String>,
    pub tools: Vec<HostTool>,
    /// Reasoning effort of new sessions; an error if the model lacks it.
    pub effort: Option<String>,
    /// Fast mode of new sessions; an error if the model lacks it.
    pub fast: Option<bool>,
    /// The key for `provider`, instead of one from the environment or a file.
    pub api_key: Option<String>,
    /// The endpoint of the `openai` provider.
    pub base_url: Option<String>,
    /// Connections described here instead of in providers.json. The first is
    /// used unless `provider` names another.
    pub providers: Vec<Connection>,
    /// Ask the host for the key of each request ([`CREDENTIALS_METHOD`]).
    pub credentials: bool,
    /// Added to the system prompt: one text or several.
    pub instructions: Option<Texts>,
    /// `false`, or the built-in tools to offer. Then only what the host
    /// passes is there: no skills, MCP servers or extensions of the user.
    pub builtin_tools: Option<Builtins>,
    pub skills: Vec<HostSkill>,
    /// Send diagnostic events ([`EVENT_METHOD`]).
    pub events: bool,
    /// Keep each session's updates, so `_nyq/stream` can replay them.
    pub stream_log: bool,
    /// Look up every provider's models at the start [default: true].
    pub list_models: Option<bool>,
}

/// One text or several.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Texts {
    One(String),
    Many(Vec<String>),
}

impl Texts {
    /// The texts joined, or an error over [`MAX_INSTRUCTIONS`].
    pub fn joined(&self) -> Result<String> {
        let text = match self {
            Texts::One(text) => text.trim().to_string(),
            Texts::Many(all) => {
                let all: Vec<&str> = all.iter().map(|t| t.trim()).collect();
                all.join("\n\n").trim().to_string()
            }
        };
        ensure!(
            text.len() <= MAX_INSTRUCTIONS,
            "instructions are {} bytes; the limit is {MAX_INSTRUCTIONS}",
            text.len()
        );
        Ok(text)
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum Builtins {
    All(bool),
    Only(Vec<String>),
}

/// A connection as in providers.json, with camelCase or snake_case keys and
/// header values given directly.
#[derive(Clone, Deserialize)]
#[serde(from = "serde_json::Map<String, Value>")]
pub struct Connection(serde_json::Map<String, Value>);

impl From<serde_json::Map<String, Value>> for Connection {
    fn from(map: serde_json::Map<String, Value>) -> Self {
        Self(map)
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Connection({})",
            self.0.get("id").unwrap_or(&Value::Null)
        )
    }
}

impl Connection {
    fn definition(&self) -> Result<Definition> {
        let mut map = snake_keys(&self.0);
        let id = match map.get("id").and_then(Value::as_str) {
            Some(id) => id.to_string(),
            None => bail!("providers: every entry needs an `id`"),
        };
        // `models`: ids, or what is known about each.
        match map.remove("models") {
            Some(Value::Array(ids)) => {
                if let (Some(first), false) = (ids.first(), map.contains_key("model")) {
                    map.insert("model".into(), first.clone());
                }
                let all = ids.into_iter().map(|id| match id {
                    Value::String(id) => Ok((id, serde_json::json!({}))),
                    _ => bail!("providers.{id}: models must be ids, or an object by id"),
                });
                let all: serde_json::Map<_, _> = all.collect::<Result<_>>()?;
                map.insert("model_metadata".into(), all.into());
            }
            Some(models) => {
                map.insert("model_metadata".into(), models);
            }
            None => {}
        }
        if let Some(Value::Object(models)) = map.get_mut("model_metadata") {
            for options in models.values_mut() {
                if let Value::Object(o) = options {
                    *o = snake_keys(o);
                }
            }
            let only = models.keys().next().filter(|_| models.len() == 1).cloned();
            if let Some(only) = only.filter(|_| !map.contains_key("model")) {
                map.insert("model".into(), only.into());
            }
        }
        for nested in ["model_defaults", "timeouts"] {
            if let Some(Value::Object(o)) = map.get_mut(nested) {
                *o = snake_keys(o);
            }
        }
        map.entry("api_key").or_insert(Value::Null);
        map.entry("protocol").or_insert("openai".into());
        let headers = match map.remove("headers") {
            Some(Value::Object(headers)) => headers,
            None | Some(Value::Null) => Default::default(),
            Some(_) => bail!("providers.{id}: headers must be an object"),
        };
        // Errors may quote the input, which can hold a key.
        let mut d: Definition = serde_json::from_value(map.into()).map_err(|e| {
            let e = e.to_string();
            let known = ["unknown field", "missing field", "unknown variant"];
            match known.iter().any(|k| e.starts_with(k)) {
                true => anyhow::anyhow!("providers.{id}: {e}"),
                false => anyhow::anyhow!("providers.{id}: a value has the wrong type"),
            }
        })?;
        for (name, value) in headers {
            let value = match value {
                Value::String(value) => FromEnv {
                    env: "(given in code)".into(),
                    value: Some(value),
                },
                other => serde_json::from_value(other).map_err(|_| {
                    anyhow::anyhow!("providers.{id}.headers.{name}: must be a text")
                })?,
            };
            d.headers.0.push((name, value));
        }
        Ok(d)
    }
}

/// `baseUrl` and `base_url` are the same key.
fn snake_keys(map: &serde_json::Map<String, Value>) -> serde_json::Map<String, Value> {
    let snake = |key: &String| {
        let mut out = String::new();
        for c in key.chars() {
            if c.is_ascii_uppercase() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        }
        out
    };
    map.iter().map(|(k, v)| (snake(k), v.clone())).collect()
}

/// A skill of the host: its text, or the folder (or SKILL.md) that has it.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct HostSkill {
    pub name: String,
    pub description: String,
    pub instructions: String,
    /// More files of the skill, by relative path.
    pub resources: std::collections::BTreeMap<String, String>,
    pub path: Option<PathBuf>,
}

/// What `acp` needs beyond the global flags to serve a program.
#[derive(Clone, Debug, Default)]
pub struct Library {
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub instructions: String,
    /// Only the tools, skills and servers the host passes.
    pub only_given: bool,
    pub skills: Vec<Skill>,
    pub credentials: bool,
    pub events: bool,
    pub stream_log: bool,
    pub skip_listing: bool,
}

/// An error with a code the host can match on.
#[derive(Debug)]
pub struct Coded {
    pub code: &'static str,
    pub message: String,
}

impl Coded {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// The code of `error`, for hosts; `error` when it is none of the known ones.
pub fn code_of(error: &anyhow::Error) -> &'static str {
    use crate::provider::sse::HttpError;
    for e in error.chain() {
        if let Some(coded) = e.downcast_ref::<Coded>() {
            return coded.code;
        }
        if let Some(http) = e.downcast_ref::<HttpError>() {
            return match http.status {
                _ if crate::agent::is_context_overflow(error) => "context_too_long",
                401 | 403 => "auth",
                429 => "rate_limited",
                _ => "provider",
            };
        }
        if e.is::<config::NoModel>() {
            return "no_model";
        }
        if e.is::<reqwest::Error>() || e.is::<http::HeaderTimeout>() {
            return "network";
        }
    }
    "error"
}

/// A function of the host the model can call.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostTool {
    pub name: String,
    pub description: String,
    /// JSON Schema object for the arguments.
    #[serde(default = "empty_schema")]
    pub input_schema: Value,
    /// Ask for permission before each call. Off by default: the host chose
    /// to offer the tool.
    #[serde(default)]
    pub needs_approval: bool,
    /// Calls change nothing, so several may run at once.
    #[serde(default)]
    pub read_only: bool,
}

fn empty_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {}})
}

/// Clears [`RUNNING`] unless the engine took it over.
struct Claim(bool);

impl Claim {
    fn take() -> Result<Self> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return Err(Coded::new("already_running", "a nyq engine is already running in this process; open another session on it, or close it first").into());
        }
        Ok(Claim(true))
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.0 {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
}

/// A running agent. Every method can be called from any thread.
pub struct Engine {
    input: Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>,
    output: Mutex<mpsc::Receiver<String>>,
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    done: Mutex<Option<mpsc::Receiver<()>>>,
    /// Held while closing, given up once everything has stopped.
    claim: Mutex<Option<Claim>>,
}

impl Engine {
    /// Start an engine from a JSON [`Config`] (empty: all defaults).
    pub fn start(config_json: &str) -> Result<Engine> {
        let cfg = parse_config(config_json)?;
        let claim = Claim::take()?;
        http::init();
        http::check_ca_file()?;
        let opts = prepare(cfg)?;

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("nyq")
            .on_thread_start(block_sigpipe)
            .build()
            .context("starting async runtime")?;
        let (input, mut from_host) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (to_host, output) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let (mut host_in, agent_in) = tokio::io::duplex(PIPE_BYTES);
        let (agent_out, host_out) = tokio::io::duplex(PIPE_BYTES);
        runtime.spawn(async move {
            while let Some(mut line) = from_host.recv().await {
                line.push('\n');
                if host_in.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
            }
            // Dropping `host_in` is the end of input: the agent stops.
        });
        runtime.spawn(async move {
            let mut lines = tokio::io::BufReader::new(host_out).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if to_host.send(line).is_err() {
                    break;
                }
            }
        });
        runtime.spawn(async move {
            if let Err(e) = acp::run_embedded(opts, agent_in, agent_out).await {
                eprintln!("nyq: {e:#}");
            }
            let _ = finished.send(());
        });
        Ok(Engine {
            input: Mutex::new(Some(input)),
            output: Mutex::new(output),
            runtime: Mutex::new(Some(runtime)),
            done: Mutex::new(Some(done)),
            claim: Mutex::new(Some(claim)),
        })
    }

    /// Whether `config_json` would work here, without starting anything:
    /// version, protocol revision and sandbox, and the problem if there is one.
    pub fn check(config_json: &str) -> Value {
        let helper = |cfg: &Config| -> Result<()> {
            let off = |m: &str| m.eq_ignore_ascii_case("off");
            if cfg.sandbox.as_deref().is_some_and(off) {
                return Ok(());
            }
            let cwd = match &cfg.cwd {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()?,
            };
            let usable = || -> Result<()> {
                #[cfg(target_os = "linux")]
                sandbox::embedded_helper(cfg.helper_path.clone(), &cwd, &cfg.add_dirs)?;
                let _ = &cwd;
                let policy = sandbox::Policy {
                    mode: sandbox::Mode::WorkspaceWrite,
                    ..Default::default()
                };
                sandbox::check(&policy).map_err(|e| anyhow::anyhow!("{e}"))
            };
            usable().map_err(|e| Coded::new("sandbox_unavailable", format!("{e:#}")).into())
        };
        let checked = parse_config(config_json).and_then(|cfg| {
            check_tools(&cfg.tools)?;
            connections(&cfg)?;
            helper(&cfg)
        });
        let mut info = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "apiRevision": API_REVISION,
            "platform": format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH),
            "running": RUNNING.load(Ordering::SeqCst),
            "ok": checked.is_ok(),
        });
        if let Err(e) = checked {
            let code = code_of(&e);
            info["error"] = serde_json::json!({"code": code, "message": format!("{e:#}")});
        }
        info
    }

    /// Queue one JSON-RPC message for the agent.
    pub fn send(&self, message: &str) -> Result<()> {
        if message.len() > MAX_MESSAGE {
            return Err(Coded::new(
                "input_too_large",
                format!(
                    "the message is {} bytes; the limit is {MAX_MESSAGE}",
                    message.len()
                ),
            )
            .into());
        }
        // Re-encoded, so a pretty-printed message still fits on one line.
        let value: Value = serde_json::from_str(message).context("the message is not JSON")?;
        let input = lock(&self.input);
        let sent = input
            .as_ref()
            .is_some_and(|tx| tx.send(value.to_string()).is_ok());
        if !sent {
            return Err(closed());
        }
        Ok(())
    }

    /// The next message from the agent. `Ok(None)` after `timeout` without
    /// one; an error once the engine has stopped and everything was read.
    pub fn recv(&self, timeout: Duration) -> Result<Option<String>> {
        match lock(&self.output).recv_timeout(timeout) {
            Ok(line) => Ok(Some(line)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(closed()),
        }
    }

    /// Cancel running turns, stop background commands and free the threads.
    /// A `recv` blocked on another thread returns. Safe to call twice.
    pub fn close(&self) {
        let mut claim = lock(&self.claim);
        lock(&self.input).take();
        if let Some(done) = lock(&self.done).take() {
            let _ = done.recv_timeout(CLOSE_GRACE);
        }
        if let Some(runtime) = lock(&self.runtime).take() {
            tools::background::kill_all();
            runtime.shutdown_timeout(Duration::from_secs(1));
            keys::supply(None);
            ONLY_GIVEN.store(false, Ordering::SeqCst);
            crate::events::set_sink(None);
        }
        // Another engine may start now, even while a `recv` still holds this one.
        claim.take();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.close();
    }
}

/// Rust programs ignore SIGPIPE, but a host may not: writing to an MCP server
/// or hook that died would kill it. Blocked on nyq's threads, the write fails
/// with an error instead. Child processes start with a clean signal mask.
fn block_sigpipe() {
    #[cfg(unix)]
    // SAFETY: a valid, initialized set; only this thread's mask changes.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGPIPE);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Whether the engine offers only what the program passes.
static ONLY_GIVEN: AtomicBool = AtomicBool::new(false);

pub(crate) fn only_given() -> bool {
    ONLY_GIVEN.load(Ordering::SeqCst)
}

/// Whether this process has an engine.
pub(crate) fn running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn closed() -> anyhow::Error {
    Coded::new("closed", "the nyq engine is closed").into()
}

fn parse_config(config_json: &str) -> Result<Config> {
    if config_json.trim().is_empty() {
        return Ok(Config::default());
    }
    serde_json::from_str(config_json).map_err(|e| {
        let why = format!("reading the engine config: {e}");
        Coded::new("bad_config", why).into()
    })
}

/// The provider to use and the credentials and connections `cfg` supplies.
fn connections(cfg: &Config) -> Result<(Option<String>, keys::Supplied)> {
    let found = || -> Result<_> {
        let given: Vec<Definition> = cfg
            .providers
            .iter()
            .map(Connection::definition)
            .collect::<Result<_>>()?;
        let given = keys::check(&given)?;
        let provider = cfg
            .provider
            .clone()
            .or_else(|| given.first().map(|d| d.id.clone()))
            .or_else(|| cfg.base_url.as_ref().map(|_| "openai".into()));
        let name = provider.as_deref().map(|p| p.trim().to_ascii_lowercase());
        ensure!(
            cfg.base_url.is_none() || name.as_deref() == Some("openai"),
            "baseUrl is for the `openai` provider; describe other endpoints in `providers`"
        );
        if cfg.api_key.is_some() {
            let name = name.as_deref().unwrap_or_default();
            let builtin =
                name == "openai" || crate::provider::hosted::Service::parse(name).is_some();
            ensure!(
                builtin,
                "apiKey needs `provider` to name the built-in provider it is for; a connection in `providers` has its own apiKey"
            );
        }
        let supplied = keys::Supplied {
            provider: name,
            key: cfg.api_key.clone().filter(|k| !k.trim().is_empty()),
            base_url: cfg.base_url.clone(),
            connections: given,
            ask: cfg.credentials,
        };
        Ok((provider, supplied))
    };
    found().map_err(|e| Coded::new("bad_config", format!("{e:#}")).into())
}

/// Write the host's skills under `<home>/library-skills`, where the skill
/// tool can read them like any other.
fn skills(home: &Path, given: &[HostSkill]) -> Result<Vec<Skill>> {
    ensure!(given.len() <= MAX_SKILLS, "at most {MAX_SKILLS} skills");
    let mut found: Vec<Skill> = Vec::new();
    for s in given {
        let dir = match &s.path {
            Some(path) => {
                ensure!(
                    s.name.is_empty() && s.instructions.is_empty() && s.resources.is_empty(),
                    "a skill with a `path` takes nothing else"
                );
                match path.file_name() {
                    Some(name) if name == "SKILL.md" => {
                        path.parent().unwrap_or(Path::new(".")).to_path_buf()
                    }
                    _ => path.clone(),
                }
            }
            None => write_skill(home, s)?,
        };
        let skill = crate::skills::from_dir(&dir).map_err(anyhow::Error::msg)?;
        ensure!(
            !found.iter().any(|known| known.id == skill.id),
            "skill `{}` is listed twice",
            skill.id
        );
        found.push(skill);
    }
    Ok(found)
}

fn write_skill(home: &Path, s: &HostSkill) -> Result<PathBuf> {
    use sha2::{Digest, Sha256};
    let ok = (1..=64).contains(&s.name.len())
        && s.name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
    ensure!(
        ok,
        "skill name `{}` must be 1-64 letters, digits, `_` or `-`",
        s.name
    );
    ensure!(
        !s.description.trim().is_empty() && !s.instructions.trim().is_empty(),
        "skill `{}` needs a description and instructions",
        s.name
    );
    let description = s
        .description
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let text = format!(
        "---\nname: {}\ndescription: {}\n---\n\n{}\n",
        s.name,
        serde_json::to_string(&description)?,
        s.instructions.trim()
    );
    let mut files = vec![(PathBuf::from("SKILL.md"), text)];
    for (path, text) in &s.resources {
        let path = PathBuf::from(path);
        let inside = path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
        ensure!(
            inside && path.file_name().is_some_and(|n| n != "SKILL.md"),
            "skill `{}`: resource `{}` must be a relative path inside the skill",
            s.name,
            path.display()
        );
        files.push((path, text.clone()));
    }
    let mut hash = Sha256::new();
    for (path, text) in &files {
        ensure!(
            text.len() <= MAX_SKILL_FILE,
            "skill `{}`: {} is {} bytes; the limit is {MAX_SKILL_FILE}",
            s.name,
            path.display(),
            text.len()
        );
        hash.update((path.to_string_lossy().len() as u64).to_le_bytes());
        hash.update(path.to_string_lossy().as_bytes());
        hash.update((text.len() as u64).to_le_bytes());
        hash.update(text.as_bytes());
    }
    let hash: String = hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    // Named by content, so programs sharing a home do not mix versions.
    let dir = home.join("library-skills").join(hash).join(&s.name);
    for (path, text) in files {
        let path = dir.join(path);
        if std::fs::read(&path).is_ok_and(|now| now == text.as_bytes()) {
            continue;
        }
        config::write_private(&path, text.as_bytes())
            .with_context(|| format!("writing skill `{}`", s.name))?;
    }
    Ok(dir)
}

/// The settings that leave only the built-in tools `keep`.
fn only_builtins(user: &mut settings::Settings, keep: &[String]) -> Result<()> {
    let all = tools::Registry::names();
    for name in keep {
        ensure!(
            all.contains(name),
            "builtinTools: no built-in tool `{name}`"
        );
    }
    user.disabled_tools
        .extend(all.into_iter().filter(|name| !keep.contains(name)));
    Ok(())
}

/// Load settings as the CLI does and turn `cfg` into ACP options.
fn prepare(cfg: Config) -> Result<acp::Options> {
    check_tools(&cfg.tools)?;
    let (provider, supplied) = connections(&cfg)?;
    let instructions = match &cfg.instructions {
        Some(texts) => texts.joined()?,
        None => String::new(),
    };
    config::set_home(cfg.home);
    let home = config::home();
    let cwd = match cfg.cwd {
        Some(dir) => dir,
        None => std::env::current_dir().context("reading current directory")?,
    };
    let profile = profiles::resolve(&home, Some(cfg.profile.as_deref().unwrap_or("sdk")))?;
    let (mut user, warnings) = settings::load_layered_with(&home, &cwd, profile.as_ref());
    let pairs: Vec<String> = cfg
        .settings
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    let applied = settings::apply_set(&mut user, &pairs)?;
    settings::note_cli_overrides(applied);
    let only_given = match &cfg.builtin_tools {
        None | Some(Builtins::All(true)) => false,
        Some(Builtins::All(false)) => {
            only_builtins(&mut user, &[])?;
            true
        }
        Some(Builtins::Only(keep)) => {
            only_builtins(&mut user, keep)?;
            true
        }
    };
    ONLY_GIVEN.store(only_given, Ordering::SeqCst);
    let skills = skills(&home, &cfg.skills)?;
    let trust_repo = user.ci_trust_repo;
    crate::agent::start_auto_compact(user.auto_compact)?;
    settings::install(user);
    for w in warnings {
        eprintln!("nyq: {w}");
    }
    prompt::configure_ci_instructions(profiles::is_ci(), trust_repo);
    limits::configure(&settings::current(), &[])?;
    prompt::set_base(cfg.system_prompt);
    // Only an explicit mode counts, as in `nyq acp`: a full access saved for
    // the terminal must not reach an embedding app.
    let mode = match cfg.permission_mode.as_deref() {
        Some(raw) => permissions::resolve_mode(Some(raw), false, "")?.0,
        None => permissions::Mode::Ask,
    };
    let sandbox = match cfg.sandbox.as_deref() {
        Some(raw) => Some(
            <sandbox::Mode as clap::ValueEnum>::from_str(raw, true).map_err(|_| {
                anyhow::anyhow!(
                    "unknown sandbox `{raw}` (expected workspace-write, read-only or off)"
                )
            })?,
        ),
        None => None,
    };
    if settings::sandbox_mode_or(sandbox) != sandbox::Mode::Off {
        sandbox::set_embedded_helper(cfg.helper_path, &cwd, &cfg.add_dirs)
            .map_err(|e| Coded::new("sandbox_unavailable", format!("{e:#}")))?;
    }
    keys::supply(Some(supplied));
    Ok(acp::Options {
        yolo: mode.is_yolo(),
        permission_mode: mode,
        sandbox,
        no_sandbox: false,
        allow_network: cfg.allow_network,
        model: cfg.model,
        provider,
        add_dirs: cfg.add_dirs,
        no_additional_dirs: false,
        log_file: None,
        host_tools: cfg.tools,
        embedded: true,
        library: Library {
            effort: cfg.effort.filter(|e| e != "auto"),
            fast: cfg.fast,
            instructions,
            only_given,
            skills,
            credentials: cfg.credentials,
            events: cfg.events,
            stream_log: cfg.stream_log,
            skip_listing: cfg.list_models == Some(false),
        },
    })
}

/// Tools nyq adds only when there is something for them (skills, MCP).
const RESERVED: [&str; 5] = [
    "skill",
    "mcp_list_resources",
    "mcp_read_resource",
    "mcp_list_prompts",
    "mcp_get_prompt",
];

fn check_tools(host: &[HostTool]) -> Result<()> {
    let builtin = tools::Registry::builtin();
    let mut seen = std::collections::HashSet::new();
    for t in host {
        let ok = (1..=64).contains(&t.name.len())
            && t.name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        ensure!(
            ok,
            "tool name `{}` must be 1-64 letters, digits, `_` or `-`",
            t.name
        );
        ensure!(
            builtin.get(&t.name).is_none() && !RESERVED.contains(&t.name.as_str()),
            "tool name `{}` is taken by a built-in tool",
            t.name
        );
        ensure!(seen.insert(&t.name), "tool `{}` is listed twice", t.name);
        ensure!(
            t.input_schema.is_object(),
            "tool `{}`: inputSchema must be a JSON Schema object",
            t.name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool(name: &str) -> HostTool {
        serde_json::from_value(serde_json::json!({"name": name, "description": "d"})).unwrap()
    }

    #[test]
    fn host_tools_are_checked() {
        assert!(check_tools(&[tool("get_weather"), tool("other")]).is_ok());
        for bad in ["", "a b", "a/b"] {
            assert!(check_tools(&[tool(bad)]).is_err(), "{bad:?}");
        }
        for name in ["bash", "skill", "mcp_get_prompt"] {
            let taken = check_tools(&[tool(name)]).unwrap_err().to_string();
            assert!(taken.contains("built-in"), "{taken}");
        }
        assert!(check_tools(&[tool("x"), tool("x")]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_broken_pipe_does_not_signal_engine_threads() {
        std::thread::spawn(|| unsafe {
            block_sigpipe();
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut set);
            assert_eq!(libc::sigismember(&set, libc::SIGPIPE), 1);
        })
        .join()
        .unwrap();
    }

    fn config(json: Value) -> Config {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn connections_are_described_in_code() {
        let cfg = config(serde_json::json!({"providers": [{
            "id": "Mine", "baseUrl": "http://127.0.0.1:1/v1/", "apiKey": "sk-1",
            "headers": {"x-team": "blue"},
            "models": {"m1": {"contextWindow": 1000, "supportsVision": true,
                "reasoningEfforts": {"high": {"reasoningEffort": "h"}}}},
        }]}));
        let (provider, supplied) = connections(&cfg).unwrap();
        assert_eq!(provider.as_deref(), Some("mine"));
        let d = &supplied.connections[0];
        assert_eq!(
            (d.model.as_str(), d.base_url.as_str()),
            ("m1", "http://127.0.0.1:1/v1")
        );
        let options = d.model_metadata.get("m1").unwrap();
        assert_eq!(options.context_window, Some(1000));
        // Request fields are the server's: they keep their spelling.
        let efforts = options.reasoning_efforts.as_ref().unwrap();
        assert!(efforts.get("high").unwrap().contains_key("reasoningEffort"));
        assert_eq!(d.headers.0[0].1.value.as_deref(), Some("blue"));

        let list = config(serde_json::json!({"providers": [
            {"id": "a", "base_url": "http://h/v1", "models": ["z", "b"]}
        ]}));
        assert_eq!(connections(&list).unwrap().1.connections[0].model, "z");
    }

    #[test]
    fn wrong_providers_say_so_without_the_key() {
        for (json, part) in [
            (
                serde_json::json!({"apiKey": "sk-secret"}),
                "needs `provider`",
            ),
            (
                serde_json::json!({"provider": "xai", "baseUrl": "http://h"}),
                "baseUrl",
            ),
            (
                serde_json::json!({"providers": [{"id": "a", "apiKey": ["sk-secret"], "model": "m", "baseUrl": "http://h"}]}),
                "wrong type",
            ),
            (
                serde_json::json!({"providers": [{"id": "a", "baseUrl": "http://h", "model": "m", "x": 1}]}),
                "unknown field",
            ),
            (
                serde_json::json!({"providers": [{"baseUrl": "http://h", "model": "m"}]}),
                "needs an `id`",
            ),
            (
                serde_json::json!({"providers": [{"id": "openai", "baseUrl": "http://h", "model": "m"}]}),
                "reserved",
            ),
        ] {
            let e = connections(&config(json)).err().unwrap();
            assert_eq!(code_of(&e), "bad_config");
            let text = format!("{e:#}");
            assert!(text.contains(part) && !text.contains("secret"), "{text}");
        }
    }

    #[test]
    fn skills_come_from_text_or_a_folder() {
        let home = tempfile::tempdir().unwrap();
        let skill = |json| serde_json::from_value::<HostSkill>(json).unwrap();
        let text = skill(serde_json::json!({
            "name": "tone", "description": "How: \"we\" write", "instructions": "Be kind.",
            "resources": {"ref/words.md": "please"},
        }));
        let found = skills(home.path(), std::slice::from_ref(&text)).unwrap();
        assert_eq!(
            (found[0].id.as_str(), found[0].description.as_str()),
            ("tone", "How: \"we\" write")
        );
        let shown = crate::skills::load_text(&found[0]).unwrap();
        assert!(
            shown.contains("Be kind.") && shown.contains("ref/words.md"),
            "{shown}"
        );
        let folder = skill(serde_json::json!({"path": found[0].path}));
        assert_eq!(skills(home.path(), &[folder]).unwrap()[0].id, "tone");
        assert!(skills(home.path(), &[text.clone(), text.clone()]).is_err());
        for path in ["../out", "/abs", "a/../../b", "SKILL.md"] {
            let mut bad = text.clone();
            bad.resources = [(path.to_string(), "x".to_string())].into();
            assert!(skills(home.path(), &[bad]).is_err(), "{path}");
        }
    }

    #[test]
    fn built_in_tools_can_be_left_out() {
        let mut user = settings::Settings::default();
        only_builtins(&mut user, &["grep".into()]).unwrap();
        let off = |name: &str| user.disabled_tools.iter().any(|t| t == name);
        assert!(off("bash") && off("write_file") && off("ask_user_question") && !off("grep"));
        assert!(!off("skill"));
        assert!(only_builtins(&mut user, &["nope".into()]).is_err());
    }

    #[test]
    fn checking_a_config_starts_nothing() {
        let good = Engine::check(r#"{"sandbox": "off"}"#);
        assert_eq!(
            (&good["ok"], good["apiRevision"].as_u64()),
            (&true.into(), Some(API_REVISION.into()))
        );
        let bad = Engine::check(r#"{"sandbox": "off", "modle": 1}"#);
        assert_eq!(bad["error"]["code"], "bad_config");
        assert!(!running());
    }

    #[test]
    fn unknown_config_keys_are_errors() {
        let e = serde_json::from_str::<Config>(r#"{"modle": "x"}"#).unwrap_err();
        assert!(e.to_string().contains("modle"), "{e}");
    }
}
