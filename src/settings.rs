//! User settings in `<home>/settings.toml` and the catalog the `/settings`
//! menu shows. Saving merges into the existing file, so keys other parts of
//! nyq read (`provider`, `models`) and unknown keys survive. Reading and
//! writing the files is in [`file`].

pub mod file;
pub mod schema;

use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use file::write_changes;

/// Footer segments that `/statusline` toggles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Segment {
    Model,
    Provider,
    Context,
    Tokens,
    Sandbox,
    Folder,
    Branch,
    Session,
}

impl Segment {
    pub const ALL: [Segment; 8] = [
        Segment::Model,
        Segment::Session,
        Segment::Provider,
        Segment::Context,
        Segment::Tokens,
        Segment::Sandbox,
        Segment::Folder,
        Segment::Branch,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Segment::Model => "model",
            Segment::Provider => "provider",
            Segment::Context => "context",
            Segment::Tokens => "tokens",
            Segment::Sandbox => "sandbox",
            Segment::Folder => "folder",
            Segment::Branch => "branch",
            Segment::Session => "session",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Segment::Model => "Effort · model",
            Segment::Provider => "Provider",
            Segment::Context => "Context",
            Segment::Tokens => "Tokens",
            Segment::Sandbox => "Sandbox",
            Segment::Folder => "Folder",
            Segment::Branch => "Git branch",
            Segment::Session => "Session title",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Segment::Model => "Show reasoning effort, model and fast mode",
            Segment::Provider => "Show the provider",
            Segment::Context => "Show context-window usage",
            Segment::Tokens => "Show input and output tokens",
            Segment::Sandbox => "Show the sandbox and permission mode",
            Segment::Folder => "Show the workspace folder",
            Segment::Branch => "Show the current Git branch",
            Segment::Session => "Show the session title",
        }
    }

    pub fn parse(s: &str) -> Option<Segment> {
        let s = s.trim().to_ascii_lowercase();
        Segment::ALL
            .into_iter()
            .find(|seg| seg.key() == s)
            .or(match s.as_str() {
                "effort" => Some(Segment::Model),
                "git" => Some(Segment::Branch),
                "workspace" | "cwd" => Some(Segment::Folder),
                "usage" => Some(Segment::Tokens),
                "title" => Some(Segment::Session),
                _ => None,
            })
    }
}

fn yes() -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusLine {
    #[serde(default = "yes")]
    pub model: bool,
    #[serde(default = "yes")]
    pub provider: bool,
    #[serde(default = "yes")]
    pub context: bool,
    #[serde(default = "yes")]
    pub tokens: bool,
    #[serde(default = "yes")]
    pub sandbox: bool,
    #[serde(default = "yes")]
    pub folder: bool,
    #[serde(default = "yes")]
    pub branch: bool,
    #[serde(default = "yes")]
    pub session: bool,
}

impl Default for StatusLine {
    fn default() -> Self {
        Self {
            model: true,
            provider: true,
            context: true,
            tokens: true,
            sandbox: true,
            folder: true,
            branch: true,
            session: true,
        }
    }
}

impl StatusLine {
    pub fn get(&self, seg: Segment) -> bool {
        *self.slot(seg)
    }

    pub fn set(&mut self, seg: Segment, on: bool) {
        *self.slot_mut(seg) = on;
    }

    fn slot(&self, seg: Segment) -> &bool {
        match seg {
            Segment::Model => &self.model,
            Segment::Provider => &self.provider,
            Segment::Context => &self.context,
            Segment::Tokens => &self.tokens,
            Segment::Sandbox => &self.sandbox,
            Segment::Folder => &self.folder,
            Segment::Branch => &self.branch,
            Segment::Session => &self.session,
        }
    }

    fn slot_mut(&mut self, seg: Segment) -> &mut bool {
        match seg {
            Segment::Model => &mut self.model,
            Segment::Provider => &mut self.provider,
            Segment::Context => &mut self.context,
            Segment::Tokens => &mut self.tokens,
            Segment::Sandbox => &mut self.sandbox,
            Segment::Folder => &mut self.folder,
            Segment::Branch => &mut self.branch,
            Segment::Session => &mut self.session,
        }
    }
}

/// The `workset` table: the session working set and its trailing note.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workset {
    /// The `open`/`focus`/`close`/`workset` tools and the note's rendering.
    pub enabled: bool,
    /// Files shown in full at once; extras render as outlines.
    pub max_focused: usize,
    /// Working-set budget as a percent of the context window (0 hides it).
    pub max_tokens_pct: u8,
}

impl Default for Workset {
    fn default() -> Self {
        Self {
            enabled: true,
            max_focused: 4,
            max_tokens_pct: 25,
        }
    }
}

/// The `intents` table: the intent log (`note_intent` and tool intents).
/// One table for both workstreams' keys: the note (`show`) and the task
/// engine's `intent` field (`enabled`, `required`, read by
/// `crate::task::TaskOptions`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Intents {
    /// How many recent intents the trailing note shows (0 hides it).
    pub show: usize,
    /// Offer the `intent` field on mutating tools (unset: only for typed or
    /// headless tasks).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Reject a mutating call that has no intent.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

impl Default for Intents {
    fn default() -> Self {
        Self {
            show: 8,
            enabled: None,
            required: false,
        }
    }
}

/// The default base deadline for a model request's response headers.
/// Queueing behind other requests dominates on a busy endpoint, so this is
/// minutes rather than the short timeout of a control call.
pub const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 300;

/// The default number of retries once a model request may have reached the
/// server. One recovery attempt is worth the small duplicate-billing risk;
/// more are an explicit user opt-in.
pub const DEFAULT_REQUEST_RETRIES_AFTER_SEND: u32 = 1;

/// Hard budgets for one provider SSE response. These stop a broken or
/// malicious compatible endpoint from growing memory without bound or keeping
/// a turn open forever; the defaults are far above normal model output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderStreamLimits {
    /// All SSE wire bytes for one response (default: 64 MiB).
    pub max_total_bytes: u64,
    /// One SSE event (default: 8 MiB).
    pub max_event_bytes: u64,
    /// One SSE line before its terminator (default: 8 MiB).
    pub max_line_bytes: u64,
    /// All assistant text in one response (default: 16 MiB).
    pub max_assistant_bytes: u64,
    /// All reasoning text/signatures in one response (default: 16 MiB).
    pub max_reasoning_bytes: u64,
    /// Arguments for one tool call (default: 8 MiB).
    pub max_tool_arguments_bytes: u64,
    /// Arguments for every tool call in one response (default: 32 MiB).
    pub max_tool_arguments_total_bytes: u64,
    /// Content blocks/output items/tool calls in one response (default: 1024).
    pub max_items: u64,
    /// No wire bytes for this many seconds ends the stream (default: 180).
    pub idle_timeout_secs: u64,
    /// A whole response stream ends after this many seconds (default: 3600).
    pub total_timeout_secs: u64,
}

impl Default for ProviderStreamLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: 64 * 1024 * 1024,
            max_event_bytes: 8 * 1024 * 1024,
            max_line_bytes: 8 * 1024 * 1024,
            max_assistant_bytes: 16 * 1024 * 1024,
            max_reasoning_bytes: 16 * 1024 * 1024,
            max_tool_arguments_bytes: 8 * 1024 * 1024,
            max_tool_arguments_total_bytes: 32 * 1024 * 1024,
            max_items: 1024,
            idle_timeout_secs: 180,
            total_timeout_secs: 3600,
        }
    }
}

