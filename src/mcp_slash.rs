//! `/mcp` in the interactive session: list servers and their tools, add,
//! remove and reload servers without restarting, connect, sign in, trust
//! project servers, and browse resources and prompts.

use anyhow::{bail, Context, Result};

use crate::agent::Agent;
use crate::mcp::{self, McpManager, Scope, ServerConfig, Transport};
use crate::ui::mcp_menu::{Entry, WAITING};
use crate::ui::{self, tui::Tui};
use crate::{config, mcp_cli, mcp_features, tools};

/// Whether `cfg` connects without being asked: profile servers, and project
/// servers the user trusted (unless a profile server has the same name).
pub(crate) fn starts(
    servers: &[ServerConfig],
    trusted: &std::collections::HashSet<String>,
    cfg: &ServerConfig,
) -> bool {
    let profile = |name: &str| {
        servers
            .iter()
            .any(|s| s.scope == Scope::Profile && s.name == name)
    };
    cfg.scope == Scope::Profile || (trusted.contains(&cfg.name) && !profile(&cfg.name))
}

/// Connect the servers that start on their own. Print mode (`quiet`) waits
/// for every one before its single turn; interactively only `required`
/// servers hold up startup and the rest connect in the background (see
/// [`McpManager::status`]). A `required` server that fails is an error.
pub async fn connect_profile_servers(
    mcp: &mut McpManager,
    agent: &mut Agent,
    servers: &[ServerConfig],
    quiet: bool,
) -> Result<()> {
    mcp.attach(&mut agent.tools);
    mcp.files_changed(config_files(&agent.cwd));
    let trusted = mcp_cli::trusted_project(&config::home(), &agent.cwd);
    let (now, later): (Vec<ServerConfig>, Vec<ServerConfig>) = servers
        .iter()
        .filter(|s| starts(servers, &trusted, s) && s.options.enabled)
        .cloned()
        .partition(|s| quiet || s.options.required);
    for (cfg, result) in now.iter().zip(mcp.connect_all(&now).await) {
        trace_result(cfg, &result);
        let result = result.and_then(|tools| {
            let n = tools.len();
            install_mcp_tools(agent, &cfg.name, tools).map(|()| n)
        });
        if result.is_err() {
            let _ = mcp.disconnect(&cfg.name).await;
        }
        match result {
            Ok(n) if !quiet => ui::info(&format!("MCP {}: {n} tools", cfg.name)),
            Ok(_) => {}
            Err(e) if cfg.options.required => {
                bail!("required MCP server '{}' did not start: {e:#} (set \"required\": false in its config to continue without it)", cfg.name)
            }
            Err(e) => ui::error(&format!("MCP {}: {e:#}", cfg.name)),
        }
    }
    mcp.start_background(later, !quiet);
    if !quiet {
        let project: Vec<_> = servers
            .iter()
            .filter(|s| !starts(servers, &trusted, s))
            .map(|s| s.name.as_str())
            .collect();
        if !project.is_empty() {
            ui::info(&format!(
                "Project MCP servers in .mcp.json: {} (approve with /mcp approve NAME, which shows what each one runs)",
                project.join(", ")
            ));
        }
    }
    Ok(())
}

fn trace_result(cfg: &ServerConfig, result: &Result<Vec<Box<dyn tools::Tool>>>) {
    crate::trace::log("mcp", || match result {
        Ok(tools) => format!("{} connected · {} tools", cfg.name, tools.len()),
        Err(e) => format!("{} failed: {e:#}", cfg.name),
    });
}

fn drop_server_tools(agent: &mut Agent, name: &str) {
    agent.tools.remove_mcp_server(name);
}

fn install_mcp_tools(
    agent: &mut Agent,
    name: &str,
    tools: Vec<Box<dyn tools::Tool>>,
) -> Result<()> {
    for tool in tools {
        if let Err(e) = agent.tools.try_insert(tool) {
            agent.tools.remove_mcp_server(name);
            anyhow::bail!("MCP {name}: {e}");
        }
    }
    Ok(())
}

