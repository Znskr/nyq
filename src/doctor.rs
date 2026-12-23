//! Read-only status snapshots and bounded health checks; credentials never enter output.
mod env;
mod mcp;

use crate::{
    config, mcp as servers,
    provider::{custom::KeySource, Provider},
    sandbox, skills, ui,
};
use anyhow::Result;
use serde_json::{json, Value};
use std::{
    io::{IsTerminal, Write},
    path::Path,
};

pub fn version() {
    ui::info(&format!("nyq {}", env!("CARGO_PKG_VERSION")));
}
fn auth_sources(home: &Path) -> Vec<String> {
    let mut sources = Vec::new();
    if std::env::var("NYQ_API_KEY").is_ok_and(|v| !v.trim().is_empty()) {
        sources.push("NYQ_API_KEY".into());
    }
    if std::fs::read(home.join("model.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["api_key"].as_str().is_some_and(|k| !k.trim().is_empty()))
    {
        sources.push("model.json api_key".into());
    }
    for service in crate::provider::hosted::Service::ALL {
        if let Some(source) = crate::provider::hosted::key_source(home, service) {
            sources.push(format!("{} key ({source})", service.title()));
        }
    }
    if let Ok(definitions) = crate::provider::custom::load(home) {
        for definition in definitions {
            match definition.key_source() {
                KeySource::Stored => {
                    sources.push(format!("{} key (providers.json)", definition.id))
                }
                KeySource::Env { name, set: true } => {
                    sources.push(format!("{} key (${name})", definition.id))
                }
                _ => {}
            }
        }
    }
    sources
}
/// The base URL of model requests, from [`Provider::endpoint`], without
/// anything that could be a credential.
fn shown_endpoint(url: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(url).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    let url = url.to_string();
    let url = url.trim_end_matches('/');
    Some(url.strip_suffix("/models").unwrap_or(url).to_owned())
}

pub fn status(
    home: &Path,
    cwd: &Path,
    provider: Option<&dyn Provider>,
    policy: &sandbox::Policy,
    context: u64,
    mcp_state: (&[servers::ServerConfig], &[(String, usize)]),
    skills_count: usize,
) -> Value {
    let (servers, connected) = mcp_state;
    json!({"version": env!("CARGO_PKG_VERSION"), "provider": provider.map(Provider::name), "model": provider.map(Provider::model),
        "provider_endpoint": provider.and_then(Provider::endpoint).and_then(|url| shown_endpoint(&url)),
        "effort": provider.and_then(Provider::effort).unwrap_or("auto"), "profile_dir": home,
        "auth_sources": auth_sources(home), "sandbox": sandbox::describe(policy),
        "sandbox_status": sandbox::status(policy),
        "mcp": servers.iter().map(|s| json!({"name": s.name, "connected": connected.iter().any(|(name, _)| name == &s.name)})).collect::<Vec<_>>(),
        "skills_count": skills_count, "permissions_file": crate::permissions::user_path(home),
        "project_permissions_file": crate::permissions::project_path(cwd), "context_window": context,
        "max_agent_steps": crate::agent::describe_step_limit(crate::agent::step_limit().0),
        "agent_effort": crate::agent::describe_effort(crate::agent::effort_setting().0), "trace": crate::trace::describe(),
        "record_requests": if crate::events::recording_requests() {
            format!("on: full model requests are saved under {}", home.join("requests").display())
        } else {
            "off (NYQ_RECORD_REQUESTS=1 saves each model request for diagnosis)".to_string()
        },
        "system_prompt_files": crate::prompt::prompt_files(cwd, home),
        "commands": crate::acp::BUILTIN_COMMANDS.iter()
            .map(|(name, description)| json!({"name": name, "description": description})).collect::<Vec<_>>(),
        "disabled_tools": crate::settings::current().disabled_tools,
        "disabled_skills": crate::settings::current().disabled_skills,
        "context_limits": crate::limits::report()})
}
pub fn show_status(value: &Value, as_json: bool) -> Result<()> {
    show_status_to(value, as_json, false)
}

/// [`show_status`] for the standalone `nyq status` report.
pub fn show_cli_status(value: &Value, as_json: bool) -> Result<()> {
    show_status_to(value, as_json, true)
}

fn show_status_to(value: &Value, as_json: bool, report: bool) -> Result<()> {
    if as_json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        let mut lines = Vec::new();
        match &value["session"] {
            // Only `/status` is about a conversation.
            Value::Null => {}
            s => lines.push(match s["id"].as_str() {
                Some(id) => format!("session {id} (saved; continue it with nyq -r {id})"),
                None => "session not saved".into(),
            }),
        }
        lines.push(format!(
            "nyq {}",
            value["version"].as_str().unwrap_or_default()
        ));
        for key in [
            "provider",
            "model",
            "provider_endpoint",
            "effort",
            "profile_dir",
            "auth_sources",
            "sandbox",
            "mcp",
            "skills_count",
            "permissions_file",
            "project_permissions_file",
            "context_window",
            "max_agent_steps",
            "agent_effort",
            "trace",
            "record_requests",
            "system_prompt_files",
            "disabled_tools",
            "disabled_skills",
        ] {
            let v = &value[key];
            lines.push(format!(
                "  {key}: {}",
                v.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string())
            ));
        }
        // Only limits that differ from their defaults.
        let changed: Vec<String> = value["context_limits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|l| l["source"] != "default")
            .map(|l| {
                format!(
                    "{}={} ({})",
                    l["name"].as_str().unwrap_or_default(),
                    l["bytes"].as_u64().map_or("off".into(), |b| b.to_string()),
                    l["source"].as_str().unwrap_or_default()
                )
            })
            .collect();
        if !changed.is_empty() {
            lines.push(format!("  context_limits: {}", changed.join(", ")));
        }
        for warning in value["warnings"].as_array().into_iter().flatten() {
            lines.push(format!(
                "  warning: {}",
                warning.as_str().unwrap_or_default()
            ));
        }
        if report {
            ui::report(&lines);
        } else {
            ui::list(&lines);
        }
    }
    Ok(())
}
pub fn show_agent_status(
    agent: &crate::agent::Agent,
    manager: &servers::McpManager,
    servers: &[servers::ServerConfig],
    skills_count: usize,
) -> Result<()> {
    let value = status(
        &config::home(),
        &agent.cwd,
        Some(agent.provider.as_ref()),
        &agent.sandbox,
        agent.context_window,
        (servers, &manager.connected()),
        skills_count,
    );
    let mut value = value;
    value["session"] = match &agent.session {
        Some(s) => json!({"id": s.id, "saved": true}),
        None => json!({"id": null, "saved": false}),
    };
    // Live state of each server (connecting, ready, needs sign-in, failed).
    if let Some(list) = value["mcp"].as_array_mut() {
        for entry in list {
            let name = entry["name"].as_str().unwrap_or_default().to_string();
            let state = manager
                .status(&name)
                .map_or_else(|| "not started".to_string(), |s| s.label());
            entry["state"] = json!(state);
        }
    }
    show_status(&value, false)
}

/// The parts `nyq doctor` checks, in report order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Area {
    /// This nyq, any other on PATH, and the terminal
    Install,
    /// Settings, key bindings and the profile folder
    Config,
    /// The model, its credential and its endpoint
    Auth,
    /// Whether commands can be confined
    Sandbox,
    /// MCP configuration files
    Mcp,
    /// Saved sessions that need repair
    Sessions,
    /// git, and gh for nyq pr and nyq issue
    Git,
    /// Skill files that do not load
    Skills,
    /// The theme in use, and theme files that do not load
    Themes,
}
const AREAS: &[Area] = &[
    Area::Install,
    Area::Config,
    Area::Auth,
    Area::Sandbox,
    Area::Mcp,
    Area::Sessions,
    Area::Git,
    Area::Skills,
    Area::Themes,
];
impl Area {
    fn id(self) -> &'static str {
        match self {
            Area::Install => "install",
            Area::Config => "config",
            Area::Auth => "auth",
            Area::Sandbox => "sandbox",
            Area::Mcp => "mcp",
            Area::Sessions => "sessions",
            Area::Git => "git",
            Area::Skills => "skills",
            Area::Themes => "themes",
        }
    }
    fn heading(self) -> &'static str {
        match self {
            Area::Install => "Install",
            Area::Config => "Config",
            Area::Auth => "Auth and model",
            Area::Sandbox => "Sandbox",
            Area::Mcp => "MCP servers",
            Area::Sessions => "Sessions",
            Area::Git => "Git",
            Area::Skills => "Skills",
            Area::Themes => "Themes",
        }
    }
}

