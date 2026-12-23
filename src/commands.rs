//! Interactive slash commands for settings, the status line, sounds and
//! notifications, fast mode, image attachments, prompt templates, feedback
//! and traces, plus the session and workspace actions dispatched from `main`.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result};
use tokio_util::sync::CancellationToken;

use crate::agent::{Agent, TurnEnd};
use crate::models::ModelChoice;
use crate::session::{self, Session};
use crate::settings::{self, Category, Id, Segment};
use crate::skills::Skill;
use crate::templates::Template;
use crate::ui::{self, picker::Choice, tui::Tui};
use crate::workspace;

pub const COMMANDS: &[(&str, &str)] = &[
    ("/settings", "browse and change settings"),
    ("/statusline", "toggle status line segments: /statusline [model|session|provider|context|tokens|sandbox|folder|branch]"),
    ("/sound", "terminal bell for long turns and prompts: /sound [on|off|max]"),
    ("/notifications", "desktop notifications: /notifications [on|off|after SECONDS]"),
    ("/fast", "fast mode, when the model supports it: /fast [on|off]"),
    ("/image", "attach an image to the next message: /image PATH"),
    ("/images", "pending image attachments: /images [clear|remove N]"),
    ("/paste", "attach an image from the clipboard (also {key})"),
    ("/transcript", "full-screen transcript with search ({key})"),
    ("/keys", "key bindings and their keys (edit ~/.nyq/keybindings.toml)"),
    ("/alias", "list prompt templates from prompts/*.md (each is a /command)"),
    ("/feedback", "open nyq's issue page in your browser"),
    ("/trace", "write a redacted diagnostic trace and copy its path"),
];

/// What `/settings` and `/statusline` say where their menu can't open.
const SETTINGS_HINT: &str = "  The settings menu needs a terminal: edit ~/.nyq/settings.toml, or use /statusline SEGMENT, /sound, /notifications, /fast or /permissions MODE.";

/// A command's description with `{key}` replaced by the key bound to its
/// action; when the action is unbound the parenthetical naming it is dropped.
pub fn describe(cmd: &str, description: &str) -> String {
    describe_with(&ui::keys::current(), cmd, description)
}

fn describe_with(keys: &ui::keys::Keymap, cmd: &str, description: &str) -> String {
    use crate::ui::keys::KeyAction;
    let action = match cmd {
        "/paste" => KeyAction::PasteImage,
        "/transcript" => KeyAction::ExpandTools,
        "/model" => KeyAction::ModelMenu,
        "/instances" => KeyAction::Instances,
        "/effort" | "/thinking" => KeyAction::CycleEffort,
        _ => return description.to_string(),
    };
    let Some(at) = description.find("{key}") else {
        return description.to_string();
    };
    match keys.hint(action) {
        Some(key) => description.replace("{key}", &key),
        None => {
            let open = description[..at].rfind(" (").unwrap_or(at);
            let close = description[at..].find(')').map_or(at + 5, |i| at + i + 1);
            format!("{}{}", &description[..open], &description[close..])
        }
    }
}

/// Whether `cmd` is one of these commands.
pub fn handles(cmd: &str) -> bool {
    cmd == "/img" || COMMANDS.iter().any(|(c, _)| *c == cmd)
}

/// Efforts the current model supports.
pub fn efforts(agent: &Agent, current: Option<&ModelChoice>) -> Vec<String> {
    match current {
        Some(c) if c.provider == agent.provider.name() && c.model == agent.provider.model() => {
            c.efforts.clone()
        }
        _ => agent.provider.efforts(),
    }
}