pub async fn connect(mcp: &mut McpManager, agent: &mut Agent, cfg: &ServerConfig, quiet: bool) {
    drop_server_tools(agent, &cfg.name);
    let result = mcp.connect(cfg).await;
    trace_result(cfg, &result);
    match result {
        Ok(tools) => {
            let n = tools.len();
            if let Err(e) = install_mcp_tools(agent, &cfg.name, tools) {
                ui::error(&format!("{e:#}"));
                let _ = mcp.disconnect(&cfg.name).await;
            } else if !quiet {
                ui::info(&format!("MCP {}: {n} tools", cfg.name));
            }
        }
        Err(e) => ui::error(&format!("MCP {}: {e:#}", cfg.name)),
    }
}

/// Everything that decides how a server is started (values included, so a
/// changed secret counts as a change).
fn fingerprint(cfg: &ServerConfig) -> String {
    let transport = match &cfg.transport {
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
        } => format!("stdio {command:?} {args:?} {env:?} {cwd:?}"),
        Transport::Http { url, headers } => format!("http {url} {headers:?}"),
        Transport::Sse { url, headers } => format!("sse {url} {headers:?}"),
    };
    format!("{:?} {transport} {:?}", cfg.scope, cfg.options)
}

/// The bytes of every file that decides which servers run.
fn config_files(cwd: &std::path::Path) -> Vec<u8> {
    let home = config::home();
    let mut out = Vec::new();
    for path in [
        mcp_cli::config_path(&home),
        cwd.join(".mcp.json"),
        home.join("trusted-mcp.json"),
    ] {
        let bytes = std::fs::read(path).unwrap_or_default();
        out.extend((bytes.len() as u64).to_le_bytes());
        out.extend(bytes);
    }
    out
}

/// Load what changed in the config files since they were last read: an edit,
/// `nyq mcp add` in another terminal, an approval in another window.
pub async fn refresh_config(
    mcp: &mut McpManager,
    agent: &mut Agent,
    servers: &mut Vec<ServerConfig>,
) {
    if crate::profiles::feature("mcp") && mcp.files_changed(config_files(&agent.cwd)) {
        reload(mcp, agent, servers, false).await;
    }
}

/// Re-read the MCP configs. Servers that are gone are disconnected, changed
/// ones reconnect, new ones that start on their own connect; the rest keep
/// running untouched. With `retry`, those that failed are tried again too.
/// A project server that changed needs approval again before it starts.
pub async fn reload(
    mcp: &mut McpManager,
    agent: &mut Agent,
    servers: &mut Vec<ServerConfig>,
    retry: bool,
) {
    mcp.files_changed(config_files(&agent.cwd));
    let loaded = mcp::load(&config::home(), &agent.cwd);
    for w in &loaded.warnings {
        ui::error(w);
    }
    if loaded.broken {
        ui::info("MCP servers stay as they were until the file is fixed.");
        return;
    }
    let fresh = loaded.servers;
    mcp.attach(&mut agent.tools);
    let trusted = mcp_cli::trusted_project(&config::home(), &agent.cwd);
    let mut start = Vec::new();
    let known: std::collections::BTreeSet<String> = servers
        .iter()
        .map(|s| s.name.clone())
        .chain(mcp.connected().into_iter().map(|(n, _)| n))
        .collect();
    // The entry in use for a name: the profile's wins.
    let entry = |list: &[ServerConfig], name: &str| {
        list.iter()
            .filter(|s| s.name == name)
            .min_by_key(|s| s.scope == Scope::Project)
            .cloned()
    };
    for name in &known {
        let status = mcp.status(name);
        if status.is_none() {
            continue; // never started here
        }
        let old = entry(servers, name);
        let new = entry(&fresh, name);
        if let (Some(old), Some(new)) = (&old, &new) {
            if fingerprint(old) == fingerprint(new) {
                continue;
            }
        }
        drop_server_tools(agent, name);
        mcp.forget(name).await;
        match new {
            Some(cfg) if !cfg.options.enabled => {
                ui::info(&format!("MCP {name}: disabled, disconnected"))
            }
            Some(cfg) if starts(&fresh, &trusted, &cfg) => start.push(cfg),
            Some(_) => ui::info(&format!(
                "MCP {name}: its configuration changed, disconnected; approve it again with /mcp approve {name}"
            )),
            None => ui::info(&format!("MCP {name}: removed, disconnected")),
        }
    }
    // New servers that start on their own (and changed ones) connect in the
    // background; `/mcp` shows how they are getting on.
    for cfg in &fresh {
        let failed = matches!(
            mcp.status(&cfg.name),
            Some(mcp::Status::Failed(_) | mcp::Status::NeedsAuth(_))
        );
        if cfg.options.enabled
            && starts(&fresh, &trusted, cfg)
            && (mcp.status(&cfg.name).is_none() || (retry && failed))
            && !start.iter().any(|s| s.name == cfg.name)
        {
            start.push(cfg.clone());
        }
    }
    mcp.start_background(start, true);
    *servers = fresh;
}