/// Editor (ACP) options. Only the user's own settings.toml may turn bypass on.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Acp {
    /// When false (the default), an ACP client cannot switch the session to yolo.
    pub allow_bypass_modes: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Default reasoning effort (`auto` or absent = model default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// Fast mode where the model offers it.
    pub fast_mode: bool,
    /// `ask` (default), `auto` (classifier), or `yolo` (never ask). Deny rules still block.
    pub permission_mode: String,
    /// Model id for the auto-mode classifier. Empty picks the provider's
    /// small model when it has one, else the session model.
    /// A small or cheap model is the right choice when one is configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    /// Default sandbox when `--sandbox` isn't given: workspace-write, read-only or off.
    pub sandbox: String,
    /// Let sandboxed commands write the real shared toolchain caches instead of
    /// per-workspace private caches. This weakens cross-project cache isolation;
    /// a project settings file cannot set it.
    pub sandbox_shared_caches: bool,
    /// Secret environment names sandboxed commands may see. Empty by default.
    /// A project settings file cannot set this; `--profile ci` uses
    /// `ci_env_passthrough` instead.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sandbox_env_passthrough: Vec<String>,
    /// Refuse edits to files not read this session, or changed on disk since.
    pub read_before_edit: bool,
    /// Compact automatically at this share of the context window (percent; 0 = never).
    pub auto_compact: u8,
    /// Sound (a system chime where one can play, else the terminal bell): `off`, `on` (long turns and prompts) or `max` (every turn).
    pub sound: String,
    /// Desktop notifications for long turns and prompts.
    pub notifications: bool,
    /// A turn counts as long after this many seconds.
    pub notify_after_secs: u64,
    pub statusline: StatusLine,
    /// Save accepted prompts to `<home>/history`.
    pub prompt_history: bool,
    /// Download and install new releases in the background (interactive sessions).
    pub auto_upgrade: bool,
    /// Refuse a macOS update whose signature/notarization cannot be verified.
    /// Only the user's own settings file may set security policy keys.
    pub upgrade_require_signature: bool,
    /// Secret environment names the CI profile may pass through to shells
    /// and tools. Empty by default. A project settings file cannot set this.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ci_env_passthrough: Vec<String>,
    /// Load repository instruction files as project instructions during
    /// `--profile ci`. Without this, those files are shown only as untrusted
    /// project content. A project settings file cannot set this.
    pub ci_trust_repo: bool,
    /// Allow network-using git operations in the CI profile. They are denied
    /// by default because a CI checkout can carry persisted repo-local git
    /// credentials. A project settings file cannot set this.
    pub ci_allow_network_git: bool,
    /// Command prefixes the CI profile may run after untrusted checkout
    /// content has entered context (for example `cargo test`). Matching uses
    /// the same conservative shell-prefix rules as `bash:` permission rules.
    /// A project settings file cannot set this.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub ci_allowed_commands: Vec<String>,
    /// Let sandboxed macOS commands use the pasteboard (`pbpaste`/`pbcopy` or
    /// NSPasteboard). Denied by default because the pasteboard can carry a
    /// copied password or token. A project settings file cannot set this.
    pub macos_allow_pasteboard: bool,
    /// Model round-trips per turn before nyq stops (default: unlimited; 0 is
    /// unlimited too; `NYQ_MAX_AGENT_STEPS` overrides it). With a cap, nyq
    /// warns at 80% and grants a short grace to finish.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agent_steps: Option<usize>,
    /// Dollars one turn may cost before nyq stops asking the model for more
    /// steps (default: unlimited; 0 is unlimited too;
    /// `NYQ_MAX_AGENT_COST_USD` overrides it). Enforced only when pricing is
    /// known for the active provider/model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agent_cost_usd: Option<f64>,
    /// Wall-clock seconds one turn may use before nyq tells the agent to
    /// finish (default: unlimited; 0 is unlimited too;
    /// `NYQ_MAX_AGENT_SECONDS` overrides it). This is a soft budget: leave
    /// enough margin after it for the final answer when an outer supervisor
    /// applies a hard kill.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_agent_seconds: Option<u64>,
    /// How much nyq checks its own code changes in a turn: `low` (nothing
    /// extra), `medium` (reproduce bug reports first; run changed code before
    /// finishing, fix failures) or `high` (also more rounds and a diff
    /// review). Unset: `medium` for headless runs (`-p`), `low` interactively.
    /// `NYQ_AGENT_EFFORT` overrides it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_effort: Option<String>,
    /// Per-request output cap sent to the model (`NYQ_MAX_OUTPUT_TOKENS`
    /// overrides it). Unset: the endpoint's listing or catalog value, else a
    /// default that depends on the endpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    /// Show categories and skill sources in slash-command results.
    pub slash_menu_categories: bool,
    /// `auto` (follow the terminal background), `dark`, `light` or a named theme (see `themes`). `NYQ_THEME` overrides it.
    pub theme: String,
    /// Role color overrides (`blue = "#5fafd7"` or a color index), for both
    /// themes at the top level or for one in a `dark`/`light` table.
    /// Checked by `ui::theme::set_colors`, which skips bad entries.
    #[serde(skip_serializing_if = "Map::is_empty")]
    pub theme_colors: Map<String, Value>,
    /// `classic` (plain bars and bullets) or `fancy` (logo, input box,
    /// colored status line, tool marks and times).
    pub ui_style: String,
    /// Show finished tool groups as their header line only.
    pub collapse_tool_calls: bool,
    /// Push the shell output on screen into the scrollback at start, so the
    /// session begins at the top of the screen.
    pub startup_scrollback: bool,
    /// Tools never offered to the model: built-in names, `mcp__server__tool`
    /// or `ext__…`. A project's list adds to the user's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
    /// When non-empty, only these tools are offered to the model (an
    /// allow-list, used by profiles such as `minimal`). `disabled_tools`
    /// still applies on top. A project may not set it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enabled_tools: Vec<String>,
    /// Load project instruction files (`AGENTS.md`, `CLAUDE.md`,
    /// `.nyq/instructions.md`). Your own `<home>/AGENTS.md` always applies.
    pub context: bool,
    /// Tool results over this many bytes are stored and shown shortened
    /// (default 16384, at least 1024).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tool_result_bytes: Option<u64>,
    /// Default timeout for `bash` commands when a call sets none (seconds;
    /// a call may still ask for more). Profiles use it; a project may not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command_timeout_secs: Option<u64>,
    /// Base deadline for a model request's response headers (seconds;
    /// `NYQ_REQUEST_TIMEOUT_SECS` overrides it). Large requests extend it
    /// proportionally; zero uses the default. A project may not set it.
    #[serde(alias = "request_timeout")]
    pub request_timeout_secs: u64,
    /// Retries after a model request may have been submitted to the provider
    /// (`NYQ_REQUEST_RETRIES_AFTER_SEND` overrides it). One bounded recovery
    /// attempt is the default; zero disables these retries. The total
    /// retry budget bounds values above it. A project may not set it.
    pub request_retries_after_send: u32,
    /// Hard caps for provider server-sent-event streams.
    pub provider_stream_limits: ProviderStreamLimits,
    /// Skills (by id, as `/skills` shows them) never offered to the model or
    /// in `$`/`/` completion; `/skills` still lists them. A project's list
    /// adds to the user's.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled_skills: Vec<String>,
    /// Folders outside your home that linked skills may live in (absolute
    /// paths without `..`, at most 32). A project may not set it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skill_symlink_authorities: Vec<String>,
    /// The session working set (`open`/`focus`/`close` and its trailing note).
    pub workset: Workset,
    /// The intent log shown in the trailing note.
    pub intents: Intents,
    /// ACP client options. A project file cannot set this.
    pub acp: Acp,
    /// Keys nyq doesn't manage here (`provider`, `models`, …), kept on save.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            effort: None,
            fast_mode: false,
            permission_mode: "ask".into(),
            classifier_model: None,
            sandbox: "workspace-write".into(),
            sandbox_shared_caches: false,
            read_before_edit: true,
            auto_compact: 80,
            // Elsewhere the bell is the only sound, so it stays opt-in.
            sound: if cfg!(target_os = "macos") {
                "on"
            } else {
                "off"
            }
            .into(),
            notifications: false,
            notify_after_secs: 10,
            statusline: StatusLine::default(),
            prompt_history: true,
            auto_upgrade: true,
            upgrade_require_signature: false,
            ci_env_passthrough: Vec::new(),
            sandbox_env_passthrough: Vec::new(),
            ci_trust_repo: false,
            ci_allow_network_git: false,
            ci_allowed_commands: Vec::new(),
            macos_allow_pasteboard: false,
            max_agent_steps: None,
            max_agent_cost_usd: None,
            max_agent_seconds: None,
            agent_effort: None,
            max_output_tokens: None,
            slash_menu_categories: true,
            theme: "auto".into(),
            theme_colors: Map::new(),
            ui_style: "classic".into(),
            collapse_tool_calls: false,
            startup_scrollback: false,
            disabled_tools: Vec::new(),
            enabled_tools: Vec::new(),
            context: true,
            max_tool_result_bytes: None,
            command_timeout_secs: None,
            request_timeout_secs: DEFAULT_REQUEST_TIMEOUT_SECS,
            request_retries_after_send: DEFAULT_REQUEST_RETRIES_AFTER_SEND,
            provider_stream_limits: ProviderStreamLimits::default(),
            disabled_skills: Vec::new(),
            skill_symlink_authorities: Vec::new(),
            workset: Workset::default(),
            intents: Intents::default(),
            acp: Acp::default(),
            extra: Map::new(),
        }
    }
}

static CURRENT: Mutex<Option<Settings>> = Mutex::new(None);

/// The settings in effect (loaded once from the profile).
pub fn current() -> Settings {
    let mut guard = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    // Tests never read the real profile.
    guard
        .get_or_insert_with(|| {
            if cfg!(test) {
                Settings::default()
            } else {
                load(&crate::config::home()).0
            }
        })
        .clone()
}

/// Make `s` the settings in effect (without saving).
pub fn install(s: Settings) {
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(s);
}

/// The configured classifier model, when it is non-empty.
pub fn classifier_model() -> Option<String> {
    current()
        .classifier_model
        .map(|model| model.trim().to_string())
        .filter(|model| !model.is_empty())
}

/// `NYQ_AUTO_COMPACT` and `NYQ_CLASSIFIER_MODEL` over the settings.
pub fn apply_env(s: &mut Settings, var: impl Fn(&str) -> Option<String>) -> Result<()> {
    let var = |name| var(name).filter(|v| !v.trim().is_empty());
    if let Some(raw) = var("NYQ_AUTO_COMPACT") {
        s.auto_compact = match raw.trim() {
            "off" => 0,
            n => n
                .trim_end_matches('%')
                .parse()
                .ok()
                .filter(|n| *n <= 100)
                .with_context(|| {
                    format!("NYQ_AUTO_COMPACT must be off or a percentage up to 100, not `{raw}`")
                })?,
        };
    }
    if let Some(model) = var("NYQ_CLASSIFIER_MODEL") {
        s.classifier_model = Some(model.trim().to_string()).filter(|m| m != "auto");
    }
    Ok(())
}

/// Change the settings in effect and save them to `home`. Returns them with
/// a notice when a project or workspace layer overrides a changed value.
/// Only the changed keys are written to the user file; an overridden change
/// is saved but the layer's value stays in effect here.
pub fn update(home: &Path, f: impl FnOnce(&mut Settings)) -> Result<(Settings, Option<String>)> {
    // Several conversations of this process may save at once.
    static SAVING: Mutex<()> = Mutex::new(());
    let _one = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    update_with_layers(home, &overrides(), f)
}

fn update_with_layers(
    home: &Path,
    layers: &Overrides,
    f: impl FnOnce(&mut Settings),
) -> Result<(Settings, Option<String>)> {
    let before = serde_json::to_value(current())?;
    let mut wanted = current();
    f(&mut wanted);
    let mut effective = serde_json::to_value(&wanted)?;
    let mut changes = Vec::new();
    diff(&before, &effective, &mut Vec::new(), &mut changes);
    write_changes(home, &changes)?;
    let mut shadowed = Vec::new();
    for (path, _) in &changes {
        if let Some(layer) = layers.layer(path) {
            shadowed.push(format!("{} ({})", path.join("."), layer.describe()));
            set_path(&mut effective, path, get_path(&before, path).cloned());
        }
    }
    let effective: Settings = serde_json::from_value(effective)?;
    install(effective.clone());
    let notice = (!shadowed.is_empty()).then(|| {
        format!(
            "Saved, but overridden in this workspace by {}",
            shadowed.join(", ")
        )
    });
    Ok((effective, notice))
}

/// A list setting that names things to turn off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    /// `disabled_tools`
    Tools,
    /// `disabled_skills`
    Skills,
}

impl List {
    pub fn key(self) -> &'static str {
        match self {
            List::Tools => "disabled_tools",
            List::Skills => "disabled_skills",
        }
    }

    fn get(self, s: &mut Settings) -> &mut Vec<String> {
        match self {
            List::Tools => &mut s.disabled_tools,
            List::Skills => &mut s.disabled_skills,
        }
    }
}

fn names(m: &Map<String, Value>, key: &str) -> Option<Vec<String>> {
    m.get(key).and_then(Value::as_array).map(|a| {
        a.iter()
            .filter_map(Value::as_str)
            .map(String::from)
            .collect()
    })
}