/// Validate a direct effort choice before changing or saving anything.
pub fn parse_effort(raw: &str, efforts: &[String]) -> Result<String> {
    if raw.eq_ignore_ascii_case("auto") {
        return Ok("auto".into());
    }
    efforts
        .iter()
        .find(|effort| effort.eq_ignore_ascii_case(raw))
        .cloned()
        .ok_or_else(|| {
            let supported = std::iter::once("auto")
                .chain(efforts.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            anyhow::anyhow!(
                "unsupported reasoning effort `{raw}` (supported: {supported}); use /effort LEVEL"
            )
        })
}

/// Fill the footer fields this module owns.
pub fn sync_footer(footer: &mut ui::tui::Footer, agent: &Agent, current: Option<&ModelChoice>) {
    footer.fast = agent.provider.fast();
    footer.fast_supported = agent.provider.supports_fast();
    footer.efforts = efforts(agent, current);
    footer.models = crate::provider::listing(agent.provider.name())
        .map(|l| l.models)
        .unwrap_or_default();
    footer.branch = ui::statusline::git_branch(&agent.cwd);
    footer.segments = settings::current().statusline;
}

/// Apply the settings in effect at startup to the agent.
pub fn apply_startup(agent: &mut Agent) {
    let s = settings::current();
    crate::agent::set_auto_compact_percent(s.auto_compact);
    if s.fast_mode {
        agent.provider.set_fast(true);
    }
}

/// Save settings, saying so when a project or workspace layer overrides the change.
fn persist(
    home: &Path,
    f: impl FnOnce(&mut settings::Settings),
) -> anyhow::Result<settings::Settings> {
    let (saved, notice) = settings::update(home, f)?;
    if let Some(notice) = notice {
        ui::info(&format!("  {notice}"));
    }
    Ok(saved)
}

fn save(home: &Path, f: impl FnOnce(&mut settings::Settings)) {
    if let Err(e) = persist(home, f) {
        ui::error(&format!("could not save settings: {e:#}"));
    }
}

/// A session setting changed in the settings menu.
pub fn apply_setting(
    home: &Path,
    agent: &mut Agent,
    current: Option<&ModelChoice>,
    id: Id,
    value: &str,
) {
    match id {
        Id::Effort => {
            let effort = Some(value.to_string()).filter(|v| v != "auto");
            agent.provider.set_effort(effort.clone());
            if let Some(c) = current.filter(|c| {
                c.provider == agent.provider.name() && c.model == agent.provider.model()
            }) {
                let _ = crate::models::save_last(home, c, effort.as_deref());
            }
            save(home, |s| s.effort = effort);
        }
        Id::Fast => set_fast(home, agent, value == "on"),
        Id::Permission => set_permission_mode(home, agent, value),
        _ => {}
    }
}

/// Shift+Tab. Not saved, unlike `/permissions MODE`: a stray key press must
/// not give later sessions full access.
pub fn cycle_permission_mode(agent: &mut Agent) {
    let mode = agent.permission_mode.next();
    agent.permission_mode = mode;
    agent.sync_mode();
    ui::info(&format!(
        "  Permission mode for this session: {} ({}).",
        mode.label(),
        mode.summary()
    ));
}

fn apply_mode(home: &Path, agent: &mut Agent, mode: crate::permissions::Mode) {
    agent.permission_mode = mode;
    agent.sync_mode();
    save(home, |s| s.permission_mode = mode.as_str().into());
    ui::info(&format!(
        "  Permission mode: {} ({}).",
        mode.label(),
        mode.summary()
    ));
}

/// Set the session permission mode and save it.
pub fn set_permission_mode(home: &Path, agent: &mut Agent, raw: &str) {
    match crate::permissions::Mode::parse(raw) {
        Some(mode) => apply_mode(home, agent, mode),
        None => ui::error(&format!(
            "unknown permission mode `{raw}` (ask, auto or full-access)"
        )),
    }
}

/// `/permissions`: open the mode menu, switch mode, list rules, reload,
/// reset, or remember and revoke exact-call rules for this session.
pub async fn permissions(agent: &mut Agent, tui: &Tui, home: &Path, args: &[&str]) {
    match args {
        ["remember", rest @ ..] => {
            if let Err(e) = crate::grants::remember(agent, tui, rest).await {
                ui::error(&format!("{e:#}"));
            }
        }
        ["revoke", id] => {
            if let Err(e) = crate::grants::revoke(agent, id) {
                ui::error(&format!("{e:#}"));
            }
        }
        ["reset"] => {
            agent.allowed.clear();
            std::sync::Arc::make_mut(&mut agent.permissions).session_rules.clear();
            apply_mode(home, agent, crate::permissions::Mode::Ask);
            ui::info("  Forgot this session's grants and rules.");
        }
        [] if ui::menus_available() => tui.screen().open_permission_modes(),
        [] => list_rules(agent),
        ["reload"] => {
            let (perms, warnings) = crate::permissions::Permissions::load(home, &agent.cwd);
            for warning in &warnings {
                ui::error(warning);
            }
            agent.permissions = std::sync::Arc::new(perms);
            ui::info("Reloaded permission rules.");
            list_rules(agent);
        }
        ["rules"] => list_rules(agent),
        ["full", "access"] => apply_mode(home, agent, crate::permissions::Mode::Yolo),
        [name] => match crate::permissions::Mode::parse(name) {
            Some(mode) => apply_mode(home, agent, mode),
            None => ui::error(&format!(
                "unknown /permissions argument `{name}` (ask, auto, full-access, rules, reload, reset, remember or revoke)"
            )),
        },
        _ => ui::error("usage: /permissions [ask|auto|full-access|rules|reload|reset] | remember allow|deny TOOL ARGS-JSON | revoke ID"),
    }
}

fn list_rules(agent: &Agent) {
    let mut lines = vec![format!(
        "mode: {} ({})",
        agent.permission_mode.as_str(),
        agent.permission_mode.summary()
    )];
    lines.extend(agent.permissions.lines(&agent.allowed));
    lines.extend(crate::grants::rule_lines(&agent.permissions));
    ui::list(&lines);
}

/// `/allowlist`: view, add, remove or reset trusted commands, tools and
/// URLs, for every workspace (user) or this one (local).
pub fn allowlist(agent: &mut Agent, args: &[&str]) {
    let perms = std::sync::Arc::make_mut(&mut agent.permissions);
    match crate::grants::allowlist(perms, &mut agent.allowed, args) {
        Ok(lines) if lines.len() == 1 => ui::info(&format!("  {}", lines[0])),
        Ok(lines) => ui::list(&lines),
        Err(e) => ui::error(&e),
    }
}

/// `/yolo`: switch between yolo and ask, and save the choice.
pub fn toggle_yolo(home: &Path, agent: &mut Agent) {
    let next = if agent.permission_mode.is_yolo() {
        crate::permissions::Mode::Ask
    } else {
        crate::permissions::Mode::Yolo
    };
    apply_mode(home, agent, next);
}

/// The model came from `--model`, `--provider` or the environment, so what is
/// changed about it lasts for this run only.
static RUN_MODEL: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_run_model(on: bool) {
    RUN_MODEL.store(on, Ordering::Relaxed);
}

fn set_fast(home: &Path, agent: &mut Agent, on: bool) {
    if on && !agent.provider.supports_fast() {
        ui::info("  This model does not come with a fast mode.");
        return;
    }
    agent.provider.set_fast(on);
    let run_only = RUN_MODEL.load(Ordering::Relaxed);
    if !run_only {
        save(home, |s| s.fast_mode = on);
    }
    ui::info(&format!(
        "  Fast mode {}{}.",
        if on {
            "on: faster inference, at the model's higher fast-mode price"
        } else {
            "off"
        },
        if run_only { " (for this run)" } else { "" }
    ));
}

/// The user chose another model: fast mode costs more, so it does not carry
/// over. True when it was on.
pub(crate) fn leave_fast(home: &Path, provider: &mut dyn crate::provider::Provider) -> bool {
    let was = provider.fast();
    provider.set_fast(false);
    if settings::current().fast_mode {
        save(home, |s| s.fast_mode = false);
    }
    // The new model is saved as the default, so its options are too.
    set_run_model(false);
    was
}

/// Context for running a command.
pub struct Ctx<'a> {
    pub agent: &'a mut Agent,
    pub tui: &'a Tui,
    pub home: &'a Path,
    pub templates: &'a [Template],
    /// Each MCP server and its state.
    pub mcp: Vec<(String, crate::mcp::Status)>,
}