/// What to do with a sign-in URL in the interactive session.
pub(crate) fn show_sign_in(name: &str, browser: bool) -> impl FnOnce(&str) + Send + 'static {
    let name = name.to_string();
    move |url| {
        if browser {
            ui::info(&format!(
                "Sign in to {name} in your browser (waiting up to 5 minutes; you can keep working):\n  {url}"
            ));
            mcp::open_browser(url);
        } else {
            ui::info(&format!(
                "Open this address on any device to sign in to {name} (waiting up to 5 minutes):\n  {url}"
            ));
        }
    }
}

/// Asks in the question pane for the address the browser ended up on.
fn pane_paste(name: &str) -> mcp::Paste {
    let name = name.to_string();
    Box::new(move |problem| {
        let problem = problem.map_or_else(String::new, |p| format!("Not accepted: {p}.\n"));
        let question = format!(
            "{problem}Paste the address your browser ends up on after signing in to {name} (the page itself may not load)"
        );
        Box::pin(async move { ui::tui::ask_active(&question, &[]).await.flatten() })
    })
}

fn find<'a>(servers: &'a [ServerConfig], name: &str) -> Result<&'a ServerConfig> {
    servers
        .iter()
        .filter(|s| s.name == name)
        .min_by_key(|s| s.scope == Scope::Project)
        .with_context(|| format!("no MCP server named `{name}`"))
}

/// What `/mcp add` was asked to save.
#[derive(Debug)]
struct Add {
    name: String,
    entry: serde_json::Value,
    force: bool,
    scope: Scope,
    login: bool,
}

/// `/mcp add [options] NAME URL | [options] NAME [--] COMMAND [ARGS…]`, with
/// the options of `nyq mcp add`.
fn parse_add(args: &[&str]) -> Result<Add> {
    const USAGE: &str = "usage: /mcp add [--global|--project] [--no-login] [--header K=V] [--bearer-token-env VAR] NAME URL | /mcp add [--global|--project] [--env K=V] NAME -- COMMAND [ARGS…]";
    let mut http = false;
    let mut force = false;
    let mut scope = Scope::Profile;
    let mut login = true;
    let (mut headers, mut env) = (Vec::new(), Vec::new());
    let mut bearer = None;
    let mut words: Vec<&str> = Vec::new();
    let mut args = args.iter().copied();
    while let Some(word) = args.next() {
        // Options may stand on either side of the name; after the first word
        // of the command everything belongs to it.
        if !word.starts_with("--") || word == "--" || words.len() >= 2 {
            words.push(word);
            if word == "--" || words.len() >= 2 {
                words.extend(args.by_ref());
            }
            continue;
        }
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) => (flag, Some(value)),
            None => (word, None),
        };
        let mut value = || {
            inline
                .or_else(|| args.next())
                .with_context(|| format!("{flag} needs a value; {USAGE}"))
        };
        match flag {
            "--force" => force = true,
            "--global" => scope = Scope::Profile,
            "--project" => scope = Scope::Project,
            "--no-login" => login = false,
            "--header" => headers.push(value()?.to_string()),
            "--env" => env.push(value()?.to_string()),
            "--bearer-token-env" => bearer = Some(value()?),
            "--transport" => {
                http = match value()? {
                    "http" | "streamable-http" => true,
                    "stdio" => false,
                    _ => bail!("--transport is stdio or http"),
                };
            }
            other => bail!("unknown option {other}; {USAGE}"),
        }
    }
    let (name, command) = match &words[..] {
        [name, "--", command @ ..] | [name, command @ ..] if !command.is_empty() => (name, command),
        _ => bail!(USAGE),
    };
    let command: Vec<String> = command.iter().map(|w| w.to_string()).collect();
    mcp_cli::check_command(&command)?;
    let url = (http || mcp_cli::is_http_url(&command[0])).then(|| command[0].as_str());
    anyhow::ensure!(
        url.is_none() || command.len() == 1,
        "an HTTP server takes only a URL; {USAGE}"
    );
    let command = if url.is_some() { &[] } else { &command[..] };
    Ok(Add {
        name: name.to_string(),
        entry: mcp_cli::build_entry(url, &headers, bearer, &env, None, command)?,
        force,
        scope,
        login: login && url.is_some(),
    })
}