/// An area by name; the error suggests the closest one.
pub fn parse_area(name: &str) -> Result<Area, String> {
    <Area as clap::ValueEnum>::from_str(name, true).map_err(|_| {
        let names: Vec<_> = AREAS.iter().map(|a| a.id()).collect();
        let near = crate::settings::schema::closest(name, names.iter().copied())
            .map(|near| format!(" (did you mean {near}?)"))
            .unwrap_or_default();
        format!(
            "unknown area {name}{near}; the areas are {}",
            names.join(", ")
        )
    })
}

/// `nyq doctor [AREA…]`, with the areas still unchecked: with `--json` an
/// unknown one is reported as JSON too.
#[derive(clap::Args)]
pub struct Args {
    /// What to check: install, config, auth, sandbox, mcp, sessions, git,
    /// skills or themes [default: everything].
    #[arg(value_name = "AREA", hide_possible_values = true, value_parser = AnyArea)]
    pub areas: Vec<String>,
    /// Check everything.
    #[arg(long, conflicts_with = "areas")]
    pub all: bool,
    /// Read every saved session, not only the newest (alone: check sessions).
    #[arg(long)]
    pub deep: bool,
    /// Remove files left behind by deleted sessions (alone: check sessions).
    #[arg(long)]
    pub fix: bool,
    /// Print JSON.
    #[arg(long)]
    pub json: bool,
}

/// Takes any word, but offers the areas to completion.
#[derive(Clone)]
struct AnyArea;
impl clap::builder::TypedValueParser for AnyArea {
    type Value = String;
    fn parse_ref(
        &self,
        _: &clap::Command,
        _: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<String, clap::Error> {
        Ok(value.to_string_lossy().into_owned())
    }
    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(AREAS.iter().map(|a| a.id().into())))
    }
}