pub async fn run(cmd: &str, args: &[&str], ctx: Ctx<'_>) -> Result<()> {
    let Ctx {
        agent,
        tui,
        home,
        templates,
        mcp,
    } = ctx;
    match cmd {
        "/settings" if args.first() == Some(&"startup-scrollback") => {
            let on = match args[1..] {
                [] => !settings::current().startup_scrollback,
                ["on"] => true,
                ["off"] => false,
                _ => anyhow::bail!("Use: /settings startup-scrollback [on|off]."),
            };
            persist(home, |s| s.startup_scrollback = on)?;
            ui::info(&format!(
                "  Startup scrollback {}.",
                if on { "on" } else { "off" }
            ));
        }
        "/settings" if ui::menu_or_hint(SETTINGS_HINT) => tui.screen().open_settings(Category::All),
        "/settings" => {}
        "/statusline" if args.is_empty() && ui::menu_or_hint(SETTINGS_HINT) => {
            tui.screen().open_settings(Category::StatusLine)
        }
        "/statusline" if args.is_empty() => {}
        "/statusline" => {
            let mut changes = Vec::new();
            for a in args {
                let Some(seg) = Segment::parse(a) else {
                    anyhow::bail!("unknown status line segment `{a}` (model, provider, context, tokens, sandbox, folder, branch)");
                };
                changes.push(seg);
            }
            let mut s = settings::current();
            for seg in &changes {
                s.statusline.set(*seg, !s.statusline.get(*seg));
            }
            let saved = persist(home, |x| x.statusline = s.statusline)?;
            let shown: Vec<String> = changes
                .iter()
                .map(|seg| {
                    format!(
                        "{} {}",
                        seg.key(),
                        if saved.statusline.get(*seg) {
                            "on"
                        } else {
                            "off"
                        }
                    )
                })
                .collect();
            ui::info(&format!("  Status line: {}", shown.join(", ")));
        }
        "/sound" => {
            let level = match args.first().copied() {
                None => {
                    if settings::current().sound == "off" {
                        "on"
                    } else {
                        "off"
                    }
                }
                Some(l @ ("on" | "off" | "max")) => l,
                Some(_) => anyhow::bail!("Use: /sound [on|off|max]."),
            };
            persist(home, |s| s.sound = level.into())?;
            ui::info(&format!(
                "  Sound {level}{}",
                match level {
                    "on" => " (bell when a long turn ends or nyq waits for you)",
                    "max" => " (bell after every turn and prompt)",
                    _ => "",
                }
            ));
        }
        "/notifications" => {
            let s = settings::current();
            let (on, after) = match args {
                [] => (!s.notifications, s.notify_after_secs),
                ["on"] => (true, s.notify_after_secs),
                ["off"] => (false, s.notify_after_secs),
                ["after", n] | [n] if n.parse::<u64>().is_ok() => (true, n.parse::<u64>()?),
                _ => anyhow::bail!("Use: /notifications [on|off|after SECONDS]."),
            };
            persist(home, |s| {
                s.notifications = on;
                s.notify_after_secs = after;
            })?;
            ui::info(&if on {
                format!("  Desktop notifications on: turns longer than {after}s and prompts that wait for you.")
            } else {
                "  Desktop notifications off.".to_string()
            });
        }
        "/fast" => {
            let on = match args {
                [] => !agent.provider.fast(),
                ["on"] => true,
                ["off"] => false,
                _ => anyhow::bail!("Use: /fast [on|off]."),
            };
            set_fast(home, agent, on);
        }
        "/image" | "/img" => {
            anyhow::ensure!(!args.is_empty(), "usage: /image <path>");
            let raw = args.join(" ");
            let raw = raw.trim_matches(|c| c == '\'' || c == '"');
            let path = match raw.strip_prefix("~/") {
                Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
                None => agent.cwd.join(raw),
            };
            let image = crate::tools::image::load(&path)?;
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| raw.to_string());
            ui::info(&format!("  attached image: {label}"));
            tui.screen().attach(image, &label);
        }
        "/images" => {
            let mut s = tui.screen();
            match args {
                [] if s.attachments.is_empty() => {
                    drop(s);
                    ui::info("  no pending images");
                }
                [] => {
                    let lines: Vec<String> = s
                        .attachments
                        .iter()
                        .map(|a| {
                            format!(
                                "{} {}  {} · {} KB",
                                a.token(),
                                a.label,
                                a.image.media_type,
                                a.image.data.len() * 3 / 4 / 1024
                            )
                        })
                        .collect();
                    drop(s);
                    ui::list(&lines);
                    ui::info("  They go with your next message. /images remove N or /images clear drops them.");
                }
                ["clear"] => {
                    let ids: Vec<usize> = s.attachments.iter().map(|a| a.id).collect();
                    for id in ids {
                        s.detach(id);
                    }
                    s.redraw();
                    drop(s);
                    ui::info("  cleared pending images");
                }
                ["remove" | "rm", n] => {
                    let a = n
                        .trim_start_matches('#')
                        .parse::<usize>()
                        .ok()
                        .and_then(|id| s.detach(id));
                    let Some(a) = a else {
                        anyhow::bail!("no pending image #{n}")
                    };
                    s.redraw();
                    drop(s);
                    ui::info(&format!("  removed image: {}", a.label));
                }
                _ => anyhow::bail!("Use: /images [clear|remove N]."),
            }
        }
        "/paste" => {
            let image = tokio::task::spawn_blocking(ui::clipboard::read_image).await?;
            match image {
                Ok(image) => {
                    ui::info("  attached image: clipboard");
                    tui.screen().attach(image, "clipboard");
                }
                Err(e) => ui::info(&format!("  {e}")),
            }
        }
        "/transcript" => tui.screen().open_transcript(),
        "/keys" => {
            let mut lines = ui::keys::current().lines();
            lines.push(format!(
                "Edit {} to change these (see https://nyq.zalthar.com/docs).",
                crate::config::home().join("keybindings.toml").display()
            ));
            ui::list(&lines);
        }
        "/alias" => match args.first() {
            Some(name) => {
                let name = name.trim_start_matches('/');
                let t = templates.iter().find(|t| t.name == name).ok_or_else(|| {
                    anyhow::anyhow!("no prompt template named `{name}` (see /alias)")
                })?;
                let mut lines = vec![format!("/{} · {} · {}", t.name, t.scope, t.path.display())];
                lines.extend(t.body.lines().map(str::to_string));
                ui::list(&lines);
            }
            None => ui::list(&crate::templates::list_lines(templates)),
        },
        "/feedback" => {
            crate::login::open_browser(crate::diagnostics::FEEDBACK_URL);
            ui::info(&format!(
                "  Opened {} (if your browser didn't open, visit it yourself).",
                crate::diagnostics::FEEDBACK_URL
            ));
        }
        "/trace" => {
            let around = crate::diagnostics::Surroundings {
                home,
                mcp,
                renderer: tui.screen().diagnostics(),
            };
            let trace = crate::diagnostics::trace(agent, &around).await;
            let path = crate::diagnostics::write_trace(home, &trace)?;
            let text = path.display().to_string();
            let copied = {
                let text = text.clone();
                let copy = move || {
                    if crate::diagnostics::copy_file(&path) {
                        return Some("file copied");
                    }
                    ui::tui::copy_native(&text).map(|_| "path copied")
                };
                let copy = tokio::task::spawn_blocking(copy);
                tokio::time::timeout(std::time::Duration::from_secs(3), copy).await
            };
            let via = match copied {
                Ok(Ok(Some(via))) => via,
                _ => "path copied via the terminal",
            };
            if via != "file copied" {
                tui.screen().copy_osc52(&text);
            }
            ui::info(&format!("  Wrote a diagnostic trace to {text} ({via}). It holds the conversation, file names and settings, with secrets redacted; read it before sharing."));
            if crate::diagnostics::has_crash(&trace) {
                ui::info("  It includes the report of the last crash.");
            }
        }
        other => anyhow::bail!("unknown command {other}"),
    }
    Ok(())
}

