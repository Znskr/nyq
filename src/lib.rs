//! The nyq coding agent. `cli_main` is the `nyq` command; [`embed`] runs the
//! same agent inside another process (see libnyq/).

mod account;
mod acp;
mod agent;
mod agent_profiles;
mod ask_output;
mod auto_upgrade;
mod bench;
mod catalog;
mod classifier;
mod cli;
mod command_effect;
mod commands;
mod config;
mod config_cli;
mod diagnostics;
mod doctor;
pub mod embed;
mod envscrub;
mod events;
mod export;
mod extensions;
mod external_agent;
mod fileutil;
mod git_repo;
mod github;
mod gitrun;
mod grants;
mod hooks;
mod http;
mod instance;
mod limits;
mod login;
mod mcp;
mod mcp_call;
mod mcp_cli;
mod mcp_client;
mod mcp_features;
mod mcp_limit;
mod mcp_schema;
mod mcp_slash;
mod mcp_sse;
mod models;
mod notify;
mod orchestration;
mod outline;
mod permissions;
#[cfg(feature = "tls-rustls")]
mod pq_tls;
mod pricing;
mod profiles;
mod prompt;
mod provider;
mod record_tape;
mod release_signature;
mod sandbox;
mod scripting;
mod session;
mod settings;
mod skill_install;
mod skill_invoke;
mod skills;
mod slash;
mod subagents;
mod taint;
mod task;
mod team;
mod templates;
mod textsafe;
mod themes;
mod tool_list;
mod tools;
mod trace;
mod types;
mod ui;
mod undo;
mod upgrade;
mod usage;
mod winpath;
mod workspace;
mod worktree;

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::Parser;
use tokio_util::sync::CancellationToken;

use agent::{Agent, TurnEnd};
use ask_output::{Format, RunRecord, SubagentUsage};
use cli::{AskOpts, Cli, Command, Ctx, SessionCommand};
use mcp::{McpManager, ServerConfig};
use session::Session;
use tools::Registry;
use types::Usage;
use ui::instances;
use ui::tui::{Command as UiCommand, Footer, Tui};

const COMMANDS: &[(&str, &str)] = &[
    ("/help", "show commands"),
    ("/new", "start a fresh conversation"),
    (
        "/clear",
        "start a fresh session (background processes are kept)",
    ),
    ("/reset", "clear this conversation and stop background processes, keeping the session"),
    ("/continue", "continue an interrupted or cut-off response"),
    (
        "/rename",
        "set the session title; /rename alone asks the model",
    ),
    (
        "/resume",
        "resume a saved conversation: pick one, or /resume ID|last",
    ),
    ("/sessions", "list saved conversations"),
    (
        "/launch",
        "open another conversation in this folder; the others keep running",
    ),
    (
        "/instances",
        "the open conversations and what each is doing; switch, open or close one ({key})",
    ),
    ("/close", "close this conversation and keep the others"),
    (
        "/workspace",
        "additional directories: /workspace [list|add|remove PATH|clear]",
    ),
    (
        "/model",
        "switch model or provider ({key}); /model ID|QUERY [effort] [fast|normal]",
    ),
    (
        "/effort",
        "choose reasoning effort ({key}); /effort LEVEL (also /thinking)",
    ),
    ("/compact", "summarize the conversation to free up context"),
    ("/copy", "copy the last answer to the clipboard"),
    ("/undo", "revert the last file change nyq made"),
    ("/tools", "every tool, whether it is on and how it is approved (with --debug): /tools [list|info|disable|enable|trust|untrust NAME]"),
    ("/skills", "skills: browse, use and manage skills; /skills [list|install SOURCE [--project]|remove NAME|info NAME|create NAME|path]"),
    ("/agents", "named subagents: /agents [list|show NAME|send NAME TEXT|stop NAME|close NAME]"),
    ("/login", "sign in to nyq Pro (the only sign-in; other providers use API key env vars or /setup)"),
    ("/logout", "sign out of nyq Pro and remove sign-ins older versions stored"),
    ("/setup", "connections, default provider, credential source"),
    ("/provider", "switch provider, here and for new sessions: /provider [NAME]"),
    ("/theme", "pick a color theme; /theme NAME sets it"),
    ("/fork", "continue in a copy of this conversation, leaving the original as it is"),
    ("/mcp", "MCP servers: a menu, or /mcp [list|show|add|remove|login|logout|approve|reject|connect|disconnect|reload|path|trust|resource|prompt]"),
    ("/memory", "saved memories; /memory remove N forgets one"),
    (
        "/background",
        "background processes; /background logs|open|kill ID|last",
    ),
    (
        "/permissions",
        "permission mode and rules: /permissions [ask|auto|full-access|rules|reload|reset|remember|revoke]",
    ),
    (
        "/allowlist",
        "trusted commands, tools and URLs: /allowlist [view|add|remove|reset], scoped with workspace|global",
    ),
    (
        "/hooks",
        "list hooks and trust state; /hooks trust trusts the project's hooks",
    ),
    (
        "/extensions",
        "extensions and their state: /extensions [list|reload|trust]",
    ),
    (
        "/yolo",
        "toggle yolo mode (never ask; deny rules still block)",
    ),
    ("/usage", "usage by period and model (also /cost): /usage [session|today|24h|7d|month|30d]"),
    ("/credits", "nyq Pro plan and live usage windows"),
    (
        "/stats",
        "session turns, requests, tokens, tools and duration",
    ),
    ("/status", "configuration and runtime status"),
    ("/version", "show nyq version"),
    ("/exit", "quit (also Ctrl-D)"),
];

/// Commands listed only with `--debug` (see [`config::debug`]).
const DEBUG_COMMANDS: &[&str] = &["/tools"];

/// The `nyq` command: parse the arguments, run, and exit.
pub fn cli_main() {
    http::init();
    // Re-exec entry point used to confine a command before it starts. Runs
    // before the async runtime so no other threads exist yet.
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some(sandbox::HELPER_ARG) {
        sandbox::helper_main(args[2..].to_vec());
    }
    let runtime = tokio::runtime::Runtime::new().expect("starting async runtime");
    let result = http::check_ca_file().and_then(|()| runtime.block_on(run()));
    if let Err(e) = result {
        if let Some(Exit(code)) = e.downcast_ref::<Exit>() {
            std::process::exit(*code);
        }
        let format = ask_output::format();
        if format != Format::Text {
            // `ask --json` failed before it ran: still one JSON object.
            let failed = ask_output::Run {
                exit_code: 1,
                error: Some(&e),
                ..Default::default()
            };
            ask_output::print_result(format, ask_output::result(failed));
        } else {
            ui::error(&format!("{e:#}"));
        }
        std::process::exit(1);
    }
}

/// Ends the process with this status; whatever needed saying was printed.
#[derive(Debug)]
struct Exit(i32);

impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit status {}", self.0)
    }
}

impl std::error::Error for Exit {}

