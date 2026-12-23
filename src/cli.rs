//! The command-line surface: clap definitions and a handler for every
//! subcommand that runs without opening a conversation.
//!
//! `main::run` loads configuration and resolves the permission mode, then
//! hands the parsed command here. [`Ctx::dispatch`] reports whether it ran a
//! command, so the caller knows whether to stop or carry on into the
//! interactive or print path.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::account;
use crate::acp;
use crate::ask_output::Format;
use crate::bench;
use crate::config;
use crate::config_cli;
use crate::doctor;
use crate::export;
use crate::extensions;
use crate::github;
use crate::login;
use crate::mcp_cli;
use crate::permissions;
use crate::record_tape;
use crate::sandbox;
use crate::session;
use crate::settings;
use crate::themes;
use crate::tools;
use crate::upgrade;
use crate::usage;
use crate::workspace;

#[derive(Parser)]
#[command(
    name = "nyq",
    version,
    disable_version_flag = true,
    // A repeated flag takes its last value.
    args_override_self = true,
    about = "A small, friendly coding agent for your terminal"
)]
pub struct Cli {
    /// Start the conversation with this message.
    pub prompt: Vec<String>,
    /// Print version.
    #[arg(short = 'v', short_alias = 'V', long, action = clap::ArgAction::Version)]
    pub version: Option<bool>,
    /// Answer the prompt non-interactively and exit (reads stdin if no prompt).
    #[arg(short, long)]
    pub print: bool,
    #[command(flatten)]
    pub ask: AskOpts,
    /// Record interactive terminal output under <home>/tapes/<session>.cast.
    #[arg(long)]
    pub record: bool,
    /// Model id (overrides config).
    #[arg(short, long, global = true)]
    pub model: Option<String>,
    /// Provider: zalthar (nyq Pro), anthropic, deepseek, openai, ollama, opencode-go, opencode, xai or a custom id.
    #[arg(long, global = true)]
    pub provider: Option<String>,
    /// Run tools without asking for approval (also --yolo).
    #[arg(long = "full-access", alias = "yolo", global = true, overrides_with_all = ["mode_ask", "mode_auto"])]
    pub yolo: bool,
    /// Permission mode: ask (default), auto, or full-access. Overrides --yolo and settings.
    /// In a repository you do not trust, auto is risky: the classifier approves
    /// most changes without asking.
    #[arg(long, global = true, value_name = "MODE", overrides_with_all = ["mode_ask", "mode_auto"])]
    pub permission_mode: Option<String>,
    /// Same as --permission-mode ask.
    #[arg(long = "ask", id = "mode_ask", global = true, overrides_with_all = ["mode_auto", "yolo", "permission_mode"])]
    pub mode_ask: bool,
    /// Same as --permission-mode auto.
    #[arg(long = "auto", id = "mode_auto", global = true, overrides_with_all = ["mode_ask", "yolo", "permission_mode"])]
    pub mode_auto: bool,
    /// Reasoning effort for this run: auto or a level the model supports.
    #[arg(long, global = true, value_name = "LEVEL")]
    pub effort: Option<String>,
    /// Turn fast mode on for this run.
    #[arg(long, global = true, overrides_with = "no_fast")]
    pub fast: bool,
    /// Turn fast mode off for this run.
    #[arg(long, global = true, overrides_with = "fast")]
    pub no_fast: bool,
    /// Confine shell commands the model runs [default: workspace-write where supported].
    #[arg(long, value_enum, global = true)]
    pub sandbox: Option<sandbox::Mode>,
    /// Run shell commands with no sandbox. Required to acknowledge that
    /// `--profile ci` may run unconfined when the sandbox cannot be enforced.
    #[arg(long, global = true)]
    pub no_sandbox: bool,
    /// Allow network access from sandboxed shell commands.
    #[arg(long, global = true)]
    pub allow_network: bool,
    /// In `--profile ci`, load repository instruction files as project
    /// instructions. Without this flag they are shown only as untrusted
    /// project content. `ci_trust_repo` in your own settings is the same opt-in.
    #[arg(long, global = true)]
    pub trust_repo: bool,
    /// Add a workspace directory for this run. Repeatable.
    #[arg(long = "add-dir", value_name = "PATH", global = true)]
    pub add_dir: Vec<PathBuf>,
    /// Ignore additional directories saved for this workspace.
    #[arg(long = "no-additional-dirs", global = true)]
    pub no_additional_dirs: bool,
    /// Continue the most recent conversation in this directory.
    #[arg(short = 'c', long = "continue", global = true)]
    pub continue_last: bool,
    /// Resume a saved conversation by id (or id prefix); without an id, pick one.
    #[arg(short, long, value_name = "ID", num_args = 0..=1, default_missing_value = "", global = true)]
    pub resume: Option<String>,
    /// Override a prompt budget for this run: NAME=BYTES or NAME=off. Repeatable.
    #[arg(long = "context-limit", value_name = "NAME=BYTES", global = true)]
    pub context_limit: Vec<String>,
    /// Open N conversations (1-9) in this window. Down on an empty input,
    /// Ctrl+X or /instances lists them to switch; /launch opens one more.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u8).range(1..=crate::ui::instances::MAX as i64))]
    pub instances: Option<u8>,
    /// Show developer-only commands (`/tools`) for this run. Also NYQ_DEBUG=1.
    #[arg(long, global = true)]
    pub debug: bool,
    /// Print without colors. Also NO_COLOR=1 and TERM=dumb.
    #[arg(long, global = true)]
    pub no_color: bool,
    /// Settings profile for this run: default, minimal, ci, sdk, or a file
    /// in ~/.nyq/profiles. Also NYQ_PROFILE.
    #[arg(long, global = true, value_name = "NAME")]
    pub profile: Option<String>,
    /// Print the resolved settings with each key's source layer, then exit.
    #[arg(long, global = true)]
    pub dump_config: bool,
    /// Override a resolved setting for this run: KEY=VALUE (dotted keys for
    /// nested fields, values parse as JSON). Repeatable. Also --config.
    #[arg(
        long = "set",
        alias = "config",
        value_name = "KEY=VALUE",
        global = true
    )]
    pub set: Vec<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

