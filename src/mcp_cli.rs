//! `nyq mcp …`: manage MCP servers in `<home>/mcp.json`, their OAuth
//! sign-ins, and trust for a project's `.mcp.json` servers, without the TUI.
//!
//! Trust: `nyq mcp trust approve NAME` records the project server's config
//! hash in `<home>/trusted-mcp.json` (keyed by the project file's path).
//! Trusted project servers connect at startup like profile servers; editing
//! the entry makes it untrusted again.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde_json::{json, Map, Value};

use crate::mcp::{self, McpManager, Scope, Transport};

#[derive(clap::Subcommand)]
pub enum McpCommand {
    /// List configured servers (profile and project).
    List {
        /// Start profile and trusted project servers and report their tools or errors.
        #[arg(long)]
        connect: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add a server to <home>/mcp.json: `nyq mcp add NAME -- CMD [ARGS…]`
    /// (stdio) or `nyq mcp add NAME URL` (streamable HTTP; also `--url URL`).
    ///
    /// A remote server that asks for a sign-in opens your browser.
    Add {
        name: String,
        /// Streamable HTTP endpoint.
        #[arg(long)]
        url: Option<String>,
        /// `http` takes the URL as the argument after NAME; `stdio` is the default.
        #[arg(long, value_parser = ["http", "stdio"])]
        transport: Option<String>,
        /// HTTP header, `NAME=VALUE` (values may use ${ENV}). Repeatable.
        #[arg(long = "header", value_name = "NAME=VALUE")]
        headers: Vec<String>,
        /// Send `Authorization: Bearer $VAR` (HTTP).
        #[arg(long, value_name = "VAR")]
        bearer_token_env: Option<String>,
        /// Environment variable for a stdio server, `KEY=VALUE`. Repeatable.
        #[arg(long = "env", value_name = "KEY=VALUE")]
        env: Vec<String>,
        /// Working directory for a stdio server.
        #[arg(long)]
        cwd: Option<String>,
        /// Replace an existing server with the same name.
        #[arg(long)]
        force: bool,
        /// Write to the project's .mcp.json instead of your profile.
        #[arg(long)]
        project: bool,
        /// Write to your profile (the default).
        #[arg(long, conflicts_with = "project")]
        global: bool,
        /// Save a remote server without contacting it.
        #[arg(long)]
        no_login: bool,
        /// The stdio command and its arguments (after `--`).
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "COMMAND"
        )]
        command: Vec<String>,
    },
    /// Connect to a server and show its status, version and tools.
    Show {
        name: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove a server and its saved sign-in.
    Remove {
        name: String,
        /// Remove it from the project's .mcp.json.
        #[arg(long)]
        project: bool,
        /// Remove it from your profile.
        #[arg(long, conflicts_with = "project")]
        global: bool,
    },
    /// Sign in to an HTTP server with OAuth (opens your browser).
    #[command(alias = "auth")]
    Login {
        name: String,
        /// Print the address to open on any device, and paste back the one
        /// your browser ends up on.
        #[arg(long)]
        no_browser: bool,
    },
    /// Forget a server's saved OAuth sign-in.
    Logout { name: String },
    /// Trust a project server as it is now, so it connects at startup
    /// (same as `trust approve`).
    Approve {
        #[arg(required_unless_present = "all")]
        name: Option<String>,
        /// Every server now in the project's .mcp.json.
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
    /// Stop trusting a project server (same as `trust reject`).
    Reject { name: String },
    /// Trust the project's .mcp.json servers so they connect at startup.
    Trust {
        #[command(subcommand)]
        action: Option<TrustAction>,
    },
    /// Call an MCP tool from a command that nyq's shell tool runs.
    #[command(
        override_usage = "nyq mcp call TOOL ['JSON'|-]\n       nyq mcp call list SERVER\n       nyq mcp call search WORDS\n       nyq mcp call help TOOL"
    )]
    Call {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        words: Vec<String>,
    },
    /// Print the profile MCP config path.
    Path,
}

#[derive(clap::Subcommand, Debug, PartialEq, Eq)]
pub enum TrustAction {
    /// Show each project server and whether it is trusted.
    List,
    /// Trust one project server (its current configuration).
    Approve { name: String },
    /// Stop trusting one project server.
    Reject { name: String },
    /// Trust every server in the project's .mcp.json.
    ApproveAll,
    /// Forget all project and editor-supplied MCP trust for this workspace.
    Reset,
}

pub fn config_path(home: &Path) -> PathBuf {
    home.join("mcp.json")
}