/// `NYQ_PERMISSION_MODE`, when set: the default below the command-line flags.
fn env_permission_mode() -> Option<String> {
    std::env::var("NYQ_PERMISSION_MODE")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

async fn run() -> Result<()> {
    // Kept for relaunching after an auto-upgrade (Ctrl+G).
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let mut cli = Cli::try_parse().unwrap_or_else(|e| {
        let args: Vec<String> = std::env::args().skip(1).collect();
        if let Some(json) = mcp_cli::usage_json(&args, &e) {
            println!("{json}");
            std::process::exit(2);
        }
        e.exit()
    });
    // Runs inside a sandboxed command: before anything reads or writes files.
    if let Some(Command::Mcp {
        action: mcp_cli::McpCommand::Call { words },
    }) = &cli.command
    {
        return match mcp_call::main(words) {
            0 => Ok(()),
            status => Err(Exit(status).into()),
        };
    }
    if let Some((word, name)) = cli.misspelled_command() {
        eprintln!(
            "nyq: unknown command `{word}`; did you mean `{name}`? (`nyq ask {word}` sends it as a prompt)"
        );
        return Err(Exit(2).into());
    }
    let ask = match &cli.command {
        Some(Command::Ask { opts, .. }) => opts.clone(),
        _ => cli.ask.clone(),
    };
    ask_output::set_format(ask.format());
    if cli.no_color {
        ui::theme::disable_colors();
    }
    config::set_debug(cli.debug || config::debug_from_env());
    let home = config::home();
    let sessions_dir = home.join("sessions");
    let cwd = std::env::current_dir().context("reading current directory")?;
    trace::init_from_env(&home, &cwd);
    let profile = profiles::resolve(&home, cli.profile.as_deref())?;
    let (mut user_settings, settings_warnings) =
        settings::load_layered_with(&home, &cwd, profile.as_ref());
    settings::apply_env(&mut user_settings, |name| std::env::var(name).ok())?;
    let set_applied = settings::apply_set(&mut user_settings, &cli.set)?;
    settings::note_cli_overrides(set_applied);
    let mut color_warnings = ui::theme::set_colors(&user_settings.theme_colors);
    if let Err(e) = themes::check(&home, &user_settings.theme) {
        color_warnings.push(format!("theme: {e:#}; using nyq's own colors"));
    }
    let named = std::env::var("NYQ_THEME").unwrap_or_default();
    if !named.trim().is_empty() {
        if let Err(e) = themes::check(&home, named.trim()) {
            color_warnings.push(format!("NYQ_THEME: {e:#}; using the theme setting"));
        }
    }
    let trust_repo = cli.trust_repo || user_settings.ci_trust_repo;
    agent::start_auto_compact(user_settings.auto_compact)?;
    settings::install(user_settings);
    prompt::configure_ci_instructions(profiles::is_ci(), trust_repo);
    if profiles::is_ci() && crate::git_repo::local_extraheader_present(&cwd) {
        ui::error(
            "warning: repository-local git config contains an http extraheader (a persisted CI credential); nyq hides it from sandboxed commands, but the workflow should use `persist-credentials: false`",
        );
    }
    for w in settings_warnings.into_iter().chain(color_warnings) {
        ui::error(&w);
    }
    limits::configure(&settings::current(), &cli.context_limit)?;
    let env_mode = env_permission_mode();
    let (permission_mode, mode_warning) = permissions::resolve_mode(
        cli.mode_flag()
            .or(env_mode.as_deref().filter(|_| !cli.yolo)),
        cli.yolo,
        &settings::current().permission_mode,
    )?;
    if let Some(w) = &mode_warning {
        ui::error(w);
    }
    if cli.dump_config {
        // The settings layers, plus what this invocation's flags and env make
        // effective (`--permission-mode`/`--yolo`/`NYQ_PERMISSION_MODE`, `--sandbox`).
        let mut v = settings::dump_config();
        if let Some(map) = v
            .get_mut("settings")
            .and_then(serde_json::Value::as_object_mut)
        {
            let source = if cli.mode_flag().is_some() || cli.yolo {
                Some("cli")
            } else if env_mode.is_some() {
                Some("env")
            } else {
                None
            };
            if let Some(source) = source {
                map.insert(
                    "permission_mode".into(),
                    serde_json::json!({"value": permission_mode.as_str(), "source": source}),
                );
            }
            if let Some(sb) = cli.sandbox {
                use clap::ValueEnum;
                let name = sb
                    .to_possible_value()
                    .map(|p| p.get_name().to_string())
                    .unwrap_or_default();
                map.insert(
                    "sandbox".into(),
                    serde_json::json!({"value": name, "source": "cli"}),
                );
            }
        }
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }

    // A profile's permission_mode counts as requested for this run (like an
    // env override): it is not the "saved" mode noninteractive mode ignores.
    let explicit_mode = cli.mode_flag().is_some()
        || cli.yolo
        || env_mode.is_some()
        || matches!(
            settings::source(settings::Id::Permission),
            Some(settings::Layer::Profile)
        );
    let print = cli.print
        || matches!(cli.command, Some(Command::Ask { .. }))
        || ask.print_only()
        || profiles::headless();
    let prompt = match &cli.command {
        Some(Command::Ask { prompt, .. }) => prompt.clone(),
        _ => cli.prompt.clone(),
    };
    let resume = match &cli.command {
        Some(Command::Session {
            action: Some(SessionCommand::Resume { which }),
            ..
        })
        | Some(Command::Resume { which }) => Some(which.clone().unwrap_or_default()),
        _ => cli
            .resume
            .clone()
            .or_else(|| cli.continue_last.then(|| "last".to_string())),
    };
    anyhow::ensure!(
        !(ask.no_save && resume.is_some()),
        "--no-save cannot be combined with --resume or --continue"
    );
    if let Some(secs) = ask.timeout {
        tools::cap_commands(secs);
    }
    anyhow::ensure!(
        !ask.continue_recovery || resume.as_deref().is_some_and(|r| !r.is_empty()),
        "--continue-recovery needs a session: pass -r ID or -c"
    );
    if let Some(system) = &ask.system {
        prompt::set_base(Some(system.clone()));
    }

    let terminal = !print
        && std::io::IsTerminal::is_terminal(&std::io::stdin())
        && std::io::IsTerminal::is_terminal(&std::io::stdout());
    let opens = matches!(
        cli.command,
        None | Some(Command::Resume { .. })
            | Some(Command::Session {
                action: Some(SessionCommand::Resume { .. }),
                ..
            })
    );
    anyhow::ensure!(
        cli.instances.is_none() || (terminal && opens),
        "--instances opens several conversations in one window: it needs an interactive terminal, and does not go with -p or a command"
    );

    anyhow::ensure!(
        !(terminal && opens) || std::env::var("TERM").as_deref() != Ok("dumb"),
        "this terminal says it cannot draw a screen (TERM=dumb); use `nyq ask \"…\"` for one answer, or set TERM, for example to xterm-256color"
    );

    // Subcommands that run and exit are handled in `cli`; the rest continue
    // into the interactive or print path below.
    let command = cli.command.take();
    let ctx = Ctx {
        cli: &cli,
        home: &home,
        sessions_dir: &sessions_dir,
        cwd: &cwd,
        permission_mode,
        explicit_mode,
    };
    if ctx.dispatch(command).await? {
        return Ok(());
    }

    if terminal {
        let (_, provider) =
            config::provider_with_notice(&home, cli.provider.as_deref(), cli.model.as_deref());
        if provider.is_err_and(|e| e.is::<config::NoModel>())
            && !account::first_start(&home).await?
        {
            return Ok(());
        }
    }

    let pick = resume.as_deref() == Some("");
    let ext_mode = if terminal {
        extensions::Mode::Tui
    } else {
        extensions::Mode::Print
    };
    let l = Launch {
        cli,
        home,
        sessions_dir,
        cwd,
        permission_mode,
        args,
        upgrader: Default::default(),
    };
    let mut c = Conversation::prepare(
        &l,
        ext_mode,
        !(ask.no_save && print),
        resume.as_deref().filter(|_| !pick),
    )?;
    let (prompt_warnings, prompt_notices) = prompt::startup_messages(&l.cwd, &l.home);
    let (_, profile_problems) = agent_profiles::discover(&l.home, &l.cwd);
    for w in prompt_warnings.iter().chain(&profile_problems) {
        ui::error(w);
    }
    for n in &prompt_notices {
        ui::info(n);
    }
    if terminal {
        let (keys, key_warnings) = ui::keys::load(&l.home);
        ui::keys::install(keys);
        for w in &key_warnings {
            ui::error(w);
        }
    }
    let mut text = prompt.join(" ");
    let interactive = terminal;
    // A yolo saved from the settings menu never carries over to print mode or
    // piped input: scripts get mutations only when they ask on the command line.
    if !interactive {
        c.agent.permission_mode = cli::noninteractive_mode(c.agent.permission_mode, explicit_mode);
    }
    anyhow::ensure!(
        !l.cli.record || interactive,
        "--record requires an interactive terminal"
    );
    // NYQ_RECORD names the tape file, with or without --record.
    let tape = record_tape::env_path();
    let capture = if interactive && (l.cli.record || tape.is_some() || record_tape::debug_env()) {
        let id = &c.agent.session.as_ref().expect("session").id;
        let capture = record_tape::Capture::start(&l.home, id, tape)?;
        if !record_tape::silent_env() {
            ui::info(&format!(
                "Recording this terminal to {}.",
                capture.path.display()
            ));
        }
        Some(capture)
    } else {
        None
    };
    c.apply_flags(&l)?;
    if !interactive {
        anyhow::ensure!(
            !pick,
            "-r without an id needs a terminal to pick a session; pass -r ID or -c"
        );
        return print_mode(
            &mut c.agent,
            &mut c.mcp,
            &c.servers,
            &c.ext,
            &ask,
            &mut text,
            c.resumed.as_ref(),
        )
        .await;
    }
    let catalog = Catalog::read(&l, &c.ext);
    let footer = c.footer(&l);
    let (mut tui, terminal) = Tui::start(footer, l.home.clone(), catalog.commands.clone())?;
    let exe = upgrade::current_exe().ok();
    let upgrader = auto_upgrade::should_start(settings::current().auto_upgrade, exe.as_deref())
        .then(|| auto_upgrade::Upgrader::start(&l.home));
    if let Some(u) = upgrader {
        let _ = l.upgrader.set(u);
    }
    let l = std::sync::Arc::new(l);
    let shared = l.clone();
    instances::set_launcher(move |tui, resume| start_another(shared.clone(), tui, resume));
    for _ in 1..l.cli.instances.unwrap_or(1) {
        if let Err(e) = instances::launch(None) {
            ui::error(&e);
        }
    }
    if let Some(meta) = &c.resumed {
        open_group(&l.home, &l.sessions_dir, &l.cwd, &meta.id);
    }

    let failed = finish(converse(&l, &mut c, &mut tui, &catalog, text, pick).await);
    let mut report = None;
    if let Some(e) = &failed {
        let around = diagnostics::Surroundings {
            home: &l.home,
            mcp: mcp_states(&c.mcp, &c.servers),
            renderer: tui.screen().diagnostics(),
        };
        report = Some(diagnostics::save_error(&c.agent, &around, &format!("{e:#}")).await);
    }
    tui.failed = failed.map(|e| format!("{e:#}"));
    tui.saved = c.saved();
    let mut c = Some(c);
    if !instances::quitting() {
        // Only this conversation was closed. What it runs stops now, not
        // when the others are done.
        if let Some(c) = c.take() {
            c.close().await;
        }
    }
    drop(tui);
    let stuck = instances::wait_for_others(instance::FIRST, QUIT_GRACE).await;
    drop(terminal);
    if let Some(line) = report {
        eprintln!("{line}");
    }
    let relaunch = instances::take_relaunch();
    let saved = instances::take_saved();
    if relaunch.is_none() {
        for id in &saved {
            eprintln!("Resume with: nyq -r {id}");
        }
    }
    if let Some(u) = l.upgrader.get() {
        u.stop();
    }
    if let Some(c) = c {
        // Closes the session (and its lock).
        c.close().await;
    }
    for id in stuck {
        instance::scope(id, tools::background::kill_all);
    }
    if let Some(r) = relaunch {
        // Close the tape before handing over.
        drop(capture);
        let e = auto_upgrade::relaunch(&r);
        ui::error(&format!(
            "upgrade installed, but relaunch failed: {e}; {}",
            auto_upgrade::manual_hint(saved.last().map(String::as_str))
        ));
    }
    match instances::take_failed() {
        Some(e) => Err(anyhow::anyhow!(e)),
        None => Ok(()),
    }
}

/// How long quitting waits for the other conversations to wind down.
const QUIT_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// What every conversation of this process starts from: the command line and
/// what was resolved from it once. A mode changed later in one conversation
/// does not reach the ones launched after it.
struct Launch {
    cli: Cli,
    home: PathBuf,
    sessions_dir: PathBuf,
    cwd: PathBuf,
    permission_mode: permissions::Mode,
    /// Kept for relaunching after an auto-upgrade (Ctrl+G).
    args: Vec<std::ffi::OsString>,
    upgrader: std::sync::OnceLock<std::sync::Arc<auto_upgrade::Upgrader>>,
}

/// One conversation: its agent (session, history, grants) and the servers
/// and extensions that run for it. Nothing in here is shared.
struct Conversation {
    agent: Agent,
    mcp: McpManager,
    servers: Vec<ServerConfig>,
    ext: extensions::Extensions,
    skills: Vec<skills::Skill>,
    ws: workspace::Runtime,
    resumed: Option<session::Meta>,
}

/// Why a conversation's loop ended.
enum End {
    /// The user quit nyq.
    Quit,
    /// Only this conversation was closed, or nyq quits from another one.
    Closed,
    /// Ctrl+G: an installed upgrade takes over this conversation.
    Relaunch(auto_upgrade::Relaunch),
}

/// Pass on how a conversation ended. Returns the error it failed with.
fn finish(ended: Result<End>) -> Option<anyhow::Error> {
    match ended {
        Ok(End::Closed) => return None,
        Ok(End::Quit) => {}
        Ok(End::Relaunch(r)) => instances::set_relaunch(r),
        Err(e) => return Some(e),
    }
    instances::quit();
    None
}

/// Run another conversation on a thread and runtime of its own (see
/// `instance`), until it is closed or nyq quits.
fn start_another(l: std::sync::Arc<Launch>, mut tui: Tui, resume: Option<String>) {
    let id = tui.id;
    std::thread::spawn(move || {
        instance::enter(id);
        let ran = instance::runtime(id)
            .context("starting its runtime")
            .and_then(|runtime| {
                let ran = runtime.block_on(another(&l, &mut tui, resume.as_deref()));
                runtime.shutdown_timeout(std::time::Duration::from_secs(1));
                ran
            });
        tui.failed = ran.err().map(|e| format!("{e:#}"));
        // Tells the others, and nyq when it waits to quit, that it ended.
        drop(tui);
    });
}

async fn another(l: &Launch, tui: &mut Tui, resume: Option<&str>) -> Result<()> {
    let mut c = Conversation::prepare(l, extensions::Mode::Tui, true, resume)?;
    c.apply_flags(l)?;
    let catalog = Catalog::read(l, &c.ext);
    {
        let mut s = tui.screen();
        s.footer = c.footer(l);
        s.editor.set_commands(catalog.commands.clone());
    }
    let failed = finish(converse(l, &mut c, tui, &catalog, String::new(), false).await);
    tui.saved = c.saved();
    c.close().await;
    failed.map_or(Ok(()), Err)
}

/// Open the conversations that shared a window with session `id`, in the
/// background, as they were ordered. Those that are gone or open elsewhere
/// stay out.
fn open_group(home: &Path, sessions_dir: &Path, cwd: &Path, id: &str) {
    let mut n = 0;
    for other in instances::group_of(home, id) {
        let there = session::find(sessions_dir, &other, cwd)
            .is_ok_and(|m| m.id == other && !session::is_open(&m.path));
        if there && instances::launch(Some(other)).is_ok() {
            n += 1;
        }
    }
    if n > 0 {
        let s = if n == 1 { "" } else { "s" };
        ui::info(&format!(
            "Also opened {n} conversation{s} that shared its window (/instances)"
        ));
    }
}

/// The slash commands and prompt templates of a conversation.
struct Catalog {
    templates: Vec<templates::Template>,
    commands: Vec<(String, String)>,
    /// Words that are commands; any other `/word …` line is a prompt.
    known: HashSet<String>,
}

impl Catalog {
    fn read(l: &Launch, ext: &extensions::Extensions) -> Self {
        let (home, cwd) = (l.home.as_path(), l.cwd.as_path());
        let reserved: Vec<&str> = COMMANDS
            .iter()
            .chain(commands::COMMANDS)
            .map(|(c, _)| &c[1..])
            .chain([
                "quit",
                "q",
                "clear",
                "img",
                "transcript",
                "paste",
                "thinking",
            ])
            .collect();
        ext.reserve(reserved.iter().map(|c| c.to_string()));
        let templates = templates::discover(home, cwd, &reserved);
        let commands: Vec<(String, String)> = COMMANDS
            .iter()
            .chain(commands::COMMANDS)
            .map(|(c, d)| (c.to_string(), commands::describe(c, d)))
            .chain(templates.iter().map(|t| {
                (
                    format!("/{}", t.name),
                    format!("{} ({})", t.description, t.scope),
                )
            }))
            .collect();
        // Words that are commands; any other `/word …` line is a prompt.
        let known: HashSet<String> = commands
            .iter()
            .map(|(c, _)| c.clone())
            .chain(slash::ALIASES.iter().map(|(a, _)| a.to_string()))
            .collect();
        // Developer-only commands still run (and say how to get them), but only
        // `--debug` lists them in the `/` menu, `/help` and completion.
        let commands: Vec<(String, String)> = commands
            .into_iter()
            .filter(|(c, _)| config::debug() || !DEBUG_COMMANDS.contains(&c.as_str()))
            .collect();
        Self {
            templates,
            commands,
            known,
        }
    }
}

/// `--effort`, `--fast` and `--no-fast`, for this run only: neither changes
/// the saved choice.
fn model_flags(provider: &mut dyn provider::Provider, cli: &Cli) -> Result<()> {
    if let Some(raw) = &cli.effort {
        let effort = commands::parse_effort(raw, &provider.efforts())?;
        provider.set_effort(Some(effort).filter(|e| e != "auto"));
    }
    if let Some(on) = cli.fast_flag() {
        anyhow::ensure!(
            !on || provider.supports_fast(),
            "{} has no fast mode",
            provider.model()
        );
        provider.set_fast(on);
    }
    Ok(())
}

impl Conversation {
    /// Load what a conversation needs, resuming session `resume` if given.
    /// Without `save` it has no session.
    fn prepare(
        l: &Launch,
        ext_mode: extensions::Mode,
        save: bool,
        resume: Option<&str>,
    ) -> Result<Self> {
        let (home, cwd) = (l.home.as_path(), l.cwd.as_path());
        let (notice, provider) =
            config::provider_with_notice(home, l.cli.provider.as_deref(), l.cli.model.as_deref());
        config::show_notice(notice.as_deref());
        let provider = provider?;
        let prepared =
            workspace::Runtime::prepare(home, cwd, &l.cli.add_dir, l.cli.no_additional_dirs)?;
        for warning in &prepared.warnings {
            ui::error(warning);
        }
        let mut policy = sandbox_policy(&l.cli)?;
        policy.writable = prepared.active;
        let sandbox = std::sync::Arc::new(policy);
        let ws = prepared.runtime;
        let (hooks, hook_warnings) = hooks::Hooks::load(home, cwd);
        for w in &hook_warnings {
            ui::error(w);
        }
        let (ext, ext_warnings) = extensions::Extensions::load(home, cwd, ext_mode);
        for w in &ext_warnings {
            ui::error(w);
        }
        let hooks = hooks.with_extensions(ext.clone());
        let session = if save {
            Some(Session::create(&l.sessions_dir, cwd, provider.model())?)
        } else {
            None
        };
        let mut agent = Agent {
            session,
            usage_session_id: None,
            provider,
            tools: Registry::builtin(),
            system: String::new(),
            items: Vec::new(),
            cwd: cwd.to_path_buf(),
            permission_mode: l.permission_mode,
            review_cache: Default::default(),
            allowed: HashSet::new(),
            permissions: std::sync::Arc::new(load_permissions(home, cwd)),
            usage: Usage::default(),
            stats: Default::default(),
            context_window: 0,
            context_tokens: 0,
            context_estimated: false,
            compaction: Default::default(),
            submitted: 0,
            hooks: std::sync::Arc::new(hooks),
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
        let skills = if profiles::feature("skills") {
            skills::discover(home, cwd)
        } else {
            Vec::new()
        };
        commands::sync_prompt(&mut agent, &skills);
        if profiles::feature("skills") {
            skills::register(&mut agent.tools, skills.clone(), home, cwd);
        }

        let mut resumed = None;
        if let Some(which) = resume {
            let (s, meta, items) = session::load(&l.sessions_dir, which, cwd)?;
            agent.session = Some(s);
            agent.items = items;
            resumed = Some(meta);
        }

        let mcp = McpManager::new(home.to_path_buf());
        let (servers, warnings) = if profiles::feature("mcp") {
            mcp::load_configs(home, cwd)
        } else {
            (Vec::new(), Vec::new())
        };
        for w in &warnings {
            ui::error(w);
        }

        ext.attach(&mut agent.tools);
        if let Some(s) = &agent.session {
            ext.set_session(&s.id);
        }
        Ok(Self {
            agent,
            mcp,
            servers,
            ext,
            skills,
            ws,
            resumed,
        })
    }

    /// The saved model, effort and fast mode, and the flags that override them.
    fn apply_flags(&mut self, l: &Launch) -> Result<()> {
        let home = l.home.as_path();
        let Self { agent, resumed, .. } = self;
        commands::apply_startup(agent);
        // A resumed session keeps its model unless one is given on the command line.
        let given = l.cli.model.is_some() || l.cli.provider.is_some();
        let resumed = resumed.as_ref().filter(|_| !given);
        commands::set_run_model(given || resumed.is_none() && config::env_chooses_model());
        if let Some(meta) = resumed {
            commands::restore_prefs(home, agent, meta.prefs.as_ref());
        }
        model_flags(agent.provider.as_mut(), &l.cli)
    }

    fn footer(&self, l: &Launch) -> Footer {
        Footer {
            cwd: l.cwd.display().to_string(),
            sandbox: sandbox_label(&self.agent.sandbox),
            ..Footer::default()
        }
    }

    /// The session's id, when there is something to resume.
    fn saved(&self) -> Option<String> {
        self.agent
            .session
            .as_ref()
            .filter(|s| s.is_saved())
            .map(|s| s.id.clone())
    }

    /// Stop its commands, servers and extensions, and close its session.
    async fn close(self) {
        if let Some(s) = &self.agent.session {
            leave_subagents(&s.path);
        }
        tools::background::kill_all();
        self.mcp.shutdown().await;
        self.ext.shutdown().await;
    }
}

/// Run a conversation until it ends: read what the user submits on `tui`,
/// run commands and turns. `text` is the first prompt; `pick` opens the
/// session picker.
async fn converse(
    l: &Launch,
    c: &mut Conversation,
    tui: &mut Tui,
    catalog: &Catalog,
    mut text: String,
    pick: bool,
) -> Result<End> {
    let (home, cwd) = (l.home.as_path(), l.cwd.as_path());
    let sessions_dir = l.sessions_dir.as_path();
    let Conversation {
        agent,
        mcp,
        servers,
        ext,
        skills,
        ws,
        resumed,
    } = c;
    let Catalog {
        templates, known, ..
    } = catalog;
    tui.screen()
        .editor
        .set_skills(skill_invoke::entries(skills));
    sync_footer(tui, agent, None);
    ui::banner(env!("CARGO_PKG_VERSION"));
    tui.screen().upgrader = l.upgrader.get().cloned();
    if let Some(meta) = &*resumed {
        ui::replay(
            agent.session.as_ref().map(|s| s.path.as_path()),
            &agent.items,
        );
        ui::info(&format!("Resumed {} · {}", meta.id, meta.title));
        if let Some(s) = &agent.session {
            ui::recovery(&s.recovery);
        }
        ui::set_session_title(&meta.title);
        settle_in(agent, tui, meta);
    }
    // Prompt commands follow servers that connect or change later.
    let screen = tui.screen.clone();
    mcp.on_change(move |mcp| {
        let commands = mcp_features::prompt_commands(mcp);
        let attention = mcp.attention();
        let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
        s.editor.set_mcp_commands(commands);
        s.footer.mcp = attention;
        s.update_mcp(|entry| mcp_slash::update_entry(mcp, entry));
        s.redraw();
    });
    // Extensions start in the background; their commands and status
    // segments appear as they come up.
    let screen = tui.screen.clone();
    let watched = ext.clone();
    ext.on_change(move || {
        let mut s = screen.lock().unwrap_or_else(|e| e.into_inner());
        s.editor.set_extension_commands(watched.commands());
        s.footer.extensions = watched.statuses();
        s.redraw();
    });
    if profiles::feature("extensions") {
        ext.start();
    }
    mcp_slash::connect_profile_servers(mcp, agent, servers, false).await?;
    mcp_features::sync(agent, mcp);
    if resumed.is_some() {
        agent.adopt_transcript();
        grants::restore(agent);
    }
    tui.screen()
        .editor
        .set_mcp_commands(mcp_features::prompt_commands(mcp));
    tui.screen()
        .editor
        .set_mcp_servers(servers.iter().map(|s| s.name.clone()).collect());
    hooks::session_start(
        agent,
        if resumed.is_some() {
            "resume"
        } else {
            "startup"
        },
    )
    .await;
    agent.tools.add(Box::new(agent::AskUserTool));
    if pick {
        // A prompt given with `-r` waits in the editor until a session is picked.
        tui.screen().editor.set_text(text.trim());
        text.clear();
        open_sessions(tui, sessions_dir, agent, false)?;
    }
    let mut pending: std::collections::VecDeque<String> = (!text.trim().is_empty())
        .then_some(text)
        .into_iter()
        .collect();
    // The model's catalog entry, once picked in the switcher (for its efforts).
    let mut current: Option<models::ModelChoice> = None;
    // The session whose last turn was checked for an interruption.
    let mut checked: Option<String> = None;
    // Where its subagents are kept.
    let mut left: Option<PathBuf> = None;
    if resumed.is_none() && !pick && pending.is_empty() {
        let (dir, cwd) = (sessions_dir.to_path_buf(), cwd.to_path_buf());
        tokio::task::spawn_blocking(move || {
            if let Ok(meta) = session::find(&dir, "last", &cwd) {
                if events::interrupted_turn(&meta.path).is_some() && !session::is_open(&meta.path) {
                    ui::info("Interrupted turn · /resume to continue");
                }
            }
        });
    }

    loop {
        if tui.screen().closing() {
            return Ok(End::Closed);
        }
        grants::persist(agent);
        agent.sync_prefs();
        sync_footer(tui, agent, current.as_ref());
        let id = agent.session.as_ref().map(|s| s.id.clone());
        if id != checked {
            checked = id;
            let path = agent.session.as_ref().map(|s| s.path.clone());
            if let Some(before) = std::mem::replace(&mut left, path) {
                leave_subagents(&before);
            }
            if pending.is_empty() && offer_to_continue(agent, tui).await {
                pending.push_back("/continue".into());
            }
        }
        // A model or effort chosen during the last turn comes before the
        // messages queued in it.
        let chosen = match tui.commands.try_recv() {
            Ok(UiCommand::Submit(t)) => {
                pending.push_back(t);
                None
            }
            Ok(command) => Some(command),
            Err(_) => None,
        };
        let next = match chosen.or_else(|| pending.pop_front().map(UiCommand::Submit)) {
            Some(command) => Some(command),
            None => tokio::select! {
                c = tui.commands.recv() => c,
                // An extension sent a message while nyq was idle.
                _ = ext.queued() => {
                    let queued = ext.take_all_queued();
                    if queued.is_empty() {
                        continue;
                    }
                    Some(UiCommand::Submit(queued.join("\n\n")))
                }
                _ = subagents::news(left.as_deref()) => {
                    pending.extend(report_turn(agent, tui).await);
                    continue;
                }
            },
        };
        let line = match next {
            Some(UiCommand::Submit(t)) => t,
            Some(UiCommand::SetModel(choice, options)) => {
                if switch_model(home, agent, &choice) {
                    current = Some(choice);
                    apply_model_options(home, agent, current.as_ref(), &options);
                }
                continue;
            }
            Some(UiCommand::Resume(id)) => {
                // A window that is still empty takes the whole group.
                let fresh = agent.items.is_empty() && instances::rows().len() == 1;
                match resume_or_fork(agent, tui, sessions_dir, &id).await {
                    Ok(true) if fresh => open_group(&config::home(), sessions_dir, cwd, &id),
                    Ok(true) => {}
                    Ok(false) => open_sessions(tui, sessions_dir, agent, false)?,
                    Err(e) => ui::error(&format!("{e:#}")),
                }
                continue;
            }
            Some(UiCommand::CycleEffort) => {
                cycle_effort(home, agent, current.as_ref());
                continue;
            }
            Some(UiCommand::CyclePermissionMode) => {
                commands::cycle_permission_mode(agent);
                continue;
            }
            Some(UiCommand::Setting(id, value)) => {
                commands::apply_setting(home, agent, current.as_ref(), id, &value);
                continue;
            }
            Some(UiCommand::SetPermissionMode(mode)) => {
                commands::set_permission_mode(home, agent, &mode);
                continue;
            }
            Some(UiCommand::ApplyUpgrade) => match prepare_relaunch(tui, agent, &l.args, cwd) {
                Ok(r) => return Ok(End::Relaunch(r)),
                Err(notice) => {
                    tui.screen().set_hint(None);
                    ui::error(&notice);
                    continue;
                }
            },
            Some(UiCommand::Exit) => {
                if tui.screen().confirm_quit() {
                    return Ok(End::Quit);
                }
                continue;
            }
            // Seen at the top of the loop.
            Some(UiCommand::Close) => continue,
            None => return Ok(End::Quit),
        };
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        if let Some(cmd) = line.strip_prefix('!') {
            shell(cmd, cwd, tui).await;
            continue;
        }
        if skill_install::refresh(agent, skills, home) {
            tui.screen()
                .editor
                .set_skills(skill_invoke::entries(skills));
        }
        // A prompt template (`/name args`) sends its expanded text.
        let line = match templates::invoke(templates, &line) {
            Some(text) if !text.trim().is_empty() => text,
            _ => line,
        };
        // `/path/to/file what is this?` and `/skill-name …` are prompts.
        let is_known = |c: &str| known.contains(c) || ext.has_command(c);
        let is_command = line.starts_with('/')
            && skill_invoke::leading(skills, &line, is_known).is_none()
            && !slash::is_prompt(&line, is_known);
        let first = line.split_whitespace().next().unwrap_or("");
        if !is_command {
            mcp_slash::refresh_config(mcp, agent, servers).await;
        }
        // An MCP prompt's messages become the turn's text.
        let mut turn_text = line.clone();
        if is_command && !known.contains(first) && ext.has_command(first) {
            // An extension command prints a message and/or sends a prompt.
            let cancel = CancellationToken::new();
            tui.screen().set_busy(Some("Running"), Some(cancel.clone()));
            let args = line[first.len()..].trim().to_string();
            let result = ext.run_command(first, &args, &cancel).await;
            tui.screen().idle();
            match result {
                Ok(r) => {
                    if let Some(m) = &r.message {
                        ui::info(m);
                    }
                    match r.prompt {
                        Some(p) => turn_text = p,
                        None => continue,
                    }
                }
                Err(e) => {
                    ui::error(&format!("{e:#}"));
                    continue;
                }
            }
        } else if line.starts_with("/mcp:") {
            match mcp_features::prompt_input(agent, mcp, &line).await {
                Ok(t) => turn_text = t,
                Err(e) => {
                    ui::error(&format!("{e:#}"));
                    continue;
                }
            }
        } else if is_command {
            if line.trim() == "/model" {
                tui.open_models();
                continue;
            }
            if let Some(rest) = line.strip_prefix("/model ") {
                let args: Vec<&str> = rest.split_whitespace().collect();
                if let Err(e) = model_command(home, agent, tui, &mut current, &args).await {
                    ui::error(&format!("{e:#}"));
                }
                continue;
            }
            let cmd = line.split_whitespace().next().unwrap_or("");
            if slash::canonical(cmd) == "/effort" {
                let args: Vec<&str> = line.split_whitespace().skip(1).collect();
                if let Err(e) = effort_command(home, agent, tui, current.as_ref(), &args) {
                    ui::error(&format!("{e:#}"));
                }
                continue;
            }
            if tui.screen().instance_command(&line) {
                continue;
            }
            if commands::handles(cmd) {
                let args: Vec<&str> = line.split_whitespace().skip(1).collect();
                let ctx = commands::Ctx {
                    agent,
                    tui,
                    home,
                    templates,
                    mcp: mcp_states(mcp, servers),
                };
                if let Err(e) = commands::run(cmd, &args, ctx).await {
                    ui::error(&format!("{e:#}"));
                }
                continue;
            }
            let result = slash(&line, agent, mcp, servers, sessions_dir, tui, skills, ws).await;
            if line.starts_with("/mcp") {
                // Servers came or went: refresh resource tools and prompt commands.
                mcp_features::sync(agent, mcp);
                tui.screen()
                    .editor
                    .set_mcp_commands(mcp_features::prompt_commands(mcp));
            }
            if line.starts_with("/skills") {
                tui.screen()
                    .editor
                    .set_skills(skill_invoke::entries(skills));
            }
            match result {
                Ok(true) => continue,
                Ok(false) if tui.screen().confirm_quit() => return Ok(End::Quit),
                Ok(false) => continue,
                Err(e) => {
                    ui::error(&format!("{e:#}"));
                    continue;
                }
            }
        }
        tui.screen().print_user(&line);
        // Skills named in the prompt send their instructions with it.
        let chosen = skill_invoke::named(skills, &line);
        if !chosen.is_empty() {
            let (text, errors) = skill_invoke::turn_text(&chosen, &turn_text);
            errors.iter().for_each(|e| ui::error(e));
            let names: Vec<&str> = chosen.iter().map(|s| s.id.as_str()).collect();
            ui::info(&format!("Using skill {}", names.join(", ")));
            turn_text = text;
        }
        if tui.screen().footer.title.is_empty() {
            ui::set_session_title(&session::title_of(&line));
        }
        // UserPromptSubmit sees the text the model gets (templates and MCP
        // prompts expanded); a blocked prompt keeps its pending attachments.
        if let Some(msg) = hooks::prompt_submit(agent, &turn_text, &CancellationToken::new()).await
        {
            ui::error(&msg);
            continue;
        }
        let (mut item, mut attached, warning) = tools::image::user_turn(&turn_text, cwd);
        // Images added with /image, /paste or ctrl+v go with this message.
        let extra = std::mem::take(&mut tui.screen().attachments);
        if let types::Item::User { images, .. } = &mut item {
            for a in extra {
                images.push(a.image);
                attached.push(a.label);
            }
        }
        if let Some(warning) = warning {
            ui::error(&warning);
        } else if !attached.is_empty() {
            ui::info(&format!("Attached {}", attached.join(", ")));
        }
        let cancel = CancellationToken::new();
        tui.screen().set_busy(Some("Working"), Some(cancel.clone()));
        let started = std::time::Instant::now();
        let started_at = chrono::Utc::now();
        let result = agent
            .turn(item, &mut tui.ui(cwd.to_path_buf()), cancel.clone())
            .await;
        if !matches!(result, Ok(TurnEnd::Cancelled)) {
            notify::notify(&notify::Event::TurnEnd {
                secs: started.elapsed().as_secs(),
                failed: result.is_err(),
            });
        }
        let leftover = {
            let mut s = tui.screen();
            s.set_busy(None, None);
            s.turn_ended(ended_as(&result));
            if !matches!(result, Ok(TurnEnd::Done)) {
                // Interrupted or failed: give queued messages back for editing.
                s.dequeue();
                s.redraw();
                Vec::new()
            } else {
                s.take_queue()
            }
        };
        match result {
            Ok(TurnEnd::Done) => {}
            Ok(TurnEnd::Cancelled) => ui::info(&subagents::interrupted_notice(
                agent.session.as_ref().map(|s| s.path.as_path()),
                started_at,
            )),
            Err(e) => {
                ui::error(&format!("{e:#}"));
                if agent.take_prompt_returned() {
                    let mut s = tui.screen();
                    let queued = s.editor.text();
                    s.editor.set_text(format!("{line}\n\n{queued}").trim_end());
                    s.redraw();
                }
            }
        }
        // Keep queue order: a slash command is a barrier, so a later message
        // does not run before it, and an earlier message is not held behind it.
        pending.extend(queue_leftovers(leftover));
    }
}

/// How a turn ended, as the list of conversations shows it.
fn ended_as(result: &Result<TurnEnd>) -> instances::State {
    match result {
        Ok(TurnEnd::Cancelled) => instances::State::Stopped,
        Ok(_) => instances::State::Finished,
        Err(_) => instances::State::Failed,
    }
}

/// Stop what subagents do in a conversation that is left, and say so.
fn leave_subagents(session: &std::path::Path) {
    match subagents::leave(session) {
        0 => {}
        1 => ui::info("Stopped 1 task of a subagent in the conversation you left."),
        n => ui::info(&format!(
            "Stopped {n} tasks of subagents in the conversation you left."
        )),
    }
}

/// The turn a subagent's report starts while the main agent is idle. Returns
/// what the user queued meanwhile.
async fn report_turn(agent: &mut Agent, tui: &mut Tui) -> Vec<String> {
    let cancel = CancellationToken::new();
    tui.screen().set_busy(Some("Working"), Some(cancel.clone()));
    let started = std::time::Instant::now();
    let started_at = chrono::Utc::now();
    ui::info("A subagent reported.");
    let result = agent
        .report_turn(&mut tui.ui(agent.cwd.clone()), cancel)
        .await;
    if !matches!(result, Ok(TurnEnd::Cancelled)) {
        notify::notify(&notify::Event::TurnEnd {
            secs: started.elapsed().as_secs(),
            failed: result.is_err(),
        });
    }
    {
        let mut s = tui.screen();
        s.set_busy(None, None);
        s.turn_ended(ended_as(&result));
        if matches!(result, Ok(TurnEnd::Done)) {
            return queue_leftovers(s.take_queue()).into_iter().collect();
        }
        s.idle();
    }
    match result {
        Err(e) => ui::error(&format!("{e:#}")),
        Ok(_) => ui::info(&subagents::interrupted_notice(
            agent.session.as_ref().map(|s| s.path.as_path()),
            started_at,
        )),
    }
    Vec::new()
}

/// After opening a session that nyq stopped in the middle of a turn, ask
/// whether to go on. The last request may already have been answered and
/// billed, so it is never sent again unasked.
async fn offer_to_continue(agent: &Agent, tui: &Tui) -> bool {
    let began = agent
        .session
        .as_ref()
        .filter(|_| !agent.items.is_empty())
        .and_then(|s| events::interrupted_turn(&s.path));
    let Some(began) = began else { return false };
    let hours = (chrono::Utc::now() - began).num_hours();
    let when = match hours {
        ..24 => String::new(),
        24..48 => " more than a day ago".into(),
        _ => format!(" {} days ago", hours / 24),
    };
    let options = ["Continue it".to_string(), "Not now".to_string()];
    let title = format!("nyq stopped{when} while it was working");
    let prompt =
        "Continue the interrupted turn? The model's last request is sent again. /continue does it later.";
    tui.pick(&title, prompt, &options).await == Some(0)
}

/// Ctrl+G: check that the conversation can be handed to the upgraded binary
/// and build its command line. Errors are notices; the session keeps running.
fn prepare_relaunch(
    tui: &Tui,
    agent: &mut Agent,
    args: &[std::ffi::OsString],
    cwd: &Path,
) -> std::result::Result<auto_upgrade::Relaunch, String> {
    if let Some(notice) = auto_upgrade::apply_refusal(&tui.screen().upgrade_facts()) {
        return Err(notice.to_string());
    }
    if subagents::working(tui.id) {
        return Err("upgrade paused while subagents work; try again when they are done".into());
    }
    let resume = match agent.session.as_mut() {
        Some(s) => {
            s.flush().map_err(|e| {
                format!("upgrade paused because this conversation is not safely resumable: {e:#}")
            })?;
            s.is_saved().then(|| s.id.clone())
        }
        None => None,
    };
    let manual = auto_upgrade::manual_hint(resume.as_deref());
    let exe = upgrade::current_exe().map_err(|e| {
        format!("upgrade installed, but the executable path could not be resolved: {e:#}; {manual}")
    })?;
    if !exe.is_file() {
        return Err(format!(
            "upgrade installed, but relaunch could not be prepared: {} is missing; {manual}",
            exe.display()
        ));
    }
    Ok(auto_upgrade::Relaunch {
        exe,
        args: auto_upgrade::relaunch_args(args, resume.as_deref()),
        cwd: cwd.to_path_buf(),
    })
}

/// Read permissions.json (and the project's), reporting problems once.
fn load_permissions(home: &Path, cwd: &Path) -> permissions::Permissions {
    let (perms, warnings) = permissions::Permissions::load(home, cwd);
    for w in &warnings {
        ui::error(w);
    }
    perms
}

/// Each configured MCP server that was started, and its state.
fn mcp_states(mcp: &mcp::McpManager, servers: &[mcp::ServerConfig]) -> Vec<(String, mcp::Status)> {
    servers
        .iter()
        .filter_map(|s| Some((s.name.clone(), mcp.status(&s.name)?)))
        .collect()
}

fn sandbox_label(policy: &sandbox::Policy) -> String {
    match policy.mode {
        sandbox::Mode::Off => "no sandbox".into(),
        sandbox::Mode::ReadOnly => {
            format!("read-only{}", if policy.network { " + net" } else { "" })
        }
        sandbox::Mode::WorkspaceWrite => {
            format!("sandboxed{}", if policy.network { " + net" } else { "" })
        }
    }
}

/// `/model ID|QUERY [effort] [fast|normal]`: switch to the model `ID`, or to
/// the only model matching `QUERY` (several open the switcher filtered by
/// it). An id nobody lists is set on the current provider.
async fn model_command(
    home: &std::path::Path,
    agent: &mut Agent,
    tui: &Tui,
    current: &mut Option<models::ModelChoice>,
    args: &[&str],
) -> Result<()> {
    let wanted = models::parse_args(args);
    let cancel = CancellationToken::new();
    tui.screen()
        .set_busy(Some("Listing models"), Some(cancel.clone()));
    let listed = tokio::select! {
        r = models::list(home) => Some(r),
        _ = cancel.cancelled() => None,
    };
    tui.screen().idle();
    let Some((choices, warnings)) = listed else {
        return Ok(());
    };
    let found = models::find(&choices, &wanted.query, agent.provider.name());
    let choice = match found.as_slice() {
        [one] => (*one).clone(),
        [] if !wanted.query.contains(char::is_whitespace) => {
            // Not listed: keep the provider and take the id as given.
            let choice = models::ModelChoice {
                provider: agent.provider.name().into(),
                model: wanted.query.clone(),
                efforts: agent.provider.efforts(),
                ..Default::default()
            };
            // Fast mode is checked against the provider when it is applied.
            models::check_options(&choice, wanted.effort.as_deref(), None)?;
            // Its connection was changed: this choice accepts it as it is now.
            if !provider::custom::is_current(home, agent.provider.as_ref()) {
                if switch_model(home, agent, &choice) {
                    apply_model_options(home, agent, None, &wanted);
                }
                return Ok(());
            }
            if choice.model != agent.provider.model() {
                commands::leave_fast(home, agent.provider.as_mut());
            }
            agent.provider.set_model(choice.model.clone());
            ui::info(&format!(
                "  Model set to {} (not in the model list).",
                choice.model
            ));
            apply_model_options(home, agent, None, &wanted);
            return Ok(());
        }
        [] => anyhow::bail!("no model matches `{}`", wanted.query),
        _ if !ui::menus_available() => {
            let names: Vec<String> = choices
                .iter()
                .map(|c| format!("  {} · {}", c.provider, c.model))
                .collect();
            ui::list(&names);
            anyhow::bail!(
                "`{}` matches {} models; name one exactly",
                wanted.query,
                choices.len()
            )
        }
        _ => {
            tui.screen().show_models(choices, warnings, &wanted.query);
            return Ok(());
        }
    };
    models::check_options(&choice, wanted.effort.as_deref(), wanted.fast)?;
    let same = choice.provider == agent.provider.name()
        && choice.model == agent.provider.model()
        && provider::custom::is_current(home, agent.provider.as_ref());
    if !same && !switch_model(home, agent, &choice) {
        return Ok(());
    }
    *current = Some(choice);
    apply_model_options(home, agent, current.as_ref(), &wanted);
    Ok(())
}

fn apply_model_options(
    home: &std::path::Path,
    agent: &mut Agent,
    current: Option<&models::ModelChoice>,
    wanted: &models::ModelArgs,
) {
    if let Some(effort) = &wanted.effort {
        commands::apply_setting(home, agent, current, settings::Id::Effort, effort);
        ui::info(&format!("  Reasoning effort: {effort}."));
    }
    if let Some(fast) = wanted.fast {
        commands::apply_setting(
            home,
            agent,
            current,
            settings::Id::Fast,
            if fast { "on" } else { "off" },
        );
    }
}

/// The cross-provider privacy notice for a model switch, when one is needed.
fn cross_provider_notice(previous: &str, next: &str, retained_context: bool) -> Option<String> {
    (retained_context && previous != next).then(|| {
        format!(
            "  Note: the existing conversation context will be sent to {next} on the next request. Use /new before prompting if it must not leave {previous}."
        )
    })
}

/// Switch provider and model, keeping the conversation. False on failure
/// (already reported).
fn switch_model(home: &std::path::Path, agent: &mut Agent, choice: &models::ModelChoice) -> bool {
    let previous_provider = agent.provider.name().to_string();
    let retained_context = !agent.items.is_empty();
    let effort = agent
        .provider
        .effort()
        .map(str::to_string)
        .filter(|e| choice.efforts.contains(e));
    let same = choice.provider == previous_provider && choice.model == agent.provider.model();
    match models::build(home, choice, effort.clone()) {
        Ok(mut provider) => {
            if same {
                provider.set_fast(agent.provider.fast());
            } else if commands::leave_fast(home, agent.provider.as_mut()) {
                ui::info("  Fast mode off; /fast on turns it on where a model offers it.");
            }
            agent.provider = provider;
            agent.set_context_window(config::context_window_for(
                &choice.provider,
                choice.context_window,
            ));
            if let Err(e) = models::save_last(home, choice, effort.as_deref()) {
                ui::error(&format!("could not remember the model: {e:#}"));
            }
            ui::info(&format!(
                "  Switched to {} · {}",
                choice.provider, choice.model
            ));
            if let Some(note) =
                cross_provider_notice(&previous_provider, &choice.provider, retained_context)
            {
                ui::info(&note);
            }
            true
        }
        Err(e) => {
            ui::error(&format!("{e:#}"));
            false
        }
    }
}

/// `/effort` (also `/thinking`): choose a level or open the effort menu.
fn effort_command(
    home: &std::path::Path,
    agent: &mut Agent,
    tui: &Tui,
    current: Option<&models::ModelChoice>,
    args: &[&str],
) -> Result<()> {
    match args {
        [] if ui::menus_available() => tui.screen().open_efforts(),
        [] => {
            let efforts = commands::efforts(agent, current);
            let supported = std::iter::once("auto")
                .chain(efforts.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            ui::info(&format!(
                "  Reasoning effort: {}. Supported: {supported}. Use /effort LEVEL (also /thinking LEVEL).",
                agent.provider.effort().unwrap_or("auto")
            ));
        }
        [raw] => {
            let effort = commands::parse_effort(raw, &commands::efforts(agent, current))?;
            commands::apply_setting(home, agent, current, settings::Id::Effort, &effort);
            ui::info(&format!("  Reasoning effort: {effort}."));
        }
        _ => anyhow::bail!("usage: /effort [LEVEL] (also /thinking [LEVEL])"),
    }
    Ok(())
}

/// Ctrl+T: auto → each supported effort → auto.
fn cycle_effort(home: &std::path::Path, agent: &mut Agent, current: Option<&models::ModelChoice>) {
    let efforts = commands::efforts(agent, current);
    if efforts.is_empty() {
        ui::info("  This model has no adjustable reasoning effort.");
        return;
    }
    let next = match agent.provider.effort() {
        None => Some(efforts[0].clone()),
        Some(e) => efforts
            .iter()
            .position(|x| x == e)
            .and_then(|i| efforts.get(i + 1))
            .cloned(),
    };
    commands::apply_setting(
        home,
        agent,
        current,
        settings::Id::Effort,
        next.as_deref().unwrap_or("auto"),
    );
}

fn sync_footer(tui: &Tui, agent: &Agent, current: Option<&models::ModelChoice>) {
    let mut s = tui.screen();
    commands::sync_footer(&mut s.footer, agent, current);
    s.session = agent.session.as_ref().map(|s| s.path.clone());
    let saved = agent.session.as_ref().filter(|s| s.is_saved());
    let id = saved.map(|s| s.id.clone());
    instances::set_session(&config::home(), tui.id, id);
    s.footer.provider = agent.provider.name().to_string();
    s.footer.model = agent.provider.model().to_string();
    s.footer.effort = agent.provider.effort().map(str::to_string);
    s.footer.permission_mode = agent.permission_mode.as_str().to_string();
    s.footer.usage = agent.usage;
    s.footer.context_tokens = agent.context_tokens;
    s.footer.context_window = agent.context_window;
    s.redraw();
}

/// The requested sandbox, or by default workspace-write when this system
/// supports it (falling back to off with a warning when it doesn't).
///
/// `--profile ci` does not fall back. A pull-request checkout plus an
/// unconfined shell is the outcome the profile exists to avoid. `--no-sandbox`
/// is the acknowledgement that commands may run with full permissions.
fn sandbox_policy(cli: &Cli) -> Result<sandbox::Policy> {
    if cli.no_sandbox && matches!(cli.sandbox, Some(mode) if mode != sandbox::Mode::Off) {
        anyhow::bail!("--no-sandbox cannot be combined with --sandbox");
    }
    let acknowledged = cli.no_sandbox || cli.sandbox == Some(sandbox::Mode::Off);
    let mut policy = sandbox::Policy {
        mode: if cli.no_sandbox {
            sandbox::Mode::Off
        } else {
            settings::sandbox_mode_or(cli.sandbox)
        },
        network: cli.allow_network,
        hide_git_credentials: profiles::is_ci(),
        macos_allow_pasteboard: settings::current().macos_allow_pasteboard,
        shared_caches: settings::current().sandbox_shared_caches,
        writable: Vec::new(),
        ..Default::default()
    };
    if let Err(e) = sandbox::check(&policy) {
        match sandbox::unavailable_action(cli.sandbox.is_some(), profiles::is_ci(), acknowledged) {
            sandbox::SandboxUnavailable::FailClosed
                if profiles::is_ci() && cli.sandbox.is_none() =>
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
                ui::error(&format!(
                    "sandbox unavailable ({e}); shell commands will run unconfined"
                ));
                policy.mode = sandbox::Mode::Off;
            }
        }
    }
    Ok(policy)
}

/// The line a run on a terminal starts with: version, model and its options.
fn ask_header(agent: &Agent) -> String {
    let provider = &agent.provider;
    let mut parts = vec![
        format!("nyq {}", env!("CARGO_PKG_VERSION")),
        provider.model().to_string(),
    ];
    parts.extend(provider.effort().map(str::to_string));
    parts.extend(provider.fast().then(|| "fast".to_string()));
    parts.push("nyq ask --help".into());
    parts.join(" · ")
}

/// Answer one prompt without the TUI (`nyq -p`, `nyq ask`). Exits 130 after
/// Ctrl-C and 143 after SIGTERM, cleaning up either way.
#[allow(clippy::too_many_arguments)]
async fn print_mode(
    agent: &mut Agent,
    mcp: &mut McpManager,
    servers: &[ServerConfig],
    ext: &extensions::Extensions,
    ask: &AskOpts,
    text: &mut String,
    resumed: Option<&session::Meta>,
) -> Result<()> {
    let (cancel, signal) = cancel_on_signal();
    let mut plain = ui::PlainUi::new(agent.permission_mode.is_yolo());
    // Agent effort: print mode defaults to medium (see agent/diligence.rs).
    agent.task.headless = true;
    // W9: a typed task's stdout is its JSON result alone.
    let format = ask.format();
    let reported = format != Format::Text;
    plain.quiet = ask.quiet || reported || ask.task.is_task();
    // Someone reads along: style the answer, and ask instead of denying.
    let watched = !plain.quiet
        && std::io::IsTerminal::is_terminal(&std::io::stdout())
        && std::io::IsTerminal::is_terminal(&std::io::stderr());
    plain.prompt = ask.prompt_permissions || watched;
    plain.styled = watched.then(ui::Styled::default);
    plain.record = reported.then(|| RunRecord::new(format));
    if watched {
        ui::info(&ask_header(agent));
    }
    let requests_before = agent.stats.requests;
    let session_path = agent.session.as_ref().map(|s| s.path.clone());
    let subagents = SubagentUsage::before(session_path.as_deref());
    // W9: a `--memo` hit, and the key to store a fresh result under.
    let mut memo_hit: Option<serde_json::Value> = None;
    let mut memo_key: Option<task::MemoKey> = None;
    let result = async {
        if text.trim().is_empty() && !ask.continue_recovery {
            match read_print_input(std::io::stdin(), &cancel).await? {
                Some(input) => text.push_str(&input),
                None => return Ok(TurnEnd::Cancelled),
            }
        }
        // W9: a typed task; a memo hit whose checks pass again answers
        // without calling the model.
        if let Some(spec) = ask.task.spec(text, &agent.cwd)? {
            let home = crate::config::home();
            match task::headless::memo_lookup(agent, &spec, &home, &mut plain, &cancel).await {
                task::headless::MemoLookup::Hit(v) => {
                    memo_hit = Some(v);
                    return Ok(TurnEnd::Done);
                }
                task::headless::MemoLookup::Miss(key) => memo_key = Some(key),
                task::headless::MemoLookup::Off(Some(notice)) => ui::info(&notice),
                task::headless::MemoLookup::Off(None) => {}
            }
            agent.set_task(Some(spec));
        }
        let mut images = Vec::new();
        for path in &ask.image {
            images.push(tools::image::load(&agent.cwd.join(path))?);
        }
        if let Some(meta) = resumed {
            ui::info(&format!("Resumed {} · {}", meta.id, meta.title));
            if let Some(s) = &agent.session {
                ui::recovery(&s.recovery);
            }
            ui::set_session_title(&meta.title);
        }
        if profiles::feature("extensions") {
            ext.start();
        }
        if !plain.quiet && mcp_client::ConsoleElicitor::available() {
            mcp.set_elicitor(std::sync::Arc::new(mcp_client::ConsoleElicitor));
        }
        mcp_slash::connect_profile_servers(mcp, agent, servers, true).await?;
        mcp_features::sync(agent, mcp);
        if resumed.is_some() {
            agent.adopt_transcript();
            grants::restore(agent);
        }
        // A single answer: wait for the extensions' tools and handlers first.
        ext.wait_ready(extensions::STARTUP_TIMEOUT).await;
        hooks::session_start(
            agent,
            if resumed.is_some() {
                "resume"
            } else {
                "startup"
            },
        )
        .await;
        let start = |agent: &Agent, plain: &ui::PlainUi| {
            if format == Format::Events {
                let id = agent.session.as_ref().map(|s| s.id.as_str());
                let provider = &agent.provider;
                ask_output::print_turn_start(id, provider.name(), provider.model());
            }
            plain.activity("Working");
        };
        if ask.continue_recovery {
            start(agent, &plain);
            agent.continue_turn(&mut plain, cancel.clone()).await
        } else if let Some(msg) = hooks::prompt_submit(agent, text, &cancel).await {
            Err(anyhow::anyhow!("{msg}"))
        } else {
            let (mut item, _, warning) = tools::image::user_turn(text, &agent.cwd);
            if let Some(warning) = warning {
                ui::error(&warning);
            }
            if let types::Item::User {
                images: attached, ..
            } = &mut item
            {
                attached.extend(images);
            }
            start(agent, &plain);
            agent.turn(item, &mut plain, cancel.clone()).await
        }
    }
    .await;
    ui::clear_activity();
    // W9: how a typed task ended: 0 validated, 2 exhausted or escalated.
    let typed = memo_hit.is_some() || agent.task_spec().is_some_and(|s| s.is_typed());
    let fresh = memo_hit.is_none();
    let outcome = match memo_hit.take() {
        Some(v) => Some(task::TaskOutcome::Submitted(v)),
        None => agent.take_task_outcome(),
    };
    agent.stop_verifier();
    let code = match &result {
        Ok(TurnEnd::Done) if typed => outcome.as_ref().map_or(1, task::TaskOutcome::exit_code),
        Ok(TurnEnd::Done) => 0,
        Ok(TurnEnd::Cancelled) => match signal.load(std::sync::atomic::Ordering::SeqCst) {
            0 => 130,
            n => n,
        },
        Err(_) => 1,
    };
    if let (true, Some(key), Some(task::TaskOutcome::Submitted(v))) = (fresh, &memo_key, &outcome) {
        let evidence = agent.take_memo_evidence();
        if let Err(e) =
            task::headless::memo_put(&crate::config::home(), &agent.cwd, key, v, evidence)
        {
            ui::error(&format!("could not save the --memo result: {e}"));
        }
    }
    cancel.cancel();
    tools::background::kill_all();
    mcp.shutdown().await;
    ext.shutdown().await;
    if let Some(s) = agent.session.as_mut() {
        let _ = s.flush();
    }
    if reported {
        let cancelled = matches!(result, Ok(TurnEnd::Cancelled));
        // A stopped run ends its events as they are; `--json` still tells
        // how far it got.
        if cancelled && format == Format::Events {
            return Err(Exit(code).into());
        }
        let home = crate::config::home();
        let price = pricing::for_run(
            &home,
            agent.provider.name(),
            agent.provider.model(),
            agent.provider.endpoint().as_deref(),
        );
        let session_id = agent.session.as_ref().map(|s| s.id.as_str());
        let mut value = ask_output::result(ask_output::Run {
            record: plain.record.as_ref(),
            exit_code: code,
            model: Some(agent.provider.model()),
            credential: provider::credential_source(&home, agent.provider.name()),
            session_id,
            steps: agent.stats.requests - requests_before,
            usage: Some(agent.usage),
            cost_usd: price.map(|p| p.cost(agent.usage)),
            error: result.as_ref().err(),
            cancelled,
            subagents: subagents.since(session_path.as_deref(), session_id),
        });
        value["stop_reason"] = agent.stop_reason(&result).into();
        // W9: the typed result, or why there is none.
        match &outcome {
            Some(task::TaskOutcome::Submitted(v)) => value["result"] = v.clone(),
            Some(o) => value["report"] = serde_json::to_value(o.report()).unwrap_or_default(),
            None => {}
        }
        ask_output::print_result(format, value);
        return if code == 0 {
            Ok(())
        } else {
            Err(Exit(code).into())
        };
    }
    // W9: print the validated value; a report on stderr when it gave up.
    if typed && result.is_ok() {
        match &outcome {
            Some(task::TaskOutcome::Submitted(v)) => println!("{v}"),
            Some(o) => eprintln!("{}", serde_json::to_string(&o.report()).unwrap_or_default()),
            None if matches!(result, Ok(TurnEnd::Done)) => {
                return Err(anyhow::anyhow!("the task ended without a result"));
            }
            None => {}
        }
        if code == 2 {
            return Err(Exit(2).into());
        }
    }
    match result {
        Ok(TurnEnd::Done) => Ok(()),
        Ok(TurnEnd::Cancelled) => {
            ui::info("Interrupted.");
            Err(Exit(code).into())
        }
        Err(e) => Err(e),
    }
}

/// Stdin can wait indefinitely for EOF; keep it off the async workers.
async fn read_print_input(
    mut input: impl std::io::Read + Send + 'static,
    cancel: &CancellationToken,
) -> Result<Option<String>> {
    let read = tokio::task::spawn_blocking(move || {
        let mut text = String::new();
        input.read_to_string(&mut text).map(|_| text)
    });
    tokio::select! {
        result = read => Ok(Some(result??)),
        _ = cancel.cancelled() => Ok(None),
    }
}

/// A token that fires on Ctrl-C or SIGTERM, and the exit status the signal
/// calls for (130 or 143; 0 until one arrives). Cancel the token yourself to
/// stop listening.
fn cancel_on_signal() -> (
    CancellationToken,
    std::sync::Arc<std::sync::atomic::AtomicI32>,
) {
    use std::sync::atomic::{AtomicI32, Ordering};
    let token = CancellationToken::new();
    let code = std::sync::Arc::new(AtomicI32::new(0));
    let (t, c) = (token.clone(), code.clone());
    tokio::spawn(async move {
        #[cfg(unix)]
        let term = async {
            use tokio::signal::unix::{signal, SignalKind};
            match signal(SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let term = std::future::pending::<()>();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                c.store(130, Ordering::SeqCst);
                t.cancel();
            }
            _ = term => {
                c.store(143, Ordering::SeqCst);
                t.cancel();
            }
            _ = t.cancelled() => {}
        }
    });
    (token, code)
}

/// `!cmd`: run a command yourself (unsandboxed) and show its output.
async fn shell(cmd: &str, cwd: &Path, tui: &Tui) {
    let cancel = CancellationToken::new();
    tui.screen().set_busy(Some("Running"), Some(cancel.clone()));
    let policy = sandbox::Policy {
        mode: sandbox::Mode::Off,
        ..Default::default()
    };
    let output = tools::run_shell(cmd, cwd, &policy, &cancel, None).await;
    let mut screen = tui.screen();
    screen.idle();
    screen.print_tool("bash", cmd, Some(&output));
}

fn session_lines(dir: &std::path::Path) -> Result<Vec<String>> {
    let (all, skipped) = session::list_report(dir)?;
    let mut lines = format_sessions(&all);
    lines.extend(session::skipped_warning(skipped.len()));
    Ok(lines)
}

pub(crate) fn format_sessions(all: &[session::Meta]) -> Vec<String> {
    if all.is_empty() {
        return vec!["No saved conversations.".into()];
    }
    all.iter()
        .map(|m| {
            format!(
                "{}  {}  {}  {}",
                session_label(&m.id),
                m.updated
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M"),
                m.cwd.display(),
                m.title
            )
        })
        .collect()
}

/// Switch to a saved session (`id`, id prefix or `last`), replaying it.
async fn resume_session(
    agent: &mut Agent,
    tui: &Tui,
    sessions_dir: &std::path::Path,
    which: &str,
) -> Result<()> {
    // The open session holds the file lock. Drop it before reopening, including
    // when the target is this same session, and put it back if that fails.
    let previous = agent.session.take();
    let restore_id = previous.as_ref().map(|s| s.id.clone());
    drop(previous);
    let (s, meta, items) = match session::load(sessions_dir, which, &agent.cwd) {
        Ok(loaded) => loaded,
        Err(e) => {
            if let Some(id) = restore_id {
                if let Ok((s, _, _)) = session::load(sessions_dir, &id, &agent.cwd) {
                    agent.session = Some(s);
                }
            }
            return Err(e);
        }
    };
    agent.reset(Some(s));
    commands::restore_prefs(&config::home(), agent, meta.prefs.as_ref());
    ui::replay(agent.session.as_ref().map(|s| s.path.as_path()), &items);
    agent.items = items;
    agent.adopt_transcript();
    grants::restore(agent);
    ui::info(&format!("Resumed {} · {}", meta.id, meta.title));
    if let Some(s) = &agent.session {
        ui::recovery(&s.recovery);
    }
    ui::set_session_title(&meta.title);
    settle_in(agent, tui, &meta);
    hooks::session_start(agent, "resume").await;
    Ok(())
}

/// A resumed session belongs to the folder it is opened in, and what was
/// waiting in it when nyq stopped goes back to the input.
fn settle_in(agent: &mut Agent, tui: &Tui, meta: &session::Meta) {
    let cwd = agent.cwd.clone();
    let Some(s) = &mut agent.session else { return };
    if !session::same_cwd(&meta.cwd, &cwd) {
        if let Err(e) = s.set_workspace(&cwd) {
            ui::error(&format!("could not move the session here: {e:#}"));
        }
    }
    let waiting = session::history::saved_queue(&s.path);
    if waiting.is_empty() {
        return;
    }
    let n = waiting.len();
    tui.screen().restore(waiting);
    let _ = session::history::save_queue(&s.path, &[]);
    ui::info(&if n == 1 {
        "1 message you sent before nyq stopped was not delivered. It is back in the input.".into()
    } else {
        format!("{n} messages you sent before nyq stopped were not delivered. They are back in the input.")
    });
}

/// Resume `which`, or offer a copy of it when it is open somewhere else.
/// False: the user would rather choose another one.
async fn resume_or_fork(
    agent: &mut Agent,
    tui: &Tui,
    sessions_dir: &Path,
    which: &str,
) -> Result<bool> {
    let meta = session::find(sessions_dir, which, &agent.cwd)?;
    let own = agent.session.as_ref().is_some_and(|s| s.id == meta.id);
    if own || !session::is_open(&meta.path) || !ui::menus_available() {
        resume_session(agent, tui, sessions_dir, &meta.id).await?;
        return Ok(true);
    }
    let title = match session::open_by(&meta.path) {
        Some(pid) if pid == std::process::id() => {
            "This session is open in another conversation of this nyq".to_string()
        }
        Some(pid) => format!("This session is open in another nyq (pid {pid})"),
        None => "This session is open in another nyq".to_string(),
    };
    let options = ["Fork it and continue here", "Go back"].map(String::from);
    let question = "A fork has everything up to the last finished turn.";
    if tui.pick(&title, question, &options).await != Some(0) {
        return Ok(false);
    }
    let copy = session::history::fork(sessions_dir, &meta, &agent.cwd)?;
    resume_session(agent, tui, sessions_dir, &copy).await?;
    Ok(true)
}

/// Open the session picker, on this folder's sessions or `everywhere`;
/// without a terminal, list them.
fn open_sessions(
    tui: &Tui,
    sessions_dir: &std::path::Path,
    agent: &Agent,
    everywhere: bool,
) -> Result<()> {
    if !ui::menus_available() {
        ui::list(&session_lines(sessions_dir)?);
        ui::info("  Resume one with /resume ID or /resume last.");
        return Ok(());
    }
    let all = session::list(sessions_dir)?;
    let current = agent.session.as_ref().map(|s| s.id.as_str());
    tui.screen()
        .open_sessions(all, &agent.cwd, current, everywhere);
    Ok(())
}

/// Handle a slash command. Returns Ok(false) to quit.
#[allow(clippy::too_many_arguments)]
async fn slash(
    line: &str,
    agent: &mut Agent,
    mcp: &mut McpManager,
    servers: &mut Vec<ServerConfig>,
    sessions_dir: &std::path::Path,
    tui: &Tui,
    skills: &mut Vec<skills::Skill>,
    ws: &mut workspace::Runtime,
) -> Result<bool> {
    let mut parts = line.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    let arg: Vec<&str> = parts.collect();
    match cmd {
        "/exit" | "/quit" | "/q" => return Ok(false),
        "/help" | "/?" => {
            if ui::menus_available() {
                tui.screen().open_help();
            } else {
                let lines: Vec<String> = tui
                    .screen()
                    .editor
                    .commands()
                    .iter()
                    .map(|(c, d)| format!("{c:<14} {d}"))
                    .collect();
                ui::list(&lines);
            }
            let k = ui::keys::current();
            use ui::keys::KeyAction as K;
            ui::info(&format!(
                "  !CMD run a shell command yourself (not sandboxed) · $skill or /skill sends a skill with your message\n  {} while working steers · {} queues a follow-up · {} edits the queue · {} interrupts\n  {} transcript · {} paste an image · {} reload into a ready upgrade · /keys key bindings · prompt templates: see /alias",
                k.title(K::Submit),
                k.title(K::FollowUp),
                k.title(K::Dequeue),
                k.title(K::Interrupt),
                k.title(K::ExpandTools),
                k.title(K::PasteImage),
                k.title(K::Reload),
            ));
        }
        "/new" | "/clear" => {
            commands::fresh(agent, sessions_dir)?;
            ui::set_session_title("");
            hooks::session_start(agent, "new").await;
        }
        "/reset" => commands::reset(agent)?,
        "/fork" => commands::fork(agent, tui, sessions_dir, &arg).await?,
        "/provider" if arg.is_empty() => account::slash("/setup", &arg, agent, tui).await?,
        "/provider" => account::slash(cmd, &arg, agent, tui).await?,
        "/theme" => commands::theme(&arg, tui)?,
        "/continue" => commands::continue_response(agent, tui).await?,
        "/rename" => {
            let explicit = if arg.is_empty() {
                None
            } else {
                Some(arg.join(" "))
            };
            commands::rename(agent, tui, explicit.as_deref()).await?;
        }
        "/workspace" => commands::workspace_cmd(agent, skills, ws, &arg.join(" "))?,
        "/sessions" => ui::list(&session_lines(sessions_dir)?),
        "/skills" => skill_install::command(agent, tui, skills, &arg).await?,
        "/agents" => {
            ui::list(&subagents::command(
                agent.session.as_ref().map(|s| s.path.as_path()),
                &arg,
            )?);
            if arg.first() == Some(&"send") {
                agent.start_children(&tui.ui(agent.cwd.clone()))?;
            }
        }
        "/memory" => tools::memory::slash(&config::home(), &arg, &mut agent.system),
        "/background" => tools::background::slash(&arg).await,
        "/undo" if agent.undo.is_empty() => ui::info("  Nothing to undo."),
        "/undo" => match agent.undo.undo() {
            Ok(msg) => {
                ui::info(&format!("  {msg}"));
                // Tell the model, so it doesn't assume its edit is still there.
                agent.push(types::Item::user(format!(
                    "[The user undid your last file change: {msg}]"
                )));
            }
            Err(e) => ui::info(&format!("  {e}")),
        },
        "/copy" => {
            let last = agent.items.iter().rev().find_map(|i| match i {
                types::Item::Assistant { text } if !text.trim().is_empty() => Some(text.clone()),
                _ => None,
            });
            match last {
                Some(text) => {
                    tui.screen().copy_osc52(&text);
                    let native = {
                        let text = text.clone();
                        tokio::time::timeout(
                            std::time::Duration::from_secs(3),
                            tokio::task::spawn_blocking(move || ui::tui::copy_native(&text)),
                        )
                        .await
                    };
                    let via = match native {
                        Ok(Ok(Some(tool))) => tool,
                        _ => "terminal (OSC 52)",
                    };
                    ui::info(&format!(
                        "  Copied the last answer ({} chars) via {via}.",
                        text.chars().count()
                    ));
                }
                None => ui::info("  Nothing to copy yet."),
            }
        }
        "/compact" => {
            let cancel = CancellationToken::new();
            tui.screen()
                .set_busy(Some("Compacting"), Some(cancel.clone()));
            let result = agent.compact(&mut tui.ui(agent.cwd.clone()), &cancel).await;
            tui.screen().idle();
            if !result? {
                ui::info("Interrupted.");
            }
        }
        "/resume" => match arg.first() {
            Some(&"all") => open_sessions(tui, sessions_dir, agent, true)?,
            Some(which) => {
                resume_or_fork(agent, tui, sessions_dir, which).await?;
            }
            None => open_sessions(tui, sessions_dir, agent, false)?,
        },
        "/tools" => tool_list::command(agent, tui, &arg),
        "/mcp" => mcp_slash::command(agent, mcp, servers, tui, &arg).await?,
        "/permissions" => commands::permissions(agent, tui, &config::home(), &arg).await,
        "/allowlist" => commands::allowlist(agent, &arg),
        "/hooks" => {
            hooks::command(agent, arg.first().copied());
            if arg.first().copied() == Some("trust") {
                commands::sync_prompt(agent, skills);
            }
        }
        "/extensions" => {
            if let Some(ext) = agent.hooks.extensions().cloned() {
                extensions::slash(&ext, &arg).await;
            }
        }
        "/login" | "/logout" | "/setup" => account::slash(cmd, &arg, agent, tui).await?,
        "/yolo" => commands::toggle_yolo(&config::home(), agent),
        "/usage" | "/cost" => usage::slash(
            &config::home(),
            &arg,
            agent.session.as_ref().map(|s| s.id.as_str()),
            tui,
        )?,
        "/credits" | "/balance" => {
            anyhow::ensure!(arg.is_empty(), "usage: /credits");
            let who = crate::provider::zalthar::whoami(&config::home()).await?;
            ui::list(&crate::provider::zalthar::whoami_lines(
                &who,
                Some(chrono::Utc::now()),
            ));
        }
        "/stats" => agent.stats.show(agent.usage),
        "/status" => doctor::show_agent_status(agent, mcp, servers, skills.len())?,
        "/version" => doctor::version(),
        other => ui::error(&format!("unknown command {other} (try /help)")),
    }
    Ok(true)
}

fn session_label(id: &str) -> String {
    id.chars().take(8).collect()
}

fn is_slash_command(text: &str) -> bool {
    text.trim_start().starts_with('/')
}

/// Preserve FIFO order. Consecutive chat messages still join into one turn;
/// a slash command is not pulled ahead of or skipped past a message.
fn queue_leftovers(leftover: Vec<String>) -> Vec<String> {
    let mut pending = Vec::new();
    let mut batch = String::new();
    for text in leftover {
        if is_slash_command(&text) {
            if !batch.is_empty() {
                pending.push(std::mem::take(&mut batch));
            }
            pending.push(text);
        } else if batch.is_empty() {
            batch = text;
        } else {
            batch.push_str("\n\n");
            batch.push_str(&text);
        }
    }
    if !batch.is_empty() {
        pending.push(batch);
    }
    pending
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn piped_input_keeps_the_async_worker_responsive() {
        struct WaitingInput {
            started: Option<tokio::sync::oneshot::Sender<()>>,
            release: std::sync::mpsc::Receiver<()>,
        }
        impl std::io::Read for WaitingInput {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
                if let Some(started) = self.started.take() {
                    let _ = started.send(());
                }
                let _ = self.release.recv_timeout(std::time::Duration::from_secs(2));
                Ok(0)
            }
        }
        let cancel = CancellationToken::new();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let token = cancel.clone();
        tokio::spawn(async move {
            ready.await.unwrap();
            token.cancel();
        });
        let result = read_print_input(
            WaitingInput {
                started: Some(started),
                release: wait,
            },
            &cancel,
        )
        .await;
        release.send(()).unwrap();
        assert!(result.unwrap().is_none());
        assert_eq!(
            read_print_input(
                std::io::Cursor::new("hello\nworld"),
                &CancellationToken::new()
            )
            .await
            .unwrap()
            .as_deref(),
            Some("hello\nworld")
        );
    }

    #[test]
    fn cross_provider_notice_only_for_retained_context_across_providers() {
        let note = cross_provider_notice("openai", "anthropic", true).unwrap();
        assert!(note.contains("existing conversation context"));
        assert!(note.contains("anthropic"));
        assert!(note.contains("/new"));
        assert!(cross_provider_notice("openai", "openai", true).is_none());
        assert!(cross_provider_notice("openai", "anthropic", false).is_none());
    }

    #[test]
    fn resume_flag_value_is_optional() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).unwrap();
        assert_eq!(parse(&["nyq", "-r"]).resume.as_deref(), Some(""));
        assert_eq!(parse(&["nyq", "--resume"]).resume.as_deref(), Some(""));
        assert_eq!(parse(&["nyq", "-r", "abc"]).resume.as_deref(), Some("abc"));
        assert_eq!(parse(&["nyq", "--resume=abc", "hello"]).prompt, ["hello"]);
        assert_eq!(parse(&["nyq", "hi"]).resume, None);
        assert!(parse(&["nyq", "-c"]).continue_last);
        assert_eq!(
            parse(&["nyq", "--permission-mode", "auto"])
                .permission_mode
                .as_deref(),
            Some("auto")
        );
        assert!(matches!(
            parse(&["nyq", "permissions", "--json"]).command,
            Some(Command::Permissions { json: true })
        ));
        let ask = parse(&["nyq", "ask", "hello", "world"]);
        match ask.command {
            Some(Command::Ask { prompt, .. }) => assert_eq!(prompt, ["hello", "world"]),
            _ => panic!("ask did not parse as a subcommand"),
        }
        assert!(
            matches!(parse(&["nyq", "ask"]).command, Some(Command::Ask { prompt, .. }) if prompt.is_empty())
        );
        // Ask options and -r/-c work after the subcommand, and on -p.
        match parse(&[
            "nyq",
            "ask",
            "-r",
            "abc",
            "--json",
            "--quiet",
            "--no-save",
            "--prompt-permissions",
            "--system",
            "be brief",
            "--image",
            "a.png",
            "--image=b.png",
            "--continue-recovery",
            "go",
        ]) {
            Cli {
                resume,
                command: Some(Command::Ask { prompt, opts }),
                ..
            } => {
                assert_eq!(resume.as_deref(), Some("abc"));
                assert_eq!(prompt, ["go"]);
                assert!(
                    opts.json
                        && opts.quiet
                        && opts.no_save
                        && opts.prompt_permissions
                        && opts.continue_recovery
                );
                assert_eq!(opts.system.as_deref(), Some("be brief"));
                assert_eq!(opts.image.len(), 2);
            }
            _ => panic!("ask options did not parse"),
        }
        assert!(parse(&["nyq", "ask", "-c", "hi"]).continue_last);
        let print = parse(&["nyq", "-p", "--json", "hi"]);
        assert!(print.print && print.ask.json && print.ask.print_only());
        assert_eq!(
            parse(&[
                "nyq",
                "--context-limit",
                "skill_catalog_bytes=off",
                "ask",
                "x"
            ])
            .context_limit,
            ["skill_catalog_bytes=off"]
        );
        let dirs = parse(&[
            "nyq",
            "--add-dir",
            "/a",
            "--add-dir=/b",
            "--no-additional-dirs",
            "ask",
            "hi",
        ]);
        assert_eq!(
            dirs.add_dir,
            [
                std::path::PathBuf::from("/a"),
                std::path::PathBuf::from("/b")
            ]
        );
        assert!(dirs.no_additional_dirs);
        assert!(matches!(dirs.command, Some(Command::Ask { .. })));
        assert!(matches!(
            parse(&["nyq", "session", "show"]).command,
            Some(Command::Session { action: Some(SessionCommand::Show { which, json: false }), .. }) if which == "last"
        ));
        assert!(matches!(
            parse(&["nyq", "session"]).command,
            Some(Command::Session { action: None, .. })
        ));
        assert!(matches!(
            parse(&["nyq", "session", "abc123"]).command,
            Some(Command::Session { action: Some(SessionCommand::Other(args)), .. }) if args == ["abc123"]
        ));
        assert!(matches!(
            parse(&["nyq", "session", "resume"]).command,
            Some(Command::Session {
                action: Some(SessionCommand::Resume { which: None }),
                ..
            })
        ));
        assert!(matches!(
            parse(&["nyq", "resume", "last"]).command,
            Some(Command::Resume { which: Some(w) }) if w == "last"
        ));
        assert!(matches!(
            parse(&["nyq", "session", "delete", "abc"]).command,
            Some(Command::Session { action: Some(SessionCommand::Delete { which }), .. }) if which == "abc"
        ));
        assert!(matches!(
            parse(&["nyq", "sessions", "--all", "--limit", "5", "--json"]).command,
            Some(Command::Sessions {
                action: None,
                all: true,
                limit: Some(5),
                json: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["nyq", "sessions", "--limit", "0"]).is_err());
        assert!(matches!(
            parse(&["nyq", "sessions", "list", "--json"]).command,
            Some(Command::Sessions {
                action: Some(_),
                all: false,
                json: true,
                ..
            })
        ));
        assert!(Cli::try_parse_from(["nyq", "sessions", "show"]).is_err());
        assert!(matches!(
            parse(&["nyq", "session", "migrate", "--all", "--json"]).command,
            Some(Command::Session {
                action: Some(SessionCommand::Migrate {
                    which: None,
                    all: true,
                    json: true
                }),
                ..
            })
        ));
        assert!(matches!(
            parse(&["nyq", "session", "migrate", "abc"]).command,
            Some(Command::Session {
                action: Some(SessionCommand::Migrate { which: Some(w), all: false, .. }),
                ..
            }) if w == "abc"
        ));
        assert!(Cli::try_parse_from(["nyq", "session", "migrate"]).is_err());
        assert!(Cli::try_parse_from(["nyq", "session", "migrate", "abc", "--all"]).is_err());
        assert!(matches!(
            parse(&["nyq", "logout"]).command,
            Some(Command::Logout { provider: None })
        ));
        assert!(matches!(
            parse(&["nyq", "acp", "--log-file", "/tmp/x.log"]).command,
            Some(Command::Acp {
                log_file: Some(_),
                ..
            })
        ));
        // What `authMethods` tells editors to add to their command.
        assert!(matches!(
            parse(&["nyq", "acp", "--login"]).command,
            Some(Command::Acp { login: true, .. })
        ));
        assert!(matches!(
            parse(&["nyq", "workspace"]).command,
            Some(Command::Workspace {
                action: None,
                json: false
            })
        ));
        assert!(matches!(
            parse(&["nyq", "workspace", "--json"]).command,
            Some(Command::Workspace {
                action: None,
                json: true
            })
        ));
        assert!(matches!(
            parse(&["nyq", "workspace", "add", "lib"]).command,
            Some(Command::Workspace {
                action: Some(crate::cli::WorkspaceCommand::Add { .. }),
                ..
            })
        ));
        for args in [
            ["nyq", "doctor", "--json"],
            ["nyq", "models", "--json"],
            ["nyq", "usage", "--json"],
        ] {
            assert!(Cli::try_parse_from(args).is_ok(), "{args:?}");
        }
        assert!(matches!(
            parse(&["nyq", "mcp", "list", "--connect", "--json"]).command,
            Some(Command::Mcp {
                action: mcp_cli::McpCommand::List {
                    connect: true,
                    json: true
                }
            })
        ));
        match parse(&[
            "nyq",
            "mcp",
            "add",
            "--transport",
            "http",
            "web",
            "https://x.test/mcp",
        ])
        .command
        {
            Some(Command::Mcp {
                action:
                    mcp_cli::McpCommand::Add {
                        transport, command, ..
                    },
            }) => {
                assert_eq!(
                    (transport.as_deref(), command),
                    (Some("http"), vec!["https://x.test/mcp".to_string()])
                );
            }
            _ => panic!("mcp add --transport did not parse"),
        }
        assert!(matches!(
            parse(&["nyq", "mcp", "auth", "web"]).command,
            Some(Command::Mcp {
                action: mcp_cli::McpCommand::Login { .. }
            })
        ));
        assert!(Cli::try_parse_from(["nyq", "workspace", "add"]).is_err());
        assert!(
            matches!(parse(&["nyq", "provider", "xai"]).command, Some(Command::Provider { name: Some(n) }) if n == "xai")
        );
        match parse(&[
            "nyq", "mcp", "add", "fs", "--env", "A=1", "--", "npx", "-y", "srv",
        ])
        .command
        {
            Some(Command::Mcp {
                action:
                    mcp_cli::McpCommand::Add {
                        name, env, command, ..
                    },
            }) => {
                assert_eq!(
                    (name.as_str(), env, command),
                    (
                        "fs",
                        vec!["A=1".to_string()],
                        vec!["npx".to_string(), "-y".into(), "srv".into()]
                    )
                );
            }
            _ => panic!("mcp add did not parse"),
        }
        assert!(matches!(
            parse(&["nyq", "mcp", "trust", "approve", "x"]).command,
            Some(Command::Mcp {
                action: mcp_cli::McpCommand::Trust {
                    action: Some(mcp_cli::TrustAction::Approve { .. })
                }
            })
        ));
        assert!(Cli::try_parse_from(["nyq", "session", "delete"]).is_err());
    }

    #[test]
    fn instances_takes_a_small_number() {
        let parse = |n: &str| Cli::try_parse_from(["nyq", "--instances", n]);
        assert_eq!(parse("3").unwrap().instances, Some(3));
        for bad in ["0", "10", "two", "-1"] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    /// What one conversation is allowed stays with it, and one that opens
    /// later starts with the mode nyq was started with.
    #[tokio::test]
    async fn grants_and_modes_do_not_reach_another_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let l = Launch {
            cli: Cli::try_parse_from([
                "nyq",
                "--provider",
                "ollama",
                "-m",
                "stub",
                "--sandbox",
                "off",
            ])
            .unwrap(),
            home: dir.path().join("home"),
            sessions_dir: dir.path().join("home/sessions"),
            cwd: dir.path().to_path_buf(),
            permission_mode: permissions::Mode::Ask,
            args: Vec::new(),
            upgrader: Default::default(),
        };
        let open = || Conversation::prepare(&l, extensions::Mode::Print, true, None).unwrap();
        let (mut a, b) = (open(), open());
        a.agent.allowed.insert("bash:touch".into());
        std::sync::Arc::make_mut(&mut a.agent.permissions)
            .session_rules
            .push(grants::SessionRule {
                id: 1,
                allow: true,
                tool: "bash".into(),
                args: serde_json::json!({"command": "ls"}),
            });
        commands::cycle_permission_mode(&mut a.agent);
        a.agent.push(types::Item::user("only here"));
        let later = open();
        for other in [&b, &later] {
            assert!(other.agent.allowed.is_empty());
            assert!(other.agent.permissions.session_rules.is_empty());
            assert_eq!(other.agent.permission_mode, permissions::Mode::Ask);
            assert!(other.agent.items.is_empty());
            let id = |c: &Conversation| c.agent.session.as_ref().unwrap().id.clone();
            assert_ne!(id(&a), id(other));
        }
    }

    #[test]
    fn relaunch_knows_every_option_that_takes_a_value() {
        use clap::CommandFactory;
        let cmd = Cli::command();
        for arg in cmd.get_arguments().filter(|a| !a.is_positional()) {
            let long = format!("--{}", arg.get_long().unwrap_or_default());
            let takes = arg.get_action().takes_values();
            if long == "--resume" {
                continue;
            }
            assert_eq!(
                auto_upgrade::VALUE_LONG.contains(&long.as_str()),
                takes,
                "{long}"
            );
            if let Some(short) = arg.get_short() {
                assert_eq!(
                    auto_upgrade::VALUE_SHORT.contains(&short),
                    takes,
                    "-{short}"
                );
            }
        }
    }

    #[test]
    fn effort_command_and_thinking_alias_are_discoverable() {
        assert!(COMMANDS.iter().any(|(cmd, _)| *cmd == "/effort"));
        for name in ["/effort", "/thinking"] {
            assert!(COMMANDS
                .iter()
                .any(|(cmd, _)| *cmd == slash::canonical(name)));
        }
    }

    #[test]
    fn session_id_prefix_is_char_aligned() {
        assert_eq!(session_label("ééééé"), "ééééé");
        assert_eq!(session_label("ééééééééEXTRA").chars().count(), 8);
        assert!(is_slash_command("  /model x"));
        assert!(!is_slash_command("  model"));
    }

    #[test]
    fn queued_slash_commands_stay_in_order() {
        assert_eq!(
            queue_leftovers(vec!["/new".into(), "next prompt".into(), "/compact".into()]),
            vec!["/new".to_string(), "next prompt".into(), "/compact".into()]
        );
        assert_eq!(
            queue_leftovers(vec!["one".into(), "two".into(), "/new".into()]),
            vec!["one\n\ntwo".to_string(), "/new".into()]
        );
    }
}