// --- Session and workspace actions ---

/// Rebuild the system prompt from the current sandbox and skills.
pub fn sync_prompt(agent: &mut Agent, skills: &[Skill]) {
    agent.system = crate::prompt::system(&agent.cwd, &agent.sandbox);
    if !skills.is_empty() {
        agent
            .system
            .push_str(&format!("\n\n{}", crate::skills::prompt_section(skills)));
    }
    let profiles = crate::agent_profiles::section(agent);
    if !profiles.is_empty() {
        agent.system.push_str(&format!("\n\n{profiles}"));
    }
}

pub fn apply_dirs(agent: &mut Agent, skills: &[Skill], dirs: Vec<std::path::PathBuf>) {
    let policy = std::sync::Arc::make_mut(&mut agent.sandbox);
    policy.writable = dirs;
    sync_prompt(agent, skills);
}

/// `/fork`: go on in a new session that starts with this conversation, or
/// with what came before a chosen prompt, which goes back to the input.
pub async fn fork(agent: &mut Agent, tui: &Tui, sessions_dir: &Path, args: &[&str]) -> Result<()> {
    anyhow::ensure!(!agent.items.is_empty(), "nothing to fork yet");
    anyhow::ensure!(matches!(args, [] | ["all"]), "usage: /fork [all]");
    let prompts: Vec<(usize, String)> = agent
        .items
        .iter()
        .enumerate()
        .rev()
        .filter_map(|(i, item)| Some((i, crate::agent::prompt_text(item)?.to_string())))
        .collect();
    let mut cut = None;
    if args.is_empty() && !prompts.is_empty() && ui::menus_available() {
        let row = |label: &str, tag: &str| Choice {
            label: label.into(),
            tag: tag.into(),
        };
        let mut rows = vec![row("The whole conversation", "copy it all")];
        rows.extend(prompts.iter().map(|(_, text)| row(text, "")));
        match tui.choose("Fork from before", "Fork", rows).await {
            None => return Ok(()),
            Some(0) => {}
            Some(n) => cut = prompts.into_iter().nth(n - 1),
        }
    }
    let Some((at, prompt)) = cut else {
        return fork_at(agent, sessions_dir, None);
    };
    let agents = agent
        .session
        .as_ref()
        .map(|s| crate::subagents::as_of(&s.path, &agent.items, at))
        .unwrap_or_default();
    let mut keep = Vec::new();
    if !agents.is_empty() {
        let names = agents.join(", ");
        let options = [format!("Bring {names}"), "Fork without".to_string()];
        let question = "They had started by that prompt and have done nothing since.";
        match tui.pick("Subagents", question, &options).await {
            Some(0) => keep = agents,
            Some(_) => {}
            None => return Ok(()),
        }
    }
    // Images sent with the prompt are the last ones it has, in the order of
    // their tokens.
    let images = match &agent.items[at] {
        crate::types::Item::User { images, .. } => images.clone(),
        _ => Vec::new(),
    };
    let ids = ui::editor::image_ids(&prompt);
    let own = images.len().saturating_sub(ids.len());
    let images = ids
        .into_iter()
        .zip(images.into_iter().skip(own))
        .map(|(id, image)| (id, format!("image {id}"), image))
        .collect();
    fork_at(agent, sessions_dir, Some((at, keep)))?;
    let text = prompt;
    tui.screen()
        .restore(vec![crate::session::history::Unsent { text, images }]);
    Ok(())
}

