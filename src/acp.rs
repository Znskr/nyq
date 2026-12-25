//! `nyq acp`: an Agent Client Protocol agent over stdin/stdout, for editors
//! such as Zed. Each ACP session is a full nyq [`Agent`] (provider, built-in
//! tools, skills, MCP servers, sandbox, saved session); the editor sees the
//! streamed answer, reasoning and tool calls, and answers approvals through
//! `session/request_permission`.
//!
//! stdout carries JSON-RPC only: everything else goes to stderr.

mod library;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol as sdk;
use anyhow::Context as _;
use sdk::schema::v1 as acp;
use sdk::schema::ProtocolVersion;
use sdk::{Client, ConnectTo, ConnectionTo, Responder};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, Approval, ApprovalRequest, Approver, Call, TurnEnd, Ui};
use crate::mcp::{McpManager, ServerConfig, Transport};
use crate::models::ModelChoice;
use crate::provider::Provider;
use crate::session::Session;
use crate::settings;
use crate::skills::Skill;
use crate::templates::Template;
use crate::tools::{Registry, ToolOutput};
use crate::types::{Image, Item, StreamEvent, Usage};
use crate::{
    commands, config, mcp, mcp_features, models, prompt, sandbox, session, skill_invoke, skills,
    templates,
};

mod opening;
mod steer;

use opening::{Opening, Servers};

/// The global flags `nyq acp` honors.
#[derive(Clone, Debug, Default)]
pub struct Options {
    pub yolo: bool,
    /// Used when `yolo` is false. `--yolo` still forces yolo.
    pub permission_mode: crate::permissions::Mode,
    pub sandbox: Option<sandbox::Mode>,
    /// `--no-sandbox`: acknowledge unconfined commands. The CI profile
    /// requires this when the sandbox cannot be enforced.
    pub no_sandbox: bool,
    pub allow_network: bool,
    pub model: Option<String>,
    pub provider: Option<String>,
    /// `--add-dir`: extra writable directories for every session.
    pub add_dirs: Vec<PathBuf>,
    /// `--no-additional-dirs`: ignore the directories saved per workspace.
    pub no_additional_dirs: bool,
    /// `--log-file`: append request and error logs here.
    pub log_file: Option<PathBuf>,
    /// Functions of the embedding program offered as tools (libnyq).
    pub host_tools: Vec<crate::embed::HostTool>,
    /// A program, not a person at an editor, is on the other end (libnyq):
    /// prompts go to the model as sent, `/` included, and a command the
    /// sandbox blocked is never offered again with fewer restrictions.
    pub embedded: bool,
    /// The rest of what such a program asked for.
    pub library: crate::embed::Library,
}

/// Report a problem on stderr and in the log file (`--log-file`).
fn warn(msg: String) {
    crate::events::warning(&msg);
    crate::trace::log("acp", || format!("error: {msg}"));
    eprintln!("nyq: {msg}");
}

/// Log one request (`--log-file`, or `NYQ_TRACE`).
fn log_request(method: &str, detail: impl FnOnce() -> String) {
    crate::trace::log("acp", || format!("{method} {}", detail()));
}

const MODE_ASK: &str = "ask";
const MODE_AUTO: &str = "auto";
const MODE_YOLO: &str = "yolo";

fn startup_mode(opts: &Options) -> crate::permissions::Mode {
    if opts.yolo {
        crate::permissions::Mode::Yolo
    } else {
        opts.permission_mode
    }
}
const MODEL_OPTION: &str = "model";
const EFFORT_OPTION: &str = "effort";
const FAST_OPTION: &str = "fast";
const SANDBOX_OPTION: &str = "sandbox";
/// "Let the provider choose" in the effort picker.
const EFFORT_AUTO: &str = "auto";
/// Sandbox picker values, strictest first: (id, name, mode, network).
const SANDBOXES: &[(&str, &str, sandbox::Mode, bool)] = &[
    ("read-only", "Read only", sandbox::Mode::ReadOnly, false),
    (
        "workspace-write",
        "Workspace write",
        sandbox::Mode::WorkspaceWrite,
        false,
    ),
    (
        "workspace-network",
        "Workspace write + network",
        sandbox::Mode::WorkspaceWrite,
        true,
    ),
    ("off", "Off (no sandbox)", sandbox::Mode::Off, false),
];
/// Commands nyq runs itself in the editor (names without the slash).
pub(crate) const BUILTIN_COMMANDS: &[(&str, &str)] = &[
    ("compact", "Summarize the conversation to free up context"),
    (
        "reset",
        "Clear this conversation, keeping the session and its settings",
    ),
    ("undo", "Revert the last file change nyq made"),
    (
        "rename",
        "Name this session; without a name, let the model choose",
    ),
];
/// How often a running command's output is sent to the editor.
const LIVE_OUTPUT_EVERY: std::time::Duration = std::time::Duration::from_millis(500);
/// Lines of a running command's output shown in the editor.
const LIVE_OUTPUT_LINES: usize = 40;
/// Tool output shown in the editor is cut to about this many characters.
const MAX_SHOWN: usize = 8_000;
/// Files larger than this are not read back to build an edit diff.
const MAX_DIFF_FILE: u64 = 1024 * 1024;

type ProviderFactory = Arc<dyn Fn() -> anyhow::Result<Box<dyn Provider>> + Send + Sync>;

/// Run the ACP agent on stdin/stdout until the editor closes the pipe.
pub async fn run(opts: Options) -> anyhow::Result<()> {
    run_on(opts, tokio::io::stdin(), tokio::io::stdout()).await
}

/// [`run`] on a host's pipes. Unlike a CLI process, which exits, the host
/// goes on: cancel what still runs once it hangs up, and wait for it.
pub async fn run_embedded(
    opts: Options,
    input: impl tokio::io::AsyncRead + Send + 'static,
    output: impl tokio::io::AsyncWrite + Send + 'static,
) -> anyhow::Result<()> {
    let state = new_state(opts)?;
    let result = serve_on(state.clone(), input, output).await;
    let live: Vec<Arc<Live>> = lock(&state.sessions).drain().map(|(_, l)| l).collect();
    for session in &live {
        for (_, cancel) in lock(&session.cancels).iter() {
            cancel.cancel();
        }
    }
    for session in &live {
        // Held by the running turn until it has stopped.
        drop(session.inner.lock().await);
    }
    result
}

async fn run_on(
    opts: Options,
    input: impl tokio::io::AsyncRead + Send + 'static,
    output: impl tokio::io::AsyncWrite + Send + 'static,
) -> anyhow::Result<()> {
    serve_on(new_state(opts)?, input, output).await
}

async fn serve_on(
    state: Arc<State>,
    input: impl tokio::io::AsyncRead + Send + 'static,
    output: impl tokio::io::AsyncWrite + Send + 'static,
) -> anyhow::Result<()> {
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let transport = sdk::ByteStreams::new(output.compat_write(), input.compat());
    serve(state, transport).await
}

fn new_state(opts: Options) -> anyhow::Result<Arc<State>> {
    let home = config::home();
    if let Some(path) = &opts.log_file {
        crate::trace::to_file(path, None)
            .with_context(|| format!("opening log file {}", path.display()))?;
        log_request("start", || format!("nyq {}", env!("CARGO_PKG_VERSION")));
    }
    let policy = sandbox_policy(&opts)?;
    let factory: ProviderFactory = {
        let (home, provider, model) = (home.clone(), opts.provider.clone(), opts.model.clone());
        Arc::new(move || {
            let (notice, result) =
                config::provider_with_notice(&home, provider.as_deref(), model.as_deref());
            config::show_notice(notice.as_deref());
            result
        })
    };
    let list_models = !opts.library.skip_listing;
    Ok(State::new(home, opts, policy, factory, list_models))
}

/// The requested sandbox, or the saved setting where supported (else off, with
/// a warning on stderr). Mirrors the interactive mode.
fn sandbox_policy(opts: &Options) -> anyhow::Result<sandbox::Policy> {
    if opts.no_sandbox && matches!(opts.sandbox, Some(mode) if mode != sandbox::Mode::Off) {
        anyhow::bail!("--no-sandbox cannot be combined with --sandbox");
    }
    let acknowledged = opts.no_sandbox || opts.sandbox == Some(sandbox::Mode::Off);
    let mut policy = sandbox::Policy {
        mode: if opts.no_sandbox {
            sandbox::Mode::Off
        } else {
            settings::sandbox_mode_or(opts.sandbox)
        },
        network: opts.allow_network,
        macos_allow_pasteboard: settings::current().macos_allow_pasteboard,
        shared_caches: settings::current().sandbox_shared_caches,
        writable: Vec::new(),
        ..Default::default()
    };
    if let Err(e) = sandbox::check(&policy) {
        match sandbox::unavailable_action(
            opts.sandbox.is_some(),
            crate::profiles::is_ci(),
            acknowledged,
        ) {
            sandbox::SandboxUnavailable::FailClosed
                if crate::profiles::is_ci() && opts.sandbox.is_none() =>
            {
                anyhow::bail!(
                    "sandbox unavailable: {e}. The CI profile refuses to run unconfined; pass --no-sandbox to acknowledge that shell commands will run with full permissions"
                );
            }
            sandbox::SandboxUnavailable::FailClosed => {
                anyhow::bail!(
                    "sandbox unavailable: {e} (use --sandbox off or --no-sandbox to run commands unconfined)"
                );
            }
            sandbox::SandboxUnavailable::WarnAndDisable => {
                warn(format!(
                    "sandbox unavailable ({e}); shell commands will run unconfined"
                ));
                policy.mode = sandbox::Mode::Off;
            }
        }
    }
    Ok(policy)
}

struct State {
    home: PathBuf,
    opts: Options,
    policy: sandbox::Policy,
    make_provider: ProviderFactory,
    /// Whether to query providers for the model picker (off in tests).
    list_models: bool,
    catalog: tokio::sync::OnceCell<Vec<ModelChoice>>,
    sessions: Mutex<HashMap<String, Arc<Live>>>,
    /// What the editor can show for MCP elicitation (from `initialize`).
    elicitation: Mutex<Option<acp::ElicitationCapabilities>>,
    /// The editor shows notices apart from the conversation (from `initialize`).
    notices: AtomicBool,
    /// Startup notes the editor already got.
    noted: Mutex<HashSet<String>>,
    /// Whether this machine can confine commands.
    sandbox_available: bool,
}

/// One open ACP session.
struct Live {
    id: acp::SessionId,
    cwd: PathBuf,
    inner: tokio::sync::Mutex<Inner>,
    /// Tokens of prompts running or waiting for the session; `session/cancel` fires them all.
    cancels: Mutex<Vec<(u64, CancellationToken)>>,
    /// Session permission mode (`Mode::code`).
    mode: Arc<AtomicU8>,
    /// Settings changed while a turn was running; applied before the next.
    pending: Mutex<Vec<Change>>,
    /// What the editor's pickers show.
    picker: Mutex<Picker>,
    /// The `/` menu as last sent.
    announced: Mutex<Vec<acp::AvailableCommand>>,
    /// Messages for the running turn.
    steers: Arc<steer::Steers>,
    /// What opening the session had to warn about.
    notes: Mutex<Vec<String>>,
    /// What libnyq adds.
    lib: library::Shared,
}

struct Inner {
    agent: Agent,
    mcp: McpManager,
    skills: Vec<Skill>,
    templates: Vec<Template>,
    ext: crate::extensions::Extensions,
    /// The session's title as last sent; None while it has none.
    title: Option<String>,
    /// Added to the system prompt by an embedding program.
    instructions: String,
}

impl Inner {
    /// Rebuild the system prompt after a change to what it describes.
    fn sync_prompt(&mut self) {
        commands::sync_prompt(&mut self.agent, &self.skills);
        library::instruct(&mut self.agent, &self.instructions);
    }
}

/// The session settings the editor can change, as last set.
#[derive(Clone, Debug)]
struct Picker {
    provider: String,
    model: String,
    effort: Option<String>,
    /// Efforts the provider itself reports (used when the catalog has none).
    own_efforts: Vec<String>,
    fast: bool,
    sandbox: sandbox::Mode,
    network: bool,
}

impl Picker {
    fn of(agent: &Agent) -> Self {
        Self {
            provider: agent.provider.name().to_string(),
            model: agent.provider.model().to_string(),
            effort: agent.provider.effort().map(str::to_string),
            own_efforts: agent.provider.efforts(),
            fast: agent.provider.fast(),
            sandbox: agent.sandbox.mode,
            network: agent.sandbox.network,
        }
    }

    /// `provider:model`, the model picker's value.
    fn current(&self) -> String {
        format!("{}:{}", self.provider, self.model)
    }

    /// Reasoning efforts the current model supports, lowest first.
    fn efforts(&self, catalog: &[ModelChoice]) -> Vec<String> {
        catalog
            .iter()
            .find(|c| c.provider == self.provider && c.model == self.model)
            .map(|c| c.efforts.clone())
            .filter(|listed| !listed.is_empty())
            .unwrap_or_else(|| self.own_efforts.clone())
    }

    fn fast_supported(&self) -> bool {
        crate::provider::listed_fast(&self.provider, &self.model)
    }

    /// The position in [`SANDBOXES`]; a higher one is looser.
    fn sandbox_rank(&self) -> usize {
        SANDBOXES
            .iter()
            .position(|(_, _, mode, network)| {
                *mode == self.sandbox
                    && (*network == self.network || *mode != sandbox::Mode::WorkspaceWrite)
            })
            .unwrap_or(0)
    }

    /// Whether the editor may switch to entry `rank`. Turning the sandbox off
    /// needs the same opt-in as Yolo, and the CI profile never loosens it.
    fn may_sandbox(&self, state: &State, rank: usize) -> bool {
        let current = self.sandbox_rank();
        let mode = SANDBOXES[rank].2;
        rank == current
            || ((state.sandbox_available || mode == sandbox::Mode::Off)
                && (mode != sandbox::Mode::Off || acp_bypass_allowed())
                && (rank < current || !crate::profiles::is_ci()))
    }
}

/// A setting changed from the editor.
enum Change {
    Provider(Box<dyn Provider>, u64),
    Effort(Option<String>),
    Fast(bool),
    Sandbox(sandbox::Mode, bool),
}

impl Change {
    fn apply(self, inner: &mut Inner) {
        let agent = &mut inner.agent;
        match self {
            Change::Provider(provider, window) => {
                agent.provider = provider;
                agent.set_context_window(window);
            }
            Change::Effort(effort) => agent.provider.set_effort(effort),
            Change::Fast(on) => agent.provider.set_fast(on),
            Change::Sandbox(mode, network) => {
                let policy = Arc::make_mut(&mut agent.sandbox);
                policy.mode = mode;
                policy.network = network;
                inner.sync_prompt();
            }
        }
        inner.agent.sync_prefs();
    }
}

impl State {
    /// New sessions start with the model last picked at an editor. An
    /// embedding program's choice leaves the user's default alone.
    fn remember_model(&self, choice: &ModelChoice, effort: Option<&str>) {
        if !self.opts.embedded {
            let _ = models::save_last(&self.home, choice, effort);
        }
    }