/// `[--global|--project] NAME`.
fn parse_remove<'a>(args: &[&'a str]) -> Result<(Option<Scope>, &'a str)> {
    match args {
        ["--global", name] | [name, "--global"] => Ok((Some(Scope::Profile), name)),
        ["--project", name] | [name, "--project"] => Ok((Some(Scope::Project), name)),
        [name] if !name.starts_with('-') => Ok((None, name)),
        _ => bail!("usage: /mcp remove [--global|--project] NAME"),
    }
}

/// The servers for the `/mcp` menu.
fn menu_entries(
    home: &std::path::Path,
    cwd: &std::path::Path,
    mcp: &McpManager,
    servers: &[ServerConfig],
) -> Vec<Entry> {
    let trusted = mcp_cli::trusted_project(home, cwd);
    let entry_hash = |name: &str| {
        mcp_cli::project_entry(cwd, name)
            .map(|e| mcp_cli::config_hash(&e))
            .unwrap_or_default()
    };
    let mut entries: Vec<Entry> = servers
        .iter()
        .map(|s| {
            let project = s.scope == Scope::Project;
            let shadowed = project
                && servers
                    .iter()
                    .any(|o| o.scope == Scope::Profile && o.name == s.name);
            let runs = if project {
                mcp_cli::project_entry(cwd, &s.name)
                    .map(|e| mcp_cli::describe_entry(&e))
                    .unwrap_or_default()
            } else {
                vec![format!(
                    "  {}",
                    crate::textsafe::escape_controls(&mcp_cli::describe(&s.transport))
                )]
            };
            Entry {
                name: s.name.clone(),
                project,
                remote: matches!(s.transport, Transport::Http { .. }),
                signed_in: s.credential_file(home).is_some_and(|f| f.exists()),
                fixed: if shadowed {
                    Some("hidden by your profile".into())
                } else if !s.options.enabled {
                    Some("disabled".into())
                } else if project && !trusted.contains(&s.name) {
                    Some(WAITING.into())
                } else {
                    None
                },
                status: None,
                runs,
                hash: entry_hash(&s.name),
                tools: Vec::new(),
            }
        })
        .collect();
    // A project entry that may not even be read before it is approved.
    for skipped in mcp::load(home, cwd).skipped {
        let approvable = skipped.status == "waiting_for_approval";
        entries.push(Entry {
            project: skipped.scope == Scope::Project,
            remote: false,
            signed_in: false,
            fixed: Some(if approvable {
                WAITING.into()
            } else {
                skipped.why.clone()
            }),
            status: None,
            runs: mcp_cli::project_entry(cwd, &skipped.name)
                .filter(|_| approvable)
                .map(|e| mcp_cli::describe_entry(&e))
                .unwrap_or_default(),
            hash: entry_hash(&skipped.name),
            tools: Vec::new(),
            name: skipped.name,
        });
    }
    entries.iter_mut().for_each(|e| update_entry(mcp, e));
    entries
}

/// Bring the live part of a menu entry up to date.
pub(crate) fn update_entry(mcp: &McpManager, e: &mut Entry) {
    if e.fixed.is_none() {
        e.status = mcp.status(&e.name);
        e.tools = mcp.registered_names(&e.name);
    }
}