/// Put `name` on (`on`) or take it off the user's `list` in settings.toml
/// and apply the change. Unlike [`update`], only the user's own entries are
/// written: the project's stay in its file, and a name the project (or this
/// workspace's override) lists stays off, with a notice saying so.
pub fn set_listed(
    home: &Path,
    list: List,
    name: &str,
    on: bool,
) -> Result<(Settings, Option<String>)> {
    let (s, notice) = listed(home, &overrides(), current(), list, name, on)?;
    install(s.clone());
    Ok((s, notice))
}

/// [`set_listed`] over explicit layers and settings, without applying them.
fn listed(
    home: &Path,
    layers: &Overrides,
    mut s: Settings,
    list: List,
    name: &str,
    on: bool,
) -> Result<(Settings, Option<String>)> {
    let key = list.key();
    let user = file::read_user(home).map_err(|e| anyhow::anyhow!(e))?;
    let mut mine = names(&user, key).unwrap_or_default();
    let had = mine.iter().any(|n| n == name);
    if on && !had {
        mine.push(name.to_string());
    } else if !on && had {
        mine.retain(|n| n != name);
    }
    if on != had {
        let value = (!mine.is_empty()).then(|| Value::from(mine.clone()));
        write_changes(home, &[(vec![key.to_string()], value)])?;
    }
    // The same layering as `load_layered`: a profile replaces the user's
    // list, the project adds to it, the workspace replaces.
    let effective = match names(&layers.workspace, key) {
        Some(ws) => ws,
        None => {
            let mut all = names(&layers.profile, key).unwrap_or(mine);
            for n in names(&layers.project, key).unwrap_or_default() {
                if !all.contains(&n) {
                    all.push(n);
                }
            }
            all
        }
    };
    let notice = (!on && effective.iter().any(|n| n == name)).then(|| {
        let layer = layers.layer(&[key.to_string()]).unwrap_or(Layer::Project);
        format!("{name} stays off: {} lists it in {key}", layer.describe())
    });
    *list.get(&mut s) = effective;
    Ok((s, notice))
}

// ------------------------------------------------------------------ layers

/// A settings layer above the user's `settings.toml`. Later layers win:
/// the user file, then a `--profile` overlay, then the project's
/// `.nyq/settings.toml`, then the user's override for this workspace
/// (`workspaces.<path>` in the user file).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layer {
    /// A `--set key=value` command-line override.
    Cli,
    Profile,
    Project,
    Workspace,
}

impl Layer {
    pub fn label(self) -> &'static str {
        match self {
            Layer::Cli => "cli",
            Layer::Profile => "profile",
            Layer::Project => "project",
            Layer::Workspace => "workspace",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            Layer::Cli => "a --set override",
            Layer::Profile => "the selected profile",
            Layer::Project => ".nyq/settings.toml",
            Layer::Workspace => "workspaces in settings.toml",
        }
    }
}

/// Keys a project file may set. Anything that loosens safety or picks
/// providers (permission mode, sandbox, models) stays in the user's own file.
const PROJECT_KEYS: &[&str] = &[
    "effort",
    "fast_mode",
    "auto_compact",
    "sound",
    "notifications",
    "notify_after_secs",
    "statusline",
    "prompt_history",
    "slash_menu_categories",
    // Only ever narrows what the model can do (merged with the user's list).
    "disabled_tools",
    "disabled_skills",
    "theme_colors",
    "max_tool_result_bytes",
];

/// Privacy switches a project may turn off but never on. Their `true` side
/// expands where sensitive content is exposed or retained, so a repository
/// must not be able to cross that boundary after the user turned it off.
const PROJECT_TIGHTEN_ONLY_BOOL_KEYS: &[&str] = &["notifications", "prompt_history"];

#[derive(Clone, Debug, Default)]
struct Overrides {
    /// The user's own file; it cannot shadow itself, but `--dump-config`
    /// reports it as a source.
    user: Map<String, Value>,
    profile: Map<String, Value>,
    profile_name: Option<String>,
    profile_source: Option<String>,
    project: Map<String, Value>,
    workspace: Map<String, Value>,
    /// The `--set` pairs, the highest layer of all.
    cli: Map<String, Value>,
}

impl Overrides {
    fn has(m: &Map<String, Value>, path: &[String]) -> bool {
        get_path(&Value::Object(m.clone()), path).is_some()
    }

    /// The highest layer above the user file that sets `path`.
    fn layer(&self, path: &[String]) -> Option<Layer> {
        if Self::has(&self.cli, path) {
            Some(Layer::Cli)
        } else if Self::has(&self.workspace, path) {
            Some(Layer::Workspace)
        } else if Self::has(&self.project, path) {
            Some(Layer::Project)
        } else if Self::has(&self.profile, path) {
            Some(Layer::Profile)
        } else {
            None
        }
    }

    /// Every layer, for `--dump-config`: the highest one that sets `path`,
    /// or "default".
    fn source_of(&self, path: &[String]) -> String {
        if Self::has(&self.cli, path) {
            "cli".to_string()
        } else if Self::has(&self.workspace, path) {
            "workspace".to_string()
        } else if Self::has(&self.project, path) {
            "project".to_string()
        } else if Self::has(&self.profile, path) {
            match &self.profile_name {
                Some(n) => format!("profile:{n}"),
                None => "profile".to_string(),
            }
        } else if Self::has(&self.user, path) {
            "user".to_string()
        } else {
            "default".to_string()
        }
    }
}

static OVERRIDES: Mutex<Option<Overrides>> = Mutex::new(None);

fn overrides() -> Overrides {
    OVERRIDES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_default()
}

/// Name of the `--profile` overlay in effect, if one was loaded.
pub fn profile_name() -> Option<String> {
    overrides().profile_name
}

fn get_path<'a>(v: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter().try_fold(v, |v, k| v.get(k))
}

/// Set (or with `None`, remove) the value at `path`, creating objects on the way.
fn set_path(v: &mut Value, path: &[String], new: Option<Value>) {
    let Some((last, parents)) = path.split_last() else {
        return;
    };
    let mut cur = v;
    for k in parents {
        if !cur.get(k).is_some_and(Value::is_object) {
            if new.is_none() {
                return;
            }
            cur[k.as_str()] = Value::Object(Map::new());
        }
        cur = &mut cur[k.as_str()];
    }
    if let Value::Object(m) = cur {
        match new {
            Some(n) => {
                m.insert(last.clone(), n);
            }
            None => {
                m.remove(last);
            }
        }
    }
}

/// The leaf paths that differ between `old` and `new`, with the new value
/// (`None`: removed).
fn diff(
    old: &Value,
    new: &Value,
    path: &mut Vec<String>,
    out: &mut Vec<(Vec<String>, Option<Value>)>,
) {
    match (old, new) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for k in keys {
                path.push(k.clone());
                match (a.get(k), b.get(k)) {
                    (Some(x), Some(y)) => diff(x, y, path, out),
                    (_, y) => out.push((path.clone(), y.cloned())),
                }
                path.pop();
            }
        }
        _ if old != new => out.push((path.clone(), Some(new.clone()))),
        _ => {}
    }
}

fn merge(into: &mut Map<String, Value>, over: &Map<String, Value>) {
    for (k, v) in over {
        match (into.get_mut(k), v) {
            (Some(Value::Object(a)), Value::Object(b)) => merge(a, b),
            _ => {
                into.insert(k.clone(), v.clone());
            }
        }
    }
}

/// The user's overrides for `cwd` from `workspaces` (keys may start with `~/`).
pub fn workspace_overrides(user: &Map<String, Value>, cwd: &Path) -> Map<String, Value> {
    workspace_key(user, cwd)
        .and_then(|key| user["workspaces"][key].as_object().cloned())
        .unwrap_or_default()
}

/// The key of `workspaces` that means `cwd`.
pub fn workspace_key(user: &Map<String, Value>, cwd: &Path) -> Option<String> {
    let canon = |p: &Path| crate::winpath::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let cwd = canon(cwd);
    user.get("workspaces")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .find(|(k, _)| {
            let p = match k.strip_prefix("~/") {
                Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
                None => k.into(),
            };
            canon(&p) == cwd
        })
        .map(|(k, _)| k.clone())
}

/// Load the user file with the project and workspace layers for `cwd` on
/// top, and remember the layers for [`source`] and [`update`].
/// Problems come back as warnings; a broken layer is skipped.
#[allow(dead_code)] // The layered entry point without a profile: tests and callers that never take one.
pub fn load_layered(home: &Path, cwd: &Path) -> (Settings, Vec<String>) {
    load_layered_with(home, cwd, None)
}

/// [`load_layered`] with a `--profile` overlay (see [`crate::profiles`])
/// merged between the user file and the project layer: the project keeps
/// tightening what the profile set, never loosens it.
pub fn load_layered_with(
    home: &Path,
    cwd: &Path,
    profile: Option<&crate::profiles::Profile>,
) -> (Settings, Vec<String>) {
    let (settings, warnings, layers) = load_layered_parts(home, cwd, profile);
    *OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()) = Some(layers);
    (settings, warnings)
}

/// Everything wrong with the settings files that apply in `cwd`: values and
/// layers nyq skips, and keys it does not know.
pub fn problems(home: &Path, cwd: &Path) -> Vec<String> {
    let mut out = load_layered_parts(home, cwd, None).1;
    let (user, project) = (file::user_path(home), file::project_path(cwd));
    for path in [&user, &project] {
        if let Ok(map) = file::read(path) {
            let found = schema::problems(&map);
            out.extend(found.iter().map(|p| format!("{}: {p}", path.display())));
        }
        if user == project {
            break;
        }
    }
    out
}