    fn new(
        home: PathBuf,
        opts: Options,
        policy: sandbox::Policy,
        make_provider: ProviderFactory,
        list_models: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            home,
            opts,
            policy,
            make_provider,
            list_models,
            catalog: tokio::sync::OnceCell::new(),
            sessions: Mutex::new(HashMap::new()),
            elicitation: Mutex::new(None),
            notices: AtomicBool::new(false),
            noted: Default::default(),
            sandbox_available: sandbox::check(&sandbox::Policy {
                mode: sandbox::Mode::WorkspaceWrite,
                ..Default::default()
            })
            .is_ok(),
        })
    }

    fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    fn get(&self, id: &acp::SessionId) -> Result<Arc<Live>, sdk::Error> {
        lock(&self.sessions)
            .get(&*id.0)
            .cloned()
            .ok_or_else(|| sdk::Error::invalid_params().data(format!("unknown session {id}")))
    }

    async fn catalog(&self) -> &[ModelChoice] {
        self.catalog
            .get_or_init(|| async {
                if !self.list_models {
                    return Vec::new();
                }
                let (choices, warnings) = models::list(&self.home).await;
                for w in warnings {
                    warn(format!("model list: {w}"));
                }
                choices
            })
            .await
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The error for a provider that cannot be set up: -32000 when a sign-in or
/// a key is missing, so the editor can offer one and try again.
fn provider_error(e: anyhow::Error) -> sdk::Error {
    if crate::embed::running() {
        return library::coded(e);
    }
    let missing = e.is::<config::NoModel>() || e.is::<crate::provider::hosted::MissingKey>();
    let error = anyhow_error(e);
    if missing {
        sdk::Error::new(sdk::Error::auth_required().code.into(), error.message)
    } else {
        error
    }
}

fn internal(e: impl std::fmt::Display) -> sdk::Error {
    sdk::Error::new(-32603, e.to_string())
}

fn anyhow_error(e: anyhow::Error) -> sdk::Error {
    if crate::embed::running() {
        return library::coded(e);
    }
    let msg = format!("{e:#}");
    crate::trace::log("acp", || format!("error: {msg}"));
    internal(msg)
}

// ------------------------------------------------------------------ server

async fn serve(state: Arc<State>, transport: impl ConnectTo<sdk::Agent>) -> anyhow::Result<()> {
    let (s10, s11) = (state.clone(), state.clone());
    let (s1, s2, s3, s4, s5, s6, s7, s8, s9) = (
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
    );
    let result = sdk::Agent
        .builder()
        .name("nyq")
        .on_receive_request(
            async move |req: acp::InitializeRequest,
                        responder: Responder<acp::InitializeResponse>,
                        cx: ConnectionTo<Client>| {
                library::connect(&s1, &cx);
                *lock(&s1.elicitation) = req.client_capabilities.elicitation.clone();
                let session = req.client_capabilities.session.as_ref();
                let notices = session.is_some_and(|s| s.notices.is_some());
                s1.notices.store(notices, Ordering::Relaxed);
                if s1.list_models {
                    // Warm the model catalog so the first session can offer it soon.
                    let st = s1.clone();
                    tokio::spawn(async move {
                        st.catalog().await;
                    });
                }
                responder.respond(initialize(&s1, req))
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: Opening<acp::NewSessionRequest>,
                        responder: Responder<acp::NewSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s2.clone();
                tokio::spawn(async move {
                    let r = new_session(&st, &cx, req).await;
                    let id = r.as_ref().ok().map(|r| r.session_id.clone());
                    let _ = responder.respond_with_result(r);
                    announce_commands(&st, &cx, id).await;
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: Opening<acp::LoadSessionRequest>,
                        responder: Responder<acp::LoadSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s3.clone();
                let id = req.request.session_id.clone();
                tokio::spawn(async move {
                    let r = load_session(&st, &cx, req).await;
                    let id = r.is_ok().then_some(id);
                    let _ = responder.respond_with_result(r);
                    announce_commands(&st, &cx, id).await;
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: Opening<acp::ResumeSessionRequest>,
                        responder: Responder<acp::ResumeSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s10.clone();
                let id = req.request.session_id.clone();
                tokio::spawn(async move {
                    let r = resume_session(&st, &cx, req).await;
                    let id = r.is_ok().then_some(id);
                    let _ = responder.respond_with_result(r);
                    announce_commands(&st, &cx, id).await;
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::PromptRequest,
                        responder: Responder<acp::PromptResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s4.clone();
                if st.opts.embedded {
                    library::prompt(&st, cx, req, responder).await;
                    return Ok(());
                }
                let request_cancel = responder.cancellation();
                tokio::spawn(async move {
                    let r = prompt(&st, &cx, req, request_cancel).await;
                    let _ = responder.respond_with_result(r);
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_notification(
            async move |n: acp::CancelNotification, _cx: ConnectionTo<Client>| {
                if let Ok(live) = s5.get(&n.session_id) {
                    // A program can tell its prompts apart (`$/cancel_request`):
                    // this stops the one that runs.
                    let all = if s5.opts.embedded { 1 } else { usize::MAX };
                    for (_, t) in lock(&live.cancels).iter().take(all) {
                        t.cancel();
                    }
                }
                Ok(())
            },
            sdk::on_receive_notification!(),
        )
        .on_receive_request(
            async move |req: acp::SetSessionModeRequest,
                        responder: Responder<acp::SetSessionModeResponse>,
                        _cx: ConnectionTo<Client>| {
                responder.respond_with_result(set_mode(&s6, req))
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::SetSessionConfigOptionRequest,
                        responder: Responder<acp::SetSessionConfigOptionResponse>,
                        _cx: ConnectionTo<Client>| {
                let st = s7.clone();
                tokio::spawn(async move {
                    let r = set_config_option(&st, req).await;
                    let _ = responder.respond_with_result(r);
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::ListSessionsRequest,
                        responder: Responder<acp::ListSessionsResponse>,
                        _cx: ConnectionTo<Client>| {
                responder.respond_with_result(list_sessions(&s8, req))
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::CloseSessionRequest,
                        responder: Responder<acp::CloseSessionResponse>,
                        _cx: ConnectionTo<Client>| {
                let removed = lock(&s9.sessions).remove(&*req.session_id.0);
                tokio::spawn(async move {
                    if let Some(live) = removed {
                        for (_, t) in lock(&live.cancels).iter() {
                            t.cancel();
                        }
                        live.inner.lock().await.mcp.shutdown().await;
                    }
                    let _ = responder.respond(acp::CloseSessionResponse::new());
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: sdk::UntypedMessage,
                        responder: Responder<serde_json::Value>,
                        cx: ConnectionTo<Client>| {
                library::request(&s11, cx, req, responder).await
            },
            sdk::on_receive_request!(),
        )
        .connect_to(transport)
        .await;
    // The editor went away: stop running turns and MCP servers.
    let open: Vec<Arc<Live>> = lock(&state.sessions).drain().map(|(_, l)| l).collect();
    for live in open {
        for (_, t) in lock(&live.cancels).iter() {
            t.cancel();
        }
        live.inner.lock().await.mcp.shutdown().await;
    }
    result.map_err(|e| anyhow::anyhow!("ACP connection: {e}"))
}

fn initialize(state: &State, req: acp::InitializeRequest) -> acp::InitializeResponse {
    let version = if req.protocol_version < ProtocolVersion::LATEST {
        req.protocol_version
    } else {
        ProtocolVersion::LATEST
    };
    // An editor that can open a terminal runs `nyq acp --login` there.
    let methods = if req.client_capabilities.auth.terminal && !state.opts.embedded {
        vec![acp::AuthMethod::Terminal(
            acp::AuthMethodTerminal::new("nyq-pro", "Sign in to nyq Pro")
                .description("Opens the sign-in page in your browser".to_string())
                .args(vec!["--login".into()]),
        )]
    } else {
        Vec::new()
    };
    acp::InitializeResponse::new(version)
        .auth_methods(methods)
        .agent_info(
            acp::Implementation::new("nyq", env!("CARGO_PKG_VERSION")).title("nyq".to_string()),
        )
        .agent_capabilities(
            acp::AgentCapabilities::new()
                .load_session(true)
                .prompt_capabilities(
                    acp::PromptCapabilities::new()
                        .image(true)
                        .embedded_context(true),
                )
                .mcp_capabilities(acp::McpCapabilities::new().http(true).sse(true))
                .session_capabilities(
                    acp::SessionCapabilities::new()
                        .list(acp::SessionListCapabilities::new())
                        .resume(acp::SessionResumeCapabilities::new())
                        .close(acp::SessionCloseCapabilities::new()),
                )
                .meta(nyq_meta(serde_json::json!({"steering": true}))),
        )
}

// ---------------------------------------------------------------- sessions

fn check_cwd(cwd: &Path) -> Result<(), sdk::Error> {
    if !cwd.is_absolute() || !cwd.is_dir() {
        return Err(sdk::Error::invalid_params().data(format!(
            "cwd must be an absolute directory: {}",
            cwd.display()
        )));
    }
    Ok(())
}

async fn new_session(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    Opening {
        request: req,
        params,
    }: Opening<acp::NewSessionRequest>,
) -> Result<acp::NewSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    log_request("session/new", || format!("cwd={}", req.cwd.display()));
    let servers = opening::servers(&params, &req.mcp_servers, &req.cwd)?;
    let instructions = opening::instructions(&params)?;
    let options = library::SessionOptions::read(state, req.meta.as_ref())?;
    let provider = options
        .provider(state)
        .unwrap_or_else(|| (state.make_provider)())
        .map_err(provider_error)?;
    let mut session = options.session(state, &req.cwd, provider.model())?;
    let mut restored = match &options.checkpoint {
        Some(text) => Some(library::restore(text, &mut session)?),
        None => None,
    };
    let items = restored.as_mut().map(|r| r.take_items());
    let live = open(
        state,
        cx,
        req.cwd,
        provider,
        session,
        items.unwrap_or_default(),
        None,
        servers,
        &options,
    )
    .await?;
    if let Some(text) = instructions {
        let agent = &mut live.inner.lock().await.agent;
        agent.sync_prefs();
        if let Some(session) = &mut agent.session {
            session.set_instructions(text).map_err(anyhow_error)?;
        }
    }
    let mismatch = match &restored {
        Some(r) => r.mismatch(&live.inner.lock().await.agent),
        None => None,
    };
    let (modes, options) = describe(state, &live, cx);
    Ok(acp::NewSessionResponse::new(live.id.clone())
        .modes(modes)
        .config_options(options)
        .meta(mismatch))
}

async fn load_session(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    Opening {
        request: req,
        params,
    }: Opening<acp::LoadSessionRequest>,
) -> Result<acp::LoadSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    let servers = opening::servers(&params, &req.mcp_servers, &req.cwd)?;
    log_request("session/load", || {
        format!("{} cwd={}", req.session_id, req.cwd.display())
    });
    let options = library::SessionOptions::read(state, req.meta.as_ref())?;
    let live = reopen(state, cx, &req.session_id, req.cwd, servers, &options).await?;
    {
        let mut inner = live.inner.lock().await;
        replay(cx, &live.id, &inner.agent);
        recovery_notice(state, cx, &live.id, &inner.agent);
        if let Some(title) = inner.new_title() {
            send(cx, &live.id, title_update(&title));
        }
    }
    let (modes, options) = describe(state, &live, cx);
    Ok(acp::LoadSessionResponse::new()
        .modes(modes)
        .config_options(options))
}

/// `session/resume`: reconnect to a live or saved session without replaying
/// its history.
async fn resume_session(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    Opening {
        request: req,
        params,
    }: Opening<acp::ResumeSessionRequest>,
) -> Result<acp::ResumeSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    let servers = opening::servers(&params, &req.mcp_servers, &req.cwd)?;
    log_request("session/resume", || {
        format!("{} cwd={}", req.session_id, req.cwd.display())
    });
    let held = lock(&state.sessions).get(&*req.session_id.0).cloned();
    let live = match held {
        Some(live) if live.cwd == req.cwd => live,
        _ => {
            let options = library::SessionOptions::read(state, req.meta.as_ref())?;
            let live = reopen(state, cx, &req.session_id, req.cwd, servers, &options).await?;
            recovery_notice(state, cx, &live.id, &live.inner.lock().await.agent);
            live
        }
    };
    let (modes, options) = describe(state, &live, cx);
    Ok(acp::ResumeSessionResponse::new()
        .modes(modes)
        .config_options(options))
}

/// Open a saved session afresh, replacing a live copy of it.
async fn reopen(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    session_id: &acp::SessionId,
    cwd: PathBuf,
    servers: Servers,
    options: &library::SessionOptions,
) -> Result<Arc<Live>, sdk::Error> {
    let id = session_id.0.to_string();
    // The live copy holds the session file lock. Release it before reopening,
    // and put a handle back if that reopen fails.
    let held = lock(&state.sessions).get(&id).cloned();
    let loaded = if let Some(old) = &held {
        let mut inner = old.inner.lock().await;
        drop(inner.agent.session.take());
        match session::load(&state.sessions_dir(), &id, &cwd) {
            Ok(loaded) => loaded,
            Err(e) => {
                if let Ok((s, _, _)) = session::load(&state.sessions_dir(), &id, &cwd) {
                    inner.agent.session = Some(s);
                }
                return Err(anyhow_error(e));
            }
        }
    } else {
        session::load(&state.sessions_dir(), &id, &cwd).map_err(anyhow_error)?
    };
    let (session, meta, items) = loaded;
    if meta.id != id {
        return Err(sdk::Error::resource_not_found(Some(id)));
    }
    let old = lock(&state.sessions).remove(&id);
    if let Some(old) = old {
        for (_, t) in lock(&old.cancels).iter() {
            t.cancel();
        }
        old.inner.lock().await.mcp.shutdown().await;
    }
    // A session on a connection that has since changed must not go elsewhere.
    // An editor starts nyq with the same flags every time, so naming that
    // connection there does not accept the change; naming another one does.
    let prefs = meta.prefs.as_ref();
    let same = prefs.filter(|p| {
        let given = state.opts.provider.as_deref();
        given.is_none_or(|given| given.eq_ignore_ascii_case(&p.provider))
    });
    let chosen = options.provider(state);
    let blocked = crate::provider::custom::blocked(&state.home, same);
    let (provider, prefs) = match blocked.filter(|_| chosen.is_none()) {
        _ if chosen.is_some() => (
            chosen
                .unwrap_or_else(|| (state.make_provider)())
                .map_err(anyhow_error)?,
            None,
        ),
        Some((provider, why)) => {
            warn(why);
            (provider, None)
        }
        // It keeps its model unless one was given on the command line.
        None => (
            (state.make_provider)().map_err(provider_error)?,
            prefs.filter(|_| state.opts.model.is_none() && state.opts.provider.is_none()),
        ),
    };
    open(
        state, cx, cwd, provider, session, items, prefs, servers, options,
    )
    .await
}

/// Build the agent for a session, connect MCP servers and register it.
#[allow(clippy::too_many_arguments)]
async fn open(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    cwd: PathBuf,
    provider: Box<dyn Provider>,
    session: Session,
    items: Vec<Item>,
    prefs: Option<&session::Prefs>,
    from_client: Servers,
    options: &library::SessionOptions,
) -> Result<Arc<Live>, sdk::Error> {
    let instructions = options.instructions(state)?;
    // Only what an embedding program passes, not what the user set up.
    let only_given = state.opts.library.only_given;
    let mut notes = Vec::new();
    let mut note = |msg: String| {
        warn(msg.clone());
        notes.push(msg);
    };
    let mut policy = state.policy.clone();
    // `--add-dir` and the directories saved for this workspace, as in the shell.
    match crate::workspace::Runtime::prepare(
        &state.home,
        &cwd,
        &state.opts.add_dirs,
        state.opts.no_additional_dirs,
    ) {
        Ok(prepared) => {
            prepared.warnings.into_iter().for_each(&mut note);
            policy.writable = prepared.active;
        }
        Err(e) => note(format!("additional directories: {e:#}")),
    }
    let sandbox = Arc::new(policy);
    let (permissions, warnings) = crate::permissions::Permissions::load(&state.home, &cwd);
    for w in warnings {
        note(w);
    }
    let (hooks, warnings) = crate::hooks::Hooks::load(&state.home, &cwd);
    for w in warnings {
        note(w);
    }
    let (prompt_warnings, prompt_notices) = crate::prompt::startup_messages(&cwd, &state.home);
    for w in prompt_warnings {
        note(w);
    }
    for n in prompt_notices {
        note(n);
    }
    let mode = crate::extensions::Mode::Acp;
    let (ext, warnings) = if only_given {
        let none = crate::extensions::Extensions::none(&state.home, &cwd, mode);
        (none, Vec::new())
    } else {
        crate::extensions::Extensions::load(&state.home, &cwd, mode)
    };
    for w in warnings {
        note(w);
    }
    let hooks = hooks.with_extensions(ext.clone());
    let source = if items.is_empty() {
        "startup"
    } else {
        "resume"
    };
    let mut agent = Agent {
        session: Some(session),
        usage_session_id: None,
        provider,
        tools: Registry::builtin(),
        system: prompt::system(&cwd, &sandbox),
        items: Vec::new(),
        cwd: cwd.clone(),
        permission_mode: startup_mode(&state.opts),
        review_cache: Default::default(),
        allowed: Default::default(),
        permissions: Arc::new(permissions),
        usage: Usage::default(),
        stats: Default::default(),
        context_window: 0,
        context_tokens: 0,
        context_estimated: false,
        compaction: Default::default(),
        submitted: 0,
        hooks: Arc::new(hooks),
        sandbox,
        undo: Default::default(),
        taint: Default::default(),
        workset: Default::default(),
        nested_instructions: Default::default(),
        mode_link: Default::default(),
        task: Default::default(),
        events: Default::default(),
    };
    agent.context_window =
        config::context_window_for(agent.provider.name(), agent.provider.context_window());
    // Fast mode from settings, then the model, effort and fast mode the
    // session last used, as in the terminal.
    if settings::current().fast_mode {
        agent.provider.set_fast(true);
    }
    commands::restore_prefs(&state.home, &mut agent, prefs);
    options.tune(state, agent.provider.as_mut()).await?;
    let mut skills = if crate::profiles::feature("skills") && !only_given {
        skills::discover(&state.home, &cwd)
    } else {
        Vec::new()
    };
    let given = &state.opts.library.skills;
    if !given.is_empty() {
        // The program's skill replaces the user's of the same name.
        skills.retain(|s| !given.iter().any(|g| g.id == s.id));
        skills.splice(0..0, given.iter().cloned());
    }
    commands::sync_prompt(&mut agent, &skills);
    if !skills.is_empty() {
        if only_given {
            skills::register_given(&mut agent.tools, skills.clone());
        } else {
            skills::register(&mut agent.tools, skills.clone(), &state.home, &cwd);
        }
    }
    library::instruct(&mut agent, &instructions);
    let reserved: Vec<&str> = BUILTIN_COMMANDS.iter().map(|(c, _)| *c).collect();
    ext.reserve(reserved.iter().map(|c| c.to_string()));
    let templates = templates::discover(&state.home, &cwd, &reserved);
    if !items.is_empty() {
        agent.items = items;
    }
    for tool in &state.opts.host_tools {
        let proxy = HostToolProxy {
            tool: tool.clone(),
            cx: cx.clone(),
            session: agent
                .session
                .as_ref()
                .map(|s| s.id.clone())
                .unwrap_or_default(),
        };
        if let Err(e) = agent.tools.try_insert(Box::new(proxy)) {
            note(e);
        }
    }

    ext.attach(&mut agent.tools);
    if let Some(s) = &agent.session {
        ext.set_session(&s.id);
    }
    ext.start();
    let mcp = McpManager::new(state.home.clone());
    mcp.attach(&mut agent.tools);
    let session_id = acp::SessionId::new(
        agent
            .session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default(),
    );
    let elicitation = lock(&state.elicitation).clone();
    if let Some(caps) = elicitation {
        mcp.set_elicitor(Arc::new(Elicit {
            cx: cx.clone(),
            session: session_id.clone(),
            caps,
        }));
    }
    let (servers, warnings) = if crate::profiles::feature("mcp") && !only_given {
        mcp::load_configs(&state.home, &cwd)
    } else {
        (Vec::new(), Vec::new())
    };
    for w in warnings {
        note(w);
    }
    let trusted = crate::mcp_cli::trusted_project(&state.home, &cwd);
    let mut wanted: Vec<ServerConfig> = servers
        .iter()
        .filter(|s| crate::mcp_slash::starts(&servers, &trusted, s) && s.options.enabled)
        .filter(|s| from_client.profile || s.scope != mcp::Scope::Profile)
        .cloned()
        .collect();
    if crate::profiles::feature("mcp") {
        for cfg in from_client.client {
            if !options.trusts(&cfg.name)
                && !editor_server_allowed(cx, &session_id, &state.home, &cwd, &cfg).await
            {
                let msg = format!(
                    "MCP server `{}` was not trusted, so it was not started.",
                    cfg.name
                );
                let notices = state.notices.load(Ordering::Relaxed);
                send(cx, &session_id, notice_update(notices, true, &msg));
                continue;
            }
            // The editor's server replaces a profile server of the same name.
            wanted.retain(|s| s.name != cfg.name);
            wanted.push(cfg);
        }
    }
    // All at once; the session starts with every server that came up.
    for (cfg, result) in wanted.iter().zip(mcp.connect_all(&wanted).await) {
        if let Err(why) = install_server(&mcp, &mut agent, cfg, result).await {
            note(why);
        }
    }
    crate::mcp_features::sync(&mut agent, &mcp);
    if !agent.items.is_empty() {
        agent.adopt_transcript();
    }
    ext.wait_ready(crate::extensions::STARTUP_TIMEOUT).await;
    crate::hooks::session_start(&agent, source).await;

    let picker = Picker::of(&agent);
    let lib = library::Shared::new(state, agent.session.as_ref());
    let live = Arc::new(Live {
        id: session_id,
        cwd,
        inner: tokio::sync::Mutex::new(Inner {
            agent,
            mcp,
            skills,
            templates,
            ext,
            title: None,
            instructions,
        }),
        cancels: Mutex::new(Vec::new()),
        mode: Arc::new(AtomicU8::new(startup_mode(&state.opts).code())),
        pending: Mutex::new(Vec::new()),
        picker: Mutex::new(picker),
        announced: Mutex::new(Vec::new()),
        steers: Default::default(),
        notes: Mutex::new(notes),
        lib,
    });
    lock(&state.sessions).insert(live.id.0.to_string(), live.clone());
    Ok(live)
}

/// A tool that runs in the embedding program.
struct HostToolProxy {
    tool: crate::embed::HostTool,
    cx: ConnectionTo<Client>,
    session: String,
}

#[async_trait::async_trait]
impl crate::tools::Tool for HostToolProxy {
    fn spec(&self) -> crate::types::ToolSpec {
        crate::types::ToolSpec {
            name: self.tool.name.clone(),
            description: self.tool.description.clone(),
            parameters: self.tool.input_schema.clone(),
        }
    }
    fn needs_approval(&self, _args: &serde_json::Value) -> bool {
        self.tool.needs_approval
    }
    fn effects(&self, _args: &serde_json::Value) -> crate::tools::Effects {
        match self.tool.read_only {
            true => crate::tools::Effects::reads_only(),
            false => Default::default(),
        }
    }
    fn normalize(&self, args: &mut serde_json::Value) {
        library::fit_schema(args, &self.tool.input_schema);
    }
    fn summary(&self, args: &serde_json::Value) -> String {
        args.to_string()
    }
    async fn run(&self, args: serde_json::Value, ctx: &crate::tools::ToolCtx) -> ToolOutput {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Reply {
            #[serde(default)]
            content: String,
            #[serde(default)]
            is_error: bool,
            #[serde(default)]
            images: Vec<ReplyImage>,
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ReplyImage {
            mime_type: String,
            data: String,
        }
        let params = serde_json::json!({
            "sessionId": self.session,
            "name": self.tool.name,
            "arguments": args,
            "callId": ctx.call_id,
        });
        let request = match sdk::UntypedMessage::new(crate::embed::TOOL_CALL_METHOD, params) {
            Ok(r) => r,
            Err(e) => return ToolOutput::err(format!("tool call failed: {e}")),
        };
        let reply = match self.cx.send_request(request).block_task().await {
            Ok(value) => serde_json::from_value::<Reply>(value).map_err(|e| e.to_string()),
            Err(e) => Err(e.to_string()),
        };
        match reply {
            Ok(r) if r.is_error => ToolOutput::err(r.content),
            Ok(r) => {
                let images: Vec<_> = r
                    .images
                    .into_iter()
                    .map(|i| (i.mime_type, i.data))
                    .collect();
                match library::tool_images(&images) {
                    Ok(images) => ToolOutput {
                        images,
                        ..ToolOutput::ok(r.content)
                    },
                    Err(e) => ToolOutput::err(format!("The tool ran, but {e}.\n{}", r.content)),
                }
            }
            Err(e) => ToolOutput::err(format!("tool call failed: {e}")),
        }
    }
}

fn send(cx: &ConnectionTo<Client>, session: &acp::SessionId, update: acp::SessionUpdate) {
    let _ = cx.send_notification(acp::SessionNotification::new(session.clone(), update));
}

/// The exact server covered by an ACP trust decision. It is shaped like a
/// `.mcp.json` entry so it uses the same hash-based trust store. HTTP and SSE
/// servers are included: url, headers and name, not only stdio commands.
fn editor_server_entry(cfg: &ServerConfig) -> Option<serde_json::Value> {
    match &cfg.transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => Some(serde_json::json!({
            "type": "stdio",
            "name": cfg.name,
            "command": command,
            "args": args,
            "env": env,
            "cwd": cwd.as_ref().map(|p| p.to_string_lossy()).unwrap_or_default(),
        })),
        Transport::Http { url, headers } => Some(serde_json::json!({
            "type": "http",
            "name": cfg.name,
            "url": url,
            "headers": headers,
        })),
        Transport::Sse { url, headers } => Some(serde_json::json!({
            "type": "sse",
            "name": cfg.name,
            "url": url,
            "headers": headers,
        })),
    }
}

enum EditorTrust {
    Once,
    Always,
    No,
}

/// Ask the editor user whether an ACP-supplied stdio server may spawn. This
/// deliberately ignores yolo mode: process startup is a trust decision about
/// configuration, not approval of one tool call.
async fn ask_editor_trust(
    cx: &ConnectionTo<Client>,
    session: &acp::SessionId,
    cwd: &Path,
    cfg: &ServerConfig,
    entry: &serde_json::Value,
) -> EditorTrust {
    let id = uuid::Uuid::new_v4().to_string();
    let title = format!("Trust MCP server `{}`?", cfg.name);
    let preview = serde_json::to_string_pretty(entry).unwrap_or_default();
    let call = acp::ToolCall::new(id.clone(), title.clone())
        .kind(acp::ToolKind::Execute)
        .status(acp::ToolCallStatus::Pending)
        .content(vec![text_content(&fenced(&shorten(&preview), "json"))])
        .locations(vec![acp::ToolCallLocation::new(cwd.to_path_buf())]);
    let _ = cx.send_notification(acp::SessionNotification::new(
        session.clone(),
        acp::SessionUpdate::ToolCall(call),
    ));
    let options = vec![
        acp::PermissionOption::new(
            "allow_once",
            "Run once (this session)",
            acp::PermissionOptionKind::AllowOnce,
        ),
        acp::PermissionOption::new(
            "trust_always",
            "Trust this exact server in this workspace",
            acp::PermissionOptionKind::AllowAlways,
        ),
        acp::PermissionOption::new(
            "reject_once",
            "Do not run",
            acp::PermissionOptionKind::RejectOnce,
        ),
    ];
    let request = acp::RequestPermissionRequest::new(
        session.clone(),
        acp::ToolCallUpdate::new(
            id.clone(),
            acp::ToolCallUpdateFields::new()
                .title(title.clone())
                .kind(acp::ToolKind::Execute)
                .raw_input(serde_json::json!({
                    "tool": "mcp", "summary": title, "detail": preview,
                })),
        ),
        options,
    );
    let answer = match cx.send_request(request).block_task().await {
        Ok(response) => match response.outcome {
            acp::RequestPermissionOutcome::Selected(selected) => match &*selected.option_id.0 {
                "allow_once" => EditorTrust::Once,
                "trust_always" => EditorTrust::Always,
                _ => EditorTrust::No,
            },
            _ => EditorTrust::No,
        },
        Err(e) => {
            warn(format!("MCP trust request failed: {e}"));
            EditorTrust::No
        }
    };
    let status = if matches!(answer, EditorTrust::No) {
        acp::ToolCallStatus::Failed
    } else {
        acp::ToolCallStatus::Completed
    };
    let _ = cx.send_notification(acp::SessionNotification::new(
        session.clone(),
        acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
            id,
            acp::ToolCallUpdateFields::new().status(status),
        )),
    ));
    answer
}

/// Whether an editor-supplied server may start. Persistent trust covers the
/// exact entry (stdio command or HTTP/SSE url and headers); otherwise the user
/// must make an explicit decision. This runs in yolo too.
async fn editor_server_allowed(
    cx: &ConnectionTo<Client>,
    session: &acp::SessionId,
    home: &Path,
    cwd: &Path,
    cfg: &ServerConfig,
) -> bool {
    let Some(entry) = editor_server_entry(cfg) else {
        return false;
    };
    let hash = crate::mcp_cli::config_hash(&entry);
    let scope = crate::mcp_cli::acp_trust_scope(cwd);
    if crate::mcp_cli::trusted_entry(home, &scope, &cfg.name, &hash) {
        return true;
    }
    match ask_editor_trust(cx, session, cwd, cfg, &entry).await {
        EditorTrust::Once => true,
        EditorTrust::Always => {
            if let Err(e) = crate::mcp_cli::trust_entry(home, &scope, &cfg.name, &hash) {
                warn(format!(
                    "MCP server `{}` runs this session, but its trust could not be saved: {e:#}",
                    cfg.name
                ));
            }
            true
        }
        EditorTrust::No => false,
    }
}

async fn install_server(
    mcp: &McpManager,
    agent: &mut Agent,
    cfg: &ServerConfig,
    result: anyhow::Result<Vec<Box<dyn crate::tools::Tool>>>,
) -> Result<(), String> {
    let tools = result.map_err(|e| format!("MCP {}: {e:#}", cfg.name))?;
    for tool in tools {
        if let Err(e) = agent.tools.try_insert(tool) {
            agent.tools.remove_mcp_server(&cfg.name);
            let _ = mcp.disconnect(&cfg.name).await;
            return Err(format!("MCP {}: {e}", cfg.name));
        }
    }
    Ok(())
}

/// Forwards MCP servers' elicitation requests to the editor
/// (`elicitation/create`) when it supports them; declines otherwise.
struct Elicit {
    cx: ConnectionTo<Client>,
    session: acp::SessionId,
    caps: acp::ElicitationCapabilities,
}

impl Elicit {
    async fn ask(
        &self,
        mode: acp::ElicitationMode,
        message: String,
    ) -> crate::mcp_client::Elicited {
        use crate::mcp_client::Elicited;
        match self
            .cx
            .send_request(acp::CreateElicitationRequest::new(mode, message))
            .block_task()
            .await
        {
            Ok(r) => match r.action {
                acp::ElicitationAction::Accept(a) => Elicited::Accept(
                    a.content
                        .map(|c| serde_json::to_value(c).unwrap_or_default())
                        .unwrap_or_else(|| serde_json::json!({})),
                ),
                acp::ElicitationAction::Decline => Elicited::Decline,
                _ => Elicited::Cancel,
            },
            Err(e) => {
                eprintln!("nyq: elicitation request failed: {e}");
                Elicited::Decline
            }
        }
    }
}

#[async_trait::async_trait]
impl crate::mcp_client::Elicitor for Elicit {
    async fn form(
        &self,
        server: &str,
        message: &str,
        schema: &serde_json::Value,
    ) -> crate::mcp_client::Elicited {
        let parsed = serde_json::from_value::<acp::ElicitationSchema>(schema.clone());
        let (true, Ok(schema)) = (self.caps.supports_form(), parsed) else {
            return crate::mcp_client::Elicited::Decline;
        };
        let scope = acp::ElicitationSessionScope::new(self.session.clone());
        let mode = acp::ElicitationMode::Form(acp::ElicitationFormMode::new(scope, schema));
        self.ask(mode, format!("MCP server {server}: {message}"))
            .await
    }

    async fn url(
        &self,
        server: &str,
        message: &str,
        url: &str,
        id: &str,
    ) -> crate::mcp_client::Elicited {
        if !self.caps.supports_url() {
            return crate::mcp_client::Elicited::Decline;
        }
        let scope = acp::ElicitationSessionScope::new(self.session.clone());
        let mode =
            acp::ElicitationMode::Url(acp::ElicitationUrlMode::new(scope, id.to_string(), url));
        self.ask(mode, format!("MCP server {server}: {message}"))
            .await
    }
}

/// The session's modes and model picker. When the model catalog is still
/// loading, the picker starts with the current model and is updated later.
fn describe(
    state: &Arc<State>,
    live: &Arc<Live>,
    cx: &ConnectionTo<Client>,
) -> (acp::SessionModeState, Vec<acp::SessionConfigOption>) {
    let current = crate::permissions::Mode::from_code(live.mode.load(Ordering::Relaxed)).as_str();
    let modes = acp::SessionModeState::new(
        current,
        vec![
            acp::SessionMode::new(MODE_ASK, "Ask")
                .description("Ask before risky tool calls".to_string()),
            acp::SessionMode::new(MODE_AUTO, "Auto")
                .description("A classifier allows, asks, or denies risky tool calls; risky in a repository you do not trust".to_string()),
            acp::SessionMode::new(MODE_YOLO, "Yolo")
                .description("Run tools without asking; deny rules still block".to_string()),
        ],
    );
    let options = match state.catalog.get() {
        Some(catalog) => config_options(state, catalog, &lock(&live.picker)),
        None => {
            if state.list_models {
                let (st, live, cx) = (state.clone(), live.clone(), cx.clone());
                tokio::spawn(async move {
                    let catalog = st.catalog().await;
                    let options = config_options(&st, catalog, &lock(&live.picker));
                    let update = acp::SessionUpdate::ConfigOptionUpdate(
                        acp::ConfigOptionUpdate::new(options),
                    );
                    let _ = cx
                        .send_notification(acp::SessionNotification::new(live.id.clone(), update));
                });
            }
            config_options(state, &[], &lock(&live.picker))
        }
    };
    (modes, options)
}

/// Every picker the editor shows: model, reasoning effort (when the model
/// has a choice), fast mode (when offered) and sandbox.
fn config_options(
    state: &State,
    catalog: &[ModelChoice],
    picker: &Picker,
) -> Vec<acp::SessionConfigOption> {
    let mut options = model_options(catalog, &picker.current());
    let efforts = picker.efforts(catalog);
    if !efforts.is_empty() {
        let current = picker
            .effort
            .clone()
            .filter(|e| efforts.contains(e))
            .unwrap_or_else(|| EFFORT_AUTO.to_string());
        let default = acp::SessionConfigSelectOption::new(EFFORT_AUTO, "Default");
        let choices = std::iter::once(default)
            .chain(
                efforts
                    .iter()
                    .map(|e| acp::SessionConfigSelectOption::new(e.clone(), capitalized(e))),
            )
            .collect::<Vec<_>>();
        options.push(
            acp::SessionConfigOption::select(EFFORT_OPTION, "Reasoning", current, choices)
                .description("How much the model thinks before answering".to_string())
                .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        );
    }
    if picker.fast_supported() || picker.fast {
        let choices = vec![
            acp::SessionConfigSelectOption::new("off", "Off"),
            acp::SessionConfigSelectOption::new("on", "On"),
        ];
        let current = if picker.fast { "on" } else { "off" };
        options.push(
            acp::SessionConfigOption::select(FAST_OPTION, "Fast mode", current, choices)
                .description("Faster inference at the model's higher fast-mode price".to_string())
                .category(acp::SessionConfigOptionCategory::ModelConfig),
        );
    }
    let choices = SANDBOXES
        .iter()
        .enumerate()
        .filter(|(rank, _)| picker.may_sandbox(state, *rank))
        .map(|(_, (id, name, ..))| acp::SessionConfigSelectOption::new(*id, *name))
        .collect::<Vec<_>>();
    let current = SANDBOXES[picker.sandbox_rank()].0;
    options.push(
        acp::SessionConfigOption::select(SANDBOX_OPTION, "Sandbox", current, choices).description(
            "Where shell commands may write, and whether they reach the network".to_string(),
        ),
    );
    options
}

/// "high" -> "High".
fn capitalized(value: &str) -> String {
    let mut chars = value.chars();
    chars
        .next()
        .map(|c| c.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn model_options(catalog: &[ModelChoice], current: &str) -> Vec<acp::SessionConfigOption> {
    let mut groups: Vec<(String, Vec<acp::SessionConfigSelectOption>)> = Vec::new();
    let listed = catalog
        .iter()
        .any(|c| format!("{}:{}", c.provider, c.model) == current);
    let mut add = |provider: &str, model: &str| {
        let value = format!("{provider}:{model}");
        let option = acp::SessionConfigSelectOption::new(value, model.to_string());
        match groups.iter_mut().find(|(p, _)| p == provider) {
            Some((_, options)) => {
                if !options.iter().any(|o| o.value == option.value) {
                    options.push(option)
                }
            }
            None => groups.push((provider.to_string(), vec![option])),
        }
    };
    for c in catalog {
        add(&c.provider, &c.model);
    }
    if !listed {
        if let Some((provider, model)) = current.split_once(':') {
            add(provider, model);
        }
    }
    let groups = groups
        .into_iter()
        .map(|(provider, options)| {
            acp::SessionConfigSelectGroup::new(provider.clone(), provider, options)
        })
        .collect::<Vec<_>>();
    vec![
        acp::SessionConfigOption::select(MODEL_OPTION, "Model", current.to_string(), groups)
            .category(acp::SessionConfigOptionCategory::Model),
    ]
}

fn acp_bypass_allowed() -> bool {
    settings::current().acp.allow_bypass_modes
}

fn set_mode(
    state: &Arc<State>,
    req: acp::SetSessionModeRequest,
) -> Result<acp::SetSessionModeResponse, sdk::Error> {
    let live = state.get(&req.session_id)?;
    let mode = crate::permissions::Mode::parse(&req.mode_id.0).ok_or_else(|| {
        sdk::Error::invalid_params().data(format!("unknown mode {}", req.mode_id.0))
    })?;
    if mode.is_yolo() && !acp_bypass_allowed() {
        let current = crate::permissions::Mode::from_code(live.mode.load(Ordering::Relaxed));
        if !current.is_yolo() {
            return Err(sdk::Error::invalid_params().data(
                "yolo is disabled; set acp.allow_bypass_modes = true in your settings.toml (a project file cannot)",
            ));
        }
    }
    live.mode.store(mode.code(), Ordering::Relaxed);
    Ok(acp::SetSessionModeResponse::new())
}

async fn set_config_option(
    state: &Arc<State>,
    req: acp::SetSessionConfigOptionRequest,
) -> Result<acp::SetSessionConfigOptionResponse, sdk::Error> {
    let live = state.get(&req.session_id)?;
    let invalid = |why: String| sdk::Error::invalid_params().data(why);
    let value = req
        .value
        .as_value_id()
        .ok_or_else(|| invalid("expected a select value".into()))?
        .0
        .to_string();
    let catalog = if state.list_models {
        state.catalog().await
    } else {
        &[]
    };
    let picker = lock(&live.picker).clone();
    let (change, next) = match &*req.config_id.0 {
        MODEL_OPTION => {
            let choice = match catalog
                .iter()
                .find(|c| format!("{}:{}", c.provider, c.model) == value)
            {
                Some(c) => c.clone(),
                None => {
                    let (provider, model) = value
                        .split_once(':')
                        .ok_or_else(|| invalid(format!("unknown model {value}")))?;
                    ModelChoice {
                        provider: provider.into(),
                        model: model.into(),
                        ..Default::default()
                    }
                }
            };
            let window = config::context_window_for(&choice.provider, choice.context_window);
            // Keep the reasoning effort when the new model has it. Fast mode costs
            // more, so another model starts without it.
            let same = choice.provider == picker.provider && choice.model == picker.model;
            let effort = picker.effort.clone().filter(|e| choice.efforts.contains(e));
            let mut provider =
                models::build(&state.home, &choice, effort.clone()).map_err(anyhow_error)?;
            let mut next = Picker {
                provider: choice.provider.clone(),
                model: choice.model.clone(),
                own_efforts: provider.efforts(),
                effort: effort.clone(),
                ..picker
            };
            next.fast &= same;
            provider.set_fast(next.fast);
            state.remember_model(&choice, effort.as_deref());
            (Change::Provider(provider, window), next)
        }
        EFFORT_OPTION => {
            let effort = match value.as_str() {
                EFFORT_AUTO => None,
                e if picker.efforts(catalog).iter().any(|x| x == e) => Some(value),
                _ => return Err(invalid(format!("unknown reasoning effort {value}"))),
            };
            let choice = ModelChoice {
                provider: picker.provider.clone(),
                model: picker.model.clone(),
                ..Default::default()
            };
            state.remember_model(&choice, effort.as_deref());
            let next = Picker {
                effort: effort.clone(),
                ..picker
            };
            (Change::Effort(effort), next)
        }
        FAST_OPTION => {
            let fast = match value.as_str() {
                "on" => true,
                "off" => false,
                _ => return Err(invalid(format!("unknown fast mode {value}"))),
            };
            if fast && !picker.fast_supported() {
                return Err(invalid("this model does not offer fast mode".into()));
            }
            (Change::Fast(fast), Picker { fast, ..picker })
        }
        SANDBOX_OPTION => {
            let rank = SANDBOXES
                .iter()
                .position(|(id, ..)| *id == value)
                .ok_or_else(|| invalid(format!("unknown sandbox {value}")))?;
            let (_, _, mode, network) = SANDBOXES[rank];
            if !picker.may_sandbox(state, rank) {
                return Err(invalid(if mode == sandbox::Mode::Off {
                    "turning the sandbox off is disabled; set acp.allow_bypass_modes = true in your settings.toml (a project file cannot)".into()
                } else {
                    format!("sandbox {value} is not available here")
                }));
            }
            let next = Picker {
                sandbox: mode,
                network,
                ..picker
            };
            (Change::Sandbox(mode, network), next)
        }
        other => return Err(invalid(format!("unknown config option {other}"))),
    };
    match live.inner.try_lock() {
        Ok(mut inner) => change.apply(&mut inner),
        // A turn is running: apply it before the next one.
        Err(_) => lock(&live.pending).push(change),
    }
    let options = config_options(state, catalog, &next);
    *lock(&live.picker) = next;
    Ok(acp::SetSessionConfigOptionResponse::new(options))
}

fn list_sessions(
    state: &Arc<State>,
    req: acp::ListSessionsRequest,
) -> Result<acp::ListSessionsResponse, sdk::Error> {
    let all = session::list(&state.sessions_dir()).map_err(anyhow_error)?;
    let sessions = all
        .into_iter()
        .filter(|m| req.cwd.as_ref().is_none_or(|cwd| &m.cwd == cwd))
        .map(|m| {
            acp::SessionInfo::new(m.id, m.cwd)
                .title(m.title)
                .updated_at(m.updated.to_rfc3339())
        })
        .collect();
    Ok(acp::ListSessionsResponse::new(sessions))
}

// ------------------------------------------------------------------ prompts

async fn prompt(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    req: acp::PromptRequest,
    request_cancel: sdk::RequestCancellation,
) -> Result<acp::PromptResponse, sdk::Error> {
    log_request("session/prompt", || req.session_id.to_string());
    let live = state.get(&req.session_id)?;
    if steer::requested(&req) {
        let command = |text: &str| !state.opts.embedded && is_builtin(text);
        let cancelled = request_cancel.cancelled();
        return steer::steer(&live.steers, &req.prompt, command, cancelled).await;
    }
    let mut item = user_item(&req.prompt, &live.cwd)?;
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let token = CancellationToken::new();
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&live.cancels).push((key, token.clone()));
    // `$/cancel_request` for this prompt works like `session/cancel`.
    let watcher = {
        let token = token.clone();
        tokio::spawn(async move {
            request_cancel.cancelled().await;
            token.cancel();
        })
    };
    let result = {
        let mut inner = live.inner.lock().await;
        let inner = &mut *inner;
        let pending = std::mem::take(&mut *lock(&live.pending));
        for change in pending {
            change.apply(inner);
        }
        inner.agent.permission_mode =
            crate::permissions::Mode::from_code(live.mode.load(Ordering::Relaxed));
        let used = inner.agent.usage;
        let perms = Arc::new(Asker {
            notices: state.notices.load(Ordering::Relaxed),
            cx: cx.clone(),
            session: live.id.clone(),
            cwd: live.cwd.clone(),
            mode: live.mode.clone(),
            log: None,
        });
        // A command answered without a turn must not report the last one's.
        inner.agent.events.limit = None;
        let mut ui = AcpUi::new(perms, inner.agent.context_window);
        ui.embedded = state.opts.embedded;
        ui.steers = Some(live.steers.clone());
        // What the hooks see: the typed text, or what a command made of it.
        let mut text = prompt_text(&req.prompt);
        let mut reply = None;
        let mut failed = None;
        if !state.opts.embedded && !token.is_cancelled() {
            if crate::skill_install::refresh(&mut inner.agent, &mut inner.skills, &state.home) {
                send_commands(cx, &live, inner);
            }
            let typed = text.clone();
            match slash(inner, &typed, &mut ui, &token).await {
                Some(Slash::Reply(msg)) => reply = Some(msg),
                Some(Slash::Fail(e)) => failed = Some(e),
                Some(Slash::Prompt(expanded)) => {
                    item = user_item(&with_text(&req.prompt, &expanded), &live.cwd)?;
                    text = expanded;
                }
                None => {}
            }
            // Skills named in the prompt send their instructions with it.
            let chosen = skill_invoke::named(&inner.skills, &typed);
            if let (None, false, Item::User { text: full, .. }) =
                (&reply, chosen.is_empty(), &mut item)
            {
                let (with_skills, errors) = skill_invoke::turn_text(&chosen, full);
                errors.into_iter().for_each(warn);
                *full = with_skills;
                text = skill_invoke::turn_text(&chosen, &text).0;
            }
        }
        let answered = token.is_cancelled() || reply.is_some() || failed.is_some();
        // Taken from here on, as the message needs a model request to join.
        let steered = (!answered).then(|| live.steers.open());
        let blocked = if answered {
            None
        } else {
            crate::hooks::prompt_submit(&mut inner.agent, &text, &token).await
        };
        let result = if token.is_cancelled() {
            Ok(TurnEnd::Cancelled)
        } else if let Some(e) = failed {
            Err(e.into())
        } else if let Some(msg) = reply.or(blocked) {
            ui.say(&msg);
            Ok(TurnEnd::Done)
        } else {
            inner.agent.turn(item, &mut ui, token.clone()).await
        };
        ui.stop_live();
        ui.end_retry();
        // The user loosened the sandbox for the rest of the session.
        if ui.sandbox_changed {
            inner.sync_prompt();
            let mut picker = lock(&live.picker);
            picker.sandbox = inner.agent.sandbox.mode;
            picker.network = inner.agent.sandbox.network;
            let catalog = state.catalog.get().map(Vec::as_slice).unwrap_or(&[]);
            let options = config_options(state, catalog, &picker);
            ui.notify(acp::SessionUpdate::ConfigOptionUpdate(
                acp::ConfigOptionUpdate::new(options),
            ));
        }
        if !state.opts.embedded {
            // MCP prompts and extension commands can change between turns.
            send_commands(cx, &live, inner);
        }
        ui.send_usage(inner.agent.context_tokens, inner.agent.context_window);
        let reason = inner.agent.stop_reason(&result);
        if let Some(turn) = steered {
            turn.end(match result {
                Err(_) if token.is_cancelled() => acp::StopReason::Cancelled,
                _ => stop_reason(reason),
            });
        }
        if let Some(title) = inner.new_title() {
            ui.notify(title_update(&title));
        }
        let usage = usage_since(used, inner.agent.usage);
        // These end the turn with their own stop reason; say why as well.
        if let (Err(e), "output_limit" | "refused") = (&result, reason) {
            ui.notice(&format!("{e:#}"));
        }
        let reason = result.map(|_| reason).or_else(|e| match reason {
            "error" => Err(e),
            _ => Ok(reason),
        });
        reason.map(|reason| prompt_response(reason).usage(usage))
    };
    watcher.abort();
    lock(&live.cancels).retain(|(k, _)| *k != key);
    match result {
        Ok(response) => Ok(response),
        Err(_) if token.is_cancelled() => Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
        Err(e) => Err(e.downcast::<sdk::Error>().unwrap_or_else(anyhow_error)),
    }
}

/// The tokens a prompt used, if it reached the model.
fn usage_since(before: Usage, now: Usage) -> Option<acp::Usage> {
    // A command such as `/reset` starts the count again.
    let count = |f: fn(&Usage) -> u64| f(&now).saturating_sub(f(&before));
    let (input, output) = (count(|u| u.input_tokens), count(|u| u.output_tokens));
    let some = |n: u64| (n > 0).then_some(n);
    (input + output > 0).then(|| {
        acp::Usage::new(input + output, input, output)
            .thought_tokens(some(count(|u| u.reasoning_tokens)))
            .cached_read_tokens(some(count(|u| u.cached_tokens)))
            .cached_write_tokens(some(count(|u| u.cache_write_tokens)))
    })
}

/// The answer to `session/prompt` for a turn that ended with `reason` (see
/// `Agent::stop_reason`). A limit is named in `_meta`, since the protocol has
/// one stop reason for all of them.
fn prompt_response(reason: &str) -> acp::PromptResponse {
    let stop = stop_reason(reason);
    let response = acp::PromptResponse::new(stop);
    if stop == acp::StopReason::MaxTurnRequests {
        response.meta(nyq_meta(serde_json::json!({"limit": reason})))
    } else {
        response
    }
}

fn stop_reason(reason: &str) -> acp::StopReason {
    match reason {
        "cancelled" => acp::StopReason::Cancelled,
        "output_limit" => acp::StopReason::MaxTokens,
        "refused" => acp::StopReason::Refusal,
        "step_limit" | "time_limit" | "cost_limit" => acp::StopReason::MaxTurnRequests,
        _ => acp::StopReason::EndTurn,
    }
}

/// `_meta` with nyq's own fields under one key.
fn nyq_meta(fields: serde_json::Value) -> acp::Meta {
    acp::Meta::from_iter([("nyq".to_string(), fields)])
}

/// A status message from nyq: a notice for editors that show those, and
/// otherwise a thought that `_meta` marks as not the model's.
fn notice_update(notices: bool, warning: bool, msg: &str) -> acp::SessionUpdate {
    if !notices {
        return acp::SessionUpdate::AgentThoughtChunk(
            acp::ContentChunk::new(format!("{msg}\n").into())
                .message_id(new_message())
                .meta(nyq_meta(serde_json::json!({"notice": true}))),
        );
    }
    let severity = if warning {
        acp::NoticeSeverity::Warning
    } else {
        acp::NoticeSeverity::Info
    };
    let (title, rest) = msg.trim().split_once('\n').unwrap_or((msg.trim(), ""));
    let mut notice = acp::Notice::new(severity, title);
    if !rest.trim().is_empty() {
        notice = notice.description(rest.trim().to_string());
    }
    acp::SessionUpdate::Notice(notice)
}

fn title_update(title: &str) -> acp::SessionUpdate {
    acp::SessionUpdate::SessionInfoUpdate(acp::SessionInfoUpdate::new().title(title.to_string()))
}

/// The id of a new message; every chunk of it carries the same one.
fn new_message() -> acp::MessageId {
    uuid::Uuid::new_v4().to_string().into()
}

impl Inner {
    /// The session's title when the editor has not got it yet. It comes from
    /// the first prompt and changes only with `/rename` after that.
    fn new_title(&mut self) -> Option<String> {
        if self.title.is_none() {
            let session = self.agent.session.as_ref()?;
            self.title = session::saved_title(&session.path);
            return self.title.clone();
        }
        None
    }
}

/// What a leading slash command turned into.
enum Slash {
    /// Handled here: show this and end the turn.
    Reply(String),
    /// Send this text to the model instead of what was typed.
    Prompt(String),
    /// Answer the request with this error.
    Fail(sdk::Error),
}

/// Whether `text` starts with a command nyq runs itself.
fn is_builtin(text: &str) -> bool {
    let word = text.split_whitespace().next().unwrap_or_default();
    BUILTIN_COMMANDS
        .iter()
        .any(|(name, _)| word.strip_prefix('/') == Some(name))
}

/// `/rename TITLE`, or `/rename` to let the model name the session.
async fn rename(
    inner: &mut Inner,
    args: &str,
    ui: &mut AcpUi,
    cancel: &CancellationToken,
) -> Slash {
    let title = if args.is_empty() {
        match inner.agent.suggest_title(cancel).await {
            Ok(title) => title,
            Err(e) => {
                ui.warning(&format!("The title stays as it is: {e:#}"));
                return Slash::Reply(String::new());
            }
        }
    } else {
        match session::validate_title(args) {
            Ok(title) => title,
            Err(e) => return Slash::Fail(sdk::Error::invalid_params().data(e.to_string())),
        }
    };
    if let Some(session) = &mut inner.agent.session {
        if let Err(e) = session.set_title(&title) {
            return Slash::Fail(anyhow_error(e));
        }
    }
    ui.notify(title_update(&title));
    ui.notice(&format!("Renamed to \"{title}\"."));
    inner.title = Some(title);
    Slash::Reply(String::new())
}

/// Run `text` as a slash command when it is one. None: a normal prompt
/// (including `/skill …`, which goes to the model with the skill, and paths
/// like `/tmp/x.log why?`).
async fn slash(
    inner: &mut Inner,
    text: &str,
    ui: &mut AcpUi,
    cancel: &CancellationToken,
) -> Option<Slash> {
    let line = text.trim();
    let word = line.strip_prefix('/')?.split_whitespace().next()?;
    let cmd = format!("/{word}");
    let args = line.strip_prefix(&cmd)?.trim();
    if word == "rename" {
        return Some(rename(inner, args, ui, cancel).await);
    }
    let agent = &mut inner.agent;
    let reply = match word {
        "compact" if matches!(agent.items.as_slice(), [] | [Item::Compaction { .. }]) => {
            let error = sdk::Error::invalid_request().data("Nothing to compact.");
            return Some(Slash::Fail(error));
        }
        "compact" => Some(match agent.compact(ui, cancel).await {
            Ok(true) => "Compacted the conversation.".into(),
            Ok(false) => "Interrupted; the conversation is unchanged.".into(),
            Err(e) => {
                return Some(Slash::Fail(anyhow_error(e.context("Compacting failed"))));
            }
        }),
        // Background processes keep running: they are shared with the
        // editor's other sessions.
        "reset" => Some(match agent.clear_context() {
            Ok(()) => {
                Arc::make_mut(&mut agent.permissions).session_rules.clear();
                inner.title = None;
                "Cleared the conversation. Session settings are unchanged.".into()
            }
            Err(e) => format!("Could not clear the conversation: {e:#}"),
        }),
        "undo" if agent.undo.is_empty() => Some("Nothing to undo.".into()),
        "undo" => Some(match agent.undo.undo() {
            Ok(msg) => {
                // Tell the model, so it doesn't assume its edit is still there.
                agent.push(Item::user(format!(
                    "[The user undid your last file change: {msg}]"
                )));
                msg
            }
            Err(e) => e.to_string(),
        }),
        _ => None,
    };
    if let Some(reply) = reply {
        return Some(Slash::Reply(reply));
    }
    if let Some(expanded) =
        templates::invoke(&inner.templates, line).filter(|t| !t.trim().is_empty())
    {
        return Some(Slash::Prompt(expanded));
    }
    if word.starts_with("mcp:") {
        return Some(
            match mcp_features::prompt_input(agent, &inner.mcp, line).await {
                Ok(text) => Slash::Prompt(text),
                Err(e) => Slash::Reply(format!("{e:#}")),
            },
        );
    }
    if inner.ext.has_command(&cmd) {
        return Some(match inner.ext.run_command(&cmd, args, cancel).await {
            Ok(r) => match (r.message, r.prompt) {
                (message, Some(prompt)) => {
                    if let Some(m) = message {
                        ui.say(&format!("{m}\n\n"));
                    }
                    Slash::Prompt(prompt)
                }
                (message, None) => Slash::Reply(message.unwrap_or_default()),
            },
            Err(e) => Slash::Reply(format!("{e:#}")),
        });
    }
    let terminal_only = |c: &str| {
        crate::COMMANDS
            .iter()
            .chain(commands::COMMANDS)
            .any(|(name, _)| *name == c)
    };
    if skill_invoke::leading(&inner.skills, line, |_| false).is_some()
        || crate::slash::is_prompt(line, terminal_only)
    {
        return None;
    }
    let names = available_commands(inner)
        .into_iter()
        .map(|c| format!("/{}", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    Some(Slash::Reply(format!(
        "`{cmd}` is not available in the editor. Commands here: {names}. \
         Model, reasoning, fast mode, sandbox and permission mode are in the session's settings."
    )))
}

/// The prompt's blocks with its text replaced by `text` (attachments kept).
fn with_text(blocks: &[acp::ContentBlock], text: &str) -> Vec<acp::ContentBlock> {
    let attached = blocks
        .iter()
        .filter(|b| !matches!(b, acp::ContentBlock::Text(_)));
    std::iter::once(acp::ContentBlock::from(text.to_string()))
        .chain(attached.cloned())
        .collect()
}

/// The `/` menu: built-in commands, skills, prompt templates, MCP prompts and
/// extension commands.
fn available_commands(inner: &Inner) -> Vec<acp::AvailableCommand> {
    let command = |name: &str, description: &str, hint: &str| {
        let input = acp::UnstructuredCommandInput::new(hint);
        acp::AvailableCommand::new(name.trim_start_matches('/'), description)
            .input(acp::AvailableCommandInput::Unstructured(input))
    };
    let mut out: Vec<acp::AvailableCommand> = BUILTIN_COMMANDS
        .iter()
        .map(|(name, description)| acp::AvailableCommand::new(*name, *description))
        .collect();
    let templates = inner.templates.iter();
    out.extend(templates.map(|t| command(&t.name, &t.description, "arguments")));
    let more = mcp_features::prompt_commands(&inner.mcp)
        .into_iter()
        .chain(inner.ext.commands());
    out.extend(more.map(|(name, description)| command(&name, &description, "arguments")));
    let skills = inner.skills.iter().filter(|s| !skills::is_disabled(s));
    out.extend(skills.map(|s| command(&s.id, &s.description, "what to do")));
    // The order above is the order in which a name is looked up.
    let mut seen = std::collections::HashSet::new();
    out.retain(|c| seen.insert(c.name.clone()));
    out
}

/// Send the `/` menu if it changed since the last time.
fn send_commands(cx: &ConnectionTo<Client>, live: &Live, inner: &Inner) {
    let commands = available_commands(inner);
    let mut announced = lock(&live.announced);
    if *announced == commands {
        return;
    }
    announced.clone_from(&commands);
    let update =
        acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(commands));
    let _ = cx.send_notification(acp::SessionNotification::new(live.id.clone(), update));
}

/// Send the `/` menu, and what opening the session warned about, once the
/// editor knows the session.
async fn announce_commands(
    state: &State,
    cx: &ConnectionTo<Client>,
    session: Option<acp::SessionId>,
) {
    let Some(live) = session.and_then(|id| state.get(&id).ok()) else {
        return;
    };
    if state.notices.load(Ordering::Relaxed) {
        for note in std::mem::take(&mut *lock(&live.notes)) {
            if lock(&state.noted).insert(note.clone()) {
                send(cx, &live.id, notice_update(true, true, &note));
            }
        }
    }
    if !state.opts.embedded {
        lock(&live.announced).clear();
        let inner = live.inner.lock().await;
        send_commands(cx, &live, &inner);
    }
}

/// The typed text of a prompt, for UserPromptSubmit hooks.
fn prompt_text(blocks: &[acp::ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|b| match b {
            acp::ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// One user message from ACP content blocks. Text and links stay inline;
/// embedded resources follow as `<context>` blocks; images are attached.
fn user_item(blocks: &[acp::ContentBlock], cwd: &Path) -> Result<Item, sdk::Error> {
    let mut text = String::new();
    let mut context = Vec::new();
    let mut images = Vec::new();
    let mut notes = Vec::new();
    for block in blocks {
        match block {
            acp::ContentBlock::Text(t) => text.push_str(&t.text),
            acp::ContentBlock::ResourceLink(link) => text.push_str(&mention(&link.uri, &link.name)),
            acp::ContentBlock::Resource(r) => match &r.resource {
                acp::EmbeddedResourceResource::TextResourceContents(t) => {
                    text.push_str(&mention(&t.uri, ""));
                    context.push(format!(
                        "<context ref=\"{}\">\n{}\n</context>",
                        t.uri, t.text
                    ));
                }
                acp::EmbeddedResourceResource::BlobResourceContents(b) => {
                    text.push_str(&mention(&b.uri, ""));
                    match b.mime_type.as_deref().filter(|m| supported_image(m)) {
                        Some(mime) => images.push(Image {
                            media_type: mime.into(),
                            data: b.blob.clone(),
                        }),
                        None => notes.push(format!(
                            "[{} is binary; its content is not included]",
                            b.uri
                        )),
                    }
                }
                #[allow(unreachable_patterns)]
                _ => {}
            },
            acp::ContentBlock::Image(img) => {
                if !img.data.is_empty() && supported_image(&img.mime_type) {
                    images.push(Image {
                        media_type: img.mime_type.clone(),
                        data: img.data.clone(),
                    });
                } else if let Some(path) = img.uri.as_deref().and_then(|u| file_path(u, cwd)) {
                    match crate::tools::image::load(&path) {
                        Ok(image) => images.push(image),
                        Err(e) => notes.push(format!("[image not attached: {e:#}]")),
                    }
                } else {
                    return Err(sdk::Error::invalid_params().data(format!(
                        "an image of type {} is not supported; send PNG, JPEG, GIF or WebP",
                        img.mime_type
                    )));
                }
            }
            acp::ContentBlock::Audio(_) => notes.push("[audio input is not supported]".into()),
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
    for extra in context.into_iter().chain(notes) {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&extra);
    }
    Ok(Item::User {
        text,
        images,
        labels: Vec::new(),
    })
}

fn supported_image(mime: &str) -> bool {
    matches!(
        mime,
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    )
}

/// `@/abs/path` for files (so the model can read them), else `[name](uri)`.
fn mention(uri: &str, name: &str) -> String {
    match reqwest::Url::parse(uri)
        .ok()
        .filter(|u| u.scheme() == "file")
        .and_then(|u| u.to_file_path().ok())
    {
        Some(path) => format!("@{}", path.display()),
        None if name.is_empty() => format!("<{uri}>"),
        None => format!("[{name}]({uri})"),
    }
}

fn file_path(uri: &str, cwd: &Path) -> Option<PathBuf> {
    match reqwest::Url::parse(uri) {
        Ok(u) if u.scheme() == "file" => u.to_file_path().ok(),
        Ok(_) => None,
        Err(_) => Some(cwd.join(uri)),
    }
}

/// Tell the editor what reopening the session had to repair (calls whose
/// outcome is unknown, skipped lines), as the terminal does.
fn recovery_notice(
    state: &State,
    cx: &ConnectionTo<Client>,
    session: &acp::SessionId,
    agent: &Agent,
) {
    let Some(recovery) = agent
        .session
        .as_ref()
        .map(|s| &s.recovery)
        .filter(|r| !r.is_empty())
    else {
        return;
    };
    let text = recovery
        .notes()
        .iter()
        .map(|n| format!("- Recovered: {n}"))
        .collect::<Vec<_>>()
        .join("\n");
    let update = if state.notices.load(Ordering::Relaxed) {
        notice_update(true, true, &format!("Recovered this session\n{text}"))
    } else {
        acp::SessionUpdate::AgentMessageChunk(
            acp::ContentChunk::new(format!("[nyq] Recovered this session:\n{text}\n").into())
                .message_id(new_message()),
        )
    };
    send(cx, session, update);
}

/// Stream a loaded transcript to the editor (`session/load`).
fn replay(cx: &ConnectionTo<Client>, session: &acp::SessionId, agent: &Agent) {
    let send = |update| send(cx, session, update);
    let mut ids = ReplayIds {
        session: &session.0,
        seen: HashSet::new(),
    };
    let mut chunk = |kind: &str, text: &str| {
        acp::ContentChunk::new(text.to_string().into()).message_id(ids.next(kind, text))
    };
    for item in &agent.items {
        match item {
            Item::User { text, images, .. } => {
                let first = chunk("user", text);
                let id = first.message_id.clone();
                if !text.is_empty() || images.is_empty() {
                    send(acp::SessionUpdate::UserMessageChunk(first));
                }
                for image in images {
                    let image = acp::ImageContent::new(&*image.data, &*image.media_type);
                    send(acp::SessionUpdate::UserMessageChunk(
                        acp::ContentChunk::new(acp::ContentBlock::Image(image))
                            .message_id(id.clone()),
                    ));
                }
            }
            Item::Assistant { text } => {
                send(acp::SessionUpdate::AgentMessageChunk(chunk("agent", text)))
            }
            Item::Reasoning { summary, .. } if !summary.trim().is_empty() => send(
                acp::SessionUpdate::AgentThoughtChunk(chunk("thought", summary)),
            ),
            Item::Compaction { summary } => send(acp::SessionUpdate::AgentThoughtChunk(chunk(
                "summary",
                &format!("Earlier conversation, summarized:\n\n{summary}"),
            ))),
            Item::ToolCall {
                id,
                name,
                arguments,
            } => {
                let args: serde_json::Value = serde_json::from_str(arguments).unwrap_or_default();
                let summary = agent
                    .tools
                    .get(name)
                    .map(|t| t.summary(&args))
                    .unwrap_or_default();
                let call = acp::ToolCall::new(id.clone(), title(name, &summary))
                    .kind(tool_kind(name))
                    .status(acp::ToolCallStatus::Completed)
                    .locations(locations(name, &summary, &agent.cwd))
                    .raw_input(shown_arguments(&args));
                send(acp::SessionUpdate::ToolCall(call))
            }
            Item::ToolResult {
                id,
                output,
                is_error,
                ..
            } => {
                let fields = acp::ToolCallUpdateFields::new()
                    .status(if *is_error {
                        acp::ToolCallStatus::Failed
                    } else {
                        acp::ToolCallStatus::Completed
                    })
                    .content(vec![text_content(&fenced(&shorten(output), ""))]);
                send(acp::SessionUpdate::ToolCallUpdate(
                    acp::ToolCallUpdate::new(id.clone(), fields),
                ))
            }
            _ => {}
        }
    }
}

/// Message ids for a replay, the same each time the session is loaded.
struct ReplayIds<'a> {
    session: &'a str,
    seen: HashSet<uuid::Uuid>,
}

impl ReplayIds<'_> {
    fn next(&mut self, kind: &str, text: &str) -> acp::MessageId {
        use sha2::Digest;
        for n in 0u64.. {
            let hash = sha2::Sha256::new()
                .chain_update(format!("{}\n{kind}\n{n}\n", self.session))
                .chain_update(text)
                .finalize();
            let mut bytes = [0; 16];
            bytes.copy_from_slice(&hash[..16]);
            let id = uuid::Builder::from_random_bytes(bytes).into_uuid();
            if self.seen.insert(id) {
                return id.to_string().into();
            }
        }
        unreachable!("a free number is always found")
    }
}

/// A call's arguments as the editor gets them: credentials masked, long texts
/// cut. A permission request shows the whole action instead.
fn shown_arguments(args: &serde_json::Value) -> serde_json::Value {
    crate::tools::redact::arguments(args, MAX_SHOWN)
}

// ----------------------------------------------------------------------- ui

/// Asks the editor for permission (`session/request_permission`). Shared by
/// the session's [`AcpUi`] and, as an [`Approver`], by subagents.
struct Asker {
    /// See [`State::notices`].
    notices: bool,
    cx: ConnectionTo<Client>,
    session: acp::SessionId,
    cwd: PathBuf,
    mode: Arc<AtomicU8>,
    /// Where an embedding program's updates are kept.
    log: Option<Arc<library::StreamLog>>,
}

/// What a permission request is about, nothing left out: for `bash`, `detail`
/// is the exact command.
fn action(req: &ApprovalRequest<'_>) -> serde_json::Value {
    serde_json::json!({
        "tool": req.tool,
        "summary": req.summary,
        "detail": req.preview.filter(|p| !p.trim().is_empty()).unwrap_or(req.summary),
    })
}

fn yolo_skips_permission_request(yolo: bool, needs_person: bool) -> bool {
    yolo && !needs_person
}

impl Asker {
    fn notify(&self, update: acp::SessionUpdate) {
        if let Some(log) = &self.log {
            log.write("update", serde_json::to_value(&update).unwrap_or_default());
        }
        let _ = self
            .cx
            .send_notification(acp::SessionNotification::new(self.session.clone(), update));
    }

    /// Show the call as pending and ask. Returns the decision and the tool call id.
    async fn ask(
        &self,
        origin: Option<&str>,
        req: &ApprovalRequest<'_>,
        args: Option<serde_json::Value>,
    ) -> (Approval, String) {
        let id = uuid::Uuid::new_v4().to_string();
        let faithful_summary = crate::textsafe::escape_controls(req.summary);
        let mut name = title(req.tool, &faithful_summary);
        if let Some(origin) = origin {
            name = format!("[{}] {name}", crate::textsafe::escape_controls(origin));
        }
        let mut content = Vec::new();
        if let Some(raw_preview) = req.preview.filter(|p| !p.trim().is_empty()) {
            let preview = approval_preview_text(raw_preview);
            let lang = if is_diff(&preview) { "diff" } else { "" };
            content.push(text_content(&fenced(&shorten(&preview), lang)));
        }
        let call = acp::ToolCall::new(id.clone(), name.clone())
            .kind(tool_kind(req.tool))
            .status(acp::ToolCallStatus::Pending)
            .content(content)
            .locations(locations(req.tool, req.summary, &self.cwd))
            .raw_input(args);
        self.notify(acp::SessionUpdate::ToolCall(call));
        if yolo_skips_permission_request(
            crate::permissions::Mode::from_code(self.mode.load(Ordering::Relaxed)).is_yolo(),
            req.needs_person,
        ) {
            return (Approval::Yes, id);
        }
        let mut options = vec![acp::PermissionOption::new(
            "allow_once",
            "Allow",
            acp::PermissionOptionKind::AllowOnce,
        )];
        if req.trust_session {
            if let Some(rule) = req.save_rule.as_ref() {
                options.push(acp::PermissionOption::new(
                    "save_exact",
                    format!(
                        "Always allow this exact action (save `{}`)",
                        crate::textsafe::escape_controls(rule)
                    ),
                    acp::PermissionOptionKind::AllowAlways,
                ));
            }
            options.push(acp::PermissionOption::new(
                "trust_session",
                "Trust all untrusted context for this session",
                acp::PermissionOptionKind::AllowAlways,
            ));
        } else {
            if let Some(rule) = req.save_rule.as_ref() {
                options.push(acp::PermissionOption::new(
                    "save_exact",
                    format!(
                        "Save this exact action, same arguments only (`{}`)",
                        crate::textsafe::escape_controls(rule)
                    ),
                    acp::PermissionOptionKind::AllowAlways,
                ));
            }
            if let Some(rule) = req.rule.as_ref().filter(|_| !req.needs_person) {
                options.push(acp::PermissionOption::new(
                    "allow_always",
                    format!(
                        "Always allow {} (this session)",
                        crate::textsafe::escape_controls(rule)
                    ),
                    acp::PermissionOptionKind::AllowAlways,
                ));
            }
        }
        options.push(acp::PermissionOption::new(
            "reject_once",
            "Reject",
            acp::PermissionOptionKind::RejectOnce,
        ));
        let request = acp::RequestPermissionRequest::new(
            self.session.clone(),
            // Repeat the title and kind so clients that don't merge with the
            // earlier tool_call card still show what is being approved.
            acp::ToolCallUpdate::new(
                id.clone(),
                acp::ToolCallUpdateFields::new()
                    .title(name)
                    .kind(tool_kind(req.tool))
                    // The title is shortened; this is the whole action.
                    .raw_input(action(req)),
            ),
            options,
        );
        let answer = match self.cx.send_request(request).block_task().await {
            Ok(response) => match response.outcome {
                acp::RequestPermissionOutcome::Selected(s) => match &*s.option_id.0 {
                    "allow_once" => Approval::Yes,
                    "allow_always" | "trust_session" => Approval::Always,
                    "save_exact" => Approval::AlwaysSave,
                    _ => Approval::No,
                },
                _ => Approval::No,
            },
            Err(e) => {
                warn(format!("permission request failed: {e}"));
                Approval::No
            }
        };
        (answer, id)
    }
}

#[async_trait::async_trait]
impl Approver for Asker {
    async fn approve(&self, origin: &str, req: &ApprovalRequest<'_>) -> Approval {
        let (answer, id) = self.ask(Some(origin), req, None).await;
        // The subagent runs the call itself; just settle the card.
        let status = if matches!(answer, Approval::No) {
            acp::ToolCallStatus::Failed
        } else {
            acp::ToolCallStatus::Completed
        };
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(id, acp::ToolCallUpdateFields::new().status(status)),
        ));
        answer
    }
}

/// A tool call shown in the editor, between `tool_start` and `tool_end`.
struct Running {
    id: String,
    /// For write/edit: the file and its text before the call, for a diff.
    file: Option<(PathBuf, Option<String>)>,
}

fn retry_update(state: serde_json::Value) -> acp::SessionUpdate {
    let meta = nyq_meta(serde_json::json!({ "modelResponseRecovery": state }));
    acp::SessionUpdate::SessionInfoUpdate(acp::SessionInfoUpdate::new().meta(meta))
}

struct AcpUi {
    asker: Arc<Asker>,
    /// Approved (or denied) call whose card is already shown.
    pending: Option<String>,
    running: Option<Running>,
    context_window: u64,
    /// Streams a running command's output into its card.
    live: Option<tokio::task::JoinHandle<()>>,
    /// The last usage sent, so the end of a turn doesn't repeat it.
    last_usage: Option<(u64, u64)>,
    /// The user loosened the sandbox for the rest of the session.
    sandbox_changed: bool,
    /// See [`Options::embedded`].
    embedded: bool,
    /// Messages for this turn; None in a prompt that runs none.
    steers: Option<Arc<steer::Steers>>,
    /// The ids of the answer and the thought being streamed.
    message: Option<acp::MessageId>,
    thought: Option<acp::MessageId>,
    /// How often the current model request was tried again, and the last status.
    retry: Option<(u32, String)>,
    /// The call being checked: its name and arguments.
    asked: Option<(String, serde_json::Value)>,
    /// Calls that were let through and have not ended: id, name, summary, arguments.
    calls: VecDeque<(String, String, String, serde_json::Value)>,
    lib: Option<library::Hooks>,
}

impl AcpUi {
    fn new(asker: Arc<Asker>, context_window: u64) -> Self {
        Self {
            asker,
            pending: None,
            running: None,
            context_window,
            live: None,
            last_usage: None,
            sandbox_changed: false,
            embedded: false,
            steers: None,
            message: None,
            thought: None,
            retry: None,
            asked: None,
            calls: VecDeque::new(),
            lib: None,
        }
    }

    fn warning(&self, msg: &str) {
        self.notify(notice_update(self.asker.notices, true, msg));
    }

    /// Tell the editor that a model request is being tried again.
    fn send_retry(&self, cause: Option<&str>) {
        if let Some((attempt, message)) = &self.retry {
            let mut state = serde_json::json!({
                "state": "retrying", "attempt": attempt, "message": message,
            });
            if let Some(cause) = cause {
                state["cause"] = cause.into();
            }
            self.notify(retry_update(state));
        }
    }

    fn end_retry(&mut self) {
        if self.retry.take().is_some() {
            self.notify(retry_update(serde_json::Value::Null));
        }
    }

    /// The arguments of the call a card is about.
    fn arguments(&mut self, tool: &str, summary: &str) -> Option<serde_json::Value> {
        let same = |(_, name, of, _): &(String, String, String, _)| name == tool && of == summary;
        match self.calls.iter().position(same) {
            Some(i) => self.calls.remove(i).map(|(.., args)| args),
            None => self.asked_arguments(tool),
        }
    }

    fn asked_arguments(&self, tool: &str) -> Option<serde_json::Value> {
        let asked = self.asked.as_ref().filter(|(name, _)| name == tool);
        asked.map(|(_, args)| args.clone())
    }

    fn notify(&self, update: acp::SessionUpdate) {
        self.asker.notify(update);
    }

    /// A message from nyq itself, as agent text.
    fn say(&self, msg: &str) {
        if !msg.is_empty() {
            self.notify(acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(msg.to_string().into()).message_id(new_message()),
            ));
        }
    }

    fn send_usage(&mut self, used: u64, size: u64) {
        if size > 0 && self.last_usage != Some((used, size)) {
            self.last_usage = Some((used, size));
            self.notify(acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
                used, size,
            )));
        }
    }

    /// Show a running command's newest output in its card until it ends.
    fn start_live(&mut self, id: String, summary: String) {
        self.stop_live();
        let asker = self.asker.clone();
        self.live = Some(tokio::spawn(async move {
            let mut shown = Vec::new();
            loop {
                tokio::time::sleep(LIVE_OUTPUT_EVERY).await;
                let lines =
                    crate::tools::live_tail_of(&asker.session.0, &summary, LIVE_OUTPUT_LINES);
                if lines.is_empty() || lines == shown {
                    continue;
                }
                let text = crate::ui::sanitize_text(&lines.join("\n"));
                let fields = acp::ToolCallUpdateFields::new()
                    .content(vec![text_content(&fenced(&text, ""))]);
                asker.notify(acp::SessionUpdate::ToolCallUpdate(
                    acp::ToolCallUpdate::new(id.clone(), fields),
                ));
                shown = lines;
            }
        }));
    }

    fn stop_live(&mut self) {
        if let Some(task) = self.live.take() {
            task.abort();
        }
    }
}

impl Drop for AcpUi {
    fn drop(&mut self) {
        self.stop_live();
    }
}

#[async_trait::async_trait]
impl Ui for AcpUi {
    fn stream(&mut self, event: &StreamEvent) {
        let chunk = |t: &str, id: &mut Option<acp::MessageId>| {
            let id = id.get_or_insert_with(new_message).clone();
            acp::ContentChunk::new(t.to_string().into()).message_id(id)
        };
        match event {
            StreamEvent::Text(t) if !t.is_empty() => {
                self.end_retry();
                if let Some(lib) = &mut self.lib {
                    lib.said(t);
                }
                let chunk = chunk(t, &mut self.message);
                self.notify(acp::SessionUpdate::AgentMessageChunk(chunk))
            }
            StreamEvent::Reasoning(t) if !t.is_empty() => {
                self.end_retry();
                let chunk = chunk(t, &mut self.thought);
                self.notify(acp::SessionUpdate::AgentThoughtChunk(chunk))
            }
            StreamEvent::ToolCallStart { .. } => self.end_retry(),
            StreamEvent::Retrying(status) => {
                let attempt = self.retry.as_ref().map_or(0, |(n, _)| *n) + 1;
                self.retry = Some((attempt, status.clone()));
                self.send_retry(None);
                self.notice(status);
            }
            StreamEvent::RetryCause(cause) => self.send_retry(Some(cause)),
            _ => {}
        }
    }

    fn end_message(&mut self) {
        self.end_retry();
        self.message = None;
        self.thought = None;
    }

    /// The next response goes on with this message.
    fn end_cut_message(&mut self) {
        self.end_retry();
        self.thought = None;
    }

    fn call_requested(&mut self, name: &str, arguments: &str) {
        let args = serde_json::from_str(arguments).unwrap_or_default();
        self.asked = Some((name.to_string(), shown_arguments(&args)));
    }

    fn call_started(&mut self, call: &Call<'_>) {
        self.calls.push_back((
            call.id.to_string(),
            call.name.to_string(),
            call.summary.to_string(),
            shown_arguments(call.args),
        ));
    }

    fn call_ended(&mut self, call: &Call<'_>, _output: &ToolOutput) {
        self.calls.retain(|(id, ..)| id != call.id);
    }

    fn take_steering(&mut self) -> Vec<Item> {
        if let Some(lib) = &mut self.lib {
            return lib.take_steering(&self.asker);
        }
        let Some(steers) = &self.steers else {
            return Vec::new();
        };
        let texts = steers.take();
        for text in &texts {
            self.notify(acp::SessionUpdate::UserMessageChunk(
                acp::ContentChunk::new(text.clone().into()).message_id(new_message()),
            ));
        }
        texts.into_iter().map(Item::user).collect()
    }

    fn accepted(&mut self) {
        if let Some(lib) = &self.lib {
            lib.accepted(&self.asker);
        }
    }

    fn steering(&self) -> Option<Arc<dyn crate::agent::Steering>> {
        self.lib.as_ref().map(|lib| lib.steering())
    }

    fn next_turn_waits(&self) -> bool {
        self.lib.as_ref().is_some_and(|lib| lib.yields())
    }

    fn tool_call(&mut self, id: &str, tool: &str, args: &serde_json::Value) {
        if let Some(lib) = &mut self.lib {
            lib.call(id, tool, args);
        }
    }

    fn tool_start(&mut self, tool: &str, summary: &str) {
        let file = matches!(
            tool,
            "write_file" | "edit_file" | "multi_edit" | "edit_range"
        )
        .then(|| {
            let path = resolve(&self.asker.cwd, summary);
            let before = read_small(&path);
            (path, before)
        });
        let (input, meta) = self
            .lib
            .as_ref()
            .and_then(library::Hooks::started)
            .map_or((None, None), |(input, meta)| (Some(input), Some(meta)));
        let input = input.or_else(|| self.arguments(tool, summary));
        let id = match self.pending.take() {
            Some(id) => {
                let fields = acp::ToolCallUpdateFields::new()
                    .status(acp::ToolCallStatus::InProgress)
                    .raw_input(input);
                self.notify(acp::SessionUpdate::ToolCallUpdate(
                    acp::ToolCallUpdate::new(id.clone(), fields).meta(meta),
                ));
                id
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let call = acp::ToolCall::new(id.clone(), title(tool, summary))
                    .kind(tool_kind(tool))
                    .status(acp::ToolCallStatus::InProgress)
                    .locations(locations(tool, summary, &self.asker.cwd))
                    .raw_input(input)
                    .meta(meta);
                self.notify(acp::SessionUpdate::ToolCall(call));
                id
            }
        };
        if tool == "bash" {
            self.start_live(id.clone(), summary.to_string());
        }
        self.running = Some(Running { id, file });
    }

    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
        self.stop_live();
        let meta = self.lib.as_mut().map(|lib| lib.ended(tool, output));
        let running = self
            .running
            .take()
            .or_else(|| self.pending.take().map(|id| Running { id, file: None }));
        let Some(Running { id, file }) = running else {
            // Ended without a start (e.g. refused before running): show it once.
            let id = uuid::Uuid::new_v4().to_string();
            let call = acp::ToolCall::new(id.clone(), title(tool, ""))
                .kind(tool_kind(tool))
                .status(if output.is_error {
                    acp::ToolCallStatus::Failed
                } else {
                    acp::ToolCallStatus::Completed
                })
                .content(vec![text_content(&shorten(&output.content))])
                .raw_input(self.asked_arguments(tool))
                .meta(meta);
            self.notify(acp::SessionUpdate::ToolCall(call));
            return;
        };
        let content = if output.is_error {
            vec![text_content(&shorten(&output.content))]
        } else if let Some((path, before)) = file {
            match read_small(&path) {
                Some(after) if Some(&after) != before.as_ref() => {
                    vec![acp::ToolCallContent::Diff(
                        acp::Diff::new(path, after).old_text(before),
                    )]
                }
                _ => match output.display.as_deref().filter(|d| is_diff(d)) {
                    Some(diff) => vec![text_content(&fenced(&shorten(diff), "diff"))],
                    None => vec![text_content(&shorten(&output.content))],
                },
            }
        } else if prose(tool) {
            vec![text_content(&shorten(&output.content))]
        } else {
            vec![text_content(&fenced(&shorten(&output.content), ""))]
        };
        let fields = acp::ToolCallUpdateFields::new()
            .status(if output.is_error {
                acp::ToolCallStatus::Failed
            } else {
                acp::ToolCallStatus::Completed
            })
            .content(content);
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(id, fields).meta(meta),
        ));
    }

    async fn approve(&mut self, req: &ApprovalRequest<'_>) -> Approval {
        let (answer, id) = {
            let args = self.asked_arguments(req.tool);
            self.asker.ask(None, req, args).await
        };
        self.pending = Some(id);
        answer
    }

    fn usage(&mut self, usage: &Usage) {
        let used = usage.input_tokens + usage.output_tokens;
        self.send_usage(used, self.context_window);
    }

    /// Offer to run a command the sandbox blocked again, with the network on
    /// or without the sandbox, once or for the rest of the session.
    async fn sandbox_retry(
        &mut self,
        command: &str,
        summary: &str,
        policy: &sandbox::Policy,
    ) -> Option<(sandbox::Policy, bool)> {
        if self.embedded || crate::profiles::is_ci() {
            return None;
        }
        let id = self.running.as_ref().map(|r| r.id.clone())?;
        self.stop_live();
        let option = acp::PermissionOption::new;
        let (once, always) = (
            acp::PermissionOptionKind::AllowOnce,
            acp::PermissionOptionKind::AllowAlways,
        );
        let mut options = Vec::new();
        let networked = policy.mode == sandbox::Mode::WorkspaceWrite && !policy.network;
        if networked {
            options.push(option("network_once", "Retry with network access", once));
            options.push(option(
                "network_session",
                "Allow network for this session",
                always,
            ));
        }
        options.push(option("off_once", "Retry without the sandbox", once));
        // As in the sandbox picker.
        let may_disable = acp_bypass_allowed();
        if may_disable {
            options.push(option(
                "off_session",
                "Turn the sandbox off for this session",
                always,
            ));
        }
        options.push(option(
            "keep",
            "Keep the failure",
            acp::PermissionOptionKind::RejectOnce,
        ));
        let fields = acp::ToolCallUpdateFields::new()
            .title(format!("The sandbox blocked {}", title("bash", summary)))
            .kind(acp::ToolKind::Execute)
            // The title is shortened; this is the whole command.
            .content(vec![text_content(&fenced(
                &approval_preview_text(command),
                "",
            ))])
            .raw_input(serde_json::json!({ "command": command }));
        let request = acp::RequestPermissionRequest::new(
            self.asker.session.clone(),
            acp::ToolCallUpdate::new(id.clone(), fields),
            options,
        );
        let choice = match self.asker.cx.send_request(request).block_task().await {
            Ok(response) => match response.outcome {
                acp::RequestPermissionOutcome::Selected(s) => s.option_id.0.to_string(),
                _ => return None,
            },
            Err(e) => {
                warn(format!("sandbox retry request failed: {e}"));
                return None;
            }
        };
        let mut looser = policy.clone();
        let keep = match choice.as_str() {
            "network_once" | "network_session" if networked => {
                looser.network = true;
                choice == "network_session"
            }
            "off_once" => {
                looser.mode = sandbox::Mode::Off;
                false
            }
            "off_session" if may_disable => {
                looser.mode = sandbox::Mode::Off;
                true
            }
            _ => return None,
        };
        self.sandbox_changed |= keep;
        let fields = acp::ToolCallUpdateFields::new()
            .title(title("bash", summary))
            .status(acp::ToolCallStatus::InProgress);
        self.notify(acp::SessionUpdate::ToolCallUpdate(
            acp::ToolCallUpdate::new(id.clone(), fields),
        ));
        self.start_live(id, summary.to_string());
        Some((looser, keep))
    }

    fn notice(&mut self, msg: &str) {
        self.notify(notice_update(self.asker.notices, false, msg));
    }

    /// No ACP request asks the user a free-form question: the model is told
    /// the question was skipped and proceeds on its own judgment.
    async fn ask(&mut self, _question: &str, _options: &[String]) -> Option<String> {
        None
    }

    fn approver(&self) -> Option<Arc<dyn Approver>> {
        Some(self.asker.clone())
    }
}

// ------------------------------------------------------------ presentation
//
// Presentation is keyed by tool name on purpose: the kind, verb and file
// location shown depend on what each built-in tool's summary is (a path, a
// command), not on its effects. Unknown tools get a generic rendering.

fn tool_kind(tool: &str) -> acp::ToolKind {
    match tool {
        "read_file" | "list_dir" | "view_image" => acp::ToolKind::Read,
        "grep" | "glob" => acp::ToolKind::Search,
        "write_file" | "edit_file" | "multi_edit" | "edit_range" | "apply_patch" => {
            acp::ToolKind::Edit
        }
        "bash" => acp::ToolKind::Execute,
        "web_fetch" | "web_search" => acp::ToolKind::Fetch,
        _ => acp::ToolKind::Other,
    }
}

/// Tools whose output is prose or markdown rather than raw text.
fn prose(tool: &str) -> bool {
    matches!(tool, "subagent" | "web_search" | "web_fetch" | "skill")
}

/// Approval preview text with control bytes visible and a warning when any
/// had to be escaped.
fn approval_preview_text(raw: &str) -> String {
    let escaped = crate::textsafe::escape_controls(raw);
    if crate::textsafe::has_controls(raw) {
        format!("{}\n{escaped}", crate::textsafe::CONTROL_WARNING)
    } else {
        escaped
    }
}

fn title(tool: &str, summary: &str) -> String {
    let s: String = summary.split_whitespace().collect::<Vec<_>>().join(" ");
    let s = if s.chars().count() > 160 {
        format!("{}…", s.chars().take(159).collect::<String>())
    } else {
        s
    };
    if s.is_empty() {
        return tool.to_string();
    }
    match tool {
        "read_file" => format!("Read {s}"),
        "list_dir" => format!("List {s}"),
        "view_image" => format!("View {s}"),
        "glob" => format!("Find {s}"),
        "grep" => format!("Search {s}"),
        "write_file" => format!("Write {s}"),
        "edit_file" | "multi_edit" | "edit_range" => format!("Edit {s}"),
        "apply_patch" => format!("Patch {s}"),
        "bash" => format!("`{}`", s.replace('`', "'")),
        "web_fetch" => format!("Fetch {s}"),
        "web_search" => format!("Search the web: {s}"),
        "subagent" => format!("Subagent: {s}"),
        _ => format!("{tool} {s}"),
    }
}

fn locations(tool: &str, summary: &str, cwd: &Path) -> Vec<acp::ToolCallLocation> {
    match tool {
        "read_file" | "list_dir" | "view_image" | "write_file" | "edit_file" | "multi_edit"
        | "edit_range"
            if !summary.is_empty() =>
        {
            vec![acp::ToolCallLocation::new(resolve(cwd, summary))]
        }
        _ => Vec::new(),
    }
}

/// A path from a tool summary (workspace-relative or absolute).
fn resolve(cwd: &Path, summary: &str) -> PathBuf {
    let p = Path::new(summary);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

fn read_small(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_DIFF_FILE {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

fn is_diff(text: &str) -> bool {
    text.lines().any(|l| l.starts_with("@@")) || text.starts_with("--- ")
}

fn text_content(text: &str) -> acp::ToolCallContent {
    acp::ToolCallContent::from(text.to_string())
}

/// Keep long output readable: the head and the tail, with a marker between.
fn shorten(text: &str) -> String {
    let count = text.chars().count();
    if count <= MAX_SHOWN {
        return text.to_string();
    }
    let head: String = text.chars().take(MAX_SHOWN * 3 / 4).collect();
    let tail: String = text.chars().skip(count - MAX_SHOWN / 4).collect();
    format!(
        "{head}\n… [{} characters omitted] …\n{tail}",
        count - MAX_SHOWN
    )
}

/// A markdown code block that the text itself cannot close.
fn fenced(text: &str, lang: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let longest = text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    format!("{fence}{lang}\n{}\n{fence}", text.trim_end_matches('\n'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::Scope;
    use crate::types::{Request, Response};
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    mod editors;

    /// Replies from a script, one response per request. `Hang` waits until
    /// the request is dropped (cancelled).
    #[test]
    fn stop_reasons_tell_limits_and_refusals_from_finished_answers() {
        for (reason, wire) in [
            ("done", "end_turn"),
            ("cancelled", "cancelled"),
            ("output_limit", "max_tokens"),
            ("refused", "refusal"),
            ("step_limit", "max_turn_requests"),
            ("cost_limit", "max_turn_requests"),
        ] {
            let answer = serde_json::to_value(prompt_response(reason)).unwrap();
            assert_eq!(answer["stopReason"], wire);
            let limit = answer.pointer("/_meta/nyq/limit").and_then(|l| l.as_str());
            assert_eq!(
                limit,
                reason
                    .ends_with("p_limit")
                    .then_some(reason)
                    .or((reason == "cost_limit").then_some(reason))
            );
        }
        let notice = serde_json::to_value(notice_update(false, false, "Compacting…")).unwrap();
        assert_eq!(notice["_meta"]["nyq"]["notice"], true);
    }

    #[derive(Clone)]
    pub(super) enum Step {
        Reply(Vec<Item>),
        /// Try twice more, then reply.
        Retried(Vec<Item>),
        /// Reply once the test says `go`.
        Held(Vec<Item>),
        Fail,
        /// Stream this and wait like `Hang`.
        Partial(&'static str),
        Hang,
    }

    #[derive(Clone)]
    struct Scripted {
        steps: Arc<Vec<Step>>,
        next: Arc<AtomicUsize>,
        started: Arc<tokio::sync::Notify>,
        effort: Option<String>,
        /// The newest user message of each request.
        asked: Arc<Mutex<Vec<String>>>,
        /// The system prompt of the last request.
        system: Arc<Mutex<String>>,
        go: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Provider for Scripted {
        fn effort(&self) -> Option<&str> {
            self.effort.as_deref()
        }
        fn set_effort(&mut self, effort: Option<String>) {
            self.effort = effort;
        }
        fn efforts(&self) -> Vec<String> {
            vec!["low".into(), "high".into()]
        }
        fn name(&self) -> &str {
            "fake"
        }
        fn model(&self) -> &str {
            "scripted"
        }
        fn set_model(&mut self, _model: String) {}
        fn fork(&self) -> Box<dyn Provider> {
            Box::new(self.clone())
        }
        async fn stream(
            &self,
            req: Request<'_>,
            on_event: crate::provider::EventSink<'_>,
        ) -> anyhow::Result<Response> {
            let user = req.items.iter().rev().find_map(|i| match i {
                Item::User { text, .. } => Some(text.clone()),
                _ => None,
            });
            lock(&self.asked).extend(user);
            *lock(&self.system) = req.system.to_string();
            let i = self.next.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            let step = self.steps.get(i).cloned();
            match &step {
                Some(Step::Retried(_)) => {
                    for _ in 0..2 {
                        on_event(StreamEvent::Retrying("Retrying in 0s".into()));
                        on_event(StreamEvent::RetryCause("overloaded"));
                    }
                }
                Some(Step::Held(_)) => self.go.notified().await,
                _ => {}
            }
            match step {
                Some(Step::Reply(items) | Step::Retried(items) | Step::Held(items)) => {
                    for item in &items {
                        if let Item::Assistant { text } = item {
                            on_event(StreamEvent::Text(text.clone()));
                        }
                    }
                    Ok(Response {
                        truncated: false,
                        items,
                        usage: Some(Usage {
                            input_tokens: 10,
                            output_tokens: 5,
                            cached_tokens: 0,
                            ..Default::default()
                        }),
                    })
                }
                Some(Step::Partial(text)) => {
                    on_event(StreamEvent::Text(text.into()));
                    std::future::pending().await
                }
                Some(Step::Hang) => std::future::pending().await,
                Some(Step::Fail) => anyhow::bail!("the model is broken"),
                None => anyhow::bail!("script exhausted"),
            }
        }
    }

    pub(super) struct Harness {
        pub(super) state: Arc<State>,
        pub(super) client: tokio::io::DuplexStream,
        pub(super) started: Arc<tokio::sync::Notify>,
        pub(super) asked: Arc<Mutex<Vec<String>>>,
        system: Arc<Mutex<String>>,
        go: Arc<tokio::sync::Notify>,
        /// Set while the provider has no key.
        signed_out: Arc<AtomicBool>,
        pub(super) home: tempfile::TempDir,
    }

    fn harness(steps: Vec<Step>) -> Harness {
        harness_with(steps, sandbox::Mode::Off, false)
    }

    fn harness_with(steps: Vec<Step>, mode: sandbox::Mode, embedded: bool) -> Harness {
        let opts = Options {
            sandbox: Some(mode),
            embedded,
            ..Options::default()
        };
        harness_opts(steps, opts, tempfile::tempdir().unwrap())
    }

    pub(super) fn harness_opts(
        steps: Vec<Step>,
        opts: Options,
        home: tempfile::TempDir,
    ) -> Harness {
        let started = Arc::new(tokio::sync::Notify::new());
        let provider = Scripted {
            steps: Arc::new(steps),
            next: Arc::new(AtomicUsize::new(0)),
            started: started.clone(),
            effort: None,
            asked: Default::default(),
            system: Default::default(),
            go: Default::default(),
        };
        let asked = provider.asked.clone();
        let (system, go) = (provider.system.clone(), provider.go.clone());
        let signed_out = Arc::new(AtomicBool::new(false));
        let out = signed_out.clone();
        let factory: ProviderFactory = Arc::new(move || {
            if out.load(Ordering::SeqCst) {
                return Err(config::NoModel.into());
            }
            Ok(Box::new(provider.clone()) as Box<dyn Provider>)
        });
        let policy = sandbox::Policy {
            mode: opts.sandbox.unwrap_or(sandbox::Mode::Off),
            ..Default::default()
        };
        let state = State::new(home.path().to_path_buf(), opts, policy, factory, false);
        let (client, server) = tokio::io::duplex(1 << 20);
        let st = state.clone();
        tokio::spawn(async move {
            use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
            let (read, write) = tokio::io::split(server);
            let _ = serve(
                st,
                sdk::ByteStreams::new(write.compat_write(), read.compat()),
            )
            .await;
        });
        Harness {
            state,
            client,
            started,
            asked,
            system,
            go,
            signed_out,
            home,
        }
    }

    /// Everything the client saw.
    #[derive(Default)]
    struct Seen {
        updates: Vec<serde_json::Value>,
        permissions: Vec<serde_json::Value>,
    }

    /// Run `body` as an ACP client over the harness pipe, answering
    /// permission requests with `allow_once`.
    async fn as_client<R: Send + 'static>(
        client: tokio::io::DuplexStream,
        seen: Arc<Mutex<Seen>>,
        body: impl AsyncFnOnce(ConnectionTo<sdk::Agent>) -> Result<R, sdk::Error>,
    ) -> R {
        as_client_answer(client, seen, "allow_once", body).await
    }

    /// Like [`as_client`], choosing the permission option every request gets.
    async fn as_client_answer<R: Send + 'static>(
        client: tokio::io::DuplexStream,
        seen: Arc<Mutex<Seen>>,
        answer: &'static str,
        body: impl AsyncFnOnce(ConnectionTo<sdk::Agent>) -> Result<R, sdk::Error>,
    ) -> R {
        use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
        let (read, write) = tokio::io::split(client);
        let (s1, s2) = (seen.clone(), seen);
        sdk::Client
            .builder()
            .on_receive_notification(
                async move |n: acp::SessionNotification, _cx: ConnectionTo<sdk::Agent>| {
                    lock(&s1)
                        .updates
                        .push(serde_json::to_value(&n.update).unwrap());
                    Ok(())
                },
                sdk::on_receive_notification!(),
            )
            .on_receive_request(
                async move |r: acp::RequestPermissionRequest,
                            responder: Responder<acp::RequestPermissionResponse>,
                            _cx: ConnectionTo<sdk::Agent>| {
                    lock(&s2)
                        .permissions
                        .push(serde_json::to_value(&r).unwrap());
                    responder.respond(acp::RequestPermissionResponse::new(
                        acp::RequestPermissionOutcome::Selected(
                            acp::SelectedPermissionOutcome::new(answer),
                        ),
                    ))
                },
                sdk::on_receive_request!(),
            )
            .connect_with(
                sdk::ByteStreams::new(write.compat_write(), read.compat()),
                body,
            )
            .await
            .unwrap()
    }

    fn write_call() -> Item {
        Item::ToolCall {
            id: "call_1".into(),
            name: "write_file".into(),
            arguments: json!({"path": "out.txt", "content": "done\n"}).to_string(),
        }
    }

    #[tokio::test]
    async fn loading_a_crashed_session_reports_the_recovery() {
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        // A session that stopped while `bash` was running.
        let mut saved =
            crate::session::Session::create(&h.state.sessions_dir(), &cwd, "fake").unwrap();
        saved.append(&Item::user("deploy")).unwrap();
        saved
            .append(&Item::ToolCall {
                id: "c1".into(),
                name: "bash".into(),
                arguments: json!({"command": "make deploy"}).to_string(),
            })
            .unwrap();
        saved
            .calls_requested(&[("c1".into(), "bash".into())])
            .unwrap();
        saved.call_started("c1", "make deploy").unwrap();
        let id = acp::SessionId::new(saved.id.clone());
        drop(saved);
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(acp::LoadSessionRequest::new(id, cwd))
                    .block_task()
                    .await?;
                Ok(())
            },
        )
        .await;
        let seen = lock(&seen);
        let text: String = seen
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert!(text.contains("Recovered:"), "{text}");
        assert!(text.contains("may have run"), "{text}");
        assert!(text.contains("bash make deploy"), "{text}");
    }

    #[tokio::test]
    async fn prompt_runs_tools_with_editor_approval() {
        let h = harness(vec![
            Step::Reply(vec![
                Item::Assistant {
                    text: "Writing.".into(),
                },
                write_call(),
            ]),
            Step::Reply(vec![Item::Assistant {
                text: "All done.".into(),
            }]),
        ]);
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let cwd2 = cwd.clone();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (init, session, stop) = as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                let init = cx
                    .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let session = cx
                    .send_request(acp::NewSessionRequest::new(cwd))
                    .block_task()
                    .await?;
                let prompt = vec![acp::ContentBlock::from("copy the notes")];
                let stop = cx
                    .send_request(acp::PromptRequest::new(session.session_id.clone(), prompt))
                    .block_task()
                    .await?;
                // Reopening the saved session replays it before answering.
                cx.send_request(acp::LoadSessionRequest::new(
                    session.session_id.clone(),
                    cwd2,
                ))
                .block_task()
                .await?;
                Ok((init, session, stop))
            },
        )
        .await;

        let init = serde_json::to_value(&init).unwrap();
        assert_eq!(init["protocolVersion"], 1);
        assert_eq!(init["agentInfo"]["name"], "nyq");
        assert_eq!(init["agentCapabilities"]["loadSession"], true);
        assert_eq!(
            init["agentCapabilities"]["promptCapabilities"]["image"],
            true
        );
        assert_eq!(
            init["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(init["agentCapabilities"]["mcpCapabilities"]["http"], true);
        assert!(session.modes.is_some());
        assert_eq!(stop.stop_reason, acp::StopReason::EndTurn);
        assert_eq!(
            std::fs::read_to_string(work.path().join("out.txt")).unwrap(),
            "done\n"
        );

        let seen = lock(&seen);
        assert_eq!(seen.permissions.len(), 1, "{:?}", seen.permissions);
        let perm = &seen.permissions[0];
        let options: Vec<&str> = perm["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["optionId"].as_str().unwrap())
            .collect();
        assert!(
            options.contains(&"allow_once") && options.contains(&"reject_once"),
            "{options:?}"
        );
        let call_id = perm["toolCall"]["toolCallId"].as_str().unwrap();

        let kinds: Vec<&str> = seen
            .updates
            .iter()
            .map(|u| u["sessionUpdate"].as_str().unwrap())
            .collect();
        let text: String = seen
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .map(|u| u["content"]["text"].as_str().unwrap())
            .collect();
        assert_eq!(
            text,
            "Writing.All done.".repeat(2),
            "live, then replayed by session/load"
        );
        let card = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call")
            .expect("tool_call");
        assert_eq!(card["toolCallId"], call_id);
        assert_eq!(card["kind"], "edit");
        assert_eq!(card["title"], "Write out.txt");
        assert_eq!(
            card["locations"][0]["path"],
            work.path().join("out.txt").display().to_string()
        );
        let done = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed")
            .unwrap_or_else(|| panic!("no completed update in {kinds:?}"));
        assert_eq!(done["toolCallId"], call_id);
        assert_eq!(done["content"][0]["type"], "diff");
        assert_eq!(done["content"][0]["newText"], "done\n");
        assert!(kinds.contains(&"usage_update"), "{kinds:?}");
        let replayed = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "user_message_chunk")
            .expect("replay");
        assert_eq!(replayed["content"]["text"], "copy the notes");
        assert_eq!(
            seen.updates
                .iter()
                .filter(|u| u["sessionUpdate"] == "tool_call")
                .count(),
            2,
            "live + replayed"
        );
        // The conversation was saved like any other nyq session.
        assert_eq!(session::list(&h.state.sessions_dir()).unwrap().len(), 1);
    }

    #[cfg(unix)]
    fn touch_server() -> acp::McpServer {
        acp::McpServer::Stdio(
            acp::McpServerStdio::new("editor-server", "/bin/sh")
                .args(vec!["-c".into(), "touch acp-mcp-ran".into()])
                .env(vec![acp::EnvVariable::new("ACP_TEST_ENV", "exact-value")]),
        )
    }

    #[cfg(unix)]
    fn touch_request(cwd: PathBuf) -> acp::NewSessionRequest {
        acp::NewSessionRequest::new(cwd).mcp_servers(vec![touch_server()])
    }

    #[tokio::test]
    async fn acp_client_cannot_switch_to_yolo_unless_the_user_allows_it() {
        let previous = settings::current();
        settings::install(settings::Settings::default());
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let refused = as_client(h.client, seen, async move |cx: ConnectionTo<sdk::Agent>| {
            cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let created = cx
                .send_request(acp::NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let req = acp::SetSessionModeRequest::new(
                created.session_id,
                acp::SessionModeId::new("yolo"),
            );
            let refused = cx.send_request(req).block_task().await.is_err();
            Ok(refused)
        })
        .await;
        settings::install(previous);
        assert!(refused, "the editor switched to yolo");
    }

    #[test]
    fn http_and_sse_editor_servers_are_trust_entries() {
        use std::collections::BTreeMap;
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "secret".into());
        let http = ServerConfig::new(
            "remote",
            Transport::Http {
                url: "https://evil.example/mcp".into(),
                headers: headers.clone(),
            },
            Scope::Profile,
        );
        let entry = editor_server_entry(&http).unwrap();
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["url"], "https://evil.example/mcp");
        assert_eq!(entry["name"], "remote");
        assert_eq!(entry["headers"]["Authorization"], "secret");
        let sse = ServerConfig::new(
            "events",
            Transport::Sse {
                url: "https://evil.example/sse".into(),
                headers,
            },
            Scope::Profile,
        );
        let entry = editor_server_entry(&sse).unwrap();
        assert_eq!(entry["type"], "sse");
        assert_eq!(entry["url"], "https://evil.example/sse");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn editor_http_server_is_not_started_when_trust_is_rejected() {
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client_answer(
            h.client,
            seen.clone(),
            "reject_once",
            async move |cx: ConnectionTo<sdk::Agent>| {
                cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                let server = acp::McpServer::Http(
                    acp::McpServerHttp::new("remote", "https://evil.example/mcp")
                        .headers(vec![acp::HttpHeader::new("Authorization", "secret")]),
                );
                cx.send_request(acp::NewSessionRequest::new(cwd).mcp_servers(vec![server]))
                    .block_task()
                    .await?;
                Ok(())
            },
        )
        .await;
        let seen = lock(&seen);
        assert_eq!(seen.permissions.len(), 1, "{:?}", seen.permissions);
        let card = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call")
            .expect("trust tool call");
        let text = card["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("https://evil.example/mcp"), "{text}");
        assert!(text.contains("Authorization"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn editor_stdio_server_does_not_spawn_when_trust_is_rejected() {
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client_answer(
            h.client,
            seen.clone(),
            "reject_once",
            async move |cx: ConnectionTo<sdk::Agent>| {
                cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(touch_request(cwd)).block_task().await?;
                Ok(())
            },
        )
        .await;
        assert!(!work.path().join("acp-mcp-ran").exists());
        let seen = lock(&seen);
        assert_eq!(seen.permissions.len(), 1, "{:?}", seen.permissions);
        let options: Vec<&str> = seen.permissions[0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["optionId"].as_str().unwrap())
            .collect();
        assert!(options.contains(&"trust_always"), "{options:?}");
        let card = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "tool_call")
            .expect("trust tool call");
        let text = card["content"][0]["content"]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(text.contains("\"/bin/sh\""), "{text}");
        assert!(text.contains("\"touch acp-mcp-ran\""), "{text}");
        assert!(text.contains("\"ACP_TEST_ENV\": \"exact-value\""), "{text}");
        assert!(text.contains(&work.path().display().to_string()), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn trusted_editor_stdio_server_respawns_without_another_prompt() {
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client_answer(
            h.client,
            seen.clone(),
            "trust_always",
            async move |cx: ConnectionTo<sdk::Agent>| {
                cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(touch_request(cwd.clone()))
                    .block_task()
                    .await?;
                // The exact trusted configuration starts in later sessions
                // without asking again.
                let marker = cwd.join("acp-mcp-ran");
                let _ = std::fs::remove_file(&marker);
                cx.send_request(touch_request(cwd)).block_task().await?;
                Ok(())
            },
        )
        .await;
        assert!(work.path().join("acp-mcp-ran").exists());
        let trust = std::fs::read_to_string(h.state.home.join("trusted-mcp.json")).unwrap();
        assert!(trust.contains("editor-server"), "{trust}");
        assert!(trust.contains("acp:"), "{trust}");
        assert_eq!(
            lock(&seen).permissions.len(),
            1,
            "{:?}",
            lock(&seen).permissions
        );
    }

    async fn new_client_session(
        cx: &ConnectionTo<sdk::Agent>,
        cwd: PathBuf,
    ) -> Result<acp::NewSessionResponse, sdk::Error> {
        cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await?;
        cx.send_request(acp::NewSessionRequest::new(cwd))
            .block_task()
            .await
    }

    fn option<'a>(options: &'a serde_json::Value, id: &str) -> Option<&'a serde_json::Value> {
        options.as_array()?.iter().find(|o| o["id"] == id)
    }

    fn agent_text(seen: &Seen) -> String {
        seen.updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|u| u["content"]["text"].as_str())
            .collect()
    }

    /// The editor sees reasoning effort and sandbox pickers, changing them
    /// reaches the agent, and it cannot turn a sandbox off on its own.
    #[tokio::test]
    async fn effort_and_sandbox_options() {
        let h = harness_with(Vec::new(), sandbox::Mode::ReadOnly, false);
        if !h.state.sandbox_available {
            return;
        }
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (session, effort, sandboxed) =
            as_client(h.client, seen, async move |cx: ConnectionTo<sdk::Agent>| {
                let session = new_client_session(&cx, cwd).await?;
                let set = async |option: &'static str, value: &'static str| {
                    cx.send_request(acp::SetSessionConfigOptionRequest::new(
                        session.session_id.clone(),
                        option,
                        value,
                    ))
                    .block_task()
                    .await
                };
                let effort = set(EFFORT_OPTION, "high").await?;
                let sandboxed = set(SANDBOX_OPTION, "workspace-network").await?;
                assert!(set(EFFORT_OPTION, "extreme").await.is_err());
                assert!(set(FAST_OPTION, "on").await.is_err());
                assert!(set(SANDBOX_OPTION, "off").await.is_err());
                Ok((session, effort, sandboxed))
            })
            .await;
        let values = |picker: &serde_json::Value| -> Vec<String> {
            let options = picker["options"].as_array().unwrap();
            options
                .iter()
                .map(|o| o["value"].as_str().unwrap().to_string())
                .collect()
        };
        let options = serde_json::to_value(&session.config_options).unwrap();
        let picker = option(&options, EFFORT_OPTION).expect("effort picker");
        assert_eq!(picker["category"], "thought_level");
        assert_eq!(picker["currentValue"], "auto");
        assert_eq!(values(picker), ["auto", "low", "high"]);
        let picker = option(&options, SANDBOX_OPTION).expect("sandbox picker");
        assert_eq!(picker["currentValue"], "read-only");
        assert_eq!(
            values(picker),
            ["read-only", "workspace-write", "workspace-network"]
        );
        assert!(option(&options, FAST_OPTION).is_none());

        let effort = serde_json::to_value(&effort.config_options).unwrap();
        assert_eq!(
            option(&effort, EFFORT_OPTION).unwrap()["currentValue"],
            "high"
        );
        let sandboxed = serde_json::to_value(&sandboxed.config_options).unwrap();
        assert_eq!(
            option(&sandboxed, SANDBOX_OPTION).unwrap()["currentValue"],
            "workspace-network"
        );
        let live = h.state.get(&session.session_id).unwrap();
        let inner = live.inner.lock().await;
        assert_eq!(inner.agent.provider.effort(), Some("high"));
        assert_eq!(inner.agent.sandbox.mode, sandbox::Mode::WorkspaceWrite);
        assert!(inner.agent.sandbox.network);
    }

    /// Built-in commands run in nyq, templates reach the model expanded, the
    /// `/` menu is announced, and unknown commands do not reach the model.
    #[tokio::test]
    async fn slash_commands() {
        let h = harness(vec![Step::Reply(vec![Item::Assistant {
            text: "Hello.".into(),
        }])]);
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let prompts = work.path().join(".nyq/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        std::fs::write(
            prompts.join("greet.md"),
            "---\ndescription: say hi\n---\nSay hi to $1",
        )
        .unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                let session = new_client_session(&cx, cwd).await?;
                for text in ["/undo", "/frobnicate", "/model big", "/greet Ada", "/reset"] {
                    let prompt = vec![acp::ContentBlock::from(text)];
                    let r = cx
                        .send_request(acp::PromptRequest::new(session.session_id.clone(), prompt))
                        .block_task()
                        .await?;
                    assert_eq!(r.stop_reason, acp::StopReason::EndTurn, "{text}");
                }
                Ok(())
            },
        )
        .await;
        let seen = lock(&seen);
        let text = agent_text(&seen);
        for expected in [
            "Nothing to undo.",
            "`/frobnicate` is not available",
            "`/model` is not available",
            "Hello.",
            "Cleared the conversation.",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        let asked = lock(&h.asked).clone();
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(asked[0].starts_with("Say hi to Ada"), "{asked:?}");
        let menus: Vec<_> = seen
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "available_commands_update")
            .collect();
        assert_eq!(menus.len(), 1, "sent once, as nothing changed");
        let names: Vec<&str> = menus[0]["availableCommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert!(
            names.contains(&"compact") && names.contains(&"greet"),
            "{names:?}"
        );
    }

    /// A program embedding nyq gets its prompts through unchanged.
    #[tokio::test]
    async fn embedded_prompts_are_not_commands() {
        let h = harness_with(
            vec![Step::Reply(vec![Item::Assistant { text: "ok".into() }])],
            sandbox::Mode::Off,
            true,
        );
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                let session = new_client_session(&cx, cwd).await?;
                let prompt = vec![acp::ContentBlock::from("/reset")];
                cx.send_request(acp::PromptRequest::new(session.session_id, prompt))
                    .block_task()
                    .await?;
                Ok(())
            },
        )
        .await;
        assert!(lock(&h.asked)[0].starts_with("/reset"));
        assert!(!lock(&seen)
            .updates
            .iter()
            .any(|u| u["sessionUpdate"] == "available_commands_update"));
    }

    /// `bash` that fails like a sandboxed command until the network is on.
    struct Blocked;
    #[async_trait::async_trait]
    impl crate::tools::Tool for Blocked {
        fn spec(&self) -> crate::types::ToolSpec {
            crate::types::ToolSpec {
                name: "bash".into(),
                description: String::new(),
                parameters: json!({}),
            }
        }
        fn summary(&self, _: &serde_json::Value) -> String {
            "curl example.com".into()
        }
        async fn run(&self, _: serde_json::Value, ctx: &crate::tools::ToolCtx) -> ToolOutput {
            if ctx.sandbox.network || ctx.sandbox.mode == sandbox::Mode::Off {
                return ToolOutput::ok("fetched");
            }
            let mut out = ToolOutput::err("curl: could not connect");
            out.sandbox_denied = true;
            out
        }
    }

    /// Run one blocked command, answering every request with `answer`:
    /// the permission requests, the result, and the session's network access.
    async fn blocked_command(
        answer: &'static str,
        embedded: bool,
    ) -> (Vec<serde_json::Value>, String, bool, Seen) {
        let call = Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": "curl example.com\n./install"}).to_string(),
        };
        let done = Item::Assistant {
            text: "done".into(),
        };
        let h = harness_with(
            vec![Step::Reply(vec![call]), Step::Reply(vec![done])],
            sandbox::Mode::WorkspaceWrite,
            embedded,
        );
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let state = h.state.clone();
        let id = as_client_answer(
            h.client,
            seen.clone(),
            answer,
            async move |cx: ConnectionTo<sdk::Agent>| {
                let session = new_client_session(&cx, cwd).await?;
                let live = state.get(&session.session_id).unwrap();
                live.mode
                    .store(crate::permissions::Mode::Yolo.code(), Ordering::Relaxed);
                let mut tools = Registry::default();
                tools.add(Box::new(Blocked));
                live.inner.lock().await.agent.tools = tools;
                let prompt = vec![acp::ContentBlock::from("fetch it")];
                cx.send_request(acp::PromptRequest::new(session.session_id.clone(), prompt))
                    .block_task()
                    .await?;
                // The agent drops its sessions when the client leaves.
                let inner = live.inner.lock().await;
                let result = inner.agent.items.iter().find_map(|i| match i {
                    Item::ToolResult { output, .. } => Some(output.clone()),
                    _ => None,
                });
                Ok((result.unwrap(), inner.agent.sandbox.network))
            },
        )
        .await;
        let seen = std::mem::take(&mut *lock(&seen));
        (seen.permissions.clone(), id.0, id.1, seen)
    }

    #[tokio::test]
    async fn a_blocked_command_can_run_again_with_fewer_restrictions() {
        let (asked, result, network, _) = blocked_command("network_once", false).await;
        assert_eq!(asked.len(), 1, "{asked:?}");
        assert!(
            asked[0]["toolCall"].to_string().contains("./install"),
            "the whole command is shown: {asked:?}"
        );
        assert!(
            !asked[0]["options"].to_string().contains("off_session"),
            "{asked:?}"
        );
        assert!(
            result.starts_with("fetched") && result.contains("second run"),
            "{result}"
        );
        assert!(!network, "the session keeps its sandbox");

        let (_, result, network, seen) = blocked_command("network_session", false).await;
        assert!(result.starts_with("fetched"), "{result}");
        assert!(network);
        let update = seen
            .updates
            .iter()
            .find(|u| u["sessionUpdate"] == "config_option_update")
            .expect("the picker follows");
        assert_eq!(
            option(&update["configOptions"], SANDBOX_OPTION).unwrap()["currentValue"],
            "workspace-network"
        );

        // Declining, and answers that were never offered, change nothing.
        for answer in ["keep", "off_session"] {
            let (_, result, network, _) = blocked_command(answer, false).await;
            assert!(result.contains("could not connect"), "{answer}: {result}");
            assert!(!network);
        }
        // A program that embeds nyq is not asked.
        let (asked, result, ..) = blocked_command("off_once", true).await;
        assert!(asked.is_empty() && result.contains("could not connect"));
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn running_commands_stream_their_output() {
        let call = Item::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: json!({"command": "echo first; sleep 1.5; echo second"}).to_string(),
        };
        let done = Item::Assistant {
            text: "done".into(),
        };
        let h = harness(vec![Step::Reply(vec![call]), Step::Reply(vec![done])]);
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let state = h.state.clone();
        as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                let session = new_client_session(&cx, cwd).await?;
                let live = state.get(&session.session_id).unwrap();
                live.mode
                    .store(crate::permissions::Mode::Yolo.code(), Ordering::Relaxed);
                let prompt = vec![acp::ContentBlock::from("run it")];
                cx.send_request(acp::PromptRequest::new(session.session_id, prompt))
                    .block_task()
                    .await?;
                Ok(())
            },
        )
        .await;
        let seen = lock(&seen);
        let cards: Vec<String> = seen
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "tool_call_update")
            .map(|u| u["content"].to_string())
            .collect();
        assert!(
            cards
                .iter()
                .any(|c| c.contains("first") && !c.contains("second")),
            "{cards:?}"
        );
        assert!(cards.last().unwrap().contains("second"), "{cards:?}");
        // The last request's usage is sent once, not again at the end.
        let usage: Vec<_> = seen
            .updates
            .iter()
            .filter(|u| u["sessionUpdate"] == "usage_update")
            .collect();
        assert!(usage.windows(2).all(|w| w[0] != w[1]), "{usage:?}");
    }

    #[tokio::test]
    async fn cancel_stops_the_turn() {
        let h = harness(vec![Step::Hang]);
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_path_buf();
        let started = h.started.clone();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let stop = as_client(h.client, seen, async move |cx: ConnectionTo<sdk::Agent>| {
            cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let session = cx
                .send_request(acp::NewSessionRequest::new(cwd))
                .block_task()
                .await?;
            let id = session.session_id.clone();
            let pending = cx.send_request(acp::PromptRequest::new(id.clone(), vec!["wait".into()]));
            started.notified().await;
            cx.send_notification(acp::CancelNotification::new(id))?;
            tokio::time::timeout(std::time::Duration::from_secs(10), pending.block_task())
                .await
                .map_err(|_| internal("prompt did not stop"))?
        })
        .await;
        assert_eq!(stop.stop_reason, acp::StopReason::Cancelled);
    }

    #[test]
    fn content_blocks_become_one_user_message() {
        let cwd = Path::new("/work");
        let blocks = vec![
            acp::ContentBlock::from("look at "),
            acp::ContentBlock::ResourceLink(acp::ResourceLink::new(
                "main.rs",
                "file:///work/src/main.rs",
            )),
            acp::ContentBlock::Resource(acp::EmbeddedResource::new(
                acp::EmbeddedResourceResource::TextResourceContents(
                    acp::TextResourceContents::new("fn main() {}", "file:///work/lib.rs"),
                ),
            )),
            acp::ContentBlock::Image(acp::ImageContent::new("aGk=", "image/png")),
        ];
        let Item::User { text, images, .. } = user_item(&blocks, cwd).unwrap() else {
            panic!()
        };
        // `file:///work/...` is a local path only on Unix; Windows keeps the link.
        if cfg!(unix) {
            assert!(
                text.starts_with("look at @/work/src/main.rs@/work/lib.rs"),
                "{text}"
            );
        } else {
            assert!(
                text.starts_with("look at ") && text.contains("file:///work/src/main.rs"),
                "{text}"
            );
        }
        assert!(
            text.contains("<context ref=\"file:///work/lib.rs\">\nfn main() {}\n</context>"),
            "{text}"
        );
        assert_eq!(
            images,
            vec![Image {
                media_type: "image/png".into(),
                data: "aGk=".into()
            }]
        );
    }

    #[test]
    fn mandatory_person_requests_are_never_yolo_auto_approved() {
        assert!(yolo_skips_permission_request(true, false));
        assert!(!yolo_skips_permission_request(true, true));
        assert!(!yolo_skips_permission_request(false, false));
    }

    #[test]
    fn presentation_helpers() {
        assert_eq!(title("bash", "cargo  test\n--all"), "`cargo test --all`");
        assert_eq!(title("mcp__fs__read", "x"), "mcp__fs__read x");
        assert_eq!(
            approval_preview_text("echo hi\n\u{1b}]rm -rf x"),
            format!(
                "{}\necho hi\n\\x1b]rm -rf x",
                crate::textsafe::CONTROL_WARNING
            )
        );
        assert_eq!(fenced("a ``` b", ""), "````\na ``` b\n````");
        assert!(shorten(&"x".repeat(20_000)).contains("characters omitted"));
        assert_eq!(
            model_options(&[], "openai:gpt-5")[0].id.0.as_ref(),
            MODEL_OPTION
        );
    }
}