/// Copy the first items, up to `before` (with the subagents to bring), or
/// everything.
fn fork_at(
    agent: &mut Agent,
    sessions_dir: &Path,
    before: Option<(usize, Vec<String>)>,
) -> Result<()> {
    let end = before.as_ref().map_or(agent.items.len(), |(at, _)| *at);
    let mut copy = Session::create(sessions_dir, &agent.cwd, agent.provider.model())?;
    for item in &agent.items[..end] {
        copy.append(item)?;
    }
    copy.flush()?;
    if let Some(old) = &agent.session {
        copy.copy_state(old)?;
        crate::tools::artifacts::copy_session(&crate::config::home(), &old.id, &copy.id)
            .context("copying stored tool results")?;
        match &before {
            Some((_, names)) => crate::subagents::copy(&old.path, &copy.path, names)?,
            None => crate::subagents::copy_all(&old.path, &copy.path)?,
        }
    }
    let old = agent.session.replace(copy);
    if before.is_some() {
        agent.items.truncate(end);
        // Files read after that point are not known to the model any more.
        agent.tools.file_ledger().clear();
        agent.adopt_transcript();
        ui::replay(
            agent.session.as_ref().map(|s| s.path.as_path()),
            &agent.items,
        );
    }
    agent.sync_prefs();
    if let (Some(ext), Some(s)) = (agent.hooks.extensions(), &agent.session) {
        ext.set_session(&s.id);
    }
    ui::set_session_title("");
    ui::info(&match old {
        Some(s) => format!(
            "  Forked. The original is session {} (/resume {}).",
            s.id, s.id
        ),
        None => "  Forked.".into(),
    });
    Ok(())
}