#[derive(Debug)]
struct Check {
    name: String,
    ok: bool,
    detail: String,
    /// What to do about it.
    hint: String,
    /// Informational checks warn (`!`) instead of failing doctor.
    required: bool,
}
impl Check {
    fn status(&self) -> &'static str {
        match (self.ok, self.required) {
            (true, _) => "ok",
            (false, true) => "fail",
            (false, false) => "warn",
        }
    }
    /// The check, and how to fix it on a line of its own.
    fn lines(&self) -> Vec<String> {
        let mark = match self.status() {
            "ok" => "✓",
            "fail" => "✗",
            _ => "!",
        };
        let mut lines = vec![format!("{mark} {}: {}", self.name, self.detail)];
        if !self.ok && !self.hint.is_empty() {
            lines.push(format!("  fix: {}", self.hint));
        }
        lines
    }
}
fn check(
    name: impl Into<String>,
    ok: bool,
    detail: impl Into<String>,
    hint: impl Into<String>,
) -> Check {
    Check {
        name: name.into(),
        ok,
        detail: detail.into(),
        hint: hint.into(),
        required: true,
    }
}
/// The expiry (ms) of a JWT-shaped bearer token, when it carries one.
fn jwt_exp_ms(token: &str) -> Option<i64> {
    use base64::Engine;
    let payload = token.split('.').nth(1)?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice::<Value>(&bytes).ok()?["exp"]
        .as_i64()
        .and_then(|s| s.checked_mul(1000))
}

/// Whether a token expiring at `exp_ms` is still good for a minute.
fn access_token_fresh(exp_ms: i64, now_ms: i64) -> bool {
    exp_ms.saturating_sub(60_000) > now_ms
}
fn writable(home: &Path) -> bool {
    let path = home.join(format!(".doctor-{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(home)?;
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&path)?;
        file.write_all(b"nyq")?;
        file.sync_all()
    })();
    let _ = std::fs::remove_file(path);
    result.is_ok()
}
async fn reachable(endpoint: &str) -> Result<()> {
    // Bound the entire HEAD/GET probe, including fallback, to five seconds.
    let limit = std::time::Duration::from_secs(5);
    let probe = async {
        let client = crate::http::no_redirect_builder().build()?;
        match client.head(endpoint).send().await {
            Ok(r) if r.status() != reqwest::StatusCode::METHOD_NOT_ALLOWED => return Ok(()),
            _ => client.get(endpoint).send().await,
        }
        .map(|_| ())
        // The address may carry a credential.
        .map_err(|e| crate::http::explain(e.without_url()))
    };
    tokio::time::timeout(limit, probe)
        .await
        .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in {} s", limit.as_secs())))
}
/// Run-time facts doctor reports alongside its checks.
pub struct Facts<'a> {
    pub permission_mode: crate::permissions::Mode,
    pub sessions_dir: &'a Path,
}

/// Whether `program --version` runs within five seconds.
async fn runs(program: &str) -> bool {
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        tokio::process::Command::new(program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .is_some_and(|o| o.status.success())
}

fn info(
    name: impl Into<String>,
    ok: bool,
    detail: impl Into<String>,
    hint: impl Into<String>,
) -> Check {
    Check {
        required: false,
        ..check(name, ok, detail, hint)
    }
}

/// Check the areas asked for (all of them when none is) and print a report.
pub async fn doctor(
    home: &Path,
    cwd: &Path,
    provider: Option<&dyn Provider>,
    policy: &sandbox::Policy,
    facts: &Facts<'_>,
    args: &Args,
) -> Result<()> {
    let areas = args.areas.iter().map(|a| parse_area(a));
    let mut areas = match areas.collect::<Result<Vec<_>, _>>() {
        Ok(areas) => areas,
        Err(e) => {
            if args.json {
                let ids: Vec<_> = AREAS.iter().map(|a| a.id()).collect();
                let error = json!({"code": "unknown_area", "message": e});
                println!("{:#}", json!({"ok": false, "error": error, "areas": ids}));
            } else {
                eprintln!("error: {e}");
            }
            std::process::exit(2);
        }
    };
    if areas.is_empty() && !args.all && (args.deep || args.fix) {
        areas.push(Area::Sessions);
    }
    let progress = |text: &str| {
        if !args.json && std::io::stderr().is_terminal() {
            eprint!("\r\x1b[K{text}");
        }
    };
    let mut report: Vec<(Area, Vec<Check>)> = Vec::new();
    for &area in AREAS {
        if !areas.is_empty() && !areas.contains(&area) {
            continue;
        }
        progress(&format!("Checking {}…", area.id()));
        let checks = match area {
            Area::Install => install_checks(),
            Area::Config => config_checks(home, cwd, facts),
            Area::Auth => auth_checks(home, provider).await,
            Area::Sandbox => sandbox_checks(policy),
            Area::Mcp => mcp::checks(home, cwd).await,
            Area::Sessions => session_checks(home, facts.sessions_dir, args.deep, args.fix),
            Area::Git => git_checks(cwd).await,
            Area::Skills => vec![skills_check(home, cwd), profiles_check(home, cwd)],
            Area::Themes => theme_checks(home),
        };
        report.push((area, checks));
    }
    progress("");
    let all = || report.iter().flat_map(|(_, checks)| checks);
    let count = |status: &str| all().filter(|c| c.status() == status).count();
    let passed = count("fail") == 0;
    if args.json {
        let list: Vec<Value> = report
            .iter()
            .flat_map(|(area, checks)| checks.iter().map(move |c| (area, c)))
            .map(|(area, c)| {
                let fix = (!c.ok && !c.hint.is_empty()).then_some(&c.hint);
                json!({"area": area.id(), "name": c.name, "ok": c.ok, "status": c.status(),
                    "required": c.required, "detail": c.detail, "hint": c.hint, "fix": fix})
            })
            .collect();
        let areas: Vec<_> = report.iter().map(|(area, _)| area.id()).collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"ok": passed, "areas": areas, "checks": list}))?
        );
        if !passed {
            // The JSON already says what failed.
            std::process::exit(1);
        }
        return Ok(());
    }
    let sources = auth_sources(home);
    let mut lines = vec![
        format!("nyq {}", env!("CARGO_PKG_VERSION")),
        format!("  workspace: {}", cwd.display()),
        format!(
            "  model: {}",
            provider.map_or("none".into(), |p| format!("{}/{}", p.name(), p.model()))
        ),
        format!(
            "  credentials: {}",
            if sources.is_empty() {
                "none".into()
            } else {
                sources.join(", ")
            }
        ),
        format!("  permission mode: {}", facts.permission_mode.as_str()),
    ];
    for (area, checks) in &report {
        lines.push(area.heading().to_string());
        lines.extend(
            checks
                .iter()
                .flat_map(Check::lines)
                .map(|l| format!("  {l}")),
        );
    }
    let mut totals = vec![format!("{} ok", count("ok"))];
    for (n, word) in [(count("warn"), "to look at"), (count("fail"), "failed")] {
        if n > 0 {
            totals.push(format!("{n} {word}"));
        }
    }
    lines.push(totals.join(" · "));
    print_report(&lines);
    anyhow::ensure!(passed, "doctor found failing checks");
    Ok(())
}

