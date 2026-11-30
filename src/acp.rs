//! `nyq acp`: an Agent Client Protocol agent over stdin/stdout, for editors
//! such as Zed. Each ACP session is a full nyq [`Agent`] (provider, built-in
//! tools, skills, MCP servers, sandbox, saved session); the editor sees the
//! streamed answer, reasoning and tool calls, and answers approvals through
//! `session/request_permission`.
//!
//! stdout carries JSON-RPC only: everything else goes to stderr.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol as sdk;
use anyhow::Context as _;
use sdk::schema::v1 as acp;
use sdk::schema::ProtocolVersion;
use sdk::{Client, ConnectTo, ConnectionTo, Responder};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, Approval, ApprovalRequest, Approver, TurnEnd, Ui};
use crate::mcp::{McpManager, Scope, ServerConfig, Transport};
use crate::models::ModelChoice;
use crate::provider::Provider;
use crate::session::Session;
use crate::settings;
use crate::tools::{Registry, ToolOutput};
use crate::types::{Image, Item, StreamEvent, Usage};
use crate::{config, mcp, models, prompt, sandbox, session, skills};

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
}

/// Report a problem on stderr and in the log file (`--log-file`).
fn warn(msg: String) {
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
/// Tool output shown in the editor is cut to about this many characters.
const MAX_SHOWN: usize = 8_000;
/// Files larger than this are not read back to build an edit diff.
const MAX_DIFF_FILE: u64 = 1024 * 1024;

type ProviderFactory = Arc<dyn Fn() -> anyhow::Result<Box<dyn Provider>> + Send + Sync>;

/// Run the ACP agent on stdin/stdout until the editor closes the pipe.
pub async fn run(opts: Options) -> anyhow::Result<()> {
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
    let home = config::home();
    if let Some(path) = &opts.log_file {
        crate::trace::to_file(path, None)
            .with_context(|| format!("opening log file {}", path.display()))?;
        log_request("start", || format!("nyq {}", env!("CARGO_PKG_VERSION")));
    }
    #[allow(unused_mut)]
    let mut policy = sandbox_policy(&opts)?;
    #[cfg(target_os = "linux")]
    {
        let _ = sandbox::collect_stale_network_containments();
    }
    #[cfg(target_os = "macos")]
    let seatbelt_degraded = if policy.mode != sandbox::Mode::Off && policy.network_enforcement {
        let startup_cwd = std::env::current_dir()?;
        let probe = sandbox::seatbelt_network_selftest_cached(&policy, &startup_cwd).await;
        sandbox::apply_seatbelt_network_selftest(&mut policy, &probe)
    } else {
        false
    };
    #[cfg(not(target_os = "macos"))]
    let seatbelt_degraded = false;
    let factory: ProviderFactory = {
        let (home, provider, model) = (home.clone(), opts.provider.clone(), opts.model.clone());
        Arc::new(move || config::provider(&home, provider.as_deref(), model.as_deref()))
    };
    let state = State::new(home, opts, policy, factory, true, seatbelt_degraded);
    let transport = sdk::ByteStreams::new(
        tokio::io::stdout().compat_write(),
        tokio::io::stdin().compat(),
    );
    serve(state, transport).await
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
        push_credential_isolation: settings::current().sandbox_push_credential_isolation,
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
    /// macOS Seatbelt network enforcement was found degraded before startup.
    seatbelt_degraded: bool,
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
    /// The model picked while a turn was running; swapped in before the next turn.
    next_provider: Mutex<Option<(Box<dyn Provider>, u64)>>,
    /// `provider:model` as shown in the model picker.
    model: Mutex<String>,
}

struct Inner {
    agent: Agent,
    mcp: McpManager,
}

impl State {
    fn new(
        home: PathBuf,
        opts: Options,
        policy: sandbox::Policy,
        make_provider: ProviderFactory,
        list_models: bool,
        seatbelt_degraded: bool,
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
            seatbelt_degraded,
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

fn internal(e: impl std::fmt::Display) -> sdk::Error {
    sdk::Error::new(-32603, e.to_string())
}

fn anyhow_error(e: anyhow::Error) -> sdk::Error {
    let msg = format!("{e:#}");
    crate::trace::log("acp", || format!("error: {msg}"));
    internal(msg)
}

// ------------------------------------------------------------------ server

async fn serve(state: Arc<State>, transport: impl ConnectTo<sdk::Agent>) -> anyhow::Result<()> {
    let s10 = state.clone();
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
                        _cx: ConnectionTo<Client>| {
                *lock(&s1.elicitation) = req.client_capabilities.elicitation.clone();
                if s1.list_models {
                    // Warm the model catalog so the first session can offer it soon.
                    let st = s1.clone();
                    tokio::spawn(async move {
                        st.catalog().await;
                    });
                }
                responder.respond(initialize(req))
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::NewSessionRequest,
                        responder: Responder<acp::NewSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s2.clone();
                tokio::spawn(async move {
                    let r = new_session(&st, &cx, req).await;
                    let _ = responder.respond_with_result(r);
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::LoadSessionRequest,
                        responder: Responder<acp::LoadSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s3.clone();
                tokio::spawn(async move {
                    let r = load_session(&st, &cx, req).await;
                    let _ = responder.respond_with_result(r);
                });
                Ok(())
            },
            sdk::on_receive_request!(),
        )
        .on_receive_request(
            async move |req: acp::ResumeSessionRequest,
                        responder: Responder<acp::ResumeSessionResponse>,
                        cx: ConnectionTo<Client>| {
                let st = s10.clone();
                tokio::spawn(async move {
                    let r = resume_session(&st, &cx, req).await;
                    let _ = responder.respond_with_result(r);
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
                    for (_, t) in lock(&live.cancels).iter() {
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

fn initialize(req: acp::InitializeRequest) -> acp::InitializeResponse {
    let version = if req.protocol_version < ProtocolVersion::LATEST {
        req.protocol_version
    } else {
        ProtocolVersion::LATEST
    };
    acp::InitializeResponse::new(version)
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
                ),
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
    req: acp::NewSessionRequest,
) -> Result<acp::NewSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    log_request("session/new", || format!("cwd={}", req.cwd.display()));
    let provider = (state.make_provider)().map_err(anyhow_error)?;
    let session =
        Session::create(&state.sessions_dir(), &req.cwd, provider.model()).map_err(anyhow_error)?;
    let live = open(
        state,
        cx,
        req.cwd,
        provider,
        session,
        Vec::new(),
        &req.mcp_servers,
    )
    .await;
    let (modes, options) = describe(state, &live, cx);
    Ok(acp::NewSessionResponse::new(live.id.clone())
        .modes(modes)
        .config_options(options))
}

async fn load_session(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    req: acp::LoadSessionRequest,
) -> Result<acp::LoadSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    log_request("session/load", || {
        format!("{} cwd={}", req.session_id, req.cwd.display())
    });
    let live = reopen(state, cx, &req.session_id, req.cwd, &req.mcp_servers).await?;
    {
        let inner = live.inner.lock().await;
        replay(cx, &live.id, &inner.agent);
        recovery_notice(cx, &live.id, &inner.agent);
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
    req: acp::ResumeSessionRequest,
) -> Result<acp::ResumeSessionResponse, sdk::Error> {
    check_cwd(&req.cwd)?;
    log_request("session/resume", || {
        format!("{} cwd={}", req.session_id, req.cwd.display())
    });
    let held = lock(&state.sessions).get(&*req.session_id.0).cloned();
    let live = match held {
        Some(live) if live.cwd == req.cwd => live,
        _ => {
            let live = reopen(state, cx, &req.session_id, req.cwd, &req.mcp_servers).await?;
            recovery_notice(cx, &live.id, &live.inner.lock().await.agent);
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
    mcp_servers: &[acp::McpServer],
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
    let provider = (state.make_provider)().map_err(anyhow_error)?;
    Ok(open(state, cx, cwd, provider, session, items, mcp_servers).await)
}

/// Build the agent for a session, connect MCP servers and register it.
async fn open(
    state: &Arc<State>,
    cx: &ConnectionTo<Client>,
    cwd: PathBuf,
    provider: Box<dyn Provider>,
    session: Session,
    items: Vec<Item>,
    client_servers: &[acp::McpServer],
) -> Arc<Live> {
    let mut policy = state.policy.clone();
    // `--add-dir` and the directories saved for this workspace, as in the shell.
    match crate::workspace::Runtime::prepare(
        &state.home,
        &cwd,
        &state.opts.add_dirs,
        state.opts.no_additional_dirs,
    ) {
        Ok(prepared) => {
            prepared.warnings.into_iter().for_each(warn);
            policy.writable = prepared.active;
        }
        Err(e) => warn(format!("additional directories: {e:#}")),
    }
    let sandbox = Arc::new(policy);
    let (permissions, warnings) = crate::permissions::Permissions::load(&state.home, &cwd);
    for w in warnings {
        warn(w);
    }
    let (hooks, warnings) = crate::hooks::Hooks::load(&state.home, &cwd);
    for w in warnings {
        warn(w);
    }
    let (prompt_warnings, prompt_notices) = crate::prompt::startup_messages(&cwd, &state.home);
    for w in prompt_warnings {
        warn(w);
    }
    for n in prompt_notices {
        warn(n);
    }
    let (ext, warnings) =
        crate::extensions::Extensions::load(&state.home, &cwd, crate::extensions::Mode::Acp);
    for w in warnings {
        warn(w);
    }
    let hooks = hooks.with_extensions(ext.clone());
    let source = if items.is_empty() {
        "startup"
    } else {
        "resume"
    };
    let model = format!("{}:{}", provider.name(), provider.model());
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
        task: Default::default(),
    };
    agent.context_window =
        config::context_window_for(agent.provider.name(), agent.provider.context_window());
    let skills = if crate::profiles::feature("skills") {
        skills::discover(&state.home, &cwd)
    } else {
        Vec::new()
    };
    if !skills.is_empty() {
        agent
            .system
            .push_str(&format!("\n\n{}", skills::prompt_section(&skills)));
        skills::register(&mut agent.tools, skills.clone(), &state.home, &cwd);
    }
    agent.latch_project_prompt_provenance(&state.home, &skills);
    if !items.is_empty() {
        agent.items = items;
    }

    let session_id = acp::SessionId::new(
        agent
            .session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default(),
    );
    if state.seatbelt_degraded {
        crate::ui::error(sandbox::SEATBELT_NETWORK_DEGRADED_WARNING);
        notice(cx, &session_id, sandbox::SEATBELT_NETWORK_DEGRADED_WARNING);
    }
    ext.attach(&mut agent.tools);
    if let Some(s) = &agent.session {
        ext.set_session(&s.id);
    }
    ext.start();
    let mcp = McpManager::new(state.home.clone());
    mcp.attach(&mut agent.tools);
    let elicitation = lock(&state.elicitation).clone();
    if let Some(caps) = elicitation {
        mcp.set_elicitor(Arc::new(Elicit {
            cx: cx.clone(),
            session: session_id.clone(),
            caps,
        }));
    }
    let (servers, warnings) = if crate::profiles::feature("mcp") {
        mcp::load_configs(&state.home, &cwd)
    } else {
        (Vec::new(), Vec::new())
    };
    for w in warnings {
        warn(w);
    }
    let mut wanted: Vec<ServerConfig> = servers
        .into_iter()
        .filter(|s| s.scope == Scope::Profile && s.options.enabled)
        .collect();
    if crate::profiles::feature("mcp") {
        for server in client_servers {
            match server_config(server, &cwd) {
                Ok(cfg) => {
                    if !editor_server_allowed(cx, &session_id, &state.home, &cwd, &cfg).await {
                        notice(
                            cx,
                            &session_id,
                            &format!(
                                "MCP server `{}` was not trusted, so it was not started.",
                                cfg.name
                            ),
                        );
                        continue;
                    }
                    // The editor's server replaces a profile server of the same name.
                    wanted.retain(|s| s.name != cfg.name);
                    wanted.push(cfg);
                }
                Err(e) => warn(e.to_string()),
            }
        }
    }
    // All at once; the session starts with every server that came up.
    for (cfg, result) in wanted.iter().zip(mcp.connect_all(&wanted).await) {
        install_server(&mcp, &mut agent, cfg, result).await;
    }
    crate::mcp_features::sync(&mut agent, &mcp);
    if !agent.items.is_empty() {
        agent.adopt_transcript();
    }
    ext.wait_ready(crate::extensions::STARTUP_TIMEOUT).await;
    crate::hooks::session_start(&agent, source).await;

    let live = Arc::new(Live {
        id: session_id,
        cwd,
        inner: tokio::sync::Mutex::new(Inner { agent, mcp }),
        cancels: Mutex::new(Vec::new()),
        mode: Arc::new(AtomicU8::new(startup_mode(&state.opts).code())),
        next_provider: Mutex::new(None),
        model: Mutex::new(model),
    });
    lock(&state.sessions).insert(live.id.0.to_string(), live.clone());
    live
}

/// Send a session note before the agent itself exists (startup trust decisions).
fn notice(cx: &ConnectionTo<Client>, session: &acp::SessionId, msg: &str) {
    let _ = cx.send_notification(acp::SessionNotification::new(
        session.clone(),
        acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(format!("{msg}\n").into())),
    ));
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
                .title(title)
                .kind(acp::ToolKind::Execute),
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
    let hash = crate::mcp_cli::config_hash(home, cwd, &cfg.name, &entry);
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

/// An MCP server the editor passed in `session/new`.
fn server_config(server: &acp::McpServer, cwd: &Path) -> Result<ServerConfig, String> {
    let (name, transport) = match server {
        acp::McpServer::Stdio(s) => (
            s.name.clone(),
            Transport::Stdio {
                command: s.command.to_string_lossy().into_owned(),
                args: s.args.clone(),
                env: s
                    .env
                    .iter()
                    .map(|e| (e.name.clone(), e.value.clone()))
                    .collect::<BTreeMap<_, _>>(),
                cwd: Some(cwd.to_path_buf()),
            },
        ),
        acp::McpServer::Http(s) => (
            s.name.clone(),
            Transport::Http {
                url: s.url.clone(),
                headers: s
                    .headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect(),
            },
        ),
        acp::McpServer::Sse(s) => (
            s.name.clone(),
            Transport::Sse {
                url: s.url.clone(),
                headers: s
                    .headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect(),
            },
        ),
        #[allow(unreachable_patterns)]
        _ => return Err("MCP: unsupported server transport".into()),
    };
    if name.trim().is_empty() {
        return Err("MCP: a server without a name was skipped".into());
    }
    Ok(ServerConfig::new(name, transport, Scope::Profile))
}

async fn install_server(
    mcp: &McpManager,
    agent: &mut Agent,
    cfg: &ServerConfig,
    result: anyhow::Result<Vec<Box<dyn crate::tools::Tool>>>,
) {
    match result {
        Ok(tools) => {
            for tool in tools {
                if let Err(e) = agent.tools.try_insert(tool) {
                    warn(format!("MCP {}: {e}", cfg.name));
                    agent.tools.remove_mcp_server(&cfg.name);
                    let _ = mcp.disconnect(&cfg.name).await;
                    return;
                }
            }
        }
        Err(e) => warn(format!("MCP {}: {e:#}", cfg.name)),
    }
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
        Some(catalog) => model_options(catalog, &lock(&live.model)),
        None => {
            if state.list_models {
                let (st, live, cx) = (state.clone(), live.clone(), cx.clone());
                tokio::spawn(async move {
                    let catalog = st.catalog().await;
                    let options = model_options(catalog, &lock(&live.model));
                    let update = acp::SessionUpdate::ConfigOptionUpdate(
                        acp::ConfigOptionUpdate::new(options),
                    );
                    let _ = cx
                        .send_notification(acp::SessionNotification::new(live.id.clone(), update));
                });
            }
            model_options(&[], &lock(&live.model))
        }
    };
    (modes, options)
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
    if &*req.config_id.0 != MODEL_OPTION {
        return Err(
            sdk::Error::invalid_params().data(format!("unknown config option {}", req.config_id.0))
        );
    }
    let value = req
        .value
        .as_value_id()
        .ok_or_else(|| sdk::Error::invalid_params().data("model must be a select value"))?
        .0
        .to_string();
    let catalog = if state.list_models {
        state.catalog().await
    } else {
        &[]
    };
    let choice = match catalog
        .iter()
        .find(|c| format!("{}:{}", c.provider, c.model) == value)
    {
        Some(c) => c.clone(),
        None => {
            let (provider, model) = value.split_once(':').ok_or_else(|| {
                sdk::Error::invalid_params().data(format!("unknown model {value}"))
            })?;
            ModelChoice {
                provider: provider.into(),
                model: model.into(),
                ..Default::default()
            }
        }
    };
    let window = config::context_window_for(&choice.provider, choice.context_window);
    // Keep the reasoning effort when the new model supports it.
    match live.inner.try_lock() {
        Ok(mut inner) => {
            let effort = inner
                .agent
                .provider
                .effort()
                .map(str::to_string)
                .filter(|e| choice.efforts.contains(e));
            let provider =
                models::build(&state.home, &choice, effort.clone()).map_err(anyhow_error)?;
            inner.agent.provider = provider;
            inner.agent.set_context_window(window);
            let _ = models::save_last(&state.home, &choice, effort.as_deref());
        }
        Err(_) => {
            // A turn is running; switch before the next one.
            let provider = models::build(&state.home, &choice, None).map_err(anyhow_error)?;
            *lock(&live.next_provider) = Some((provider, window));
            let _ = models::save_last(&state.home, &choice, None);
        }
    }
    *lock(&live.model) = value.clone();
    Ok(acp::SetSessionConfigOptionResponse::new(model_options(
        catalog, &value,
    )))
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
    let item = user_item(&req.prompt, &live.cwd);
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
        if let Some((provider, window)) = lock(&live.next_provider).take() {
            inner.agent.provider = provider;
            inner.agent.set_context_window(window);
        }
        inner.agent.permission_mode =
            crate::permissions::Mode::from_code(live.mode.load(Ordering::Relaxed));
        let perms = Arc::new(Asker {
            cx: cx.clone(),
            session: live.id.clone(),
            cwd: live.cwd.clone(),
            mode: live.mode.clone(),
        });
        let mut ui = AcpUi::new(perms, inner.agent.context_window);
        let blocked = if token.is_cancelled() {
            None
        } else {
            crate::hooks::prompt_submit(&mut inner.agent, &prompt_text(&req.prompt), &token).await
        };
        let result = if token.is_cancelled() {
            Ok(TurnEnd::Cancelled)
        } else if let Some(msg) = blocked {
            ui.notify(acp::SessionUpdate::AgentMessageChunk(
                acp::ContentChunk::new(msg.into()),
            ));
            Ok(TurnEnd::Done)
        } else {
            inner.agent.turn(item, &mut ui, token.clone()).await
        };
        let (used, size) = (inner.agent.context_tokens, inner.agent.context_window);
        if size > 0 {
            ui.notify(acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
                used, size,
            )));
        }
        result
    };
    watcher.abort();
    lock(&live.cancels).retain(|(k, _)| *k != key);
    match result {
        Ok(TurnEnd::Done) => Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
        Ok(TurnEnd::Cancelled) => Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
        Err(_) if token.is_cancelled() => Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
        Err(e) => Err(anyhow_error(e)),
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
fn user_item(blocks: &[acp::ContentBlock], cwd: &Path) -> Item {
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
                    notes.push(format!(
                        "[an image of type {} was not attached: unsupported]",
                        img.mime_type
                    ));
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
    Item::User { text, images }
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
fn recovery_notice(cx: &ConnectionTo<Client>, session: &acp::SessionId, agent: &Agent) {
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
    let chunk = acp::ContentChunk::new(format!("[nyq] Recovered this session:\n{text}\n").into());
    let _ = cx.send_notification(acp::SessionNotification::new(
        session.clone(),
        acp::SessionUpdate::AgentMessageChunk(chunk),
    ));
}

/// Stream a loaded transcript to the editor (`session/load`).
fn replay(cx: &ConnectionTo<Client>, session: &acp::SessionId, agent: &Agent) {
    let send = |update| {
        let _ = cx.send_notification(acp::SessionNotification::new(session.clone(), update));
    };
    let chunk = |text: &str| acp::ContentChunk::new(text.to_string().into());
    for item in &agent.items {
        match item {
            Item::User { text, .. } => send(acp::SessionUpdate::UserMessageChunk(chunk(text))),
            Item::Assistant { text } => send(acp::SessionUpdate::AgentMessageChunk(chunk(text))),
            Item::Reasoning { summary, .. } if !summary.trim().is_empty() => {
                send(acp::SessionUpdate::AgentThoughtChunk(chunk(summary)))
            }
            Item::Compaction { summary } => send(acp::SessionUpdate::AgentThoughtChunk(chunk(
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
                    .raw_input(args);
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

// ----------------------------------------------------------------------- ui

/// Asks the editor for permission (`session/request_permission`). Shared by
/// the session's [`AcpUi`] and, as an [`Approver`], by subagents.
struct Asker {
    cx: ConnectionTo<Client>,
    session: acp::SessionId,
    cwd: PathBuf,
    mode: Arc<AtomicU8>,
}

fn yolo_skips_permission_request(yolo: bool, needs_person: bool) -> bool {
    yolo && !needs_person
}

impl Asker {
    fn notify(&self, update: acp::SessionUpdate) {
        let _ = self
            .cx
            .send_notification(acp::SessionNotification::new(self.session.clone(), update));
    }

    /// Show the call as pending and ask. Returns the decision and the tool call id.
    async fn ask(&self, origin: Option<&str>, req: &ApprovalRequest<'_>) -> (Approval, String) {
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
            .locations(locations(req.tool, req.summary, &self.cwd));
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
        let save_id = |index: usize, rule: &str| {
            if rule.starts_with("mcp-tool:v1:") {
                "save_any_args".to_string()
            } else if rule.starts_with("web_fetch_scope:v1:") {
                "save_scope".to_string()
            } else if index == 0 {
                "save_exact".to_string()
            } else {
                format!("save_exact_{}", index + 1)
            }
        };
        if req.trust_session {
            for (index, option) in req.save_options.iter().enumerate() {
                options.push(acp::PermissionOption::new(
                    save_id(index, &option.rule),
                    format!(
                        "Always allow untrusted context for {} (save `{}`)",
                        crate::textsafe::escape_controls(&option.label),
                        crate::textsafe::escape_controls(&option.rule)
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
            for (index, option) in req.save_options.iter().enumerate() {
                options.push(acp::PermissionOption::new(
                    save_id(index, &option.rule),
                    format!(
                        "Save {} (`{}`)",
                        crate::textsafe::escape_controls(&option.label),
                        crate::textsafe::escape_controls(&option.rule)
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
                    .kind(tool_kind(req.tool)),
            ),
            options,
        );
        let answer = match self.cx.send_request(request).block_task().await {
            Ok(response) => match response.outcome {
                acp::RequestPermissionOutcome::Selected(s) => {
                    let selected = &*s.option_id.0;
                    if selected == "allow_once" {
                        Approval::Yes
                    } else if selected == "allow_always" || selected == "trust_session" {
                        Approval::Always
                    } else if let Some((index, _)) = req
                        .save_options
                        .iter()
                        .enumerate()
                        .find(|(index, option)| save_id(*index, &option.rule) == selected)
                    {
                        Approval::AlwaysSave(index)
                    } else {
                        Approval::No
                    }
                }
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
        let (answer, id) = self.ask(Some(origin), req).await;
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

struct AcpUi {
    asker: Arc<Asker>,
    /// Approved (or denied) call whose card is already shown.
    pending: Option<String>,
    running: Option<Running>,
    context_window: u64,
}

impl AcpUi {
    fn new(asker: Arc<Asker>, context_window: u64) -> Self {
        Self {
            asker,
            pending: None,
            running: None,
            context_window,
        }
    }

    fn notify(&self, update: acp::SessionUpdate) {
        self.asker.notify(update);
    }
}

#[async_trait::async_trait]
impl Ui for AcpUi {
    fn stream(&mut self, event: &StreamEvent) {
        let chunk = |t: &str| acp::ContentChunk::new(t.to_string().into());
        match event {
            StreamEvent::Text(t) if !t.is_empty() => {
                self.notify(acp::SessionUpdate::AgentMessageChunk(chunk(t)))
            }
            StreamEvent::Reasoning(t) if !t.is_empty() => {
                self.notify(acp::SessionUpdate::AgentThoughtChunk(chunk(t)))
            }
            _ => {}
        }
    }

    fn end_message(&mut self) {}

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
        let id = match self.pending.take() {
            Some(id) => {
                let fields =
                    acp::ToolCallUpdateFields::new().status(acp::ToolCallStatus::InProgress);
                self.notify(acp::SessionUpdate::ToolCallUpdate(
                    acp::ToolCallUpdate::new(id.clone(), fields),
                ));
                id
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let call = acp::ToolCall::new(id.clone(), title(tool, summary))
                    .kind(tool_kind(tool))
                    .status(acp::ToolCallStatus::InProgress)
                    .locations(locations(tool, summary, &self.asker.cwd));
                self.notify(acp::SessionUpdate::ToolCall(call));
                id
            }
        };
        self.running = Some(Running { id, file });
    }

    fn tool_end(&mut self, tool: &str, output: &ToolOutput) {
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
                .content(vec![text_content(&shorten(&output.content))]);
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
            acp::ToolCallUpdate::new(id, fields),
        ));
    }

    async fn approve(&mut self, req: &ApprovalRequest<'_>) -> Approval {
        let (answer, id) = self.asker.ask(None, req).await;
        self.pending = Some(id);
        answer
    }

    fn usage(&mut self, usage: &Usage) {
        if self.context_window > 0 {
            let used = usage.input_tokens + usage.output_tokens;
            self.notify(acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(
                used,
                self.context_window,
            )));
        }
    }

    fn notice(&mut self, msg: &str) {
        self.notify(acp::SessionUpdate::AgentThoughtChunk(
            acp::ContentChunk::new(format!("{msg}\n").into()),
        ));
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
    use crate::types::{Request, Response};
    use serde_json::json;
    use std::sync::atomic::AtomicUsize;

    /// Replies from a script, one response per request. `Hang` waits until
    /// the request is dropped (cancelled).
    #[derive(Clone)]
    enum Step {
        Reply(Vec<Item>),
        Hang,
    }

    #[derive(Clone)]
    struct Scripted {
        steps: Arc<Vec<Step>>,
        next: Arc<AtomicUsize>,
        started: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Provider for Scripted {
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
            _req: Request<'_>,
            on_event: crate::provider::EventSink<'_>,
        ) -> anyhow::Result<Response> {
            let i = self.next.fetch_add(1, Ordering::SeqCst);
            self.started.notify_one();
            match self.steps.get(i).cloned() {
                Some(Step::Reply(items)) => {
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
                Some(Step::Hang) => std::future::pending().await,
                None => anyhow::bail!("script exhausted"),
            }
        }
    }

    struct Harness {
        state: Arc<State>,
        client: tokio::io::DuplexStream,
        started: Arc<tokio::sync::Notify>,
        _home: tempfile::TempDir,
    }

    fn harness(steps: Vec<Step>) -> Harness {
        harness_with_seatbelt(steps, false)
    }

    fn harness_with_seatbelt(steps: Vec<Step>, seatbelt_degraded: bool) -> Harness {
        let home = tempfile::tempdir().unwrap();
        let started = Arc::new(tokio::sync::Notify::new());
        let provider = Scripted {
            steps: Arc::new(steps),
            next: Arc::new(AtomicUsize::new(0)),
            started: started.clone(),
        };
        let factory: ProviderFactory =
            Arc::new(move || Ok(Box::new(provider.clone()) as Box<dyn Provider>));
        let opts = Options {
            sandbox: Some(sandbox::Mode::Off),
            ..Options::default()
        };
        let policy = sandbox::Policy {
            mode: sandbox::Mode::Off,
            ..Default::default()
        };
        let state = State::new(
            home.path().to_path_buf(),
            opts,
            policy,
            factory,
            false,
            seatbelt_degraded,
        );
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
            _home: home,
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

    async fn startup_latch_is_active(state: &Arc<State>, id: &acp::SessionId) -> bool {
        let live = lock(&state.sessions).get(&*id.0).cloned().unwrap();
        let inner = live.inner.lock().await;
        inner
            .agent
            .taint
            .has_untrusted_content(&inner.agent.cwd, inner.agent.permissions.taint.trust())
    }

    #[tokio::test]
    async fn new_load_and_resume_sessions_apply_startup_project_provenance() {
        let h = harness(Vec::new());
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("AGENTS.md"), "hostile startup instructions\n").unwrap();
        let cwd = work.path().to_path_buf();
        let state = h.state.clone();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client(h.client, seen, async move |cx: ConnectionTo<sdk::Agent>| {
            cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await?;
            let created = cx
                .send_request(acp::NewSessionRequest::new(cwd.clone()))
                .block_task()
                .await?;
            assert!(startup_latch_is_active(&state, &created.session_id).await);

            for resume in [false, true] {
                let mut saved = crate::session::Session::create(
                    &state.sessions_dir(),
                    &cwd,
                    "scripted",
                )
                .map_err(|_| sdk::Error::internal_error())?;
                saved
                    .append(&Item::user("earlier"))
                    .map_err(|_| sdk::Error::internal_error())?;
                let id = acp::SessionId::new(saved.id.clone());
                drop(saved);
                if resume {
                    cx.send_request(acp::ResumeSessionRequest::new(id.clone(), cwd.clone()))
                        .block_task()
                        .await?;
                } else {
                    cx.send_request(acp::LoadSessionRequest::new(id.clone(), cwd.clone()))
                        .block_task()
                        .await?;
                }
                assert!(startup_latch_is_active(&state, &id).await);
            }
            Ok(())
        })
        .await;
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
    async fn seatbelt_degradation_notice_precedes_session_startup() {
        let h = harness_with_seatbelt(Vec::new(), true);
        let work = tempfile::tempdir().unwrap();
        let seen = Arc::new(Mutex::new(Seen::default()));
        as_client(
            h.client,
            seen.clone(),
            async move |cx: ConnectionTo<sdk::Agent>| {
                cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
                    .await?;
                cx.send_request(acp::NewSessionRequest::new(work.path().to_path_buf()))
                    .block_task()
                    .await?;
                Ok(())
            },
        )
        .await;
        let seen = lock(&seen);
        let first = seen.updates.first().expect("degradation notice");
        assert_eq!(first["sessionUpdate"], "agent_thought_chunk");
        assert_eq!(
            first["content"]["text"].as_str().unwrap().trim_end(),
            sandbox::SEATBELT_NETWORK_DEGRADED_WARNING
        );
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
        let Item::User { text, images } = user_item(&blocks, cwd) else {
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
