//! nyq inside another process: what `libnyq` (the C library behind the
//! Python, TypeScript, Swift and Kotlin packages) is built on.
//!
//! An [`Engine`] is the same agent `nyq acp` runs, with in-memory pipes in
//! place of stdin and stdout: the host sends and receives Agent Client
//! Protocol messages, one JSON object each. On top of ACP the host can offer
//! its own functions as tools (see [`HostTool`]), called with
//! [`TOOL_CALL_METHOD`] requests.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::{acp, config, http, limits, permissions, profiles, prompt, sandbox, settings, tools};

/// The request the engine sends the host to run one of its tools.
pub const TOOL_CALL_METHOD: &str = "_nyq/tool_call";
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
}

fn empty_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {}})
}

/// Clears [`RUNNING`] unless the engine took it over.
struct Claim(bool);

impl Claim {
    fn take() -> Result<Self> {
        ensure!(
            !RUNNING.swap(true, Ordering::SeqCst),
            "a nyq engine is already running in this process; open another session on it, or close it first"
        );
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
        let cfg: Config = if config_json.trim().is_empty() {
            Config::default()
        } else {
            serde_json::from_str(config_json).context("reading the engine config")?
        };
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

    /// Queue one JSON-RPC message for the agent.
    pub fn send(&self, message: &str) -> Result<()> {
        // Re-encoded, so a pretty-printed message still fits on one line.
        let value: Value = serde_json::from_str(message).context("the message is not JSON")?;
        let input = lock(&self.input);
        let sent = input
            .as_ref()
            .is_some_and(|tx| tx.send(value.to_string()).is_ok());
        ensure!(sent, "the nyq engine is closed");
        Ok(())
    }

    /// The next message from the agent. `Ok(None)` after `timeout` without
    /// one; an error once the engine has stopped and everything was read.
    pub fn recv(&self, timeout: Duration) -> Result<Option<String>> {
        match lock(&self.output).recv_timeout(timeout) {
            Ok(line) => Ok(Some(line)),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => bail!("the nyq engine is closed"),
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

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Load settings as the CLI does and turn `cfg` into ACP options.
fn prepare(cfg: Config) -> Result<acp::Options> {
    check_tools(&cfg.tools)?;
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
    let trust_repo = user.ci_trust_repo;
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
        sandbox::set_embedded_helper(cfg.helper_path, &cwd, &cfg.add_dirs)?;
    }
    Ok(acp::Options {
        yolo: mode.is_yolo(),
        permission_mode: mode,
        sandbox,
        no_sandbox: false,
        allow_network: cfg.allow_network,
        model: cfg.model,
        provider: cfg.provider,
        add_dirs: cfg.add_dirs,
        no_additional_dirs: false,
        log_file: None,
        host_tools: cfg.tools,
        // The user's terminal default is not the embedding program's to change.
        remember_model: false,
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

    #[test]
    fn unknown_config_keys_are_errors() {
        let e = serde_json::from_str::<Config>(r#"{"modle": "x"}"#).unwrap_err();
        assert!(e.to_string().contains("modle"), "{e}");
    }
}