impl Cli {
    /// The permission mode asked for by `--permission-mode`, `--ask` or `--auto`.
    pub fn mode_flag(&self) -> Option<&str> {
        self.permission_mode
            .as_deref()
            .or(self.mode_ask.then_some("ask"))
            .or(self.mode_auto.then_some("auto"))
    }

    /// The command a one-word prompt is a typo of: `nyq stauts`. Short words
    /// (`next`), a different first letter, and flags that already say the word
    /// is a prompt (`-p`, `--json`, `-r`, …) are never treated as typos.
    pub fn misspelled_command(&self) -> Option<(&str, String)> {
        use clap::CommandFactory;
        let [word] = self.prompt.as_slice() else {
            return None;
        };
        let is_prompt = self.print
            || self.ask.format() != Format::Text
            || self.ask.quiet
            || self.ask.no_save
            || self.continue_last
            || self.resume.is_some();
        if self.command.is_some() || is_prompt || word.len() < 5 {
            return None;
        }
        Cli::command()
            .get_subcommands()
            .flat_map(|c| std::iter::once(c.get_name()).chain(c.get_all_aliases()))
            .filter(|name| name.len() >= 5 && name.chars().next() == word.chars().next())
            .find(|name| strsim::osa_distance(name, word) == 1)
            .map(|name| (word.as_str(), name.to_string()))
    }

    /// `--fast` or `--no-fast`, when given.
    pub fn fast_flag(&self) -> Option<bool> {
        self.fast.then_some(true).or(self.no_fast.then_some(false))
    }
}

/// Options for one non-interactive answer (`nyq ask`, `nyq -p`).
#[derive(clap::Args, Clone, Default)]
pub struct AskOpts {
    /// Print one JSON object with the answer, tool calls and exit code (implies -p).
    #[arg(long, overrides_with = "stream_events")]
    pub json: bool,
    /// Print a JSON line for each event as it happens, the result last (implies -p).
    #[arg(long, overrides_with = "json")]
    pub stream_events: bool,
    /// Don't print the assistant's text; with --json only the JSON is printed (implies -p).
    #[arg(long)]
    pub quiet: bool,
    /// Replace the built-in base system prompt for this run.
    #[arg(long, value_name = "TEXT")]
    pub system: Option<String>,
    /// Don't create or save a session (implies -p; not with --resume or --continue).
    #[arg(long)]
    pub no_save: bool,
    /// Ask y/N on the terminal for permission requests also with --json,
    /// --stream-events or --quiet, or when the output goes elsewhere.
    #[arg(long)]
    pub prompt_permissions: bool,
    /// Attach an image to the prompt. Repeatable.
    #[arg(long, value_name = "PATH")]
    pub image: Vec<PathBuf>,
    /// Stop a shell command after this many seconds, whatever the model asked for.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,
    /// Continue the interrupted or cut-off response of the resumed session (with -r ID or -c).
    #[arg(long)]
    pub continue_recovery: bool,
    // W9: typed tasks (`--schema`, `--validate`, `--budget`, `--memo`).
    #[command(flatten)]
    pub task: crate::task::headless::TaskOpts,
}

impl AskOpts {
    /// Options that only make sense without the interactive terminal.
    pub fn print_only(&self) -> bool {
        self.format() != Format::Text
            || self.quiet
            || self.no_save
            || self.continue_recovery
            || self.timeout.is_some()
            || self.task.is_task()
    }

    /// How stdout reports the run.
    pub fn format(&self) -> Format {
        match (self.json, self.stream_events) {
            (true, _) => Format::Json,
            (_, true) => Format::Events,
            _ => Format::Text,
        }
    }
}