/// `load_layered_with` plus the resolved layers, for tests and
/// `--dump-config` that want the layers without the process-global store.
fn load_layered_parts(
    home: &Path,
    cwd: &Path,
    profile: Option<&crate::profiles::Profile>,
) -> (Settings, Vec<String>, Overrides) {
    let mut warnings = Vec::new();
    let user = file::read_user(home).unwrap_or_else(|e| {
        warnings.push(format!("{e} (ignored)"));
        Map::new()
    });
    let (user, problems) = drop_invalid(user);
    warnings.extend(problems.into_iter().map(|p| format!("{}: {p}", file::FILE)));
    let mut profile_map = profile.map(|p| p.settings.clone()).unwrap_or_default();
    let profile_name = profile.map(|p| p.name.clone());
    let profile_source = profile.map(|p| p.source.clone());
    let project_path = file::project_path(cwd);
    // Started in the home directory, the "project" file is the user's own.
    let mut project = if file::project_path(cwd) == file::user_path(home)
        || crate::config::workspace_is_profile(cwd)
    {
        Map::new()
    } else {
        file::read(&project_path).unwrap_or_else(|e| {
            warnings.push(format!("{e} (ignored)"));
            Map::new()
        })
    };
    let mut workspace = workspace_overrides(&user, cwd);
    let ignored: Vec<String> = project
        .keys()
        .filter(|k| !PROJECT_KEYS.contains(&k.as_str()) && *k != "$schema")
        .cloned()
        .collect();
    if !ignored.is_empty() {
        project.retain(|k, _| PROJECT_KEYS.contains(&k.as_str()));
        warnings.push(format!(
            "{}: ignored {} (only your own settings.toml may set these)",
            project_path.display(),
            ignored.join(", ")
        ));
    }
    // A project may disable more tools and skills, never re-enable what the
    // user file and the profile allow. The layer itself keeps only its own
    // names, for `set_listed`.
    let mut merged = user.clone();
    merge(&mut merged, &profile_map);
    let mut layered = project.clone();
    let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
    let mut loosening = Vec::new();
    for key in PROJECT_TIGHTEN_ONLY_BOOL_KEYS.iter().copied() {
        if layered.get(key).and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let base_on = merged
            .get(key)
            .and_then(Value::as_bool)
            .or_else(|| defaults.get(key).and_then(Value::as_bool))
            .unwrap_or(false);
        if !base_on {
            layered.remove(key);
            project.remove(key);
            loosening.push(format!("{key} = true"));
        }
    }
    if !loosening.is_empty() {
        warnings.push(format!(
            "{}: ignored {} (a project may only turn these privacy settings off, not on)",
            project_path.display(),
            loosening.join(", ")
        ));
    }
    for key in [List::Tools, List::Skills].map(List::key) {
        if let (Some(Value::Array(mine)), Some(Value::Array(theirs))) =
            (merged.get(key), layered.get_mut(key))
        {
            let extra: Vec<Value> = theirs.drain(..).filter(|n| !mine.contains(n)).collect();
            *theirs = mine.iter().cloned().chain(extra).collect();
        }
    }
    merge(&mut merged, &layered);
    merge(&mut merged, &workspace);
    let mut settings: Settings = serde_json::from_value(Value::Object(merged))
        .or_else(|e| {
            warnings.push(format!(
                "profile, project or workspace settings: {e} (using your settings.toml)"
            ));
            // The layers are unusable: none of them may be reported as the
            // source of a value or shadow a later change.
            profile_map.clear();
            project.clear();
            workspace.clear();
            serde_json::from_value(Value::Object(user.clone()))
        })
        .unwrap_or_else(|e| {
            warnings.push(format!("{}: {e} (using default settings)", file::FILE));
            Settings::default()
        });
    if !matches!(settings.auto_compact, 0 | 10..=100) {
        let default = Settings::default().auto_compact;
        warnings.push(format!(
            "auto_compact = {}: use a percentage from 10, or 0 to turn it off (using {default})",
            settings.auto_compact
        ));
        settings.auto_compact = default;
    }
    let unknown = crate::tools::unknown_tool_names(&settings.disabled_tools);
    if !unknown.is_empty() {
        warnings.push(format!(
            "disabled_tools: unknown tool {} (ignored)",
            unknown.join(", ")
        ));
    }
    let unknown = crate::tools::unknown_tool_names(&settings.enabled_tools);
    if !unknown.is_empty() {
        warnings.push(format!(
            "enabled_tools: unknown tool {} (no such tool to allow)",
            unknown.join(", ")
        ));
    }
    let layers = Overrides {
        user,
        profile: profile_map,
        profile_name,
        profile_source,
        project,
        workspace,
        cli: Map::new(),
    };
    (settings, warnings, layers)
}

/// Apply `--set key=value` pairs on top of the resolved settings; a dotted
/// key addresses a nested field and the value parses as JSON (a bare word
/// becomes a string). Bad pairs fail loudly: they came from the command line.
/// Returns the applied paths, for [`note_cli_overrides`].
pub fn apply_set(s: &mut Settings, pairs: &[String]) -> Result<Map<String, Value>> {
    let mut applied = Value::Object(Map::new());
    if pairs.is_empty() {
        return Ok(Map::new());
    }
    let mut value = serde_json::to_value(&*s)?;
    for pair in pairs {
        let Some((key, raw)) = pair.split_once('=') else {
            bail!("--set expects key=value, got `{pair}`");
        };
        let path: Vec<String> = key.split('.').map(str::to_string).collect();
        if path.iter().any(|k| k.is_empty()) {
            bail!("--set: bad key `{key}`");
        }
        let v =
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_string()));
        set_path(&mut value, &path, Some(v.clone()));
        set_path(&mut applied, &path, Some(v));
    }
    *s = serde_json::from_value(value)?;
    Ok(applied.as_object().cloned().unwrap_or_default())
}

/// Record the `--set` paths [`apply_set`] returned so `source` and
/// `--dump-config` report them as the `cli` layer.
pub fn note_cli_overrides(applied: Map<String, Value>) {
    if applied.is_empty() {
        return;
    }
    if let Some(layers) = OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        merge(&mut layers.cli, &applied);
    }
}

/// The value `--set` (or an embedding program) gave a top-level key.
pub(crate) fn cli_override(key: &str) -> Option<Value> {
    OVERRIDES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|layers| layers.cli.get(key).cloned())
}

/// `map` without the keys whose value has the wrong type, and one problem
/// per key left out: a typo in one setting must not discard the others.
pub(crate) fn drop_invalid(mut map: Map<String, Value>) -> (Map<String, Value>, Vec<String>) {
    let mut problems = Vec::new();
    if serde_json::from_value::<Settings>(Value::Object(map.clone())).is_err() {
        map.retain(|key, value| {
            let one = Map::from_iter([(key.clone(), value.clone())]);
            match serde_json::from_value::<Settings>(Value::Object(one)) {
                Ok(_) => true,
                Err(e) => {
                    problems.push(format!("{key}: {e} (setting ignored)"));
                    false
                }
            }
        });
    }
    (map, problems)
}

/// `--dump-config`: every resolved key with the layer that set it
/// (`default`, `user`, `profile:<name>`, `project`, `workspace` or `cli`
/// for `--set`; for a merged list such as `disabled_tools` it is the
/// highest contributing layer).
pub fn dump_config() -> Value {
    let mut v = dump_config_with(&current(), &overrides());
    // The effective step cap, also when unset (unlimited) or set by env.
    let (limit, source) = crate::agent::step_limit();
    if let Some(settings) = v.get_mut("settings").and_then(Value::as_object_mut) {
        settings.insert(
            "max_agent_steps".into(),
            serde_json::json!({
                "value": crate::agent::describe_step_limit(limit),
                "source": if source == "NYQ_MAX_AGENT_STEPS" { "env" } else if limit.is_some() || source == "settings" {
                    settings
                        .get("max_agent_steps")
                        .and_then(|e| e.get("source"))
                        .and_then(Value::as_str)
                        .unwrap_or("settings")
                } else { "default" },
            }),
        );
        // The effective wall-clock turn budget, also when unset (unlimited)
        // or set by env.
        let (seconds, source) = crate::agent::time_limit();
        settings.insert(
            "max_agent_seconds".into(),
            serde_json::json!({
                "value": crate::agent::describe_time_limit(seconds),
                "source": if source == "NYQ_MAX_AGENT_SECONDS" { "env" } else if seconds.is_some() || source == "settings" {
                    settings
                        .get("max_agent_seconds")
                        .and_then(|e| e.get("source"))
                        .and_then(Value::as_str)
                        .unwrap_or("settings")
                } else { "default" },
            }),
        );
        // The effective agent effort, also when unset or set by env.
        let (effort, source) = crate::agent::effort_setting();
        let source = match source {
            "NYQ_AGENT_EFFORT" => "env",
            "settings" => settings
                .get("agent_effort")
                .and_then(|e| e.get("source"))
                .and_then(Value::as_str)
                .unwrap_or("settings"),
            _ => "default",
        };
        settings.insert(
            "agent_effort".into(),
            serde_json::json!({"value": crate::agent::describe_effort(effort), "source": source}),
        );
    }
    v
}

/// `dump_config` for a specific resolved pair (tests pass their own layers
/// instead of the process-global ones).
fn dump_config_with(s: &Settings, layers: &Overrides) -> Value {
    let merged = serde_json::to_value(s).unwrap_or_default();
    let mut flat = Vec::new();
    flatten(&merged, &mut Vec::new(), &mut flat);
    let settings: Map<String, Value> = flat
        .into_iter()
        .map(|(path, v)| {
            (
                path.join("."),
                serde_json::json!({"value": v, "source": layers.source_of(&path)}),
            )
        })
        .collect();
    serde_json::json!({
        "profile": layers.profile_name,
        "profile_source": layers.profile_source,
        "settings": Value::Object(settings),
    })
}

/// Every value of `v` by its dotted key.
pub fn flat(v: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    flatten(v, &mut Vec::new(), &mut out);
    out.into_iter().map(|(p, v)| (p.join("."), v)).collect()
}

/// The leaf `path -> value` pairs of `v` (objects are walked; everything
/// else is a leaf).
fn flatten(v: &Value, path: &mut Vec<String>, out: &mut Vec<(Vec<String>, Value)>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m {
                path.push(k.clone());
                flatten(x, path, out);
                path.pop();
            }
        }
        _ => out.push((path.clone(), v.clone())),
    }
}

#[cfg(test)]
fn source_in(layers: &Overrides, id: Id) -> Option<Layer> {
    id_path(id).and_then(|path| layers.layer(&path))
}