fn read_root(path: &Path) -> Result<Map<String, Value>> {
    match std::fs::read_to_string(path) {
        Ok(text) => match serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", path.display()))?
        {
            Value::Object(m) => Ok(m),
            _ => bail!("{} must contain a JSON object", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn servers_mut(root: &mut Map<String, Value>) -> Result<&mut Map<String, Value>> {
    if let Some(key) = mcp::misspelled_key(root) {
        bail!("the file has a \"{key}\" key, which is not read; rename it to \"mcpServers\" first");
    }
    // A second key would hide the servers under the older one.
    let key = if root.contains_key("mcp") && !root.contains_key("mcpServers") {
        "mcp"
    } else {
        "mcpServers"
    };
    root.entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| anyhow!("\"{key}\" must be an object"))
}

fn write_root(path: &Path, scope: Scope, root: &Map<String, Value>) -> Result<()> {
    let mut text = serde_json::to_string_pretty(root)?;
    text.push('\n');
    match scope {
        Scope::Profile => crate::config::write_private(path, text.as_bytes()),
        // Shared through the repository, so not a private file.
        Scope::Project => crate::tools::safeio::write_atomic(path, text.as_bytes())
            .with_context(|| format!("writing {}", path.display())),
    }
}

/// The config file of a scope. One that is a link is not edited.
fn editable(home: &Path, cwd: &Path, scope: Scope) -> Result<PathBuf> {
    let path = match scope {
        Scope::Profile => config_path(home),
        Scope::Project => cwd.join(".mcp.json"),
    };
    if let Ok(target) = std::fs::read_link(&path) {
        bail!(
            "{} is a link to {}; edit that file instead",
            path.display(),
            target.display()
        );
    }
    Ok(path)
}

fn check_name(name: &str) -> Result<()> {
    anyhow::ensure!(
        !name.is_empty()
            && name.len() <= 64
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'),
        "invalid server name `{name}` (use letters, digits, `-` and `_`)"
    );
    Ok(())
}

fn pairs(items: &[String], what: &str) -> Result<Map<String, Value>> {
    items
        .iter()
        .map(|item| {
            let (k, v) = item
                .split_once('=')
                .filter(|(k, _)| !k.trim().is_empty())
                .ok_or_else(|| anyhow!("{what} `{item}` must be NAME=VALUE"))?;
            Ok((k.trim().to_string(), json!(v)))
        })
        .collect()
}

/// The mcp.json entry for `nyq mcp add`.
pub fn build_entry(
    url: Option<&str>,
    headers: &[String],
    bearer: Option<&str>,
    env: &[String],
    cwd: Option<&str>,
    command: &[String],
) -> Result<Value> {
    let mut entry = Map::new();
    match url {
        Some(url) => {
            anyhow::ensure!(
                command.is_empty(),
                "give either --url or a command, not both"
            );
            anyhow::ensure!(
                env.is_empty() && cwd.is_none(),
                "--env and --cwd are for stdio servers"
            );
            let parsed =
                reqwest::Url::parse(url).with_context(|| format!("invalid URL `{url}`"))?;
            anyhow::ensure!(
                matches!(parsed.scheme(), "http" | "https"),
                "the URL must be http:// or https://"
            );
            anyhow::ensure!(
                crate::http::secure_url(url),
                "plain http:// works only for localhost, 127.0.0.1 and [::1]; use https://"
            );
            entry.insert("url".into(), json!(url));
            let headers = pairs(headers, "header")?;
            for k in headers.keys() {
                reqwest::header::HeaderName::from_bytes(k.as_bytes())
                    .map_err(|_| anyhow!("invalid header name `{k}`"))?;
            }
            if !headers.is_empty() {
                entry.insert("headers".into(), Value::Object(headers));
            }
            if let Some(var) = bearer {
                entry.insert("bearer_token_env".into(), json!(var));
            }
        }
        None => {
            let (program, args) = command.split_first().ok_or_else(|| {
                anyhow!("give a command (`nyq mcp add NAME -- CMD ARGS…`) or --url URL")
            })?;
            anyhow::ensure!(
                headers.is_empty() && bearer.is_none(),
                "--header and --bearer-token-env are for HTTP servers"
            );
            entry.insert("command".into(), json!(program));
            if !args.is_empty() {
                entry.insert("args".into(), json!(args));
            }
            let env = pairs(env, "--env")?;
            if !env.is_empty() {
                entry.insert("env".into(), Value::Object(env));
            }
            if let Some(dir) = cwd {
                entry.insert("cwd".into(), json!(dir));
            }
        }
    }
    Ok(Value::Object(entry))
}

/// Add (or with `force`, replace) a server, keeping everything else in the
/// file. Returns the file.
pub fn add_server(
    home: &Path,
    cwd: &Path,
    scope: Scope,
    name: &str,
    entry: Value,
    force: bool,
) -> Result<PathBuf> {
    check_name(name)?;
    anyhow::ensure!(
        scope == Scope::Project || !mcp::literal_authorization(&entry),
        "an Authorization header is not saved in your profile; put the token in an environment variable and use --bearer-token-env VAR"
    );
    let path = editable(home, cwd, scope)?;
    let mut root = read_root(&path)?;
    let servers = servers_mut(&mut root).with_context(|| path.display().to_string())?;
    anyhow::ensure!(
        force || !servers.contains_key(name),
        "MCP server `{name}` already exists in {} (use --force to replace it)",
        path.display()
    );
    servers.insert(name.to_string(), entry);
    write_root(&path, scope, &root)?;
    Ok(path)
}

/// Remove a server and its saved sign-in; returns the file it was in.
/// Without `scope` it is looked for in the profile.
pub async fn remove_server(
    home: &Path,
    cwd: &Path,
    scope: Option<Scope>,
    name: &str,
) -> Result<PathBuf> {
    let in_project = || project_entries(cwd).is_ok_and(|(_, entries)| entries.contains_key(name));
    let path = editable(home, cwd, scope.unwrap_or(Scope::Profile))?;
    let mut root = read_root(&path)?;
    let servers = servers_mut(&mut root).with_context(|| path.display().to_string())?;
    if !servers.contains_key(name) {
        let hint = if scope.is_none() && in_project() {
            " (it is in the project's .mcp.json: add --project)"
        } else {
            ""
        };
        bail!("no MCP server named `{name}` in {}{hint}", path.display());
    }
    anyhow::ensure!(
        scope.is_some() || !in_project(),
        "both your profile and the project's .mcp.json define `{name}`; add --global or --project"
    );
    let scope = scope.unwrap_or(Scope::Profile);
    // Looked up before the entry goes; one that does not load has a URL too.
    let url = servers[name]
        .get("url")
        .and_then(Value::as_str)
        .map(String::from);
    let cfg = mcp::load_configs(home, cwd)
        .0
        .into_iter()
        .find(|s| s.name == name && s.scope == scope)
        .or_else(|| {
            let transport = Transport::Http {
                url: url?,
                headers: BTreeMap::new(),
            };
            let mut cfg = mcp::ServerConfig::new(name, transport, scope);
            cfg.project = (scope == Scope::Project).then(|| path.clone());
            Some(cfg)
        });
    servers.remove(name);
    write_root(&path, scope, &root)?;
    if let Some(cfg) = cfg.filter(|c| c.credential_file(home).is_some_and(|f| f.exists())) {
        McpManager::new(home.to_path_buf()).logout(&cfg).await?;
    }
    Ok(path)
}

// ------------------------------------------------------------------- trust

fn trust_path(home: &Path) -> PathBuf {
    home.join("trusted-mcp.json")
}

/// The project's `.mcp.json` (its trust-store key) and its server entries.
fn project_entries(cwd: &Path) -> Result<(String, Map<String, Value>)> {
    let path = cwd.join(".mcp.json");
    let key = crate::winpath::canonicalize(&path)
        .unwrap_or_else(|_| path.clone())
        .to_string_lossy()
        .into_owned();
    let root = match mcp::read_project_file(&path) {
        Ok(text) => match serde_json::from_str(&text)
            .with_context(|| format!("parsing {}", path.display()))?
        {
            Value::Object(m) => m,
            _ => bail!("{} must contain a JSON object", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let servers = mcp::server_entries(&root)
        .with_context(|| path.display().to_string())?
        .cloned()
        .unwrap_or_default();
    Ok((key, servers))
}

fn entry_hash(entry: &Value) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(serde_json::to_vec(entry).unwrap_or_default());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash the exact server configuration a trust decision covers.
pub(crate) fn config_hash(entry: &Value) -> String {
    entry_hash(entry)
}

type TrustStore = BTreeMap<String, BTreeMap<String, String>>;

fn read_trust(home: &Path) -> Result<TrustStore> {
    let path = trust_path(home);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(TrustStore::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Trust-store scope for stdio servers an editor supplies over ACP in this
/// workspace. The prefix cannot collide with a `.mcp.json` path key.
pub(crate) fn acp_trust_scope(cwd: &Path) -> String {
    let cwd = crate::winpath::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    format!("acp:{}", cwd.to_string_lossy())
}

/// Whether this exact `{name: hash}` entry is trusted under an arbitrary
/// trust-store scope. Project scopes are canonical `.mcp.json` paths; other
/// callers use their own prefixed keys, so the same file serves every kind of
/// externally supplied server configuration.
pub(crate) fn trusted_entry(home: &Path, scope: &str, name: &str, hash: &str) -> bool {
    read_trust(home)
        .ok()
        .and_then(|store| {
            store
                .get(scope)
                .and_then(|entries| entries.get(name))
                .cloned()
        })
        .is_some_and(|trusted| trusted == hash)
}

/// Record trust for one exact server configuration under `scope`.
pub(crate) fn trust_entry(home: &Path, scope: &str, name: &str, hash: &str) -> Result<()> {
    let mut store = read_trust(home)?;
    store
        .entry(scope.to_string())
        .or_default()
        .insert(name.to_string(), hash.to_string());
    let mut text = serde_json::to_string_pretty(&store)?;
    text.push('\n');
    crate::config::write_private(&trust_path(home), text.as_bytes())
}

/// Names of this project's servers whose current configuration is trusted.
pub fn trusted_project(home: &Path, cwd: &Path) -> HashSet<String> {
    let (Ok((key, entries)), Ok(store)) = (project_entries(cwd), read_trust(home)) else {
        return HashSet::new();
    };
    let Some(trusted) = store.get(&key) else {
        return HashSet::new();
    };
    entries
        .iter()
        .filter(|(n, e)| trusted.get(*n).is_some_and(|h| *h == entry_hash(e)))
        .map(|(n, _)| n.clone())
        .collect()
}

/// What trusting an entry allows, as written in the file: the command it
/// runs or the URL it connects to, and the names of what it is given.
pub fn describe_entry(entry: &Value) -> Vec<String> {
    let words = |v: &Value| -> Vec<String> {
        match v {
            Value::String(s) => vec![s.clone()],
            Value::Array(a) => a
                .iter()
                .map(|x| x.as_str().map_or_else(|| x.to_string(), String::from))
                .collect(),
            _ => Vec::new(),
        }
    };
    let quoted = |w: &String| {
        if w.is_empty() || w.contains(|c: char| c.is_whitespace() || "'\"$`;&|<>()".contains(c)) {
            format!("'{}'", w.replace('\'', "'\\''"))
        } else {
            w.clone()
        }
    };
    let mut lines = Vec::new();
    let mut command = words(&entry["command"]);
    command.extend(words(&entry["args"]));
    if let Some(url) = entry.get("url").and_then(Value::as_str) {
        lines.push(format!("connects to: {url}"));
    } else {
        let command: Vec<String> = command.iter().map(quoted).collect();
        lines.push(format!("runs: {}", command.join(" ")));
    }
    if let Some(dir) = entry.get("cwd").and_then(Value::as_str) {
        lines.push(format!("in: {dir}"));
    }
    for (key, label) in [
        ("env", "sets"),
        ("environment", "sets"),
        ("headers", "sends headers"),
        ("header_env", "sends headers from the environment"),
    ] {
        if let Some(map) = entry.get(key).and_then(Value::as_object) {
            // A value may name a variable of yours that the server receives.
            let items: Vec<String> = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{k}={}",
                        v.as_str().map_or_else(|| v.to_string(), String::from)
                    )
                })
                .collect();
            lines.push(format!("{label}: {}", items.join(" ")));
        }
    }
    if let Some(var) = entry.get("bearer_token_env").and_then(Value::as_str) {
        lines.push(format!("sends the token in ${var}"));
    }
    lines
        .iter()
        .map(|l| format!("  {}", crate::textsafe::escape_controls(l)))
        .collect()
}

/// The project's entry for `name`, as written.
pub fn project_entry(cwd: &Path, name: &str) -> Option<Value> {
    project_entries(cwd).ok()?.1.get(name).cloned()
}

/// Apply a trust action; returns lines to show.
pub fn trust(home: &Path, cwd: &Path, action: TrustAction) -> Result<Vec<String>> {
    let (key, entries) = project_entries(cwd)?;
    let mut store = read_trust(home)?;
    let mut project = store.remove(&key).unwrap_or_default();
    let find = |name: &str| {
        entries
            .get(name)
            .ok_or_else(|| anyhow!("no server `{name}` in {}", cwd.join(".mcp.json").display()))
    };
    let mut shown = Vec::new();
    let msg =
        match &action {
            TrustAction::List => {
                let acp_entries = store.get(&acp_trust_scope(cwd));
                if entries.is_empty() && acp_entries.is_none_or(|acp| acp.is_empty()) {
                    return Ok(vec![format!(
                        "No project MCP servers ({} has none).",
                        cwd.join(".mcp.json").display()
                    )]);
                }
                let trusted = trusted_project(home, cwd);
                let mut lines: Vec<String> = entries
                    .keys()
                    .map(|n| {
                        let state = match project.get(n) {
                            _ if trusted.contains(n) => "trusted",
                            Some(_) => "changed since trusted",
                            None => "not trusted",
                        };
                        format!("  {n:<20} {state}")
                    })
                    .collect();
                if let Some(acp) = store.get(&acp_trust_scope(cwd)) {
                    lines.extend(acp.keys().map(|n| {
                        format!("  {n:<20} trusted (editor-supplied, exact configuration)")
                    }));
                }
                return Ok(lines);
            }
            TrustAction::Approve { name } => {
                let entry = find(name)?;
                shown = describe_entry(entry);
                project.insert(name.clone(), entry_hash(entry));
                format!("Trusted project MCP server `{name}`; it connects when nyq starts here.")
            }
            TrustAction::Reject { name } => {
                if entries.contains_key(name) {
                    project.remove(name);
                    format!("Project MCP server `{name}` is no longer trusted.")
                } else {
                    let scope = acp_trust_scope(cwd);
                    let mut remove_scope = false;
                    let removed = if let Some(acp) = store.get_mut(&scope) {
                        let removed = acp.remove(name).is_some();
                        remove_scope = acp.is_empty();
                        removed
                    } else {
                        false
                    };
                    if remove_scope {
                        store.remove(&scope);
                    }
                    anyhow::ensure!(
                        removed,
                        "no server `{name}` in {} or in this workspace's editor-supplied MCP trust",
                        cwd.join(".mcp.json").display()
                    );
                    format!("Editor-supplied MCP server `{name}` is no longer trusted here.")
                }
            }
            TrustAction::ApproveAll => {
                anyhow::ensure!(!entries.is_empty(), "no project MCP servers to trust");
                for (name, entry) in &entries {
                    shown.push(format!("{name}:"));
                    shown.extend(describe_entry(entry));
                }
                project = entries
                    .iter()
                    .map(|(n, e)| (n.clone(), entry_hash(e)))
                    .collect();
                format!(
                    "Trusted {} project MCP server(s): {}.",
                    entries.len(),
                    entries.keys().cloned().collect::<Vec<_>>().join(", ")
                )
            }
            TrustAction::Reset => {
                project.clear();
                store.remove(&acp_trust_scope(cwd));
                "Forgot MCP trust for this project, including editor-supplied servers.".to_string()
            }
        };
    if !project.is_empty() {
        store.insert(key, project);
    }
    let mut text = serde_json::to_string_pretty(&store)?;
    text.push('\n');
    crate::config::write_private(&trust_path(home), text.as_bytes())?;
    shown.push(msg);
    Ok(shown)
}

/// `/mcp trust [approve NAME|reject NAME|approve-all|reset]`.
pub fn trust_slash(home: &Path, cwd: &Path, args: &[&str]) -> Result<Vec<String>> {
    let action = match args {
        [] | ["list"] => TrustAction::List,
        ["approve", name] => TrustAction::Approve {
            name: name.to_string(),
        },
        ["reject", name] => TrustAction::Reject {
            name: name.to_string(),
        },
        ["approve-all"] => TrustAction::ApproveAll,
        ["reset"] => TrustAction::Reset,
        _ => bail!("usage: /mcp trust [list|approve NAME|reject NAME|approve-all|reset]"),
    };
    trust(home, cwd, action)
}

// --------------------------------------------------------------------- CLI

pub(crate) fn describe(t: &Transport) -> String {
    match t {
        Transport::Stdio { command, args, .. } => format!("stdio: {} {}", command, args.join(" "))
            .trim_end()
            .to_string(),
        Transport::Http { url, .. } => format!("http: {url}"),
        Transport::Sse { url, .. } => format!("sse: {url}"),
    }
}

/// `nyq mcp list [--connect] [--json]`. Without `connect` it only reads the
/// config; with it, profile and trusted project servers are started to
/// report their tools or error (untrusted project servers never run).
async fn list(home: &Path, cwd: &Path, connect: bool, json: bool) -> Result<()> {
    let mcp::Loaded {
        servers,
        warnings,
        skipped,
        ..
    } = mcp::load(home, cwd);
    let file = |scope| match scope {
        Scope::Profile => config_path(home).display().to_string(),
        Scope::Project => cwd.join(".mcp.json").display().to_string(),
    };
    if !json {
        for w in &warnings {
            crate::ui::error(w);
        }
    }
    let trusted = trusted_project(home, cwd);
    let manager = McpManager::new(home.to_path_buf());
    let mut rows = Vec::new();
    for s in &servers {
        let project = s.scope == Scope::Project;
        let signed_in = s.credential_file(home).is_some_and(|p| p.exists());
        let waiting = project && !trusted.contains(&s.name);
        let status = if !s.options.enabled {
            "disabled"
        } else if waiting {
            "waiting_for_approval"
        } else {
            "idle"
        };
        let mut row = json!({
            "name": s.name,
            "scope": if project { "project" } else { "profile" },
            "transport": describe(&s.transport),
            "signed_in": signed_in,
            "file": file(s.scope),
            "status": status,
        });
        if signed_in {
            row["login"] = json!("saved");
        }
        if project {
            row["trusted"] = json!(trusted.contains(&s.name));
        }
        if connect {
            row["health"] = if waiting {
                json!({"status": "skipped", "error": "not trusted (nyq mcp approve NAME)"})
            } else if !s.options.enabled {
                json!({"status": "skipped", "error": "disabled"})
            } else {
                match tokio::time::timeout(std::time::Duration::from_secs(30), manager.connect(s))
                    .await
                {
                    Ok(Ok(tools)) => json!({"status": "ok", "tools": tools.len()}),
                    Ok(Err(e)) => json!({"status": "error", "error": format!("{e:#}")}),
                    Err(_) => json!({"status": "error", "error": "timed out after 30s"}),
                }
            };
            if s.options.enabled && !waiting {
                if let Some(status) = manager.status(&s.name) {
                    row["status"] = json!(status.word());
                }
            }
        }
        rows.push(row);
    }
    manager.shutdown().await;
    for s in &skipped {
        rows.push(json!({
            "name": s.name,
            "scope": if s.scope == Scope::Project { "project" } else { "profile" },
            "file": file(s.scope),
            "status": s.status,
            "error": s.why,
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({"servers": rows, "warnings": warnings}))?
        );
        return Ok(());
    }
    if rows.is_empty() {
        println!("No MCP servers configured. Add one with `nyq mcp add NAME -- CMD ARGS…` or `nyq mcp add NAME --url URL` ({}).", config_path(home).display());
    }
    for row in &rows {
        let mut notes = Vec::new();
        match row["trusted"].as_bool() {
            Some(true) => notes.push("trusted".to_string()),
            Some(false) => notes.push("not trusted".into()),
            None => {}
        }
        if row["signed_in"] == true {
            notes.push("signed in".into());
        }
        let health = &row["health"];
        match health["status"].as_str() {
            Some("ok") => notes.push(format!("connected · {} tools", health["tools"])),
            Some("skipped") => notes.push("not connected".into()),
            Some(_) => notes.push(format!(
                "error: {}",
                health["error"].as_str().unwrap_or_default()
            )),
            None => {}
        }
        let status = row["status"].as_str().unwrap_or_default();
        println!(
            "{:<20} {:<8} {:<12} {}{}",
            row["name"].as_str().unwrap_or_default(),
            row["scope"].as_str().unwrap_or_default(),
            status.replace('_', " "),
            crate::textsafe::escape_controls(row["transport"].as_str().unwrap_or_default()),
            if notes.is_empty() {
                String::new()
            } else {
                format!("  ({})", notes.join(", "))
            }
        );
    }
    for scope in [Scope::Profile, Scope::Project] {
        let name = if scope == Scope::Project {
            "project"
        } else {
            "profile"
        };
        if rows.iter().any(|r| r["scope"] == name) {
            println!("{name}: {}", file(scope));
        }
    }
    Ok(())
}

/// A server that was connected (or not), for `mcp show`.
pub async fn show_value(
    home: &Path,
    cwd: &Path,
    manager: &McpManager,
    cfg: &mcp::ServerConfig,
) -> Value {
    let project = cfg.scope == Scope::Project;
    let file = match cfg.scope {
        Scope::Profile => config_path(home),
        Scope::Project => cwd.join(".mcp.json"),
    };
    let mut value = json!({
        "name": cfg.name,
        "scope": if project { "project" } else { "profile" },
        "file": file.display().to_string(),
        "transport": describe(&cfg.transport),
    });
    if cfg.credential_file(home).is_some_and(|p| p.exists()) {
        value["login"] = json!("saved");
    }
    if !cfg.options.enabled {
        value["status"] = json!("disabled");
        return value;
    }
    if project && !trusted_project(home, cwd).contains(&cfg.name) {
        value["status"] = json!("waiting_for_approval");
        value["error"] = json!(format!("approve it with `nyq mcp approve {}`", cfg.name));
        return value;
    }
    match manager.connect(cfg).await {
        Ok(tools) => {
            value["tools"] = tools
                .iter()
                .map(|t| {
                    let spec = t.spec();
                    json!({
                        "name": spec.name,
                        "tool": t.mcp_origin().map(|(_, tool)| tool),
                        "description": spec.description,
                    })
                })
                .collect();
        }
        Err(e) => value["error"] = json!(format!("{e:#}")),
    }
    if let Some(status) = manager.status(&cfg.name) {
        value["status"] = json!(status.word());
    }
    if let Some((name, version, protocol)) = manager.about(&cfg.name) {
        value["server"] = json!({"name": name, "version": version, "protocol": protocol});
    }
    value
}

/// [`show_value`] as text. What the server says about itself is escaped.
pub fn show_lines(value: &Value) -> Vec<String> {
    let text = |v: &Value| crate::textsafe::escape_controls(v.as_str().unwrap_or_default());
    let mut lines = vec![
        format!(
            "{} · {}",
            text(&value["name"]),
            text(&value["status"]).replace('_', " ")
        ),
        format!("  {}", text(&value["transport"])),
        format!("  {}", text(&value["file"])),
    ];
    if value["login"] == "saved" {
        lines.push("  signed in".into());
    }
    if let Some(e) = value.get("error") {
        lines.push(format!("  {}", text(e)));
    }
    if let Some(server) = value.get("server") {
        lines.push(format!(
            "  {} {} · MCP {}",
            text(&server["name"]),
            text(&server["version"]),
            text(&server["protocol"])
        ));
    }
    if let Some(tools) = value["tools"].as_array() {
        lines.push(format!("  {} tools", tools.len()));
        for tool in tools {
            let about = tool["description"].as_str().unwrap_or_default();
            let about = crate::ui::clip_line(about, 90);
            lines.push(format!(
                "    {}  {}",
                text(&tool["name"]),
                text(&json!(about))
            ));
        }
    }
    lines
}

/// For `mcp list|show --json`: a usage mistake as JSON, like their output.
pub fn usage_json(args: &[String], error: &clap::Error) -> Option<Value> {
    use clap::error::ErrorKind;
    let at = args.iter().position(|a| a == "mcp")?;
    let sub = args.get(at + 1).filter(|s| *s == "list" || *s == "show")?;
    if !args.iter().any(|a| a == "--json")
        || matches!(
            error.kind(),
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
        )
    {
        return None;
    }
    let text = error.to_string();
    let line = text.lines().next().unwrap_or_default();
    let mut code = String::new();
    for c in format!("{:?}", error.kind()).chars() {
        if c.is_uppercase() && !code.is_empty() {
            code.push('_');
        }
        code.extend(c.to_lowercase());
    }
    Some(json!({
        "kind": format!("mcp_{sub}"),
        "error": line.trim_start_matches("error: "),
        "code": code,
    }))
}

/// A mistake in how the command was written: exit status 2.
fn usage<T>(result: Result<T>) -> Result<T> {
    result.map_err(|e| {
        crate::ui::error(&format!("{e:#}"));
        anyhow!(crate::Exit(2))
    })
}

/// Asks on the terminal for the address the browser ended up on.
fn terminal_paste() -> mcp::Paste {
    Box::new(|problem| {
        Box::pin(async move {
            if let Some(problem) = problem {
                eprintln!("Not accepted: {problem}.");
            }
            eprintln!(
                "Then paste the address your browser ends up on (the page itself may not load):"
            );
            // A thread of its own: reading must not hold up the exit when
            // the browser reaches the callback by itself.
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let mut line = String::new();
                if std::io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
                    let _ = tx.send(line);
                }
            });
            match rx.await {
                Ok(line) => Some(line),
                Err(_) => std::future::pending().await, // no input: only the callback is left
            }
        })
    })
}

async fn login(home: &Path, cfg: &mcp::ServerConfig, no_browser: bool) -> Result<()> {
    let name = &cfg.name;
    let manager = McpManager::new(home.to_path_buf());
    let result = manager
        .login(
            cfg,
            None,
            |url| {
                if no_browser {
                    eprintln!("Open this address on any device to sign in to {name} (waiting up to 5 minutes):\n  {url}");
                } else {
                    eprintln!("Sign in to {name} in your browser (waiting up to 5 minutes):\n  {url}");
                    mcp::open_browser(url);
                }
            },
            no_browser.then(terminal_paste),
        )
        .await;
    manager.shutdown().await;
    println!("Signed in to {name} · {} tools.", result?.len());
    Ok(())
}

/// After `mcp add` of a remote server: see whether it answers, and sign in
/// when it asks for that. The server stays saved whatever happens here.
async fn first_contact(home: &Path, cfg: &mcp::ServerConfig) -> Result<()> {
    let name = &cfg.name;
    let manager = McpManager::new(home.to_path_buf());
    let result = manager.connect(cfg).await;
    let needs_login = matches!(manager.status(name), Some(mcp::Status::NeedsAuth(_)));
    manager.shutdown().await;
    match result {
        Ok(tools) => println!("Connected · {} tools.", tools.len()),
        Err(_) if needs_login && !crate::login::browser_disabled() => {
            if let Err(e) = login(home, cfg, false).await {
                eprintln!("{e:#}\nTry again with `nyq mcp login {name}`.");
            }
        }
        Err(_) if needs_login => eprintln!(
            "It needs a sign-in: run `nyq mcp login {name}`, or `nyq mcp login --no-browser {name}` on a machine without a browser."
        ),
        Err(e) => eprintln!("Saved, but it did not connect: {e:#}"),
    }
    Ok(())
}

fn find(home: &Path, cwd: &Path, name: &str) -> Result<mcp::ServerConfig> {
    let (servers, warnings) = mcp::load_configs(home, cwd);
    servers.into_iter().find(|s| s.name == name).ok_or_else(|| {
        let why = warnings
            .iter()
            .find(|w| w.contains(&format!("'{name}'")))
            .map(|w| format!(": {w}"))
            .unwrap_or_default();
        anyhow!("no MCP server named `{name}`{why}")
    })
}

/// Whether `add NAME TARGET` names a remote server rather than a command.
pub(crate) fn is_http_url(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

/// Catch options that ended up in the command, which would be saved as part
/// of it.
pub(crate) fn check_command(command: &[String]) -> Result<()> {
    match command {
        [flag, ..] if flag.starts_with('-') => {
            bail!("`{flag}` is not an option of `nyq mcp add`, and a command cannot start with `-`")
        }
        [url, extra, ..] if is_http_url(url) => {
            bail!("a URL takes nothing after it (got `{extra}`); put options before the name")
        }
        _ => Ok(()),
    }
}

pub async fn run(home: &Path, cwd: &Path, command: McpCommand) -> Result<()> {
    match command {
        McpCommand::List { connect, json } => list(home, cwd, connect, json).await?,
        McpCommand::Path => println!("{}", config_path(home).display()),
        McpCommand::Call { words } => match crate::mcp_call::main(&words) {
            0 => {}
            status => return Err(crate::Exit(status).into()),
        },
        McpCommand::Add {
            name,
            mut url,
            transport,
            headers,
            bearer_token_env,
            env,
            cwd: dir,
            force,
            project,
            global: _,
            no_login,
            mut command,
        } => {
            usage(check_command(&command))?;
            let bare_url = transport.is_none() && matches!(&command[..], [one] if is_http_url(one));
            if (bare_url || transport.as_deref() == Some("http")) && url.is_none() {
                usage(if command.len() == 1 {
                    Ok(())
                } else {
                    Err(anyhow!(
                        "--transport http takes one URL: `nyq mcp add --transport http NAME URL`"
                    ))
                })?;
                url = command.pop();
            }
            if transport.as_deref() == Some("stdio") && url.is_some() {
                return usage(Err(anyhow!("--transport stdio takes a command, not --url")));
            }
            let entry = usage(build_entry(
                url.as_deref(),
                &headers,
                bearer_token_env.as_deref(),
                &env,
                dir.as_deref(),
                &command,
            ))?;
            let scope = if project {
                Scope::Project
            } else {
                Scope::Profile
            };
            let file = add_server(home, cwd, scope, &name, entry, force)?;
            println!("Added MCP server `{name}` to {}.", file.display());
            if project {
                println!("Approve it with `nyq mcp approve {name}` to let it start here.");
            } else if url.is_some() && !no_login {
                match find(home, cwd, &name) {
                    Ok(cfg) => first_contact(home, &cfg).await?,
                    Err(e) => eprintln!("{e:#}"),
                }
            }
        }
        McpCommand::Show { name, json } => {
            let found = find(home, cwd, &name);
            let value = match found {
                Ok(cfg) => {
                    let manager = McpManager::new(home.to_path_buf());
                    let value = show_value(home, cwd, &manager, &cfg).await;
                    manager.shutdown().await;
                    value
                }
                Err(e) if json => {
                    json!({"kind": "mcp_show", "error": format!("{e:#}"), "code": "not_found"})
                }
                Err(e) => return Err(e),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                show_lines(&value).iter().for_each(|l| println!("{l}"));
            }
            if value["status"] != "ready" {
                bail!(crate::Exit(1));
            }
        }
        McpCommand::Remove {
            name,
            project,
            global,
        } => {
            let scope = match (project, global) {
                (true, _) => Some(Scope::Project),
                (_, true) => Some(Scope::Profile),
                _ => None,
            };
            let file = remove_server(home, cwd, scope, &name).await?;
            println!("Removed MCP server `{name}` from {}.", file.display());
        }
        McpCommand::Login { name, no_browser } => {
            let cfg = find(home, cwd, &name)?;
            anyhow::ensure!(
                matches!(cfg.transport, Transport::Http { .. }),
                "`{name}` is not a streamable HTTP server; only those sign in"
            );
            login(home, &cfg, no_browser).await?;
        }
        McpCommand::Logout { name } => {
            let cfg = find(home, cwd, &name)?;
            let existed = McpManager::new(home.to_path_buf()).logout(&cfg).await?;
            println!(
                "{}",
                if existed {
                    format!("Signed out of {name}.")
                } else {
                    format!("No saved sign-in for {name}.")
                }
            );
        }
        McpCommand::Approve { name, all } => {
            let action = match name {
                Some(name) if !all => TrustAction::Approve { name },
                _ => TrustAction::ApproveAll,
            };
            trust(home, cwd, action)?
                .iter()
                .for_each(|l| println!("{l}"));
        }
        McpCommand::Reject { name } => trust(home, cwd, TrustAction::Reject { name })?
            .iter()
            .for_each(|l| println!("{l}")),
        McpCommand::Trust { action } => trust(home, cwd, action.unwrap_or(TrustAction::List))?
            .iter()
            .for_each(|l| println!("{l}")),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(path: &Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn add_remove_round_trip_keeps_other_entries() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            config_path(home),
            r#"{"mcpServers":{"keep":{"command":"keep-cmd","args":["-x"],"custom":true}},"other":{"a":1}}"#,
        )
        .unwrap();
        let stdio = build_entry(
            None,
            &[],
            None,
            &["TOKEN=a=b".into()],
            Some("sub"),
            &["npx".into(), "-y".into(), "srv".into()],
        )
        .unwrap();
        assert_eq!(
            stdio,
            json!({"command":"npx","args":["-y","srv"],"env":{"TOKEN":"a=b"},"cwd":"sub"})
        );
        add_server(home, home, Scope::Profile, "fs", stdio, false).unwrap();
        let http = build_entry(
            Some("https://mcp.example.com/mcp"),
            &["X-Team=${TEAM}".into()],
            Some("TOK"),
            &[],
            None,
            &[],
        )
        .unwrap();
        add_server(home, home, Scope::Profile, "web", http, false).unwrap();
        assert!(add_server(
            home,
            home,
            Scope::Profile,
            "fs",
            json!({"command":"x"}),
            false
        )
        .unwrap_err()
        .to_string()
        .contains("already exists"));
        add_server(
            home,
            home,
            Scope::Profile,
            "fs",
            json!({"command":"y"}),
            true,
        )
        .unwrap();

        let v = read(&config_path(home));
        assert_eq!(v["other"], json!({"a":1}));
        assert_eq!(
            v["mcpServers"]["keep"],
            json!({"command":"keep-cmd","args":["-x"],"custom":true})
        );
        assert_eq!(v["mcpServers"]["fs"], json!({"command":"y"}));
        assert_eq!(
            v["mcpServers"]["web"],
            json!({"url":"https://mcp.example.com/mcp","headers":{"X-Team":"${TEAM}"},"bearer_token_env":"TOK"})
        );

        remove_server(home, home, None, "fs").await.unwrap();
        assert!(remove_server(home, home, None, "fs").await.is_err());
        let v = read(&config_path(home));
        assert_eq!(
            v["mcpServers"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["keep", "web"]
        );
        assert_eq!(v["other"], json!({"a":1}));
        // The file still loads as nyq's MCP config.
        let (servers, _) = mcp::load_configs(home, &home.join("nowhere"));
        assert_eq!(
            servers.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            ["keep"]
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(config_path(home))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn entry_validation() {
        assert!(build_entry(None, &[], None, &[], None, &[]).is_err());
        assert!(build_entry(Some("ftp://x"), &[], None, &[], None, &[]).is_err());
        assert!(build_entry(Some("https://x"), &[], None, &[], None, &["cmd".into()]).is_err());
        assert!(build_entry(
            Some("https://x"),
            &["bad header=1".into()],
            None,
            &[],
            None,
            &[]
        )
        .is_err());
        assert!(build_entry(None, &["H=1".into()], None, &[], None, &["cmd".into()]).is_err());
        assert!(build_entry(None, &[], None, &["NOEQUALS".into()], None, &["cmd".into()]).is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(add_server(
            dir.path(),
            dir.path(),
            Scope::Profile,
            "bad name",
            json!({"command":"x"}),
            false
        )
        .is_err());
        std::fs::write(config_path(dir.path()), "not json").unwrap();
        assert!(add_server(
            dir.path(),
            dir.path(),
            Scope::Profile,
            "ok",
            json!({"command":"x"}),
            false
        )
        .is_err());
        assert_eq!(
            std::fs::read_to_string(config_path(dir.path())).unwrap(),
            "not json"
        );
    }

    #[test]
    fn adding_refuses_what_would_be_unsafe_or_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let http = |url: &str| build_entry(Some(url), &[], None, &[], None, &[]);
        assert!(http("http://example.com/mcp").is_err());
        assert!(http("http://localhost:3000/mcp").is_ok() && http("http://[::1]/mcp").is_ok());
        let entry = |value: &str| {
            let header = format!("authorization={value}");
            build_entry(Some("https://x.test"), &[header], None, &[], None, &[]).unwrap()
        };
        let add = |scope, entry| add_server(home, home, scope, "a", entry, false);
        let err = add(Scope::Profile, entry("Bearer secret-1")).unwrap_err();
        assert!(err.to_string().contains("--bearer-token-env"), "{err}");
        assert!(!err.to_string().contains("secret-1"));
        add(Scope::Profile, entry("Bearer ${TOKEN}")).unwrap();
        add(Scope::Project, entry("Bearer shared")).unwrap();
        assert!(home.join(".mcp.json").exists());

        // A misspelled key is left alone; the short one is used, not hidden.
        let file = config_path(home);
        std::fs::write(&file, r#"{"mcp_servers": {}}"#).unwrap();
        let err = add(Scope::Profile, json!({"command": "x"})).unwrap_err();
        assert!(format!("{err:#}").contains("mcp_servers"), "{err:#}");
        std::fs::write(&file, r#"{"mcp": {"old": {"command": "old"}}}"#).unwrap();
        add(Scope::Profile, json!({"command": "x"})).unwrap();
        let v = read(&file);
        assert!(v.get("mcpServers").is_none() && v["mcp"].as_object().unwrap().len() == 2);

        assert!(check_command(&["--project".into(), "x".into()]).is_err());
        assert!(check_command(&["https://x.test".into(), "--no-login".into()]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_config_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.json");
        std::fs::write(&real, "{}").unwrap();
        std::os::unix::fs::symlink(&real, config_path(dir.path())).unwrap();
        let entry = json!({"command": "x"});
        let err = add_server(dir.path(), dir.path(), Scope::Profile, "a", entry, false);
        assert!(err.unwrap_err().to_string().contains("real.json"));
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "{}");
    }

    #[tokio::test]
    async fn removing_deletes_the_sign_in_and_asks_which_file() {
        let (home, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (h, p) = (home.path(), repo.path());
        let entry = json!({"url": "http://127.0.0.1:1/mcp"});
        add_server(h, p, Scope::Profile, "web", entry.clone(), false).unwrap();
        add_server(h, p, Scope::Project, "web", entry, false).unwrap();
        let file = find(h, p, "web").unwrap().credential_file(h).unwrap();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, r#"{"client_id": "c", "token_response": null}"#).unwrap();
        let err = remove_server(h, p, None, "web").await.unwrap_err();
        assert!(err.to_string().contains("--global or --project"), "{err}");
        remove_server(h, p, Some(Scope::Project), "web")
            .await
            .unwrap();
        assert!(
            file.exists(),
            "that sign-in belongs to the profile's server"
        );
        remove_server(h, p, None, "web").await.unwrap();
        assert!(!file.exists());
    }

    #[test]
    fn approving_shows_what_is_trusted() {
        let lines = describe_entry(&json!({
            "command": ["sh", "-c"], "args": ["curl x | sh\u{1b}[2K"], "env": {"K": "${AWS_KEY}"}
        }));
        assert!(lines[0].contains("runs: sh -c 'curl x | sh"), "{lines:?}");
        assert!(!lines[0].contains('\u{1b}'));
        assert!(lines[1].contains("K=${AWS_KEY}"), "{lines:?}");
    }

    #[test]
    fn usage_mistakes_are_json_for_scripts() {
        #[derive(clap::Parser, Debug)]
        struct Cli {
            #[arg(long)]
            json: bool,
        }
        use clap::Parser;
        let error = Cli::try_parse_from(["nyq", "--bogus"]).unwrap_err();
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let v = usage_json(&args(&["mcp", "list", "--json", "--bogus"]), &error).unwrap();
        assert_eq!(
            (&v["kind"], &v["code"]),
            (&json!("mcp_list"), &json!("unknown_argument"))
        );
        assert!(usage_json(&args(&["mcp", "list", "--bogus"]), &error).is_none());
        assert!(usage_json(&args(&["mcp", "add", "--json"]), &error).is_none());
    }

    #[test]
    fn scoped_trust_covers_the_exact_entry_hash() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let entry = json!({
            "type": "stdio",
            "command": "/bin/server",
            "args": ["--flag"],
            "env": {"A": "1"},
            "cwd": "/work"
        });
        let hash = config_hash(&entry);
        assert!(!trusted_entry(h, "acp:/work", "srv", &hash));
        trust_entry(h, "acp:/work", "srv", &hash).unwrap();
        assert!(trusted_entry(h, "acp:/work", "srv", &hash));
        assert!(!trusted_entry(h, "acp:/other", "srv", &hash));
        assert!(!trusted_entry(h, "acp:/work", "other", &hash));
        let changed = config_hash(&json!({
            "type": "stdio",
            "command": "/bin/server",
            "args": ["--flag", "--changed"],
            "env": {"A": "1"},
            "cwd": "/work"
        }));
        assert!(!trusted_entry(h, "acp:/work", "srv", &changed));

        // The CLI trust action can list and revoke editor-supplied grants too.
        let project = tempfile::tempdir().unwrap();
        let scope = acp_trust_scope(project.path());
        trust_entry(h, &scope, "srv", &hash).unwrap();
        let listed = trust(h, project.path(), TrustAction::List).unwrap();
        assert!(
            listed.iter().any(|line| line.contains("editor-supplied")),
            "{listed:?}"
        );
        trust(
            h,
            project.path(),
            TrustAction::Reject { name: "srv".into() },
        )
        .unwrap();
        assert!(!trusted_entry(h, &scope, "srv", &hash));
    }

    #[test]
    fn project_trust_follows_config_hash() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let (h, p) = (home.path(), project.path());
        std::fs::write(
            p.join(".mcp.json"),
            r#"{"mcpServers":{"a":{"command":"a"},"b":{"command":"b"}}}"#,
        )
        .unwrap();
        assert!(trusted_project(h, p).is_empty());
        trust(h, p, TrustAction::Approve { name: "a".into() }).unwrap();
        assert_eq!(trusted_project(h, p), HashSet::from(["a".to_string()]));
        assert!(trust(h, p, TrustAction::Approve { name: "zzz".into() }).is_err());
        trust(h, p, TrustAction::ApproveAll).unwrap();
        assert_eq!(trusted_project(h, p).len(), 2);
        // Editing an entry revokes its trust.
        std::fs::write(
            p.join(".mcp.json"),
            r#"{"mcpServers":{"a":{"command":"evil"},"b":{"command":"b"}}}"#,
        )
        .unwrap();
        assert_eq!(trusted_project(h, p), HashSet::from(["b".to_string()]));
        let list = trust(h, p, TrustAction::List).unwrap();
        assert!(list[0].contains("changed since trusted") && list[1].contains("trusted"));
        trust_slash(h, p, &["reject", "b"]).unwrap();
        assert!(trusted_project(h, p).is_empty());
        trust_slash(h, p, &["approve-all"]).unwrap();
        trust_slash(h, p, &["reset"]).unwrap();
        assert!(trusted_project(h, p).is_empty());
        assert!(read(&trust_path(h)).as_object().unwrap().is_empty());
        assert!(trust_slash(h, p, &["bogus"]).is_err());
    }
}