/// Lines for bare `/mcp` and `/mcp list`: each server's state and tools.
fn list_lines(agent: &Agent, mcp: &McpManager, servers: &[ServerConfig]) -> Vec<String> {
    if servers.is_empty() {
        return vec![
            "No MCP servers configured (/mcp add NAME COMMAND, or edit mcp.json or .mcp.json)."
                .into(),
        ];
    }
    let connected = mcp.connected();
    let mut lines = Vec::new();
    for s in servers {
        let scope = if s.scope == Scope::Project {
            "project"
        } else {
            "profile"
        };
        let state = match connected.iter().find(|(n, _)| n == &s.name) {
            Some((_, n)) if mcp.status(&s.name) == Some(mcp::Status::Ready) => {
                let (action, specific) =
                    agent.permissions.server_default(&mcp::tool_prefix(&s.name));
                let more = if specific { " + tool rules" } else { "" };
                format!("connected · {n} tools · {}{more}", action.as_str())
            }
            _ if !s.options.enabled => "disabled".into(),
            _ => match mcp.status(&s.name) {
                Some(status) if status != mcp::Status::Ready => status.label(),
                _ => "not connected".into(),
            },
        };
        lines.push(format!("{:<20} {scope:<8} {state}", s.name));
        let tools: Vec<String> = mcp
            .registered_names(&s.name)
            .iter()
            .map(|t| {
                agent
                    .tools
                    .mcp_origin(t)
                    .map(|(_, tool)| tool.clone())
                    .unwrap_or_else(|| t.clone())
            })
            .collect();
        if !tools.is_empty() {
            lines.push(format!("  tools: {}", tools.join(", ")));
        }
    }
    lines
}

/// `/mcp …`. With the menu open (it sent the command), the menu shows the
/// result and refreshes.
pub async fn command(
    agent: &mut Agent,
    mcp: &mut McpManager,
    servers: &mut Vec<ServerConfig>,
    tui: &Tui,
    arg: &[&str],
) -> Result<()> {
    if !matches!(arg, ["reload"]) {
        refresh_config(mcp, agent, servers).await;
    }
    let result = run(agent, mcp, servers, arg).await;
    tui.screen()
        .editor
        .set_mcp_servers(servers.iter().map(|s| s.name.clone()).collect());
    let menu = tui.screen().mcp_open();
    let entries = |mcp: &McpManager, servers: &[ServerConfig], agent: &Agent| {
        menu_entries(&config::home(), &agent.cwd, mcp, servers)
    };
    match result {
        Ok(None) if ui::menus_available() => {
            let entries = entries(mcp, servers, agent);
            tui.screen().open_mcp(entries);
        }
        Ok(None) => ui::list(&list_lines(agent, mcp, servers)),
        Ok(Some(lines)) if menu => {
            let entries = entries(mcp, servers, agent);
            tui.screen().refresh_mcp(entries);
            // The last line says what was done.
            if let Some(line) = lines.last() {
                tui.screen().menu_notice(line, false);
            }
        }
        Ok(Some(lines)) if lines.len() == 1 => ui::info(&lines[0]),
        Ok(Some(lines)) => ui::list(&lines),
        Err(e) if menu => {
            tui.screen().menu_notice(&format!("{e:#}"), true);
        }
        Err(e) => return Err(e),
    }
    Ok(())
}