/// The report on stdout; on a terminal with colored marks and wrapped lines.
fn print_report(lines: &[String]) {
    if !std::io::stdout().is_terminal() {
        return ui::report(lines);
    }
    let width = crossterm::terminal::size().map_or(80, |(w, _)| usize::from(w));
    ui::theme::init(&crate::settings::current().theme, false);
    for line in lines {
        let line = crate::textsafe::escape_controls(line);
        let indent = line.len() - line.trim_start().len();
        for row in ui::wrap_styled(&line, width, &" ".repeat(indent + 2)) {
            let color = match row.trim_start().chars().next() {
                Some('✓') => ui::theme::GREEN,
                Some('✗') => ui::theme::RED,
                Some('!') => ui::theme::YELLOW,
                _ => {
                    println!("{row}");
                    continue;
                }
            };
            let (blank, text) = row.split_at(row.len() - row.trim_start().len());
            let mut mark = text.chars();
            let first = mark.next().unwrap_or(' ').to_string();
            let style = ui::theme::fg(color);
            println!("{blank}{}{}", style.paint(first), mark.as_str());
        }
    }
}

/// Other `nyq` programs on PATH than `current`, first one first.
fn others_on_path(path: &std::ffi::OsStr, current: &Path) -> Vec<std::path::PathBuf> {
    let name = format!("nyq{}", std::env::consts::EXE_SUFFIX);
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let mut seen = vec![real(current)];
    std::env::split_paths(path)
        .map(|dir| dir.join(&name))
        .filter(|p| p.is_file())
        .filter(|p| {
            let p = real(p);
            let new = !seen.contains(&p);
            if new {
                seen.push(p);
            }
            new
        })
        .collect()
}

fn install_checks() -> Vec<Check> {
    let current = std::env::current_exe().unwrap_or_default();
    let others = others_on_path(&std::env::var_os("PATH").unwrap_or_default(), &current);
    let mut detail = format!("nyq {} at {}", env!("CARGO_PKG_VERSION"), current.display());
    if !others.is_empty() {
        let list: Vec<String> = others.iter().map(|p| p.display().to_string()).collect();
        detail.push_str(&format!("; also on PATH: {}", list.join(", ")));
    }
    let mut checks = vec![info(
        "nyq",
        others.is_empty(),
        detail,
        "the first one on PATH runs when you type nyq; remove copies you do not use",
    )];
    let terminal = std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && std::env::var("TERM").map_or(true, |v| v != "dumb");
    checks.push(Check { required: false, ..check(
        "terminal",
        terminal,
        if terminal {
            "interactive terminal available"
        } else {
            "interactive terminal unavailable"
        },
        "run in an interactive terminal with TERM set appropriately; print mode remains available",
    ) });
    checks
}

