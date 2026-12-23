//! Read-only status snapshots and bounded health checks; credentials never enter output.
use crate::{
    config, mcp,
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
    mcp_state: (&[mcp::ServerConfig], &[(String, usize)]),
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
        let mut lines = vec![format!(
            "nyq {}",
            value["version"].as_str().unwrap_or_default()
        )];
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
    manager: &mcp::McpManager,
    servers: &[mcp::ServerConfig],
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
impl Area {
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

#[derive(Debug)]
struct Check {
    name: &'static str,
    ok: bool,
    detail: String,
    hint: &'static str,
    /// Informational checks warn (`!`) instead of failing doctor.
    required: bool,
}
impl Check {
    fn line(&self) -> String {
        format!(
            "{} {}: {}{}",
            if self.ok {
                "✓"
            } else if self.required {
                "✗"
            } else {
                "!"
            },
            self.name,
            self.detail,
            if self.ok || self.hint.is_empty() {
                String::new()
            } else {
                format!(" — {}", self.hint)
            }
        )
    }
}
fn check(name: &'static str, ok: bool, detail: impl Into<String>, hint: &'static str) -> Check {
    Check {
        name,
        ok,
        detail: detail.into(),
        hint,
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
async fn reachable(endpoint: &str) -> bool {
    // Bound the entire HEAD/GET probe, including fallback, to five seconds.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let Ok(client) = crate::http::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return false;
        };
        let response = client.head(endpoint).send().await;
        match response {
            Ok(r) if r.status() != reqwest::StatusCode::METHOD_NOT_ALLOWED => true,
            _ => client.get(endpoint).send().await.is_ok(),
        }
    })
    .await
    .unwrap_or(false)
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

fn info(name: &'static str, ok: bool, detail: impl Into<String>, hint: &'static str) -> Check {
    Check {
        required: false,
        ..check(name, ok, detail, hint)
    }
}

/// Check `areas` (all of them when empty) and print a report.
pub async fn doctor(
    home: &Path,
    cwd: &Path,
    provider: Option<&dyn Provider>,
    policy: &sandbox::Policy,
    facts: &Facts<'_>,
    areas: &[Area],
    json: bool,
) -> Result<()> {
    let mut report: Vec<(Area, Vec<Check>)> = Vec::new();
    for &area in <Area as clap::ValueEnum>::value_variants() {
        if !areas.is_empty() && !areas.contains(&area) {
            continue;
        }
        let checks = match area {
            Area::Install => install_checks(),
            Area::Config => config_checks(home, facts),
            Area::Auth => auth_checks(home, provider).await,
            Area::Sandbox => sandbox_checks(policy),
            Area::Mcp => mcp_checks(home, cwd),
            Area::Sessions => vec![sessions_check(facts.sessions_dir)],
            Area::Git => git_checks(cwd).await,
            Area::Skills => vec![skills_check(home, cwd)],
            Area::Themes => theme_checks(home),
        };
        report.push((area, checks));
    }
    let passed = report
        .iter()
        .flat_map(|(_, checks)| checks)
        .all(|c| c.ok || !c.required);
    if json {
        let list: Vec<Value> = report
            .iter()
            .flat_map(|(area, checks)| checks.iter().map(move |c| (area, c)))
            .map(|(area, c)| {
                json!({"area": format!("{area:?}").to_lowercase(), "name": c.name, "ok": c.ok,
                    "required": c.required, "detail": c.detail, "hint": c.hint})
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"ok": passed, "checks": list}))?
        );
        if !passed {
            // The JSON already says what failed.
            std::process::exit(1);
        }
        return Ok(());
    }
    let mut lines = Vec::new();
    for (area, checks) in &report {
        lines.push(area.heading().to_string());
        lines.extend(checks.iter().map(|c| format!("  {}", c.line())));
    }
    ui::report(&lines);
    anyhow::ensure!(passed, "doctor found failing checks");
    Ok(())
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

fn config_checks(home: &Path, facts: &Facts<'_>) -> Vec<Check> {
    let mut checks = Vec::new();
    checks.push(check(
        "profile",
        writable(home),
        "profile directory write probe",
        "check profile directory permissions and available disk space",
    ));
    let (_, settings_warning) = crate::settings::load(home);
    checks.push(info(
        "settings",
        settings_warning.is_none(),
        settings_warning.unwrap_or_else(|| "settings.toml parses (or is absent)".into()),
        "fix settings.toml; nyq uses the defaults until then",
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
    let endpoint_ok = match endpoint {
        Some(url) => reachable(&url).await,
        None => false,
    };
    checks.push(check(
        "model endpoint",
        endpoint_ok,
        if endpoint_ok {
            "HTTP endpoint reachable"
        } else {
            "endpoint unavailable"
        },
        "check endpoint configuration and network access",
    ));
    checks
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

fn mcp_checks(home: &Path, cwd: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    let (_, errors) = mcp::load_configs(home, cwd);
    checks.push(check(
        "MCP config",
        errors.is_empty(),
        if errors.is_empty() {
            "configs parse"
        } else {
            "invalid config or missing environment variable"
        },
        "check mcp.json and .mcp.json syntax and referenced environment variables",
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
    checks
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

/// Saved sessions: how many, which need repair (with the command for each,
/// a few at a time), and how many are in an older format (one command
/// migrates them all).
fn sessions_check(dir: &Path) -> Check {
    const SHOWN: usize = 3;
    let health = crate::session::health(dir);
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
            format!("{} saved, all readable", health.count)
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
    let (servers, errors) = mcp::load_configs(home, cwd);
    let mut value = status(
        home,
        cwd,
        provider,
        policy,
        provider.map_or(0, |p| {
            config::context_window_for(p.name(), p.context_window())
        }),
        (&servers, &[]),
        skills::discover(home, cwd).len(),
    );
    value["mcp_config_valid"] = json!(errors.is_empty());
    value["model_config_valid"] = json!(provider.is_some());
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
        assert_eq!(
            check("git", true, "available", "install git").line(),
            "✓ git: available"
        );
        assert_eq!(
            check("auth", false, "expired", "run nyq login").line(),
            "✗ auth: expired — run nyq login"
        );
        assert_eq!(check("test", false, "failed", "").line(), "✗ test: failed");
    }
    #[test]
    fn session_check_reports_unreadable_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("sessions");
        let c = sessions_check(&dir);
        assert!(c.ok && c.detail == "0 saved, all readable", "{c:?}");
        let mut s = crate::session::Session::create(&dir, tmp.path(), "m").unwrap();
        s.append(&crate::types::Item::user("hi")).unwrap();
        s.flush().unwrap();
        std::fs::write(dir.join("deadbeef-broken.jsonl"), "not json\n").unwrap();
        let c = sessions_check(&dir);
        assert!(!c.ok && !c.required, "{c:?}");
        assert!(
            c.detail
                .starts_with("2 saved, 1 need attention: deadbeef-broken:"),
            "{c:?}"
        );
        assert!(c.line().contains("nyq session recover"));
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
        let c = sessions_check(&dir);
        assert!(!c.ok && !c.required, "{c:?}");
        let line = c.line();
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
        assert_eq!(sessions_check(&dir).detail, "5 saved, all readable");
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
        assert!(reachable(&format!("http://{addr}/models")).await);
        server.await.unwrap();
    }
}