/// `/theme [NAME]`.
pub fn theme(args: &[&str], tui: &Tui) -> Result<()> {
    let home = crate::config::home();
    match args {
        [] if ui::menus_available() => tui.screen().open_themes(),
        [] => ui::info(&format!(
            "  Theme: {}. Use /theme with one of: {}.",
            settings::current().theme,
            crate::themes::names(&home).join(", ")
        )),
        [name] => {
            crate::themes::check(&home, name)?;
            persist(&home, |s| s.theme = (*name).into())?;
            ui::theme::apply_setting(name);
            ui::info(&format!("  Theme: {name}."));
        }
        _ => anyhow::bail!("usage: /theme [NAME]"),
    }
    Ok(())
}

/// `/new` and `/clear`: a new session. Background processes are global and
/// keep running either way.
pub fn fresh(agent: &mut Agent, sessions_dir: &Path) -> Result<()> {
    agent.reset(Some(Session::create(
        sessions_dir,
        &agent.cwd,
        agent.provider.model(),
    )?));
    crate::tools::memory::refresh_section(&mut agent.system, &crate::config::home());
    ui::info("Started a new conversation.");
    Ok(())
}

/// Resume with the model, effort and fast mode a session last used. When the
/// model can't be built (signed out, provider gone), the current one stays.
pub fn restore_prefs(home: &Path, agent: &mut Agent, prefs: Option<&session::Prefs>) {
    let Some(p) = prefs.filter(|p| !p.provider.is_empty() && !p.model.is_empty()) else {
        return;
    };
    if let Some((provider, why)) = crate::provider::custom::blocked(home, prefs) {
        agent.provider = provider;
        ui::error(&why);
        return;
    }
    if p.provider != agent.provider.name() || p.model != agent.provider.model() {
        let choice = ModelChoice {
            provider: p.provider.clone(),
            model: p.model.clone(),
            ..ModelChoice::default()
        };
        match crate::models::build(home, &choice, p.effort.clone()) {
            Ok(provider) => {
                agent.provider = provider;
                agent.set_context_window(crate::config::context_window_for(
                    agent.provider.name(),
                    agent.provider.context_window(),
                ));
            }
            Err(e) => {
                ui::info(&restore_fallback_notice(
                    p,
                    &e,
                    agent.provider.name(),
                    agent.provider.model(),
                ));
                return;
            }
        }
    }
    agent.provider.set_effort(p.effort.clone());
    agent.provider.set_fast(p.fast);
}