fn config_checks(home: &Path, cwd: &Path, facts: &Facts<'_>) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(check(
        "profile",
        writable(home),
        "profile directory write probe",
        "check profile directory permissions and available disk space",
    ));
    let mut problems = crate::settings::problems(home, cwd);
    problems.retain(|p| !p.starts_with("disabled_tools:"));
    checks.push(info(
        "settings",
        problems.is_empty(),
        if problems.is_empty() {
            "settings files parse (or are absent)".into()
        } else {
            problems.join("; ")
        },
        "fix the files named; nyq ignores these entries until then",
    ));
    let mut vars: Vec<String> = Vec::new();
    vars.extend(env::problems(std::env::vars_os().filter_map(|(k, v)| {
        Some((k.into_string().ok()?, v.to_string_lossy().into_owned()))
    })));
    checks.push(info(
        "environment",
        vars.is_empty(),
        if vars.is_empty() {
            "NYQ_ and proxy variables are usable (or unset)".into()
        } else {
            vars.join("; ")
        },
        "correct or unset the variables named",
    ));
    let (_, hook_warnings) = crate::hooks::Hooks::load(home, cwd);
    checks.push(info(
        "hooks",
        hook_warnings.is_empty(),
        if hook_warnings.is_empty() {
            "hooks.json files parse (or are absent)".into()
        } else {
            hook_warnings.join("; ")
        },
        "fix the hooks.json files named",
    ));
    let disabled = crate::settings::current().disabled_tools;
    let unknown = crate::tools::unknown_tool_names(&disabled);
    checks.push(info(
        "disabled tools",
        unknown.is_empty(),
        match (disabled.is_empty(), unknown.is_empty()) {
            (true, _) => "none".to_string(),
            (false, true) => disabled.join(", "),
            (false, false) => format!("unknown: {}", unknown.join(", ")),
        },
        "check the names in disabled_tools against /tools",
    ));
    let (_, key_warnings) = crate::ui::keys::load(home);
    checks.push(info(
        "keybindings",
        key_warnings.is_empty(),
        if key_warnings.is_empty() {
            "keybindings.toml parses (or is absent)".into()
        } else {
            key_warnings.join("; ")
        },
        "fix keybindings.toml; nyq skips the entries it warned about",
    ));
    let (steps, steps_source) = crate::agent::step_limit();
    let (effort, effort_source) = crate::agent::effort_setting();
    checks.push(info(
        "agent",
        true,
        format!(
            "permission mode {} · step limit {} ({steps_source}) · agent effort {} ({effort_source})",
            facts.permission_mode.as_str(),
            crate::agent::describe_step_limit(steps),
            crate::agent::describe_effort(effort)
        ),
        "",
    ));
    checks
}

async fn auth_checks(home: &Path, provider: Option<&dyn Provider>) -> Vec<Check> {
    let configured = provider.is_some();
    let auth = match provider.map(Provider::name) {
        Some("ollama") => true,
        Some(name) if crate::provider::hosted::Service::parse(name).is_some() => {
            crate::provider::hosted::Service::parse(name)
                .is_some_and(|s| crate::provider::hosted::api_key(home, s).is_some())
        }
        Some(name) if name != "openai" => crate::provider::custom::get(home, name)
            .ok()
            .flatten()
            .is_some_and(|d| d.is_ready()),
        Some(_) => config::openai_config(home)
            .ok()
            .is_some_and(|(url, key, _)| {
                key.is_some_and(|k| {
                    !k.trim().is_empty()
                        && jwt_exp_ms(&k).is_none_or(|e| {
                            access_token_fresh(e, chrono::Utc::now().timestamp_millis())
                        })
                }) || url
                    .and_then(|u| reqwest::Url::parse(&u).ok())
                    .is_some_and(|u| {
                        matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                    })
            }),
        None => false,
    };
    let mut checks = vec![
        check(
            "model configuration",
            configured,
            if configured {
                "provider and model selected"
            } else {
                "no usable model configuration"
            },
            "run nyq login for nyq Pro, or set a provider's API key (or NYQ_BASE_URL and NYQ_MODEL)",
        ),
        check(
            "auth",
            auth,
            if auth {
                "credentials configured, or endpoint allows no key"
            } else {
                "credentials missing, invalid or expired"
            },
            "run nyq login for nyq Pro, or set the provider's API key environment variable",
        ),
    ];
    let definitions = crate::provider::custom::load(home);
    checks.push(check(
        "custom providers",
        definitions.is_ok(),
        match definitions {
            Ok(definitions) => format!("{} saved endpoints", definitions.len()),
            Err(e) => format!("{e:#}"),
        },
        "fix providers.json before changing custom providers",
    ));
    let endpoint = provider.and_then(Provider::endpoint);
    let reached = match &endpoint {
        Some(url) => reachable(url).await,
        None => Err(anyhow::anyhow!("no endpoint")),
    };
    let reached_ok = reached.is_ok();
    checks.push(check(
        "model endpoint",
        reached_ok,
        reached.map_or_else(
            |e| format!("endpoint unavailable: {e:#}"),
            |()| "HTTP endpoint reachable".into(),
        ),
        "check endpoint configuration and network access",
    ));
    if let Some(p) = provider.filter(|_| auth && reached_ok) {
        checks.push(model_check(home, p.name(), p.model()).await);
    }
    checks
}

/// Whether the provider takes the key and offers the model, by its model list.
async fn model_check(home: &Path, provider: &str, model: &str) -> Check {
    use crate::models::Verified;
    match crate::models::verify(home, provider, model).await {
        Verified::Listed => check(
            "model access",
            true,
            format!("{provider} accepts the credentials and lists {model}"),
            "",
        ),
        Verified::NotListed => info(
            "model access",
            false,
            format!("{provider} accepts the credentials but does not list {model}"),
            "nyq models shows what it offers; choose one with --model or /model",
        ),
        Verified::Refused => check(
            "model access",
            false,
            format!("{provider} refused the credentials"),
            if provider == "openai" {
                "correct the key in NYQ_API_KEY or model.json".to_string()
            } else {
                format!("nyq login {provider}, or correct the variable that holds its key")
            },
        ),
        Verified::Unknown(why) => info(
            "model access",
            true,
            format!("not checked, {provider} gave no model list: {why}"),
            "",
        ),
    }
}