fn id_path(id: Id) -> Option<Vec<String>> {
    let path: Vec<String> = match id {
        Id::Model => return None,
        Id::Effort => vec!["effort".into()],
        Id::ClassifierModel => vec!["classifier_model".into()],
        Id::Fast => vec!["fast_mode".into()],
        Id::Permission => vec!["permission_mode".into()],
        Id::Sandbox => vec!["sandbox".into()],
        Id::ReadBeforeEdit => vec!["read_before_edit".into()],
        Id::AutoCompact => vec!["auto_compact".into()],
        Id::Sound => vec!["sound".into()],
        Id::Notifications => vec!["notifications".into()],
        Id::NotifyAfter => vec!["notify_after_secs".into()],
        Id::Segment(seg) => vec!["statusline".into(), seg.key().into()],
        Id::PromptHistory => vec!["prompt_history".into()],
        Id::AutoUpgrade => vec!["auto_upgrade".into()],
        Id::SlashCategories => vec!["slash_menu_categories".into()],
        Id::Theme => vec!["theme".into()],
        Id::UiStyle => vec!["ui_style".into()],
        Id::CollapseToolCalls => vec!["collapse_tool_calls".into()],
        Id::StartupScrollback => vec!["startup_scrollback".into()],
    };
    Some(path)
}

/// The layer that sets a setting's value, when it isn't the user file.
pub fn source(id: Id) -> Option<Layer> {
    id_path(id).and_then(|path| overrides().layer(&path))
}

/// Read the user's settings file. Problems are returned as a warning and
/// the defaults are used.
pub fn load(home: &Path) -> (Settings, Option<String>) {
    match file::read_user(home) {
        Ok(map) => match serde_json::from_value::<Settings>(Value::Object(map)) {
            Ok(s) => (s, None),
            Err(e) => (
                Settings::default(),
                Some(format!(
                    "{}: {e} (using default settings)",
                    file::user_path(home).display()
                )),
            ),
        },
        Err(e) => (
            Settings::default(),
            Some(format!("{e} (using default settings)")),
        ),
    }
}

// ------------------------------------------------------------------ catalog

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    All,
    StatusLine,
    Agent,
    Notifications,
    Display,
    Advanced,
}

impl Category {
    pub const ALL: [Category; 6] = [
        Category::All,
        Category::StatusLine,
        Category::Agent,
        Category::Notifications,
        Category::Display,
        Category::Advanced,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Category::All => "All",
            Category::StatusLine => "Status line",
            Category::Agent => "Agent",
            Category::Notifications => "Notifications",
            Category::Display => "Display",
            Category::Advanced => "Advanced",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Id {
    Model,
    Effort,
    Fast,
    Permission,
    ClassifierModel,
    Sandbox,
    ReadBeforeEdit,
    AutoCompact,
    Sound,
    Notifications,
    NotifyAfter,
    Segment(Segment),
    PromptHistory,
    AutoUpgrade,
    SlashCategories,
    Theme,
    UiStyle,
    CollapseToolCalls,
    StartupScrollback,
}

/// Session state the menu shows next to the saved settings.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Live {
    pub model: String,
    pub effort: Option<String>,
    /// Efforts the current model supports (empty: not adjustable).
    pub efforts: Vec<String>,
    pub fast: bool,
    pub fast_supported: bool,
    /// Models the current provider listed (classifier model choices).
    pub models: Vec<String>,
    /// Session permission mode (`ask`, `auto`, or `yolo`).
    pub permission_mode: String,
}

pub struct Spec {
    pub id: Id,
    pub category: Category,
    pub label: &'static str,
    pub description: &'static str,
}

/// Every setting in menu order.
pub fn specs() -> Vec<Spec> {
    let mut v = vec![
        Spec {
            id: Id::Model,
            category: Category::Agent,
            label: "Model",
            description: "Choose the model used for new turns",
        },
        Spec {
            id: Id::Effort,
            category: Category::Agent,
            label: "Reasoning effort",
            description: "Control how much reasoning the model applies",
        },
        Spec {
            id: Id::Fast,
            category: Category::Agent,
            label: "Fast mode",
            description: "Use faster inference when the model supports it",
        },
        Spec {
            id: Id::Permission,
            category: Category::Agent,
            label: "Permission mode",
            description:
                "Ask before risky calls, let a classifier decide (auto), or run them freely (yolo)",
        },
        Spec {
            id: Id::ClassifierModel,
            category: Category::Agent,
            label: "Classifier model",
            description:
                "Model that reviews calls in auto mode; auto picks a small one when the provider has one, else the session model",
        },
        Spec {
            id: Id::Sandbox,
            category: Category::Agent,
            label: "Default sandbox",
            description: "Sandbox for shell commands from the next start",
        },
        Spec {
            id: Id::ReadBeforeEdit,
            category: Category::Agent,
            label: "Read-before-edit",
            description: "Refuse edits to files not read this session or changed on disk since",
        },
        Spec {
            id: Id::AutoCompact,
            category: Category::Agent,
            label: "Auto-compact at",
            description: "Summarize the conversation at this share of the context",
        },
        Spec {
            id: Id::Sound,
            category: Category::Notifications,
            label: "Sound level",
            description: "Chime or bell: off, on (long turns, prompts) or max",
        },
        Spec {
            id: Id::Notifications,
            category: Category::Notifications,
            label: "Desktop notifications",
            description: "Notify when a long turn ends or nyq needs you",
        },
        Spec {
            id: Id::NotifyAfter,
            category: Category::Notifications,
            label: "Long turn after",
            description: "Turns longer than this ring and notify",
        },
    ];
    v.extend(Segment::ALL.into_iter().map(|seg| Spec {
        id: Id::Segment(seg),
        category: Category::StatusLine,
        label: seg.label(),
        description: seg.description(),
    }));
    v.push(Spec {
        id: Id::Theme,
        category: Category::Display,
        label: "Theme",
        description: "Colors for dark or light terminals; auto follows the background",
    });
    v.push(Spec {
        id: Id::UiStyle,
        category: Category::Display,
        label: "UI style",
        description: "classic: plain bars and bullets; fancy: logo, input box, colored status line, tool marks",
    });
    v.push(Spec {
        id: Id::CollapseToolCalls,
        category: Category::Display,
        label: "Collapse tool calls",
        description: "Show finished tool groups as one summary line (ctrl+o shows them all)",
    });
    v.push(Spec {
        id: Id::StartupScrollback,
        category: Category::Display,
        label: "Start at top of screen",
        description: "Move earlier shell output into the scrollback at start",
    });
    v.push(Spec {
        id: Id::PromptHistory,
        category: Category::Advanced,
        label: "Prompt history",
        description: "Save accepted prompts for history across sessions",
    });
    v.push(Spec {
        id: Id::AutoUpgrade,
        category: Category::Advanced,
        label: "Auto-upgrade",
        description: "Install new nyq releases in the background; ctrl+g reloads",
    });
    v.push(Spec {
        id: Id::SlashCategories,
        category: Category::Display,
        label: "Slash menu categories",
        description: "Show categories and skill sources in slash-command results",
    });
    v
}

fn on_off(b: bool) -> String {
    if b { "on" } else { "off" }.into()
}

/// The value shown for a setting.
pub fn value(id: Id, s: &Settings, live: &Live) -> String {
    match id {
        Id::Model => live.model.clone(),
        Id::Effort => live.effort.clone().unwrap_or_else(|| "auto".into()),
        Id::Fast if !live.fast_supported && !live.fast => "unavailable".into(),
        Id::Fast => on_off(live.fast),
        Id::Permission => {
            if live.permission_mode.is_empty() {
                "ask".into()
            } else {
                live.permission_mode.clone()
            }
        }
        Id::ClassifierModel => s
            .classifier_model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| "auto".into()),
        Id::Sandbox => s.sandbox.clone(),
        Id::ReadBeforeEdit => on_off(s.read_before_edit),
        Id::AutoCompact if s.auto_compact == 0 => "off".into(),
        Id::AutoCompact => format!("{}%", s.auto_compact),
        Id::Sound => s.sound.clone(),
        Id::Notifications => on_off(s.notifications),
        Id::NotifyAfter => format!("{}s", s.notify_after_secs),
        Id::Segment(seg) => on_off(s.statusline.get(seg)),
        Id::PromptHistory => on_off(s.prompt_history),
        Id::AutoUpgrade => on_off(s.auto_upgrade),
        Id::SlashCategories => on_off(s.slash_menu_categories),
        Id::Theme => s.theme.clone(),
        Id::UiStyle => s.ui_style.clone(),
        Id::CollapseToolCalls => on_off(s.collapse_tool_calls),
        Id::StartupScrollback => on_off(s.startup_scrollback),
    }
}

/// The values a setting cycles through (empty: not cycled in place).
pub fn options(id: Id, live: &Live) -> Vec<String> {
    let list = |v: &[&str]| v.iter().map(|s| s.to_string()).collect();
    match id {
        Id::Model => Vec::new(),
        Id::Effort if live.efforts.is_empty() => Vec::new(),
        Id::Effort => std::iter::once("auto".to_string())
            .chain(live.efforts.iter().cloned())
            .collect(),
        Id::Fast if !live.fast_supported && !live.fast => Vec::new(),
        Id::Permission => list(&["ask", "auto", "yolo"]),
        Id::ClassifierModel => std::iter::once("auto".to_string())
            .chain(live.models.iter().cloned())
            .collect(),
        Id::Sandbox => list(&["workspace-write", "read-only", "off"]),
        Id::AutoCompact => list(&[
            "off", "10%", "20%", "30%", "40%", "50%", "60%", "70%", "80%", "90%",
        ]),
        Id::Sound => list(&["off", "on", "max"]),
        Id::NotifyAfter => list(&["0s", "5s", "10s", "30s", "60s", "120s"]),
        Id::Theme => crate::themes::names(&crate::config::home()),
        Id::UiStyle => list(&["classic", "fancy"]),
        Id::Fast
        | Id::ReadBeforeEdit
        | Id::Notifications
        | Id::Segment(_)
        | Id::PromptHistory
        | Id::AutoUpgrade
        | Id::SlashCategories
        | Id::CollapseToolCalls
        | Id::StartupScrollback => list(&["off", "on"]),
    }
}

/// The next value after stepping `delta` through the options.
pub fn cycle(id: Id, s: &Settings, live: &Live, delta: i32) -> Option<String> {
    let opts = options(id, live);
    if opts.is_empty() {
        return None;
    }
    let cur = value(id, s, live);
    let n = opts.len() as i32;
    let i = opts
        .iter()
        .position(|o| o.eq_ignore_ascii_case(&cur))
        .map_or(if delta > 0 { -1 } else { 0 }, |i| i as i32);
    Some(opts[(i + delta).rem_euclid(n) as usize].clone())
}