#[derive(Subcommand)]
pub enum Command {
    /// Play an asciicast v2 terminal tape.
    Replay {
        tape: PathBuf,
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
    },
    /// List saved conversations from this directory (newest first).
    Sessions {
        /// `list` is the same as `nyq sessions`; `convert` brings every
        /// session of an older format up to date (`nyq session migrate --all`).
        #[arg(value_name = "ACTION", value_parser = ["list", "convert"])]
        action: Option<String>,
        /// Only conversations open in a running nyq, with their subagents.
        #[arg(long, conflicts_with_all = ["limit", "cursor"])]
        live: bool,
        /// Continue after this session id, the last one of the previous page.
        #[arg(long, value_name = "ID")]
        cursor: Option<String>,
        /// Include every directory.
        #[arg(long)]
        all: bool,
        /// Show at most this many (1-100).
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=100))]
        limit: Option<u16>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resume a saved conversation (same as -r): an id, a unique prefix, or `last`.
    Resume { which: Option<String> },
    /// Answer one prompt and exit (same as -p). Reads stdin when no prompt is given.
    Ask {
        /// The request. When omitted, nyq reads stdin.
        prompt: Vec<String>,
        #[command(flatten)]
        opts: AskOpts,
    },
    /// Inspect, resume, or delete a saved conversation (`nyq session ID` shows one).
    Session {
        #[command(subcommand)]
        action: Option<SessionCommand>,
        /// Show the session with exactly this id.
        #[arg(long, value_name = "ID")]
        id: Option<String>,
        /// Show only the last N finished turns, in full (1-1000).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=1000))]
        tail: Option<u16>,
    },
    /// List, add, or remove additional workspace directories.
    Workspace {
        #[command(subcommand)]
        action: Option<WorkspaceCommand>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Summarize recorded usage (default: 30 days).
    Usage {
        /// `today` and `month` start at local midnight and on the first.
        #[arg(long, value_enum, default_value = "30d")]
        period: usage::Period,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the nyq Pro plan and its live usage windows.
    #[command(visible_alias = "balance")]
    Credits {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show configuration and runtime status without contacting providers.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Print the permission mode and persistent rules.
    Permissions {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check that nyq is set up and healthy; name areas to check only those.
    Doctor(doctor::Args),
    /// List the same provider model catalog as the interactive picker.
    Models {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Sign in to nyq Pro, the only sign-in. Other providers use their API
    /// key environment variable or /setup → Connections.
    Login {
        /// nyq Pro: zalthar, nyq-pro or nyqpro [default: nyq Pro].
        provider: Option<String>,
        /// Paste a nyq Pro API key on stdin instead of a browser sign-in.
        #[arg(long)]
        api_key: bool,
        /// Print the sign-in URL without opening a browser.
        #[arg(long)]
        no_browser: bool,
    },
    /// Sign out of nyq Pro; without a provider, also delete sign-ins older
    /// versions stored (ChatGPT, Grok, API keys in auth.json).
    Logout {
        /// nyq Pro: zalthar, nyq-pro or nyqpro [default: every stored sign-in].
        provider: Option<String>,
    },
    /// Run as an Agent Client Protocol (ACP) agent over stdio, for editors like Zed.
    Acp {
        /// Append request and error logs to this file (stdout carries the protocol).
        #[arg(long, value_name = "PATH")]
        log_file: Option<PathBuf>,
        /// Sign in to nyq Pro and exit; editors run this in a terminal.
        #[arg(long)]
        login: bool,
    },
    /// Draft a pull request for the current branch with the model; publish it with gh.
    Pr {
        /// Publish without asking (the branch is still pushed only after confirmation).
        #[arg(long, alias = "create")]
        publish: bool,
        /// Open the pull request as a draft.
        #[arg(long)]
        draft: bool,
        /// Base branch [default: the repository's default branch].
        #[arg(long, value_name = "BRANCH")]
        base: Option<String>,
        /// Extra context for the draft.
        context: Vec<String>,
    },
    /// Draft a GitHub issue from the context and repository state; publish it with gh.
    Issue {
        /// Publish without asking.
        #[arg(long, alias = "create")]
        publish: bool,
        /// What the issue is about.
        context: Vec<String>,
    },
    /// List, read or change settings.
    Config {
        #[command(subcommand)]
        action: Option<config_cli::ConfigCommand>,
    },
    /// List, check or choose color themes; yours go in ~/.nyq/themes.
    Theme {
        #[command(subcommand)]
        action: Option<themes::ThemeCommand>,
    },
    /// Print a shell completion script, e.g. `eval "$(nyq completion bash)"`.
    Completion { shell: config_cli::Shell },
    /// Upgrade nyq to the newest release (verifies SHA256SUMS and binary format).
    #[command(visible_alias = "update")]
    Upgrade {
        /// Release channel; remembered for later upgrades [default: stable].
        #[arg(long, value_enum)]
        channel: Option<upgrade::Channel>,
        /// Only report whether an update is available.
        #[arg(long)]
        check: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Choose the default provider (zalthar, anthropic, deepseek, opencode-go, opencode, xai, openai, ollama or a custom id).
    Provider { name: Option<String> },
    /// Show sign-in status per provider and the default; on a terminal, set them up.
    Setup,
    /// Manage MCP servers and project trust without opening the interactive shell.
    Mcp {
        #[command(subcommand)]
        action: mcp_cli::McpCommand,
    },
    /// List, install or remove extensions (alias: ext).
    #[command(alias = "ext")]
    Extensions {
        #[command(subcommand)]
        action: extensions::cli::ExtCommand,
    },
    /// Export a saved conversation locally (never uploaded anywhere).
    Export {
        /// Session id, a unique prefix, or `last`; omit with --all.
        which: Option<String>,
        /// Export every saved conversation (-o names a directory then).
        #[arg(long)]
        all: bool,
        /// Scrub credentials, anonymize paths (~ for home, <ws> for the
        /// workspace) and drop images. This is the default.
        #[arg(long, hide = true, conflicts_with = "no_redact")]
        redact: bool,
        /// Export the transcript verbatim: no credential scrubbing, path
        /// anonymization or image removal.
        #[arg(long = "no-redact")]
        no_redact: bool,
        /// Output format.
        #[arg(long, value_enum, default_value = "jsonl")]
        format: export::Format,
        /// Output file (or directory for --all); `-` is stdout.
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Run benchmark tasks headlessly, or compare two result files.
    Bench {
        #[command(subcommand)]
        action: BenchCommand,
    },
}

#[derive(Subcommand)]
pub enum BenchCommand {
    /// Run every task directory under DIR (one `task.toml` each) headless
    /// and record one JSONL result per task.
    Run {
        /// Directory of task folders (see bench/examples).
        dir: PathBuf,
        /// Override a resolved setting in each task run: key=value. Repeatable.
        #[arg(long = "ablate", value_name = "KEY=VALUE")]
        ablate: Vec<String>,
        /// Write results to this file (default: stdout).
        #[arg(short, long, value_name = "PATH")]
        output: Option<PathBuf>,
    },
    /// Compare two bench JSONL result files side by side.
    Report {
        /// First results file (the baseline, column A).
        a: PathBuf,
        /// Second results file (column B).
        b: PathBuf,
    },
}

#[derive(Subcommand)]
pub enum SessionCommand {
    /// Copy readable items to a new session, skipping broken lines.
    Recover {
        which: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add the current format version to an older session (or, with --all,
    /// to every one that needs it).
    Migrate {
        /// Session id, a unique prefix, or `last`; omit with --all.
        #[arg(required_unless_present = "all", conflicts_with = "all")]
        which: Option<String>,
        /// Migrate every saved session in an older format.
        #[arg(long)]
        all: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a session's diagnostic records: turns, model requests and
    /// errors, tool calls with their outcome, subagent work.
    Events {
        /// Session id, a unique prefix, or `last`.
        #[arg(default_value = "last")]
        which: String,
        /// How many of the newest records to show.
        #[arg(long, default_value_t = 200)]
        limit: usize,
        /// Print the records as JSON lines.
        #[arg(long)]
        json: bool,
    },
    /// Print a transcript summary.
    Show {
        /// Session id, a unique prefix, or `last`.
        #[arg(default_value = "last")]
        which: String,
        /// Print the metadata and stored items as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Resume a saved conversation (same as -r).
    Resume {
        /// Session id, a unique prefix, or `last`. Omit to pick one.
        which: Option<String>,
    },
    /// Delete a saved conversation.
    Delete {
        /// Session id, a unique prefix, or `last`.
        which: String,
    },
    /// `nyq session ID`: show that conversation.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand)]
pub enum WorkspaceCommand {
    /// List the primary directory and additional directories.
    List,
    /// Persist an existing directory for this workspace.
    Add { path: PathBuf },
    /// Remove a saved or launch-only additional directory.
    Remove { path: PathBuf },
    /// Remove every saved additional directory for this workspace.
    Clear,
}

/// The settings a subcommand handler reads, gathered once by `main::run`.
pub struct Ctx<'a> {
    pub cli: &'a Cli,
    pub home: &'a Path,
    pub sessions_dir: &'a Path,
    pub cwd: &'a Path,
    pub permission_mode: permissions::Mode,
    /// The permission mode was set on the command line (not just saved).
    pub explicit_mode: bool,
}

impl Ctx<'_> {
    /// Run the parsed subcommand, if any: `true` when it ran and the process
    /// is done, `false` when the interactive or print path should carry on.
    pub async fn dispatch(self, command: Option<Command>) -> Result<bool> {
        let Some(command) = command else {
            return Ok(false);
        };
        match command {
            // These three continue into a conversation.
            Command::Ask { .. } | Command::Resume { .. } => return Ok(false),
            Command::Session { action, id, tail } => return self.session(action, id, tail).await,

            Command::Replay { tape, speed } => record_tape::replay(&tape, speed).await?,
            Command::Sessions {
                action: Some(action),
                json,
                ..
            } if action == "convert" => self.migrate_all(json)?,
            Command::Sessions {
                all,
                live: true,
                json,
                ..
            } => list_live(self.sessions_dir, (!all).then_some(self.cwd), json)?,
            Command::Sessions {
                all,
                limit,
                cursor,
                json,
                ..
            } => list_sessions(
                self.sessions_dir,
                (!all).then_some(self.cwd),
                limit,
                cursor.as_deref(),
                json,
            )?,
            Command::Workspace { action, json } => {
                let request = match &action {
                    None | Some(WorkspaceCommand::List) => workspace::CliRequest::List,
                    Some(WorkspaceCommand::Add { path }) => workspace::CliRequest::Add(path),
                    Some(WorkspaceCommand::Remove { path }) => workspace::CliRequest::Remove(path),
                    Some(WorkspaceCommand::Clear) => workspace::CliRequest::Clear,
                };
                workspace::run_cli(self.home, self.cwd, request, json)?
            }
            Command::Usage { period, json } => usage::show_cli(self.home, period, json)?,
            Command::Credits { json } => {
                let who = crate::provider::zalthar::whoami(self.home).await?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&who)?);
                } else {
                    crate::provider::zalthar::whoami_lines(&who, Some(chrono::Utc::now()))
                        .iter()
                        .for_each(|line| println!("{line}"));
                }
            }
            Command::Status { json } => {
                let (notice, provider) = config::provider_with_notice(
                    self.home,
                    self.cli.provider.as_deref(),
                    self.cli.model.as_deref(),
                );
                config::show_notice(notice.as_deref());
                let provider = provider.ok();
                doctor::cli_status(
                    self.home,
                    self.cwd,
                    provider.as_deref(),
                    &self.policy(),
                    json,
                )?
            }
            Command::Permissions { json } => {
                account::cli_permissions(self.home, self.cwd, self.permission_mode, json)?
            }
            Command::Doctor(args) => {
                let (notice, provider) = config::provider_with_notice(
                    self.home,
                    self.cli.provider.as_deref(),
                    self.cli.model.as_deref(),
                );
                config::show_notice(notice.as_deref());
                let provider = provider.ok();
                let facts = doctor::Facts {
                    permission_mode: self.permission_mode,
                    sessions_dir: self.sessions_dir,
                };
                doctor::doctor(
                    self.home,
                    self.cwd,
                    provider.as_deref(),
                    &self.policy(),
                    &facts,
                    &args,
                )
                .await?
            }
            Command::Models { json } => doctor::models(self.home, json).await?,
            Command::Login {
                provider,
                api_key,
                no_browser,
            } => self.login(provider, api_key, no_browser).await?,
            Command::Logout { provider } => self.logout(provider).await?,
            Command::Acp { login: true, .. } => self.login(None, false, false).await?,
            Command::Acp { log_file, .. } => self.acp(log_file).await?,
            Command::Pr {
                publish,
                draft,
                base,
                context,
            } => {
                self.github(github::Workflow::PullRequest, publish, draft, base, context)
                    .await?
            }
            Command::Issue { publish, context } => {
                self.github(github::Workflow::Issue, publish, false, None, context)
                    .await?
            }
            Command::Config { action } => config_cli::run(self.home, action)?,
            Command::Theme { action } => themes::run(self.home, action)?,
            Command::Completion { shell } => config_cli::print(&config_cli::completion(shell))?,
            Command::Upgrade {
                channel,
                check,
                json,
            } => upgrade::run(self.home, channel, check, json).await?,
            Command::Provider { name } => account::cli_provider(self.home, name.as_deref())?,
            Command::Setup => account::cli_setup(self.home).await?,
            Command::Mcp { action } => mcp_cli::run(self.home, self.cwd, action).await?,
            Command::Extensions { action } => {
                extensions::cli::run(self.home, self.cwd, action).await?
            }
            Command::Export {
                which,
                all,
                redact,
                no_redact,
                format,
                output,
            } => export::run(
                self.sessions_dir,
                self.cwd,
                which.as_deref(),
                all,
                redact || !no_redact,
                format,
                output.as_deref(),
            )?,
            Command::Bench { action } => match action {
                BenchCommand::Run {
                    dir,
                    ablate,
                    output,
                } => {
                    bench::run(
                        &dir,
                        self.cli.profile.clone(),
                        &ablate,
                        output.as_deref(),
                        self.cli.model.as_deref(),
                        self.cli.provider.as_deref(),
                    )
                    .await?
                }
                BenchCommand::Report { a, b } => bench::report(&a, &b)?,
            },
        }
        Ok(true)
    }

    /// `nyq session …`: inspect, migrate, recover or delete a saved conversation.
    async fn session(
        &self,
        action: Option<SessionCommand>,
        id: Option<String>,
        tail: Option<u16>,
    ) -> Result<bool> {
        if id.is_some() || (action.is_none() && tail.is_some()) {
            anyhow::ensure!(action.is_none(), "--id names the session to show");
            self.show_session(id.as_deref().unwrap_or("last"), id.is_some(), tail, false)?;
            return Ok(true);
        }
        match action {
            // A resume continues into the interactive or print path.
            Some(SessionCommand::Resume { .. }) => return Ok(false),
            None => session::print_summary(self.sessions_dir, "last", self.cwd, false)?,
            Some(SessionCommand::Recover { which, json }) => {
                let (id, kept, skipped) = session::recover(self.sessions_dir, &which, self.cwd)?;
                if json {
                    println!(
                        "{}",
                        serde_json::json!({"id": id, "kept": kept, "skipped": skipped})
                    );
                } else {
                    println!("Recovered {id}: {kept} items, {skipped} broken lines skipped");
                }
            }
            Some(SessionCommand::Migrate {
                which: None,
                all: true,
                json,
            }) => self.migrate_all(json)?,
            Some(SessionCommand::Migrate { which, json, .. }) => {
                let which = which.ok_or_else(|| {
                    anyhow::anyhow!("usage: nyq session migrate <ID|last> or --all")
                })?;
                let changed = session::migrate(self.sessions_dir, &which, self.cwd)?;
                if json {
                    println!("{}", serde_json::json!({"migrated": changed}));
                } else {
                    println!(
                        "{}",
                        if changed {
                            "Session migrated"
                        } else {
                            "Session already current"
                        }
                    );
                }
            }
            Some(SessionCommand::Events { which, limit, json }) => {
                let meta = session::find(self.sessions_dir, &which, self.cwd)?;
                let records = crate::events::tail(&meta.path, limit);
                if json {
                    for r in &records {
                        println!("{r}");
                    }
                } else if records.is_empty() {
                    println!(
                        "No diagnostic records for {} (older nyq versions kept none).",
                        meta.id
                    );
                } else {
                    for line in crate::events::render(&records) {
                        println!("{line}");
                    }
                }
            }
            Some(SessionCommand::Show { which, json }) => {
                session::print_summary(self.sessions_dir, &which, self.cwd, json)?
            }
            Some(SessionCommand::Delete { which }) => {
                let meta = session::delete(self.sessions_dir, &which, self.cwd)?;
                println!("Deleted {} ({})", meta.id, meta.title);
            }
            Some(SessionCommand::Other(args)) => match args.as_slice() {
                [which, flags @ ..] if !which.starts_with('-') => {
                    let (tail, json) = show_flags(flags, tail)?;
                    self.show_session(which, false, tail, json)?
                }
                _ => bail!("{SESSION_USAGE}"),
            },
        }
        Ok(true)
    }

    /// `nyq session ID` and `ID/SUBAGENT`: a summary, or with `tail` the
    /// last finished turns. `exact` takes no id prefix.
    fn show_session(&self, which: &str, exact: bool, tail: Option<u16>, json: bool) -> Result<()> {
        let (which, agent) = match which.split_once('/') {
            Some((which, agent)) => (which, Some(agent)),
            None => (which, None),
        };
        if agent.is_none() && tail.is_none() && !exact {
            return session::print_summary(self.sessions_dir, which, self.cwd, json);
        }
        let meta = session::find(self.sessions_dir, which, self.cwd)?;
        anyhow::ensure!(
            !exact || meta.id == which,
            "No session has the id '{which}'"
        );
        let (title, items) = match agent {
            None => (meta.title.clone(), session::transcript_items(&meta.path)?),
            Some(name) => {
                let dir = crate::subagents::store_dir(&meta.path);
                let record = crate::subagents::load(&dir, name)?.ok_or_else(|| {
                    let names: Vec<_> = crate::subagents::list(&dir)
                        .into_iter()
                        .map(|r| r.name)
                        .collect();
                    anyhow::anyhow!(
                        "session {} has no subagent `{name}` (it has: {})",
                        meta.id,
                        if names.is_empty() {
                            "none".to_string()
                        } else {
                            names.join(", ")
                        }
                    )
                })?;
                (record.description, record.items)
            }
        };
        let running = agent.is_none()
            && crate::events::turn_running(&meta.path) == Some(true)
            && session::is_open(&meta.path);
        let turns = session::last_turns(&items, tail.map_or(usize::MAX, usize::from), running);
        if json {
            let id = agent.map_or(meta.id.clone(), |a| format!("{}/{a}", meta.id));
            let value = serde_json::json!({"id": id, "title": title, "turns": turns});
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            config_cli::print(&session::format_turns(&title, &turns))?;
        }
        Ok(())
    }

    /// `nyq session migrate --all` and `nyq sessions convert`.
    fn migrate_all(&self, json: bool) -> Result<()> {
        let report = session::migrate_all(self.sessions_dir, self.cwd)?;
        if json {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            for line in migrate_all_lines(&report) {
                println!("{line}");
            }
        }
        if !report.failed.is_empty() {
            bail!(
                "{} session{} could not be migrated (left unchanged)",
                report.failed.len(),
                if report.failed.len() == 1 { "" } else { "s" }
            );
        }
        Ok(())
    }

    /// `nyq login [zalthar]`: the nyq Pro browser sign-in, or a pasted key.
    async fn login(&self, provider: Option<String>, api_key: bool, no_browser: bool) -> Result<()> {
        let opts = account::LoginOpts {
            api_key,
            no_browser,
        };
        let msg = account::cli_login(self.home, provider.as_deref(), &opts).await?;
        println!("{msg}");
        Ok(())
    }

    /// `nyq logout [zalthar]`: sign out of nyq Pro, or forget every stored sign-in.
    async fn logout(&self, provider: Option<String>) -> Result<()> {
        let msg = match provider.as_deref() {
            Some(p) => login::logout(self.home, p).await?,
            None => login::logout_all(self.home).await?,
        };
        println!("{msg}");
        Ok(())
    }

    /// `nyq acp`: serve the Agent Client Protocol until the editor disconnects.
    async fn acp(&self, log_file: Option<PathBuf>) -> Result<()> {
        let permission_mode = noninteractive_mode(self.permission_mode, self.explicit_mode);
        let opts = acp::Options {
            yolo: permission_mode.is_yolo(),
            permission_mode,
            sandbox: self.cli.sandbox,
            no_sandbox: self.cli.no_sandbox,
            allow_network: self.cli.allow_network,
            model: self.cli.model.clone(),
            provider: self.cli.provider.clone(),
            add_dirs: self.cli.add_dir.clone(),
            no_additional_dirs: self.cli.no_additional_dirs,
            log_file,
            host_tools: Vec::new(),
            embedded: false,
            library: Default::default(),
        };
        let result = acp::run(opts).await;
        tools::background::kill_all();
        result
    }

    /// `nyq pr` and `nyq issue`: draft one with the model, then publish with gh.
    async fn github(
        &self,
        workflow: github::Workflow,
        publish: bool,
        draft: bool,
        base: Option<String>,
        context: Vec<String>,
    ) -> Result<()> {
        let (notice, provider) = config::provider_with_notice(
            self.home,
            self.cli.provider.as_deref(),
            self.cli.model.as_deref(),
        );
        config::show_notice(notice.as_deref());
        let provider = provider?;
        let opts = github::Options {
            context: context.join(" "),
            publish,
            draft,
            base,
        };
        let mut provider = provider;
        crate::model_flags(provider.as_mut(), self.cli)?;
        github::run(self.cwd, self.home, provider.as_ref(), workflow, opts).await
    }

    /// The sandbox `nyq status` and `nyq doctor` report, without failing on an
    /// unusable directory.
    fn policy(&self) -> sandbox::Policy {
        sandbox::Policy {
            mode: settings::sandbox_mode_or(self.cli.sandbox),
            network: self.cli.allow_network,
            macos_allow_pasteboard: settings::current().macos_allow_pasteboard,
            shared_caches: settings::current().sandbox_shared_caches,
            writable: extra_dirs(self.home, self.cwd, self.cli),
            ..Default::default()
        }
    }
}

/// Saved yolo is only for interactive terminal sessions.
pub fn noninteractive_mode(mode: permissions::Mode, explicit: bool) -> permissions::Mode {
    if mode.is_yolo() && !explicit {
        eprintln!(
            "note: the saved yolo permission mode does not apply here; pass --full-access to allow changes"
        );
        permissions::Mode::Ask
    } else {
        mode
    }
}

/// Additional workspace directories for `nyq status` / `nyq doctor`, which
/// report the configuration without failing on a bad directory.
fn extra_dirs(home: &Path, cwd: &Path, cli: &Cli) -> Vec<PathBuf> {
    workspace::Runtime::prepare(home, cwd, &cli.add_dir, cli.no_additional_dirs)
        .map(|p| p.active)
        .unwrap_or_default()
}

const SESSION_USAGE: &str =
    "usage: nyq session <ID|last>[/SUBAGENT] [--tail N] [--json] (see nyq session --help)";

/// The flags after `nyq session ID`, which clap passes on unparsed.
fn show_flags(flags: &[String], mut tail: Option<u16>) -> Result<(Option<u16>, bool)> {
    let mut json = false;
    let mut flags = flags.iter();
    while let Some(flag) = flags.next() {
        let count = match flag.as_str() {
            "--json" => {
                json = true;
                continue;
            }
            "--tail" => flags.next().map(String::as_str),
            other => other.strip_prefix("--tail="),
        };
        let Some(count) = count else {
            bail!("{SESSION_USAGE}");
        };
        let n = count.parse().ok().filter(|n| (1..=1000).contains(n));
        tail = Some(n.ok_or_else(|| anyhow::anyhow!("--tail takes 1 to 1000, not `{count}`"))?);
    }
    Ok((tail, json))
}

/// The human-readable report of `nyq session migrate --all`.
fn migrate_all_lines(report: &session::MigrateAll) -> Vec<String> {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let migrated = report.migrated.len();
    let mut lines = vec![format!(
        "Migrated {migrated} session{}; {} already current.",
        plural(migrated),
        report.current
    )];
    if !report.needs_recover.is_empty() {
        lines.push(format!(
            "Skipped {} without a readable header (salvage with `nyq session recover ID`): {}",
            report.needs_recover.len(),
            report.needs_recover.join(", ")
        ));
    }
    if !report.failed.is_empty() {
        lines.push(format!(
            "Could not migrate {} (left unchanged):",
            report.failed.len()
        ));
        lines.extend(
            report
                .failed
                .iter()
                .map(|(id, why)| format!("  {id}: {why}")),
        );
    }
    lines
}

/// `nyq sessions --live`: the conversations a nyq process has open, working
/// ones first, each with its subagents.
fn list_live(dir: &Path, cwd: Option<&Path>, json: bool) -> Result<()> {
    let (mut all, _) = session::list_report(dir)?;
    all.retain(|m| cwd.is_none_or(|cwd| session::same_cwd(&m.cwd, cwd)));
    let mut open: Vec<_> = all
        .into_iter()
        .filter(|m| session::is_open(&m.path))
        .map(|m| {
            let state = match crate::events::turn_running(&m.path) {
                Some(true) => "working",
                Some(false) => "idle",
                None => "unknown",
            };
            let agents: Vec<_> = crate::subagents::list(&crate::subagents::store_dir(&m.path))
                .into_iter()
                .filter(|a| a.status != crate::subagents::Status::Stopped)
                .collect();
            (m, state, agents)
        })
        .collect();
    open.sort_by_key(|(_, state, _)| *state != "working");
    if json {
        let list: Vec<_> = open
            .iter()
            .map(|(m, state, agents)| {
                let mut v = m.to_json();
                v["state"] = (*state).into();
                v["subagents"] = agents
                    .iter()
                    .map(|a| {
                        serde_json::json!({"name": a.name, "state": a.status.label(),
                            "description": a.description, "updated": a.updated.to_rfc3339()})
                    })
                    .collect();
                v
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    let mut out = String::new();
    for (m, state, agents) in &open {
        let model = m.prefs.as_ref().map_or(&m.model, |p| &p.model);
        out.push_str(&format!(
            "{state:<7}  {}  {:<8}  {model}  {}\n",
            m.id,
            crate::subagents::ago(m.updated),
            m.title
        ));
        for (i, a) in agents.iter().enumerate() {
            let branch = if i + 1 == agents.len() { "└" } else { "├" };
            out.push_str(&format!("  {branch} {}: {}\n", a.name, a.status.label()));
        }
    }
    if open.is_empty() {
        out = match cwd {
            Some(_) => "No open conversations in this directory (nyq sessions --live --all lists every one).\n".into(),
            None => "No open conversations.\n".into(),
        };
    }
    config_cli::print(&crate::textsafe::escape_controls(&out))
}

/// `nyq sessions`: this directory's conversations (or every one when `cwd`
/// is None), newest first.
fn list_sessions(
    dir: &Path,
    cwd: Option<&Path>,
    limit: Option<u16>,
    cursor: Option<&str>,
    json: bool,
) -> Result<()> {
    let (mut all, skipped) = session::list_report(dir)?;
    if let Some(warning) = session::skipped_warning(skipped.len()) {
        eprintln!("{warning}");
    }
    if let Some(cwd) = cwd {
        all.retain(|m| session::same_cwd(&m.cwd, cwd));
    }
    if let Some(cursor) = cursor {
        let at = all.iter().position(|m| m.id == cursor);
        let at =
            at.ok_or_else(|| anyhow::anyhow!("--cursor: no session `{cursor}` in this list"))?;
        all.drain(..=at);
    }
    let rest = limit.map_or(0, |n| all.len().saturating_sub(n.into()));
    all.truncate(all.len() - rest);
    if let (true, Some(last)) = (rest > 0 && !json, all.last()) {
        eprintln!("{rest} more: add --cursor {}", last.id);
    }
    if json {
        let list: Vec<_> = all.iter().map(session::Meta::to_json).collect();
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if all.is_empty() && cwd.is_some() {
        println!("No saved conversations in this directory (nyq sessions --all lists every one).");
    } else {
        for l in crate::format_sessions(&all) {
            println!("{l}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_parses_to_nyq_pro() {
        let cli = Cli::try_parse_from(["nyq", "login"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Login {
                provider: None,
                api_key: false,
                no_browser: false,
            })
        ));
        for id in ["zalthar", "nyq-pro", "nyqpro"] {
            let cli = Cli::try_parse_from(["nyq", "login", id]).unwrap();
            assert!(
                matches!(cli.command, Some(Command::Login { provider: Some(p), .. }) if p == id)
            );
        }
        let cli = Cli::try_parse_from(["nyq", "login", "--api-key", "--no-browser"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Login {
                provider: None,
                api_key: true,
                no_browser: true,
            })
        ));
        let cli = Cli::try_parse_from(["nyq", "logout"]).unwrap();
        assert!(matches!(
            cli.command,
            Some(Command::Logout { provider: None })
        ));
        let cli = Cli::try_parse_from(["nyq", "provider", "work-gateway"]).unwrap();
        assert!(
            matches!(cli.command, Some(Command::Provider { name: Some(p) }) if p == "work-gateway")
        );
        let cli = Cli::try_parse_from(["nyq", "setup"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Setup)));
        // Keys are never command-line arguments.
        assert!(
            Cli::try_parse_from(["nyq", "login", "zalthar", "--api-key", "not-a-real-key"])
                .is_err()
        );
        assert!(Cli::try_parse_from(["nyq", "login", "zalthar", "not-a-real-key"]).is_err());
    }

    #[test]
    fn typos_of_commands_are_not_prompts() {
        let typo = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            cli.misspelled_command().map(|(_, name)| name)
        };
        assert_eq!(typo(&["nyq", "stauts"]).as_deref(), Some("status"));
        assert_eq!(typo(&["nyq", "hello"]), None);
        assert_eq!(typo(&["nyq", "stauts of the build"]), None);
        assert_eq!(typo(&["nyq", "stauts", "please"]), None);
        assert_eq!(typo(&["nyq", "ask", "stauts"]), None);
        assert_eq!(typo(&["nyq", "next"]), None);
        assert_eq!(typo(&["nyq", "tissue"]), None);
        assert_eq!(typo(&["nyq", "-p", "stauts"]), None);
        assert_eq!(typo(&["nyq", "-c", "stauts"]), None);
    }

    #[test]
    fn session_flags_after_an_id() {
        let flags =
            |f: &[&str]| show_flags(&f.iter().map(|s| s.to_string()).collect::<Vec<_>>(), None);
        assert_eq!(flags(&["--tail", "3", "--json"]).unwrap(), (Some(3), true));
        assert_eq!(flags(&["--tail=2"]).unwrap(), (Some(2), false));
        for bad in [&["--tail"][..], &["--tail", "0"], &["--tail=x"], &["extra"]] {
            assert!(flags(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn mode_and_fast_flags() {
        let parse = |args: &[&str]| Cli::try_parse_from(args);
        assert!(parse(&["nyq", "--full-access"]).unwrap().yolo);
        assert!(parse(&["nyq", "--yolo"]).unwrap().yolo);
        let auto = parse(&["nyq", "ask", "--auto", "hi"]).unwrap();
        assert_eq!(auto.mode_flag(), Some("auto"));
        assert_eq!(parse(&["nyq", "--ask"]).unwrap().mode_flag(), Some("ask"));
        // The last one wins.
        let last = parse(&["nyq", "--ask", "--auto", "--yolo"]).unwrap();
        assert_eq!((last.mode_flag(), last.yolo), (None, true));
        let last = parse(&["nyq", "--yolo", "--permission-mode", "auto", "--ask"]).unwrap();
        assert_eq!((last.mode_flag(), last.yolo), (Some("ask"), false));
        let last = parse(&["nyq", "--fast", "--no-fast", "--model", "a", "--model=b"]).unwrap();
        assert_eq!(
            (last.fast_flag(), last.model.as_deref()),
            (Some(false), Some("b"))
        );
        let both = parse(&[
            "nyq", "--set", "a=1", "ask", "--config", "b=2", "--config", "c=3", "x",
        ]);
        assert_eq!(both.unwrap().set.len(), 2);
        assert_eq!(
            parse(&["nyq", "--no-fast"]).unwrap().fast_flag(),
            Some(false)
        );
        assert_eq!(parse(&["nyq"]).unwrap().fast_flag(), None);
    }

    #[tokio::test]
    async fn removed_logins_fail_clearly() {
        let home = tempfile::tempdir().unwrap();
        let opts = account::LoginOpts::default();
        for name in ["chatgpt", "anthropic", "grok", "custom"] {
            let cli = Cli::try_parse_from(["nyq", "login", name]).unwrap();
            let Some(Command::Login { provider, .. }) = cli.command else {
                panic!("{name}")
            };
            let error = account::cli_login(home.path(), provider.as_deref(), &opts)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("`{name}`")) && error.contains("has no sign-in"),
                "{error}"
            );
            match name {
                "anthropic" => assert!(error.contains("ANTHROPIC_API_KEY"), "{error}"),
                "custom" => assert!(error.contains("`nyq setup` → Connections"), "{error}"),
                _ => assert!(error.contains("sign-ins were removed"), "{error}"),
            }
        }
        assert!(std::fs::read_dir(home.path()).unwrap().next().is_none());
    }
}