/// The concise notice when a resumed session's saved model cannot be used.
/// Removed subscription sign-ins are an expected upgrade case, not an error;
/// other failures keep their first, actionable line.
fn restore_fallback_notice(
    prefs: &session::Prefs,
    error: &anyhow::Error,
    provider: &str,
    model: &str,
) -> String {
    if crate::account::removed_provider(&prefs.provider) {
        let label = if prefs.provider.trim().eq_ignore_ascii_case("grok") {
            "Grok"
        } else {
            "ChatGPT/Codex"
        };
        return format!(
            "Saved session model ({label}) is no longer available; using {provider} · {model}."
        );
    }
    let why = format!("{error:#}");
    let why = why.lines().next().unwrap_or("unavailable");
    format!(
        "Saved session model {} · {} is unavailable ({why}); using {provider} · {model}.",
        prefs.provider, prefs.model
    )
}

/// `/reset`: drop the transcript and background processes, keeping this
/// session's settings. (`/new` and `/clear` keep background processes.)
pub fn reset(agent: &mut Agent) -> Result<()> {
    agent.clear_context()?;
    std::sync::Arc::make_mut(&mut agent.permissions)
        .session_rules
        .clear();
    let stopped = crate::tools::background::forget_all();
    ui::info("Cleared the conversation. Session settings are unchanged.");
    if stopped > 0 {
        ui::info(&format!("Stopped {stopped} background process(es)."));
    }
    Ok(())
}

/// `/continue`: ask the model to resume a cut-off response, with no new user text.
pub async fn continue_response(agent: &mut Agent, tui: &Tui) -> Result<()> {
    let cancel = CancellationToken::new();
    tui.screen().set_busy(Some("Working"), Some(cancel.clone()));
    let result = agent
        .continue_turn(&mut tui.ui(agent.cwd.clone()), cancel)
        .await;
    tui.screen().idle();
    match result? {
        TurnEnd::Done => {}
        TurnEnd::Cancelled => ui::info("Interrupted."),
    }
    Ok(())
}

/// `/rename [title]`. With no title, ask the model for a short one.
pub async fn rename(agent: &mut Agent, tui: &Tui, explicit: Option<&str>) -> Result<()> {
    let title = match explicit.map(str::trim).filter(|text| !text.is_empty()) {
        Some(raw) => session::validate_title(raw)?,
        None => {
            let cancel = CancellationToken::new();
            tui.screen().set_busy(Some("Naming"), Some(cancel.clone()));
            let result = agent.suggest_title(&cancel).await;
            tui.screen().idle();
            result?
        }
    };
    agent
        .session
        .as_mut()
        .context("no active session to rename")?
        .set_title(&title)?;
    ui::info(&format!("Renamed: {title}"));
    ui::set_session_title(&title);
    Ok(())
}

/// `/workspace`, `/workspace add <path>`, `/workspace remove <path>`, `/workspace clear`.
pub fn workspace_cmd(
    agent: &mut Agent,
    skills: &[Skill],
    runtime: &mut workspace::Runtime,
    rest: &str,
) -> Result<()> {
    match workspace::parse_action(rest)? {
        workspace::Action::List => list(runtime),
        workspace::Action::Add(path) => {
            let message = match runtime.add(&path)? {
                workspace::Change::Added(path) => format!("Added {}", path.display()),
                workspace::Change::Already(path) => {
                    format!("Already an additional directory: {}", path.display())
                }
            };
            refresh(agent, skills, runtime)?;
            ui::info(&message);
            Ok(())
        }
        workspace::Action::Remove(path) => {
            let removed = runtime.remove(&path)?;
            refresh(agent, skills, runtime)?;
            ui::info(&format!("Removed {}", removed.display()));
            Ok(())
        }
        workspace::Action::Clear => {
            runtime.clear()?;
            refresh(agent, skills, runtime)?;
            ui::info("Cleared saved additional directories.");
            Ok(())
        }
    }
}

fn list(runtime: &workspace::Runtime) -> Result<()> {
    let view = runtime.view()?;
    for warning in view.warnings {
        ui::error(&warning);
    }
    ui::list(&view.lines);
    Ok(())
}