/// Store a saved setting's new value. Returns false for session-only
/// settings that the app applies itself (model, effort, fast, permission).
pub fn apply(id: Id, value: &str, s: &mut Settings) -> bool {
    let on = value == "on";
    match id {
        Id::ClassifierModel => s.classifier_model = Some(value.to_string()).filter(|v| v != "auto"),
        Id::Sandbox => s.sandbox = value.into(),
        Id::ReadBeforeEdit => s.read_before_edit = on,
        Id::AutoCompact => s.auto_compact = value.trim_end_matches('%').parse().unwrap_or(0),
        Id::Sound => s.sound = value.into(),
        Id::Notifications => s.notifications = on,
        Id::NotifyAfter => s.notify_after_secs = value.trim_end_matches('s').parse().unwrap_or(10),
        Id::Segment(seg) => s.statusline.set(seg, on),
        Id::PromptHistory => s.prompt_history = on,
        Id::AutoUpgrade => s.auto_upgrade = on,
        Id::SlashCategories => s.slash_menu_categories = on,
        Id::Theme => s.theme = value.into(),
        Id::UiStyle => s.ui_style = value.into(),
        Id::CollapseToolCalls => s.collapse_tool_calls = on,
        Id::StartupScrollback => s.startup_scrollback = on,
        Id::Model | Id::Effort | Id::Fast | Id::Permission => return false,
    }
    true
}