/// Carry out a `/mcp` command; returns what to show, `None` for the menu.
async fn run(
    agent: &mut Agent,
    mcp: &mut McpManager,
    servers: &mut Vec<ServerConfig>,
    arg: &[&str],
) -> Result<Option<Vec<String>>> {
    let home = config::home();
    let line = |text: String| Ok(Some(vec![text]));
    match arg {
        [] => Ok(None),
        ["list"] => Ok(Some(list_lines(agent, mcp, servers))),
        ["show", name] => {
            let cfg = find(servers, name)?.clone();
            let trusted = mcp_cli::trusted_project(&home, &agent.cwd);
            if cfg.options.enabled
                && starts(servers, &trusted, &cfg)
                && mcp.ready_peer(name).await.is_err()
            {
                connect(mcp, agent, &cfg, true).await;
            }
            Ok(Some(show_lines(agent, mcp, servers, &cfg)))
        }
        ["trust", rest @ ..] => {
            let lines = mcp_cli::trust_slash(&home, &agent.cwd, rest)?;
            match rest {
                ["reject", name] => unapproved(mcp, agent, servers, name).await,
                ["approve", ..] | ["approve-all"] => reload(mcp, agent, servers, false).await,
                _ => {}
            }
            Ok(Some(lines))
        }
        ["approve", "--all"] => {
            let lines = mcp_cli::trust_slash(&home, &agent.cwd, &["approve-all"])?;
            reload(mcp, agent, servers, false).await;
            Ok(Some(lines))
        }
        ["approve", name, shown @ ..] if shown.len() <= 1 => {
            // The menu passes the hash of the entry it showed: approve that
            // one, not what the file may hold by now.
            let now = mcp_cli::project_entry(&agent.cwd, name).map(|e| mcp_cli::config_hash(&e));
            anyhow::ensure!(
                shown.first().is_none_or(|h| now.as_deref() == Some(*h)),
                "the entry of {name} in .mcp.json changed since it was shown; look at it again"
            );
            let lines = mcp_cli::trust_slash(&home, &agent.cwd, &["approve", name])?;
            reload(mcp, agent, servers, false).await;
            Ok(Some(lines))
        }
        ["reject", name] => {
            let lines = mcp_cli::trust_slash(&home, &agent.cwd, &["reject", name])?;
            unapproved(mcp, agent, servers, name).await;
            Ok(Some(lines))
        }
        ["path"] => line(format!("  {}", mcp_cli::config_path(&home).display())),
        ["reload"] => {
            reload(mcp, agent, servers, true).await;
            line(format!(
                "Reloaded MCP config: {} server(s), {} connected (others connect in the background; /mcp shows their status).",
                servers.len(),
                mcp.connected().len()
            ))
        }
        ["add", rest @ ..] => {
            let add = parse_add(rest)?;
            let name = &add.name;
            let file =
                mcp_cli::add_server(&home, &agent.cwd, add.scope, name, add.entry, add.force)?;
            let mut lines = vec![format!("Added {name} to {}.", file.display())];
            if add.scope == Scope::Project {
                lines.push(format!("Approve it with /mcp approve {name} to let it start here."));
            } else if add.login {
                mcp.sign_in_when_added(name);
            }
            reload(mcp, agent, servers, false).await;
            Ok(Some(lines))
        }
        ["remove" | "rm", rest @ ..] => {
            let (scope, name) = parse_remove(rest)?;
            let file = mcp_cli::remove_server(&home, &agent.cwd, scope, name).await?;
            reload(mcp, agent, servers, false).await;
            line(format!("Removed {name} from {}.", file.display()))
        }
        ["resource" | "resources", rest @ ..] => {
            Ok(Some(mcp_features::resource_command(mcp, rest).await?))
        }
        ["prompt" | "prompts", rest @ ..] => {
            Ok(Some(mcp_features::prompt_command(mcp, rest).await?))
        }
        ["connect", name] => {
            let cfg = find(servers, name)?.clone();
            connect(mcp, agent, &cfg, false).await;
            Ok(Some(Vec::new()))
        }
        ["login", rest @ ..] => {
            let (name, browser) = match rest {
                ["--no-browser", name] | [name, "--no-browser"] => (name, false),
                [name] => (name, true),
                _ => bail!("usage: /mcp login [--no-browser] NAME"),
            };
            let cfg = find(servers, name)?.clone();
            anyhow::ensure!(
                matches!(cfg.transport, Transport::Http { .. }),
                "`{name}` is not a streamable HTTP server; only those sign in"
            );
            drop_server_tools(agent, name);
            let paste = (!browser).then(|| pane_paste(name));
            mcp.login_background(cfg, show_sign_in(name, browser), paste);
            Ok(Some(Vec::new()))
        }
        ["logout", name] => {
            let cfg = find(servers, name)?.clone();
            drop_server_tools(agent, name);
            let existed = mcp.logout(&cfg).await?;
            line(if existed {
                format!("Signed out of {name}.")
            } else {
                format!("No saved sign-in for {name}.")
            })
        }
        ["disconnect", name] => {
            drop_server_tools(agent, name);
            mcp.disconnect(name).await?;
            line(format!("Disconnected {name}."))
        }
        _ => bail!(
            "usage: /mcp [list|reload|path] · show|connect|disconnect|logout NAME · add … · remove [--global|--project] NAME · \
             login [--no-browser] NAME · approve NAME|--all · reject NAME · trust … · resource … · prompt …"
        ),
    }
}