fn sandbox_checks(policy: &sandbox::Policy) -> Vec<Check> {
    let mut checks = Vec::new();
    let available = sandbox::check(policy).is_ok();
    checks.push(check(
        "sandbox",
        available,
        sandbox::describe(policy),
        "install or enable the platform sandbox, or select --sandbox off",
    ));
    checks
}

async fn git_checks(cwd: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    let git = runs("git").await;
    checks.push(check(
        "git",
        git,
        if git {
            "git available"
        } else {
            "git unavailable"
        },
        "install git and add it to PATH",
    ));
    let repo = git
        && match crate::gitrun::tokio_command(cwd, crate::gitrun::RepoPolicy::Optional) {
            Ok(mut cmd) => cmd
                .args(["rev-parse", "--is-inside-work-tree"])
                .stderr(std::process::Stdio::null())
                .output()
                .await
                .is_ok_and(|o| o.status.success()),
            Err(_) => false,
        };
    checks.push(info(
        "git repository",
        repo,
        if repo {
            "the working directory is in a git repository"
        } else {
            "not a git repository"
        },
        "nyq pr and nyq issue need a git repository",
    ));
    let gh = runs("gh").await;
    checks.push(info(
        "gh",
        gh,
        if gh {
            "GitHub CLI available"
        } else {
            "GitHub CLI unavailable"
        },
        "install gh to publish with nyq pr and nyq issue",
    ));
    if repo && gh {
        checks.extend(github_check(cwd).await);
    }
    checks
}

/// Whether `gh` can see this repository; None when it is not on GitHub.
async fn github_check(cwd: &Path) -> Option<Check> {
    let view = tokio::process::Command::new("gh")
        .args(["repo", "view", "--json", "nameWithOwner"])
        .args(["--jq", ".nameWithOwner"])
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match tokio::time::timeout(std::time::Duration::from_secs(5), view).await {
        Ok(out) => out.ok()?,
        Err(_) => {
            return Some(info(
                "GitHub",
                false,
                "gh gave no answer in 5 s",
                "check your network access",
            ))
        }
    };
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).trim().to_string();
    github_result(out.status.success(), &text(&out.stdout), &text(&out.stderr))
}

fn github_result(ok: bool, name: &str, error: &str) -> Option<Check> {
    if ok {
        return Some(info("GitHub", true, format!("gh can read {name}"), ""));
    }
    if error.contains("no git remotes") || error.contains("known GitHub host") {
        return None;
    }
    let sign_in = error.contains("gh auth login") || error.contains("HTTP 401");
    Some(info(
        "GitHub",
        false,
        if sign_in {
            "gh is not signed in".to_string()
        } else {
            error.lines().next().unwrap_or("gh failed").to_string()
        },
        if sign_in {
            "gh auth login"
        } else {
            "check the remote and that your account can read it"
        },
    ))
}

fn skills_check(home: &Path, cwd: &Path) -> Check {
    let (found, problems) = skills::discover_report(home, cwd);
    let mut detail = format!("{} found", found.len());
    if !problems.is_empty() {
        detail.push_str(&format!("; {}", problems.join("; ")));
    }
    info(
        "skills",
        problems.is_empty(),
        detail,
        "fix the SKILL.md files listed",
    )
}

fn profiles_check(home: &Path, cwd: &Path) -> Check {
    let (found, problems) = crate::agent_profiles::discover(home, cwd);
    let mut detail = format!("{} found", found.len());
    if !problems.is_empty() {
        detail.push_str(&format!("; {}", problems.join("; ")));
    }
    info(
        "agent profiles",
        problems.is_empty(),
        detail,
        "fix the profile.toml files listed",
    )
}

fn theme_checks(home: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    let current = ui::theme::selected(&crate::settings::current().theme);
    let problem = crate::themes::check(home, &current).err();
    checks.push(info(
        "theme",
        problem.is_none(),
        problem.map_or(current, |e| format!("{e:#}")),
        "choose one with nyq theme set; nyq uses its own colors until then",
    ));
    let broken: Vec<String> = crate::themes::list(home)
        .into_iter()
        .filter_map(|e| e.theme.err())
        .map(|e| format!("{e:#}"))
        .collect();
    checks.push(info(
        "theme files",
        broken.is_empty(),
        if broken.is_empty() {
            "all load (or none)".into()
        } else {
            broken.join("; ")
        },
        "fix the files listed; nyq theme check FILE tests one",
    ));
    let color_warnings = crate::ui::theme::color_warnings(&crate::settings::current().theme_colors);
    checks.push(info(
        "theme colors",
        color_warnings.is_empty(),
        if color_warnings.is_empty() {
            "theme_colors valid (or unset)".into()
        } else {
            color_warnings.join("; ")
        },
        "fix theme_colors; the entries listed keep their built-in colors",
    ));
    checks
}

/// How many of the newest sessions a normal check reads, and for how long.
const RECENT: usize = 64;
const READING: std::time::Duration = std::time::Duration::from_secs(5);