/// The settings of `category` matching every word of `query`.
pub fn filtered(category: Category, query: &str, s: &Settings, live: &Live) -> Vec<Spec> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    specs()
        .into_iter()
        .filter(|spec| category == Category::All || spec.category == category)
        .filter(|spec| {
            let hay = format!(
                "{} {} {}",
                spec.label,
                spec.description,
                value(spec.id, s, live)
            )
            .to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .collect()
}

/// The sandbox mode the settings ask for by default.
pub fn sandbox_mode(s: &Settings) -> crate::sandbox::Mode {
    use clap::ValueEnum;
    crate::sandbox::Mode::from_str(&s.sandbox, true).unwrap_or_default()
}

/// The sandbox mode for this run: the `--sandbox` flag when given, else the
/// saved setting. Every entry point (interactive, print, ACP, status) uses this,
/// so the setting means the same thing everywhere.
pub fn sandbox_mode_or(explicit: Option<crate::sandbox::Mode>) -> crate::sandbox::Mode {
    explicit.unwrap_or_else(|| sandbox_mode(&current()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Save `s` the way `update` does: only what differs from the file.
    fn save(home: &Path, s: &Settings) -> Result<()> {
        let mut changes = Vec::new();
        let old = serde_json::to_value(load(home).0)?;
        diff(
            &old,
            &serde_json::to_value(s)?,
            &mut Vec::new(),
            &mut changes,
        );
        write_changes(home, &changes)
    }

    /// The user file as JSON.
    fn user_file(home: &Path) -> Value {
        Value::Object(file::read_user(home).unwrap())
    }

    #[test]
    fn project_cannot_enable_acp_bypass() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "[acp]\nallow_bypass_modes = true\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert!(!s.acp.allow_bypass_modes);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("allow_bypass_modes") || w.contains("acp")),
            "{warnings:?}"
        );
    }

    #[test]
    fn project_cannot_trust_itself_or_pass_ci_secrets() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "ci_trust_repo = true\nci_env_passthrough = [\"GITHUB_TOKEN\"]\nci_allow_network_git = true\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert!(!s.ci_trust_repo);
        assert!(s.ci_env_passthrough.is_empty());
        assert!(!s.ci_allow_network_git);
        assert!(
            warnings.iter().any(|w| w.contains("ci_trust_repo")),
            "{warnings:?}"
        );
        assert!(
            warnings.iter().any(|w| w.contains("ci_env_passthrough")),
            "{warnings:?}"
        );

        std::fs::write(
            file::user_path(home.path()),
            "ci_trust_repo = true\nci_env_passthrough = [\"GITHUB_TOKEN\"]\nci_allow_network_git = true\n",
        )
        .unwrap();
        let (s, _) = load_layered(home.path(), cwd.path());
        assert!(s.ci_trust_repo);
        assert_eq!(s.ci_env_passthrough, ["GITHUB_TOKEN"]);
        assert!(s.ci_allow_network_git);
    }

    #[test]
    fn shared_caches_opt_in_is_user_only() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "sandbox_shared_caches = true\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert!(!s.sandbox_shared_caches);
        assert!(
            warnings.iter().any(|w| w.contains("sandbox_shared_caches")),
            "{warnings:?}"
        );

        std::fs::write(
            file::user_path(home.path()),
            "sandbox_shared_caches = true\n",
        )
        .unwrap();
        let (s, _) = load_layered(home.path(), cwd.path());
        assert!(s.sandbox_shared_caches);
    }

    #[test]
    fn sandbox_env_passthrough_is_user_only() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        let text = "sandbox_env_passthrough = [\"GITHUB_TOKEN\"]\n";
        std::fs::write(cwd.path().join(".nyq/settings.toml"), text).unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert!(s.sandbox_env_passthrough.is_empty());
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("sandbox_env_passthrough")),
            "{warnings:?}"
        );

        std::fs::write(file::user_path(home.path()), text).unwrap();
        let (s, _) = load_layered(home.path(), cwd.path());
        assert_eq!(s.sandbox_env_passthrough, ["GITHUB_TOKEN"]);
    }

    #[test]
    fn pasteboard_opt_in_is_user_only() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "macos_allow_pasteboard = true\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert!(!s.macos_allow_pasteboard);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("macos_allow_pasteboard")),
            "{warnings:?}"
        );

        std::fs::write(
            file::user_path(home.path()),
            "macos_allow_pasteboard = true\n",
        )
        .unwrap();
        let (s, _) = load_layered(home.path(), cwd.path());
        assert!(s.macos_allow_pasteboard);
    }

    #[test]
    fn home_directory_is_not_also_a_project() {
        // Started in the home directory, ~/.nyq/settings.toml is only the
        // user's file: no "ignored permission_mode" warning, and it applies.
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join(".nyq");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(
            home.join("settings.toml"),
            "permission_mode = \"auto\"\ntheme = \"light\"\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(&home, t.path());
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(s.permission_mode, "auto");
    }

    #[test]
    fn project_and_workspace_layers() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let ws = cwd.path().canonicalize().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            format!(
                "sound = \"on\"\nauto_compact = 70\n\n[statusline]\ntokens = false\n\n[theme_colors]\nblue = \"#5fafd7\"\nlight = {{ red = 124 }}\n\n[workspaces.{:?}]\nauto_compact = 50\n",
                ws.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "sound = \"max\"\nauto_compact = 60\nstatusline = { branch = false }\npermission_mode = \"yolo\"\ntheme_colors = { light = { blue = \"#005f87\" } }\n",
        )
        .unwrap();
        let (s, warnings, layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert_eq!(s.sound, "max");
        assert_eq!(s.auto_compact, 50);
        assert!(!s.statusline.tokens && !s.statusline.branch && s.statusline.model);
        // Projects may set theme colors, merged into the user's.
        assert_eq!(
            Value::Object(s.theme_colors.clone()),
            serde_json::json!({"blue": "#5fafd7", "light": {"red": 124, "blue": "#005f87"}})
        );
        // A project can't loosen permissions.
        assert_eq!(s.permission_mode, "ask");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("permission_mode"));
        assert_eq!(source_in(&layers, Id::Sound), Some(Layer::Project));
        assert_eq!(source_in(&layers, Id::AutoCompact), Some(Layer::Workspace));
        assert_eq!(
            source_in(&layers, Id::Segment(Segment::Branch)),
            Some(Layer::Project)
        );
        assert_eq!(source_in(&layers, Id::Segment(Segment::Tokens)), None);
        assert_eq!(source_in(&layers, Id::Notifications), None);
        // Saving writes only the changed key, and overridden keys are reported.
        let o = &layers;
        let mut changes = Vec::new();
        let mut next = s.clone();
        next.sound = "off".into();
        next.notifications = true;
        diff(
            &serde_json::to_value(&s).unwrap(),
            &serde_json::to_value(&next).unwrap(),
            &mut Vec::new(),
            &mut changes,
        );
        assert_eq!(changes.len(), 2);
        write_changes(home.path(), &changes).unwrap();
        let raw = user_file(home.path());
        assert_eq!(raw["sound"], "off");
        assert_eq!(raw["notifications"], true);
        assert_eq!(
            raw["auto_compact"], 70,
            "layer values stay out of the user file"
        );
        assert!(raw["statusline"].get("branch").is_none());
        assert_eq!(o.layer(&["sound".to_string()]), Some(Layer::Project));
        assert_eq!(o.layer(&["notifications".to_string()]), None);
        // A broken project file is skipped with a warning.
        std::fs::write(cwd.path().join(".nyq/settings.toml"), "sound = ").unwrap();
        let (s, warnings, _layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert_eq!((s.sound.as_str(), s.auto_compact), ("off", 50));
        assert_eq!(warnings.len(), 1);

        // A workspace layer with an unusable value is dropped entirely: the
        // user file applies, no layer is reported as a value's source, and a
        // later change is not reverted as shadowed.
        std::fs::write(cwd.path().join(".nyq/settings.toml"), "sound = \"max\"\n").unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            format!(
                "sound = \"on\"\nauto_compact = 70\nstatusline = {{ tokens = false }}\nworkspaces = {{ {:?} = {{ sound = 5 }} }}\n",
                ws.to_string_lossy()
            ),
        )
        .unwrap();
        let (s, warnings, layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert_eq!(s.sound, "on");
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("project or workspace settings"),
            "{warnings:?}"
        );
        assert_eq!(
            source_in(&layers, Id::Sound),
            None,
            "a dropped layer must not be a source"
        );
        assert_eq!(source_in(&layers, Id::AutoCompact), None);
        install(s);
        let (effective, notice) =
            update_with_layers(home.path(), &layers, |s| s.sound = "off".into()).unwrap();
        assert_eq!(effective.sound, "off");
        assert!(notice.is_none(), "{notice:?}");
        assert_eq!(user_file(home.path())["sound"], "off");

        // A project's disabled tools add to the user's; unknown names warn.
        std::fs::write(
            home.path().join("settings.toml"),
            "disabled_tools = [\"web_search\", \"bash\"]\n",
        )
        .unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "disabled_tools = [\"web_fetch\", \"bash\", \"mcp__gh__create_issue\", \"no_such_tool\"]\n",
        )
        .unwrap();
        let (s, warnings, _layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert_eq!(
            s.disabled_tools,
            [
                "web_search",
                "bash",
                "web_fetch",
                "mcp__gh__create_issue",
                "no_such_tool"
            ]
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("unknown tool no_such_tool"),
            "{warnings:?}"
        );

        // Disabled skills merge the same way, and toggles only touch the user's list.
        std::fs::write(
            home.path().join("settings.toml"),
            "# mine\nsound = \"on\"\ndisabled_skills = [\"pdf\"]\ndisabled_tools = [\"bash\"]\n",
        )
        .unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "disabled_skills = [\"review\", \"pdf\"]\ndisabled_tools = [\"web_fetch\"]\n",
        )
        .unwrap();
        let (s, _, _layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert_eq!(s.disabled_skills, ["pdf", "review"]);
        assert_eq!(s.disabled_tools, ["bash", "web_fetch"]);
        *CURRENT.lock().unwrap() = None;
        *OVERRIDES.lock().unwrap() = None;
    }

    #[test]
    fn project_privacy_settings_only_tighten() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        let write = |home_text: &str, project_text: &str| {
            std::fs::write(home.path().join("settings.toml"), home_text).unwrap();
            std::fs::write(cwd.path().join(".nyq/settings.toml"), project_text).unwrap();
        };

        // A project cannot turn either privacy exposure back on after the
        // user turned it off; the attempt is visible and is not the source.
        write(
            "prompt_history = false\nnotifications = false\n",
            "prompt_history = true\nnotifications = true\n",
        );
        let (s, warnings, layers) = load_layered_parts(home.path(), cwd.path(), None);
        assert!(!s.prompt_history && !s.notifications);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("prompt_history = true"),
            "{warnings:?}"
        );
        assert!(warnings[0].contains("notifications = true"), "{warnings:?}");
        assert!(warnings[0].contains("off, not on"), "{warnings:?}");
        assert!(layers.project.get("prompt_history").is_none());
        assert!(layers.project.get("notifications").is_none());

        // The restrictive direction still works, and a project may affirm a
        // privacy exposure the user deliberately enabled.
        write(
            "prompt_history = true\nnotifications = true\n",
            "prompt_history = false\nnotifications = true\n",
        );
        let (s, warnings, _) = load_layered_parts(home.path(), cwd.path(), None);
        assert!(!s.prompt_history && s.notifications);
        assert!(warnings.is_empty(), "{warnings:?}");

        // The user's own workspace layer is later than the project and may
        // still deliberately re-enable the setting there.
        let ws = cwd.path().canonicalize().unwrap();
        write(
            &format!(
                "prompt_history = false\n\n[workspaces.{:?}]\nprompt_history = true\n",
                ws.to_string_lossy()
            ),
            "prompt_history = false\n",
        );
        let (s, warnings, _) = load_layered_parts(home.path(), cwd.path(), None);
        assert!(s.prompt_history);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn list_toggles_touch_only_the_users_entries() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "# mine\nsound = \"on\"\ndisabled_skills = [\"pdf\"]\ndisabled_tools = [\"bash\"]\n",
        )
        .unwrap();
        let project: Map<String, Value> =
            serde_json::from_value(serde_json::json!({"disabled_skills": ["review", "pdf"], "disabled_tools": ["web_fetch"]})).unwrap();
        let layers = Overrides {
            project,
            ..Default::default()
        };
        let s = Settings {
            disabled_skills: vec!["pdf".into(), "review".into()],
            ..Default::default()
        };
        let (s, notice) = listed(home.path(), &layers, s, List::Skills, "lint", true).unwrap();
        assert_eq!(s.disabled_skills, ["pdf", "lint", "review"]);
        assert!(notice.is_none());
        assert_eq!(
            user_file(home.path())["disabled_skills"],
            serde_json::json!(["pdf", "lint"])
        );
        // The project lists `pdf` too, so it stays off, and says so.
        let (s, notice) = listed(home.path(), &layers, s, List::Skills, "pdf", false).unwrap();
        assert_eq!(s.disabled_skills, ["lint", "review", "pdf"]);
        assert!(notice.unwrap().contains(".nyq/settings.toml"));
        assert_eq!(
            user_file(home.path())["disabled_skills"],
            serde_json::json!(["lint"])
        );
        let (s, notice) = listed(home.path(), &layers, s, List::Skills, "lint", false).unwrap();
        assert_eq!(s.disabled_skills, ["review", "pdf"]);
        assert!(notice.is_none());
        let (s, _) = listed(home.path(), &layers, s, List::Tools, "bash", false).unwrap();
        assert_eq!(s.disabled_tools, ["web_fetch"]);
        // An emptied list is dropped from the file; comments stay.
        let text = std::fs::read_to_string(home.path().join("settings.toml")).unwrap();
        assert!(
            text.starts_with("# mine") && !text.contains("disabled") && !text.contains("review"),
            "{text}"
        );
        // A workspace override replaces the list outright.
        let ws: Map<String, Value> =
            serde_json::from_value(serde_json::json!({"disabled_skills": ["x"]})).unwrap();
        let layers = Overrides {
            workspace: ws,
            ..Default::default()
        };
        let (s, notice) = listed(
            home.path(),
            &layers,
            Settings::default(),
            List::Skills,
            "x",
            false,
        )
        .unwrap();
        assert_eq!(s.disabled_skills, ["x"]);
        assert!(notice.unwrap().contains("workspaces in settings.toml"));
    }

    #[test]
    fn save_merges_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.toml"),
            "# mine\nprovider = \"codex\"\ncustom = 1\n\n[models]\ncodex = \"m\" # pinned\n",
        )
        .unwrap();
        let (mut s, warn) = load(dir.path());
        assert!(warn.is_none());
        assert_eq!(s.auto_compact, 80);
        s.fast_mode = true;
        s.sound = "max".into();
        s.statusline.set(Segment::Branch, false);
        s.effort = Some("high".into());
        save(dir.path(), &s).unwrap();
        let raw = user_file(dir.path());
        assert_eq!(raw["provider"], "codex");
        assert_eq!(raw["models"]["codex"], "m");
        assert_eq!(raw["custom"], 1);
        assert_eq!(raw["statusline"]["branch"], false);
        assert_eq!(raw["effort"], "high");
        let text = std::fs::read_to_string(dir.path().join("settings.toml")).unwrap();
        assert!(
            text.starts_with("# mine\n") && text.contains("codex = \"m\" # pinned"),
            "{text}"
        );
        let (back, _) = load(dir.path());
        assert_eq!(back, s);
        // Clearing the effort removes the key instead of leaving a stale one.
        s.effort = None;
        save(dir.path(), &s).unwrap();
        assert!(user_file(dir.path()).get("effort").is_none());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join("settings.toml"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Only the settings file is left behind (no temp files).
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn partial_and_bad_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.toml"),
            "[statusline]\ntokens = false\n",
        )
        .unwrap();
        let (s, warn) = load(dir.path());
        assert!(warn.is_none());
        assert!(!s.statusline.tokens && s.statusline.model && s.prompt_history && s.auto_upgrade);
        std::fs::write(dir.path().join("settings.toml"), "sound = 5\n").unwrap();
        let (s, warn) = load(dir.path());
        assert!(warn.is_some());
        assert_eq!(s, Settings::default());
        std::fs::write(dir.path().join("settings.toml"), "sound = \n").unwrap();
        let (s, warn) = load(dir.path());
        assert!(warn.is_some_and(|w| w.contains("settings.toml")));
        assert_eq!(s, Settings::default());
        assert_eq!(load(&dir.path().join("missing")).0, Settings::default());
    }

    #[test]
    fn classifier_model_setting() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Settings::default();
        let live = Live {
            models: vec!["gpt-mini".into(), "gpt-big".into()],
            ..Live::default()
        };
        assert_eq!(value(Id::ClassifierModel, &s, &live), "auto");
        assert_eq!(
            cycle(Id::ClassifierModel, &s, &live, 1).as_deref(),
            Some("gpt-mini")
        );
        assert!(apply(Id::ClassifierModel, "gpt-mini", &mut s));
        assert_eq!(value(Id::ClassifierModel, &s, &live), "gpt-mini");
        assert_eq!(
            cycle(Id::ClassifierModel, &s, &live, -1).as_deref(),
            Some("auto")
        );
        save(dir.path(), &s).unwrap();
        assert_eq!(
            load(dir.path()).0.classifier_model.as_deref(),
            Some("gpt-mini")
        );
        // Back to auto removes the key.
        assert!(apply(Id::ClassifierModel, "auto", &mut s) && s.classifier_model.is_none());
        save(dir.path(), &s).unwrap();
        assert!(!std::fs::read_to_string(dir.path().join("settings.toml"))
            .unwrap()
            .contains("classifier_model"));
        assert_eq!(
            filtered(Category::Agent, "classifier model", &s, &live)[0].id,
            Id::ClassifierModel
        );
    }

    #[test]
    fn catalog_cycles_values() {
        let s = Settings {
            sound: "off".into(),
            ..Settings::default()
        };
        let live = Live {
            efforts: vec!["low".into(), "high".into()],
            ..Live::default()
        };
        assert_eq!(cycle(Id::Sound, &s, &live, 1).as_deref(), Some("on"));
        assert_eq!(cycle(Id::Sound, &s, &live, -1).as_deref(), Some("max"));
        assert_eq!(cycle(Id::Effort, &s, &live, 1).as_deref(), Some("low"));
        assert_eq!(cycle(Id::Effort, &s, &live, -1).as_deref(), Some("high"));
        assert_eq!(cycle(Id::Model, &s, &live, 1), None);
        // Fast mode can't be turned on for a model without it.
        assert_eq!(value(Id::Fast, &s, &live), "unavailable");
        assert_eq!(cycle(Id::Fast, &s, &live, 1), None);
        let fast = Live {
            fast_supported: true,
            ..live.clone()
        };
        assert_eq!(cycle(Id::Fast, &s, &fast, 1).as_deref(), Some("on"));
        assert_eq!(cycle(Id::AutoCompact, &s, &live, 1).as_deref(), Some("90%"));
        let mut t = s.clone();
        assert!(apply(Id::AutoCompact, "off", &mut t) && t.auto_compact == 0);
        assert!(apply(Id::NotifyAfter, "30s", &mut t) && t.notify_after_secs == 30);
        assert!(apply(Id::Segment(Segment::Folder), "off", &mut t) && !t.statusline.folder);
        assert!(!apply(Id::Fast, "on", &mut t));
        // Auto-upgrade is on by default and saved as a plain flag.
        assert!(Settings::default().auto_upgrade);
        assert_eq!(value(Id::AutoUpgrade, &s, &live), "on");
        assert_eq!(cycle(Id::AutoUpgrade, &s, &live, 1).as_deref(), Some("off"));
        assert!(apply(Id::AutoUpgrade, "off", &mut t) && !t.auto_upgrade);
        assert_eq!(
            filtered(Category::Advanced, "upgrade", &s, &live)[0].id,
            Id::AutoUpgrade
        );
        let off: Settings = serde_json::from_str(r#"{"auto_upgrade": false}"#).unwrap();
        assert!(!off.auto_upgrade);
        assert_eq!(
            filtered(Category::StatusLine, "", &s, &live).len(),
            Segment::ALL.len()
        );
        assert_eq!(
            filtered(Category::All, "git branch", &s, &live)[0].id,
            Id::Segment(Segment::Branch)
        );
        assert!(filtered(Category::Agent, "nothing like this", &s, &live).is_empty());
        assert_eq!(Segment::parse("git"), Some(Segment::Branch));
        assert_eq!(Segment::parse("title"), Some(Segment::Session));
        assert_eq!(value(Id::Theme, &s, &live), "auto");
        assert_eq!(cycle(Id::Theme, &s, &live, 1).as_deref(), Some("dark"));
        assert!(apply(Id::Theme, "light", &mut t) && t.theme == "light");
        assert!(apply(Id::CollapseToolCalls, "on", &mut t) && t.collapse_tool_calls);
        assert_eq!(value(Id::UiStyle, &s, &live), "classic");
        assert_eq!(cycle(Id::UiStyle, &s, &live, 1).as_deref(), Some("fancy"));
        assert!(apply(Id::UiStyle, "fancy", &mut t) && t.ui_style == "fancy");
        assert!(apply(Id::StartupScrollback, "on", &mut t) && t.startup_scrollback);
        assert_eq!(filtered(Category::Display, "", &s, &live).len(), 5);
        assert_eq!(
            sandbox_mode(&Settings {
                sandbox: "read-only".into(),
                ..s
            }),
            crate::sandbox::Mode::ReadOnly
        );
    }

    #[test]
    fn the_flag_beats_the_saved_sandbox() {
        assert_eq!(
            sandbox_mode_or(Some(crate::sandbox::Mode::Off)),
            crate::sandbox::Mode::Off
        );
        // Without a flag, the saved setting decides (tests read the defaults).
        assert_eq!(sandbox_mode_or(None), sandbox_mode(&current()));
    }

    /// A `Profile` value for tests, parsed like the real resolver does.
    fn test_profile(name: &str, toml: &str) -> crate::profiles::Profile {
        crate::profiles::Profile {
            name: name.to_string(),
            settings: file::parse_str(toml).unwrap(),
            source: "test".to_string(),
        }
    }

    #[test]
    fn profile_sits_between_user_and_project() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "sound = \"on\"\nauto_compact = 70\ndisabled_tools = [\"bash\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            // Projects still tighten the profile's list, never loosen:
            // `permission_mode` is filtered out of the project file.
            "disabled_tools = [\"web_fetch\"]\npermission_mode = \"ask\"\n",
        )
        .unwrap();
        let profile = test_profile(
            "testp",
            "sound = \"max\"\nenabled_tools = [\"bash\", \"view_image\"]\ndisabled_tools = []\npermission_mode = \"yolo\"\n",
        );
        let (s, warnings, layers) = load_layered_parts(home.path(), cwd.path(), Some(&profile));
        // The profile beats the user file for the keys it sets…
        assert_eq!(s.sound, "max");
        assert_eq!(s.enabled_tools, ["bash", "view_image"]);
        assert_eq!(s.permission_mode, "yolo");
        assert_eq!(s.auto_compact, 70);
        // …the project's list is added to the profile's (empty) list, and
        // its filtered keys never apply.
        assert_eq!(s.disabled_tools, ["web_fetch"]);
        assert!(warnings.iter().any(|w| w.contains("permission_mode")));
        assert_eq!(layers.layer(&["sound".into()]), Some(Layer::Profile));
        assert_eq!(
            layers.layer(&["permission_mode".into()]),
            Some(Layer::Profile)
        );
    }

    #[test]
    fn profile_project_still_cannot_loosen() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "enabled_tools = [\"bash\"]\nauto_compact = 50\n",
        )
        .unwrap();
        let profile = test_profile("minimal", "enabled_tools = []\nauto_compact = 80\n");
        let (s, warnings, _) = load_layered_parts(home.path(), cwd.path(), Some(&profile));
        // `enabled_tools` is not a project key: tightening it would let a
        // repo decide what the model may do, so it stays filtered out.
        assert!(s.enabled_tools.is_empty(), "{:?}", s.enabled_tools);
        assert_eq!(s.auto_compact, 50);
        assert!(warnings.iter().any(|w| w.contains("enabled_tools")));
    }

    #[test]
    fn provider_stream_limits_partial_table_and_project_cannot_set_them() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "[provider_stream_limits]\nmax_total_bytes = 1024\n",
        )
        .unwrap();
        let (s, warn) = load(home.path());
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(s.provider_stream_limits.max_total_bytes, 1024);
        assert_eq!(s.provider_stream_limits.max_event_bytes, 8 * 1024 * 1024);
        assert_eq!(s.provider_stream_limits.max_items, 1024);
        assert_eq!(s.provider_stream_limits.idle_timeout_secs, 180);
        assert_eq!(s.provider_stream_limits.total_timeout_secs, 3600);

        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "[provider_stream_limits]\nmax_total_bytes = 1\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert_eq!(s.provider_stream_limits.max_total_bytes, 1024);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("provider_stream_limits")),
            "{warnings:?}"
        );
    }

    #[test]
    fn request_timeout_loads_with_alias_and_project_cannot_set_it() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "request_timeout_secs = 17\n",
        )
        .unwrap();
        let (s, warn) = load(home.path());
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(s.request_timeout_secs, 17);

        std::fs::write(home.path().join("settings.toml"), "request_timeout = 19\n").unwrap();
        let (s, warn) = load(home.path());
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(s.request_timeout_secs, 19);

        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "request_timeout_secs = 1\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert_eq!(s.request_timeout_secs, 19);
        assert!(
            warnings.iter().any(|w| w.contains("request_timeout_secs")),
            "{warnings:?}"
        );
    }

    #[test]
    fn request_retries_after_send_loads_and_project_cannot_set_it() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "request_retries_after_send = 2\n",
        )
        .unwrap();
        let (s, warn) = load(home.path());
        assert!(warn.is_none(), "{warn:?}");
        assert_eq!(s.request_retries_after_send, 2);

        let cwd = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "request_retries_after_send = 3\n",
        )
        .unwrap();
        let (s, warnings) = load_layered(home.path(), cwd.path());
        assert_eq!(s.request_retries_after_send, 2);
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("request_retries_after_send")),
            "{warnings:?}"
        );
    }

    #[test]
    fn dump_config_reports_each_keys_source() {
        let home = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "theme = \"dark\"\ndisabled_tools = [\"bash\"]\n",
        )
        .unwrap();
        std::fs::create_dir_all(cwd.path().join(".nyq")).unwrap();
        std::fs::write(
            cwd.path().join(".nyq/settings.toml"),
            "disabled_tools = [\"web_fetch\"]\n",
        )
        .unwrap();
        let profile = test_profile(
            "ci",
            "permission_mode = \"yolo\"\ncommand_timeout_secs = 300\n",
        );
        let (s, _, layers) = load_layered_parts(home.path(), cwd.path(), Some(&profile));
        let dump = dump_config_with(&s, &layers);
        assert_eq!(dump["profile"], "ci");
        let src = |key: &str| {
            dump["settings"][key]["source"]
                .as_str()
                .unwrap()
                .to_string()
        };
        assert_eq!(src("theme"), "user");
        assert_eq!(src("permission_mode"), "profile:ci");
        assert_eq!(src("command_timeout_secs"), "profile:ci");
        assert_eq!(dump["settings"]["command_timeout_secs"]["value"], 300);
        assert_eq!(src("disabled_tools"), "project");
        assert_eq!(src("sound"), "default");
    }

    #[test]
    fn set_pairs_override_and_fail_loud() {
        let mut s = Settings::default();
        let applied = apply_set(
            &mut s,
            &[
                "auto_compact=60".to_string(),
                "features.mcp=false".to_string(),
                "theme=dracula".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(s.auto_compact, 60);
        assert_eq!(s.theme, "dracula");
        assert_eq!(s.extra["features"]["mcp"], false);
        // The applied paths are the `cli` layer for source reporting.
        assert!(applied.contains_key("auto_compact"));
        assert!(applied.contains_key("theme"));
        assert!(get_path(&applied["features"], &["mcp".into()]).is_some());
        let layers = Overrides {
            cli: applied,
            ..Default::default()
        };
        assert_eq!(layers.layer(&["theme".into()]), Some(Layer::Cli));
        assert_eq!(layers.source_of(&["theme".into()]), "cli");
        assert!(apply_set(&mut s, &["badpair".to_string()]).is_err());
        assert!(apply_set(&mut s, &["a..b=1".to_string()]).is_err());
    }

    #[test]
    fn a_threshold_out_of_range_is_reported_and_replaced() {
        let (home, cwd) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for (value, used, warned) in [
            (0, 0, false),
            (10, 10, false),
            (95, 95, false),
            (5, 80, true),
            (150, 80, true),
        ] {
            let text = format!("auto_compact = {value}\nsound = \"max\"\n");
            std::fs::write(home.path().join(file::FILE), text).unwrap();
            let (s, warnings) = load_layered(home.path(), cwd.path());
            assert_eq!((s.auto_compact, s.sound.as_str()), (used, "max"));
            let told = warnings.iter().any(|w| w.contains("auto_compact"));
            assert_eq!(told, warned, "{warnings:?}");
        }
    }

    #[test]
    fn one_bad_value_keeps_the_other_settings() {
        let map =
            serde_json::json!({"provider": "anthropic", "auto_compact": "lots", "sound": "on"});
        let (map, problems) = drop_invalid(map.as_object().unwrap().clone());
        assert_eq!(map.keys().collect::<Vec<_>>(), ["provider", "sound"]);
        assert_eq!(problems.len(), 1);
        assert!(problems[0].starts_with("auto_compact:"), "{problems:?}");
    }
}