fn refresh(agent: &mut Agent, skills: &[Skill], runtime: &workspace::Runtime) -> Result<()> {
    let view = runtime.view()?;
    apply_dirs(agent, skills, view.active);
    for warning in view.warnings {
        ui::error(&warning);
    }
    ui::list(&view.lines);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_choices_are_validated_and_canonicalized() {
        let efforts = ["low", "medium", "high", "xhigh"].map(String::from);
        assert_eq!(parse_effort("auto", &efforts).unwrap(), "auto");
        assert_eq!(parse_effort("AUTO", &efforts).unwrap(), "auto");
        assert_eq!(parse_effort("HiGh", &efforts).unwrap(), "high");
        assert_eq!(parse_effort("XHIGH", &efforts).unwrap(), "xhigh");
        assert!(parse_effort("max", &efforts).is_err());
        assert!(parse_effort("", &efforts).is_err());
        assert!(parse_effort("high extra", &efforts).is_err());
        assert!(parse_effort("high", &["low".into()]).is_err());
        assert_eq!(parse_effort("MAX", &["max".into()]).unwrap(), "max");
        assert_eq!(parse_effort("none", &["none".into()]).unwrap(), "none");
        assert_eq!(parse_effort("AUTO", &[]).unwrap(), "auto");
        let error = parse_effort("high", &[]).unwrap_err().to_string();
        assert!(error.contains("supported: auto"));
    }

    #[test]
    fn fast_mode_is_for_this_run_when_the_model_is() {
        let home = tempfile::tempdir().unwrap();
        let mut agent = crate::agent::test_support::agent(Default::default(), None);
        agent.provider = Box::new(crate::provider::hosted::HostedProvider::new(
            crate::provider::hosted::Service::Anthropic,
            "https://api.anthropic.com/v1".into(),
            "sk-test".into(),
            "claude-opus-5-5".into(),
            None,
            Default::default(),
        ));
        set_run_model(true);
        set_fast(home.path(), &mut agent, true);
        assert!(agent.provider.fast());
        assert!(!home.path().join("settings.toml").exists());
        // Another model starts without it, and what changes then is saved.
        assert!(leave_fast(home.path(), agent.provider.as_mut()));
        assert!(!agent.provider.fast());
        assert!(!RUN_MODEL.load(Ordering::Relaxed));
    }

    #[test]
    fn restore_fallback_notices_are_concise_and_actionable() {
        let prefs = |provider: &str| crate::session::Prefs {
            provider: provider.into(),
            model: "old-model".into(),
            ..Default::default()
        };
        let error = anyhow::anyhow!("unknown provider `codex`\nwith details");
        let notice =
            restore_fallback_notice(&prefs("codex"), &error, "zalthar", "nyq-pro/deepseek-flash");
        assert_eq!(
            notice,
            "Saved session model (ChatGPT/Codex) is no longer available; using zalthar · nyq-pro/deepseek-flash."
        );
        let notice =
            restore_fallback_notice(&prefs("grok"), &error, "zalthar", "nyq-pro/deepseek-flash");
        assert!(notice.contains("(Grok)"), "{notice}");
        let error = anyhow::anyhow!("the Anthropic API needs an API key\nmore detail");
        let notice = restore_fallback_notice(
            &prefs("anthropic"),
            &error,
            "zalthar",
            "nyq-pro/deepseek-flash",
        );
        assert_eq!(
            notice,
            "Saved session model anthropic · old-model is unavailable (the Anthropic API needs an API key); using zalthar · nyq-pro/deepseek-flash."
        );
    }

    #[test]
    fn effort_descriptions_follow_the_cycle_binding() {
        let description = "choose reasoning effort ({key}); /effort LEVEL";
        let keys = ui::keys::Keymap::default();
        assert_eq!(
            describe_with(&keys, "/effort", description),
            "choose reasoning effort (ctrl+t); /effort LEVEL"
        );
        let (keys, _) = ui::keys::Keymap::parse("cycle_effort = \"f9\"");
        assert_eq!(
            describe_with(&keys, "/thinking", description),
            "choose reasoning effort (f9); /effort LEVEL"
        );
        let (keys, _) = ui::keys::Keymap::parse("cycle_effort = []");
        assert_eq!(
            describe_with(&keys, "/effort", description),
            "choose reasoning effort; /effort LEVEL"
        );
    }

    #[test]
    fn descriptions_name_the_bound_key() {
        let paste = COMMANDS.iter().find(|(c, _)| *c == "/paste").unwrap().1;
        assert_eq!(
            describe("/paste", paste),
            "attach an image from the clipboard (also ctrl+v)"
        );
        assert_eq!(
            describe("/image", "attach {key}"),
            "attach {key}",
            "only commands with a key action"
        );
        let (keys, _) = ui::keys::Keymap::parse("paste_image = \"f9\"\nexpand_tools = []");
        assert_eq!(
            describe_with(&keys, "/paste", paste),
            "attach an image from the clipboard (also f9)"
        );
        let transcript = COMMANDS
            .iter()
            .find(|(c, _)| *c == "/transcript")
            .unwrap()
            .1;
        assert_eq!(
            describe_with(&keys, "/transcript", transcript),
            "full-screen transcript with search"
        );
        assert_eq!(
            describe_with(
                &keys,
                "/model",
                "switch model or provider ({key}); /model ID"
            ),
            "switch model or provider (ctrl+p); /model ID"
        );
    }
}