fn session_checks(home: &Path, dir: &Path, deep: bool, fix: bool) -> Vec<Check> {
    let mut checks = vec![sessions_check(dir, deep)];
    let left = crate::session::leftovers(home, dir);
    let plural = if left.len() == 1 { "" } else { "s" };
    let files = format!("{} deleted session{plural}", left.len());
    checks.push(if left.is_empty() {
        info("leftovers", true, "no files of deleted sessions", "")
    } else if fix {
        let failed = crate::session::remove_leftovers(&left);
        info(
            "leftovers",
            failed.is_empty(),
            if failed.is_empty() {
                format!("removed the files of {files}")
            } else {
                failed.join("; ")
            },
            "check the permissions of the files named",
        )
    } else {
        info(
            "leftovers",
            false,
            format!("files of {files}"),
            "nyq doctor sessions --fix removes them",
        )
    });
    checks
}

/// Saved sessions: how many, which need repair (with the command for each,
/// a few at a time), and how many are in an older format (one command
/// migrates them all).
fn sessions_check(dir: &Path, deep: bool) -> Check {
    const SHOWN: usize = 3;
    let health = if deep {
        crate::session::health(dir, usize::MAX, std::time::Duration::MAX)
    } else {
        crate::session::health(dir, RECENT, READING)
    };
    let mut parts = Vec::new();
    if !health.problems.is_empty() {
        let mut listed = health.problems[..health.problems.len().min(SHOWN)].join("; ");
        if health.problems.len() > SHOWN {
            listed.push_str(&format!("; and {} more", health.problems.len() - SHOWN));
        }
        parts.push(format!(
            "{} need attention: {listed}",
            health.problems.len()
        ));
    }
    if !health.outdated.is_empty() {
        let mut examples = health.outdated[..health.outdated.len().min(SHOWN)].join(", ");
        if health.outdated.len() > SHOWN {
            examples.push_str(", …");
        }
        parts.push(format!(
            "{} in an older format (e.g. {examples}) — run `nyq session migrate --all`",
            health.outdated.len()
        ));
    }
    let ok = parts.is_empty();
    info(
        "sessions",
        ok,
        if ok {
            match health.unread {
                0 => format!("{} saved, all readable", health.count),
                n => format!(
                    "{} saved, the newest {} are readable (--deep reads all)",
                    health.count,
                    health.count - n
                ),
            }
        } else {
            format!("{} saved, {}", health.count, parts.join("; "))
        },
        if health.problems.is_empty() {
            ""
        } else {
            "repair with the command shown for each session"
        },
    )
}
pub async fn models(home: &Path, json: bool) -> Result<()> {
    let (choices, warnings) = crate::models::list(home).await;
    if json {
        let list: Vec<Value> = choices
            .iter()
            .map(|c| {
                json!({"provider": c.provider, "model": c.model, "context_window": c.context_window,
                    "efforts": c.efforts, "price": c.price})
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"models": list, "warnings": warnings}))?
        );
        return Ok(());
    }
    let mut groups = std::collections::BTreeMap::<String, Vec<String>>::new();
    for c in choices {
        groups.entry(c.provider).or_default().push(c.model);
    }
    let mut lines = Vec::new();
    for (provider, mut models) in groups {
        models.sort();
        models.dedup();
        lines.push(format!("{provider}:"));
        lines.extend(models.into_iter().map(|m| format!("  {m}")));
    }
    if lines.is_empty() {
        lines.push(
            "No models found. Run nyq login for nyq Pro, or set a provider's API key.".into(),
        );
    }
    ui::report(&lines);
    for w in warnings {
        ui::error(&w);
    }
    Ok(())
}
pub fn cli_status(
    home: &Path,
    cwd: &Path,
    provider: Option<&dyn Provider>,
    policy: &sandbox::Policy,
    as_json: bool,
) -> Result<()> {
    let (configs, errors) = servers::load_configs(home, cwd);
    let mut value = status(
        home,
        cwd,
        provider,
        policy,
        provider.map_or(0, |p| {
            config::context_window_for(p.name(), p.context_window())
        }),
        (&configs, &[]),
        skills::discover(home, cwd).len(),
    );
    value["mcp_config_valid"] = json!(errors.is_empty());
    value["model_config_valid"] = json!(provider.is_some());
    value["warnings"] = json!(crate::http::proxy_problems());
    show_cli_status(&value, as_json)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn custom_auth_sources_report_labels_not_credentials() {
        use crate::provider::custom::{self, Definition, Protocol};
        let home = tempfile::tempdir().unwrap();
        custom::save(
            home.path(),
            &Definition {
                id: "private-work".into(),
                protocol: Protocol::Openai,
                base_url: "https://work.test/v1".into(),
                api_key: Some("never-print-this-key".into()),
                model: "m".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let sources = auth_sources(home.path());
        assert!(sources
            .iter()
            .any(|s| s == "private-work key (providers.json)"));
        assert!(!format!("{sources:?}").contains("never-print-this-key"));
        custom::logout(home.path(), "private-work").unwrap();
        assert!(!auth_sources(home.path())
            .iter()
            .any(|s| s.starts_with("private-work")));
    }
    #[test]
    fn token_deadline_does_not_overflow() {
        assert!(!access_token_fresh(i64::MIN, 0));
        assert!(!access_token_fresh(0, 1));
        assert!(!access_token_fresh(60_000, 60_000));
        assert!(access_token_fresh(i64::MAX, 0));
        assert_eq!(jwt_exp_ms("a.eyJleHAiOjEwfQ.c"), Some(10_000));
        assert_eq!(jwt_exp_ms("not-a-jwt"), None);
    }
    #[cfg(unix)]
    #[test]
    fn finds_other_copies_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        let dirs = ["a", "b", "c", "d"].map(|d| tmp.path().join(d));
        for d in &dirs {
            std::fs::create_dir(d).unwrap();
        }
        std::fs::write(dirs[0].join("nyq"), "").unwrap();
        std::os::unix::fs::symlink(dirs[0].join("nyq"), dirs[1].join("nyq")).unwrap();
        std::fs::write(dirs[2].join("nyq"), "").unwrap();
        let path = std::env::join_paths(&dirs).unwrap();
        // A link to this nyq is not another copy.
        assert_eq!(
            others_on_path(&path, &dirs[0].join("nyq")),
            [dirs[2].join("nyq")]
        );
    }
    #[test]
    fn check_formatting() {
        let lines = |c: Check| c.lines().join("\n");
        assert_eq!(
            lines(check("git", true, "available", "install git")),
            "✓ git: available"
        );
        assert_eq!(
            lines(check("auth", false, "expired", "run nyq login")),
            "✗ auth: expired\n  fix: run nyq login"
        );
        assert_eq!(lines(check("test", false, "failed", "")), "✗ test: failed");
        assert_eq!(lines(info("gh", false, "missing", "")), "! gh: missing");
    }
    #[test]
    fn areas_suggest_the_closest() {
        assert_eq!(parse_area("MCP"), Ok(Area::Mcp));
        assert_eq!(
            AREAS.len(),
            <Area as clap::ValueEnum>::value_variants().len()
        );
        let e = parse_area("mpc").unwrap_err();
        assert!(e.starts_with("unknown area mpc (did you mean mcp?)"), "{e}");
        assert!(!parse_area("weather").unwrap_err().contains("mean"));
    }
    #[test]
    fn github_failures_name_the_fix() {
        let c = github_result(
            false,
            "",
            "To get started with GitHub CLI, please run:  gh auth login",
        );
        assert_eq!(c.unwrap().hint, "gh auth login");
        assert!(github_result(false, "", "no git remotes found").is_none());
        assert!(github_result(true, "a/b", "").unwrap().ok);
    }
    #[test]
    fn session_check_reports_unreadable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let c = sessions_check(&dir, false);
        assert!(c.ok && c.detail == "0 saved, all readable", "{c:?}");
        let mut s = crate::session::Session::create(&dir, tmp.path(), "m").unwrap();
        s.append(&crate::types::Item::user("hi")).unwrap();
        s.flush().unwrap();
        std::fs::write(dir.join("deadbeef-broken.jsonl"), "not json\n").unwrap();
        let c = sessions_check(&dir, false);
        assert!(!c.ok && !c.required, "{c:?}");
        assert!(
            c.detail
                .starts_with("2 saved, 1 need attention: deadbeef-broken:"),
            "{c:?}"
        );
        assert!(c.lines().join("\n").contains("nyq session recover"));
    }
    #[test]
    fn session_check_summarizes_older_sessions() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let mut ids = Vec::new();
        for _ in 0..5 {
            let mut s = crate::session::Session::create(&dir, tmp.path(), "m").unwrap();
            s.append(&crate::types::Item::user("hi")).unwrap();
            s.flush().unwrap();
            ids.push(s.id.clone());
        }
        // Strip the format version from four of them, as older nyq wrote them.
        for id in &ids[..4] {
            let path = dir.join(format!("{id}.jsonl"));
            let data = std::fs::read_to_string(&path).unwrap();
            let (first, rest) = data.split_once('\n').unwrap();
            let mut header: serde_json::Value = serde_json::from_str(first).unwrap();
            header.as_object_mut().unwrap().remove("version");
            std::fs::write(&path, format!("{header}\n{rest}")).unwrap();
        }
        let c = sessions_check(&dir, false);
        assert!(!c.ok && !c.required, "{c:?}");
        let line = c.lines().join("\n");
        assert!(
            line.starts_with("! sessions: 5 saved, 4 in an older format (e.g. ")
                && line.ends_with(", …) — run `nyq session migrate --all`"),
            "{line}"
        );
        assert_eq!(
            ids[..4]
                .iter()
                .filter(|id| line.contains(id.as_str()))
                .count(),
            3
        );
        assert!(
            !line.contains("migrate <") && !line.contains("ID`"),
            "{line}"
        );
        let report = crate::session::migrate_all(&dir, tmp.path()).unwrap();
        assert_eq!((report.migrated.len(), report.current), (4, 1));
        assert_eq!(sessions_check(&dir, false).detail, "5 saved, all readable");
    }
    #[tokio::test]
    async fn endpoint_probe_accepts_http_errors_as_reachable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = [0; 1024];
            assert!(socket.read(&mut buf).await.unwrap() > 0);
            socket
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
        });
        assert!(reachable(&format!("http://{addr}/models")).await.is_ok());
        server.await.unwrap();
    }
}