/// A project server that is no longer approved stops.
async fn unapproved(mcp: &McpManager, agent: &mut Agent, servers: &[ServerConfig], name: &str) {
    if find(servers, name).is_ok_and(|s| s.scope == Scope::Project) {
        drop_server_tools(agent, name);
        mcp.forget(name).await;
    }
}

/// `/mcp show NAME` for a server of this session.
fn show_lines(
    agent: &Agent,
    mcp: &McpManager,
    servers: &[ServerConfig],
    cfg: &ServerConfig,
) -> Vec<String> {
    let mut lines = list_lines(agent, mcp, std::slice::from_ref(cfg));
    lines.truncate(1);
    lines.push(format!(
        "  {}",
        crate::textsafe::escape_controls(&mcp_cli::describe(&cfg.transport))
    ));
    let trusted = mcp_cli::trusted_project(&config::home(), &agent.cwd);
    if !starts(servers, &trusted, cfg) {
        lines.push(format!("  waiting for approval: /mcp approve {}", cfg.name));
    }
    if let Some((name, version, protocol)) = mcp.about(&cfg.name) {
        lines.push(crate::textsafe::escape_controls(&format!(
            "  {name} {version} · MCP {protocol}"
        )));
    }
    let tools = mcp.registered_names(&cfg.name);
    if !tools.is_empty() {
        lines.push(format!("  {} tools", tools.len()));
        lines.extend(tools.iter().map(|t| format!("    {t}")));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_arguments_make_stdio_and_http_entries() {
        let add = parse_add(&["fs", "npx", "-y", "server"]).unwrap();
        assert_eq!((add.name.as_str(), add.force), ("fs", false));
        assert_eq!(
            add.entry,
            serde_json::json!({"command": "npx", "args": ["-y", "server"]})
        );
        let add = parse_add(&[
            "--force",
            "--transport",
            "http",
            "wiki",
            "https://x.dev/mcp",
        ])
        .unwrap();
        assert!(add.force && add.login);
        assert_eq!(add.entry, serde_json::json!({"url": "https://x.dev/mcp"}));
        let add = parse_add(&["wiki", "http://localhost:3000/mcp"]).unwrap();
        assert_eq!(add.entry["url"], "http://localhost:3000/mcp");
        assert!(parse_add(&["only-name"]).is_err());
        assert!(parse_add(&["--transport", "http", "w", "https://x", "extra"]).is_err());
        assert!(parse_add(&["--bogus", "a", "b"]).is_err());
    }

    #[test]
    fn fingerprints_see_secret_changes() {
        let cfg = |token: &str| {
            ServerConfig::new(
                "w",
                Transport::Http {
                    url: "https://x".into(),
                    headers: [("Authorization".to_string(), token.to_string())].into(),
                },
                Scope::Profile,
            )
        };
        assert_eq!(fingerprint(&cfg("a")), fingerprint(&cfg("a")));
        assert_ne!(fingerprint(&cfg("a")), fingerprint(&cfg("b")));
    }

    #[test]
    fn add_takes_a_command_after_a_double_dash() {
        let add = parse_add(&["files", "--", "npx", "-y", "server"]).unwrap();
        assert_eq!(add.name, "files");
        assert_eq!(
            add.entry,
            serde_json::json!({"command": "npx", "args": ["-y", "server"]})
        );
        let add = parse_add(&[
            "--env",
            "A=1",
            "files",
            "--project",
            "--",
            "npx",
            "--no-login",
        ])
        .unwrap();
        assert_eq!(add.scope, Scope::Project);
        assert_eq!(
            add.entry,
            serde_json::json!({"command": "npx", "args": ["--no-login"], "env": {"A": "1"}})
        );
        let add = parse_add(&["--no-login", "--header", "X-Team=a", "w", "https://x.dev"]).unwrap();
        assert!(!add.login);
        assert_eq!(add.entry["headers"]["X-Team"], "a");
        assert!(parse_add(&["files", "--"]).is_err());
    }
}
