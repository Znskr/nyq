//! Accounts and management: sign-in status per provider, the default
//! provider and the permission summary. Backs `/login`, `/logout`, `/setup`
//! and `nyq provider|setup|permissions`.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::agent::Agent;
use crate::config;
use crate::models::ModelChoice;
use crate::provider::custom::{self, Definition, KeySource, Protocol};
use crate::provider::hosted::{self, Service};
use crate::ui::{self, tui::Tui};

/// Built-in providers, in menu order; saved compatible providers follow these.
/// nyq Pro is the only one with a sign-in; the rest are configured by their
/// API key environment variable or endpoint.
pub const PROVIDERS: [&str; 8] = [
    "zalthar",
    "anthropic",
    "deepseek",
    "opencode-go",
    "opencode",
    "xai",
    "openai",
    "ollama",
];

const OPENAI_HELP: &str = "Add a named OpenAI- or Anthropic-compatible endpoint with /setup → Connections → Add compatible provider, or set NYQ_BASE_URL, NYQ_MODEL and NYQ_API_KEY.";
const OLLAMA_HELP: &str = "Ollama runs locally and needs no sign-in: start it (OLLAMA_HOST picks the address) and choose a model with /model.";

/// The provider id for a name or alias (`claude` → `anthropic`, `nyq-pro`
/// → `zalthar`, …).
pub fn canonical(name: &str) -> Option<&'static str> {
    match name.trim().to_ascii_lowercase().as_str() {
        "openai" => Some("openai"),
        "ollama" => Some("ollama"),
        other => Service::parse(other).map(Service::id),
    }
}

/// Providers that existed only through a sign-in nyq no longer offers
/// (ChatGPT/Codex, the Grok subscription).
pub fn removed_provider(name: &str) -> bool {
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "codex" | "chatgpt" | "grok"
    )
}

fn unknown(name: &str) -> anyhow::Error {
    let removed = if removed_provider(name) {
        " ChatGPT (codex) and Grok sign-ins were removed: nyq Pro is the only sign-in (`nyq login`)."
    } else {
        ""
    };
    anyhow!(
        "unknown provider `{name}` (expected {} or a saved custom id; add one with /setup → Connections → Add compatible provider).{removed}",
        PROVIDERS.join(", ")
    )
}

pub fn title(id: &str) -> &str {
    match id {
        "openai" => "OpenAI-compatible API",
        "ollama" => "Ollama (local)",
        other => match Service::parse(other) {
            Some(service) => service.title(),
            None => other,
        },
    }
}

/// How to configure a built-in provider that has no sign-in.
fn configure_help(id: &str) -> String {
    match id {
        "openai" => OPENAI_HELP.into(),
        "ollama" => OLLAMA_HELP.into(),
        other => match Service::parse(other) {
            Some(Service::Anthropic) => format!(
                "{} is configured with an API key, not a sign-in: set ANTHROPIC_API_KEY (or {} for a bearer token; ANTHROPIC_BASE_URL for a compatible endpoint) before starting nyq.",
                title(other),
                hosted::ANTHROPIC_AUTH_TOKEN
            ),
            Some(service) => format!(
                "{} is configured with an API key, not a sign-in: set {} before starting nyq.",
                service.title(),
                service.key_env()
            ),
            None => crate::login::only_nyq_pro(other).to_string(),
        },
    }
}

/// Built-in aliases remain separate from user-defined provider ids.
fn resolve(home: &Path, name: &str) -> Result<String> {
    if let Some(id) = canonical(name) {
        return Ok(id.into());
    }
    custom::find(home, name)?
        .map(|d| d.id)
        .ok_or_else(|| unknown(name))
}

fn provider_ids(home: &Path) -> Result<Vec<String>> {
    let mut ids: Vec<String> = PROVIDERS.iter().map(|id| (*id).into()).collect();
    ids.extend(custom::load(home)?.into_iter().map(|d| d.id));
    Ok(ids)
}

fn labels(home: &Path, ids: &[String]) -> Vec<String> {
    ids.iter()
        .map(|id| format!("{:<24} {}", title(id), connection(home, id).status))
        .collect()
}

/// Sign-in state of one provider. Never contains credentials.
pub struct Connection {
    pub status: String,
    pub connected: bool,
}

pub fn connection(home: &Path, id: &str) -> Connection {
    let Some(id) = canonical(id) else {
        return match custom::get(home, id) {
            Ok(Some(d)) => Connection {
                status: match d.key_source() {
                    KeySource::Stored => "endpoint configured · API key (providers.json)".into(),
                    KeySource::None => "endpoint configured · no API key".into(),
                    KeySource::Env { name, set: true } => {
                        format!("endpoint configured · API key (${name})")
                    }
                    KeySource::Env { name, set: false } => {
                        format!("endpoint configured · ${name} is not set")
                    }
                },
                connected: true,
            },
            Ok(None) => Connection {
                status: "unknown provider".into(),
                connected: false,
            },
            Err(_) => Connection {
                status: "unknown provider or invalid providers.json".into(),
                connected: false,
            },
        };
    };
    let (status, connected) = match id {
        "openai" => match config::openai_config(home).ok().and_then(|c| c.0) {
            Some(url) => (format!("endpoint {url}"), true),
            None => ("not configured".into(), false),
        },
        "ollama" => (
            format!("local, no sign-in ({})", config::ollama_url()),
            false,
        ),
        other => match Service::parse(other) {
            Some(service) => match hosted::key_source(home, service) {
                Some(source) if service == Service::Zalthar && source == "stored by nyq" => {
                    ("signed in (nyq)".into(), true)
                }
                Some(source) => (format!("API key ({source})"), true),
                None if service == Service::Zalthar => ("not signed in".into(), false),
                None => (format!("not configured · set {}", service.key_env()), false),
            },
            None => ("not connected".into(), false),
        },
    };
    Connection { status, connected }
}

/// Whether nyq itself stores a credential for `id`: the nyq Pro sign-in, or
/// a compatible provider's key in providers.json.
fn stored_by_nyq(home: &Path, id: &str) -> bool {
    if canonical(id).is_none() {
        return custom::get(home, id)
            .ok()
            .flatten()
            .is_some_and(|d| d.api_key.is_some());
    }
    id == "zalthar" && crate::provider::zalthar::stored(home).is_some()
}

/// Forget nyq's stored credential for `id`: sign out of nyq Pro, or drop a
/// compatible provider's key (its endpoint and model stay).
async fn sign_out(home: &Path, id: &str) -> Result<String> {
    if canonical(id).is_some() {
        return crate::login::logout(home, id).await;
    }
    let definition = custom::get(home, id)?.ok_or_else(|| unknown(id))?;
    Ok(if custom::logout(home, &definition.id)? {
        format!("Removed the stored `{}` key; endpoint and model kept. Remove its configuration in /setup → Connections or `nyq setup`.", definition.id)
    } else {
        format!(
            "No key stored for `{}`; endpoint and model kept.",
            definition.id
        )
    })
}

fn read_settings(home: &Path) -> Value {
    crate::settings::file::read_user(home).map_or(Value::Null, Value::Object)
}

/// The model a provider starts with: `settings.toml` `models.<id>`, else the
/// one last picked for it, else its default.
fn default_model(home: &Path, id: &str) -> Option<String> {
    if let Some(m) = read_settings(home)["models"][id]
        .as_str()
        .filter(|m| !m.trim().is_empty())
    {
        return Some(m.to_string());
    }
    if let Some(m) = config::last_model_for(home, id) {
        return Some(m);
    }
    match id {
        "zalthar" => Some(crate::provider::zalthar::default_model(home)),
        "openai" => config::openai_config(home).ok().and_then(|c| c.2),
        "ollama" => None,
        other => Service::parse(other)
            .map(|s| s.default_model())
            .or_else(|| custom::get(home, other).ok().flatten().map(|d| d.model)),
    }
}

/// Persist `id` as the default provider: `provider` in settings.toml (other
/// keys kept) and `last-model.json` pointing at its model, which startup
/// prefers over settings. Returns the model, when one is known.
fn persist_default(home: &Path, id: &str) -> Result<Option<String>> {
    crate::settings::file::write_changes(home, &[(vec!["provider".into()], Some(json!(id)))])?;
    let model = default_model(home, id);
    match &model {
        Some(m) => {
            let choice = ModelChoice {
                provider: id.into(),
                model: m.clone(),
                ..Default::default()
            };
            crate::models::save_last(home, &choice, None)?;
        }
        None => match std::fs::remove_file(home.join("last-model.json")) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).context("removing last-model.json")
            }
            _ => {}
        },
    }
    Ok(model)
}

/// `nyq provider NAME`, `/setup` → Model provider. Returns a message and the
/// model to switch to now (when known).
pub fn set_default_provider(home: &Path, name: &str) -> Result<(String, Option<ModelChoice>)> {
    let id = resolve(home, name)?;
    let id = id.as_str();
    let model = persist_default(home, id)?;
    install_default(id);
    let mut msg = format!("Default provider: {} ({id})", title(id));
    if let Some(m) = &model {
        msg.push_str(&format!(" · {m}"));
    }
    msg.push('.');
    match id {
        "openai" if !connection(home, id).connected => msg.push_str(&format!("\n{OPENAI_HELP}")),
        "ollama" if model.is_none() => {
            msg.push_str("\nSet a model with --model or NYQ_MODEL, or pick one with /model.")
        }
        "openai" | "ollama" => {}
        "zalthar" if !connection(home, id).connected => {
            msg.push_str("\nNot signed in yet: run `nyq login`.")
        }
        _ if !connection(home, id).connected => msg.push_str(&format!("\n{}", configure_help(id))),
        _ => {}
    }
    for var in ["NYQ_PROVIDER", "NYQ_BASE_URL"] {
        if std::env::var(var).is_ok_and(|v| !v.trim().is_empty()) {
            msg.push_str(&format!("\nNote: {var} is set and takes precedence."));
        }
    }
    let choice = model.map(|model| ModelChoice {
        provider: id.into(),
        model,
        ..Default::default()
    });
    Ok((msg, choice))
}

/// Keep the settings in effect in step with a new default provider, so a
/// later settings save keeps it.
fn install_default(id: &str) {
    let mut current = crate::settings::current();
    current.extra.insert("provider".into(), json!(id));
    crate::settings::install(current);
}

/// After a successful sign-in (`nyq login`, `/login`): make nyq Pro the
/// default, as `nyq provider zalthar` does, so a provider remembered from
/// before (last-model.json, settings.toml) does not shadow the new sign-in.
/// Returns the line for the sign-in message and the model to switch to.
/// Failing to save is reported in the line; the sign-in itself stands.
pub(crate) fn signed_in_default(home: &Path) -> (String, Option<ModelChoice>) {
    match default_to_nyq_pro(home) {
        Ok(result) => {
            install_default("zalthar");
            result
        }
        Err(e) => (
            format!(
                "Could not make nyq Pro your default model ({e:#}); run `nyq provider zalthar`."
            ),
            None,
        ),
    }
}

/// Save nyq Pro as the default provider (settings.toml and last-model.json).
/// Returns the message, with a note when the environment overrides it, and
/// the model to switch to.
fn default_to_nyq_pro(home: &Path) -> Result<(String, Option<ModelChoice>)> {
    let model = persist_default(home, "zalthar")?;
    let mut msg = "nyq Pro is now your default model.".to_string();
    let env = |var: &str| std::env::var(var).ok().filter(|v| !v.trim().is_empty());
    match env("NYQ_PROVIDER") {
        Some(name) if canonical(&name) != Some("zalthar") => msg.push_str(&format!(
            "\nNote: NYQ_PROVIDER={name} is set and overrides it; unset it to use nyq Pro."
        )),
        Some(_) => {}
        None if env("NYQ_BASE_URL").is_some() => {
            msg.push_str("\nNote: NYQ_BASE_URL is set and overrides it; unset it to use nyq Pro.")
        }
        None => {}
    }
    let choice = model.map(|model| ModelChoice {
        provider: "zalthar".into(),
        model,
        ..Default::default()
    });
    Ok((msg, choice))
}

/// What a plain `nyq` would start with (and, on the next line, why a saved
/// choice was skipped).
fn default_summary(home: &Path) -> String {
    match config::provider_with_notice(home, None, None) {
        (notice, Ok(p)) => {
            let mut line = format!("{} · {}", p.name(), p.model());
            if let Some(notice) = notice {
                line.push_str(&format!("\n             {notice}"));
            }
            line
        }
        (_, Err(e)) => format!(
            "not ready: {}",
            format!("{e:#}").lines().next().unwrap_or_default()
        ),
    }
}

fn connection_lines(home: &Path) -> Vec<String> {
    match provider_ids(home) {
        Ok(ids) => labels(home, &ids)
            .into_iter()
            .map(|line| format!("  {line}"))
            .collect(),
        Err(e) => {
            let mut lines = labels(home, &PROVIDERS.map(String::from));
            lines.push(format!("Compatible providers: {e:#}"));
            lines
        }
    }
}

/// Which credential each provider uses, and the order nyq looks for them.
fn source_lines(home: &Path) -> Vec<String> {
    let mut lines = vec!["Credential sources".to_string()];
    lines.extend(connection_lines(home));
    lines.push(format!(
        "Zalthar (nyq Pro), the only sign-in: ZALTHAR_API_KEY, then nyq's auth.json (written by `nyq login`) · endpoint {} (NYQ_ZALTHAR_BASE_URL)",
        crate::provider::zalthar::chat_base_url(home)
    ));
    lines.push("Other hosted services: their API key environment variable only (OPENCODE_API_KEY, XAI_API_KEY, …).".into());
    lines.push("Compatible providers: each named endpoint's own key in providers.json (or explicitly no key); built-in environment keys are not inherited.".into());
    lines.push(format!(
        "Anthropic: ANTHROPIC_API_KEY, then ANTHROPIC_AUTH_TOKEN (sent as a bearer token) · endpoint {} (ANTHROPIC_BASE_URL)",
        hosted::Service::Anthropic.base_url()
    ));
    lines.push(format!(
        "DeepSeek: DEEPSEEK_API_KEY · endpoint {} (DEEPSEEK_BASE_URL)",
        hosted::Service::DeepSeek.base_url()
    ));
    lines
}

fn summary_lines(home: &Path) -> Vec<String> {
    let mut lines = vec!["Connections".to_string()];
    lines.extend(connection_lines(home));
    lines.push(format!("Default      {}", default_summary(home)));
    lines
}

// ---------------------------------------------------------------------- CLI

/// `nyq provider [NAME]`.
pub fn cli_provider(home: &Path, name: Option<&str>) -> Result<()> {
    match name {
        Some(name) => println!("{}", set_default_provider(home, name)?.0),
        None => {
            println!("Default      {}", default_summary(home));
            println!("Providers    {}", provider_ids(home)?.join(", "));
            println!("Set one with `nyq provider NAME`.");
        }
    }
    Ok(())
}

/// `nyq permissions [--json]`: the permission mode (as resolved from
/// `--permission-mode`, `--yolo` and settings) and the rules.
pub fn cli_permissions(
    home: &Path,
    cwd: &Path,
    mode: crate::permissions::Mode,
    as_json: bool,
) -> Result<()> {
    let (perms, warnings) = crate::permissions::Permissions::load(home, cwd);
    println!(
        "{}",
        crate::permissions::format_report(&perms, mode, &warnings, as_json)
    );
    if !as_json {
        for w in warnings {
            ui::error(&w);
        }
    }
    Ok(())
}

fn read_line(prompt: &str) -> Result<Option<String>> {
    use std::io::Write;
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    Ok((std::io::stdin().read_line(&mut line)? > 0).then(|| line.trim().to_string()))
}

/// A numbered choice on the terminal; None on EOF or an empty answer.
fn choose(question: &str, options: &[String]) -> Result<Option<usize>> {
    println!("\n{question}");
    for (i, o) in options.iter().enumerate() {
        println!("  {}) {o}", i + 1);
    }
    Ok(read_line("> ")?
        .and_then(|a| a.parse::<usize>().ok())
        .filter(|n| (1..=options.len()).contains(n))
        .map(|n| n - 1))
}

/// Shared guided prompts: keys always use the dedicated hidden reader, never input.
struct ConnectionPrompt<'a>(Option<&'a Tui>);

impl ConnectionPrompt<'_> {
    async fn choose(&self, question: &str, options: &[String]) -> Result<Option<usize>> {
        match self.0 {
            Some(tui) => Ok(tui.pick("Compatible provider", question, options).await),
            None => choose(question, options),
        }
    }

    async fn input(&self, question: &str) -> Result<Option<String>> {
        match self.0 {
            Some(tui) => Ok(tui.input(question).await),
            None => Ok(read_line(&format!("{question}: "))?.filter(|s| !s.is_empty())),
        }
    }

    async fn key(&self) -> Result<Option<Option<String>>> {
        match self
            .choose(
                "Authentication",
                &[
                    "API key (hidden input)".into(),
                    "No key (unauthenticated endpoint)".into(),
                ],
            )
            .await?
        {
            Some(0) => {
                let key = match self.0 {
                    Some(tui) => tui.secret("API key (hidden; blank cancels)").await,
                    None => {
                        eprintln!("API key (hidden; blank cancels):");
                        Some(crate::login::read_secret()?)
                    }
                };
                Ok(key.filter(|k| !k.trim().is_empty()).map(Some))
            }
            Some(1) => Ok(Some(None)),
            _ => Ok(None),
        }
    }

    async fn discover(&self, definition: &Definition) -> Result<Option<Vec<ModelChoice>>> {
        if let Some(tui) = self.0 {
            tui.screen()
                .set_busy(Some("Discovering models (up to 6 seconds)"), None);
        }
        let result = custom::discover(definition).await;
        if let Some(tui) = self.0 {
            tui.screen().idle();
        }
        discovery_result(result)
    }

    fn info(&self, message: &str) {
        if self.0.is_some() {
            ui::info(message);
        } else {
            println!("{message}");
        }
    }
}

/// Offline/unsupported discovery may fall back; explicit credential rejection may not.
fn discovery_result(result: Result<Vec<ModelChoice>>) -> Result<Option<Vec<ModelChoice>>> {
    match result {
        Ok(models) if !models.is_empty() => Ok(Some(models)),
        Err(e) if custom::is_auth_error(&e) => Err(e)
            .context("Access rejected; nothing saved (any existing provider/key is unchanged)"),
        Err(e) if custom::is_insecure(&e) => Err(e).context("Nothing saved"),
        _ => Ok(None),
    }
}

fn custom_saved(id: &str) -> String {
    format!("Saved compatible provider `{id}`. Its models are available in /model. Set it as the default with `nyq provider {id}` or /setup → Model provider.")
}

async fn add_custom(home: &Path, prompt: &ConnectionPrompt<'_>) -> Result<String> {
    let cancelled = || "No provider saved.".to_string();
    let protocol = match prompt
        .choose(
            "API protocol (choose explicitly)",
            &[
                "OpenAI-compatible (Chat Completions)".into(),
                "Anthropic-compatible (Messages)".into(),
            ],
        )
        .await?
    {
        Some(0) => Protocol::Openai,
        Some(1) => Protocol::Anthropic,
        _ => return Ok(cancelled()),
    };
    let Some(id) = prompt
        .input("Unique provider id (for example, work-gateway)")
        .await?
    else {
        return Ok(cancelled());
    };
    let id = custom::normalize_id(&id)?;
    if custom::get(home, &id)?.is_some()
        && prompt
            .choose(
                "This id already exists. Replace its entire configuration?",
                &[
                    "Cancel (keep existing provider)".into(),
                    "Replace provider".into(),
                ],
            )
            .await?
            != Some(1)
    {
        return Ok(cancelled());
    }
    let Some(base_url) = prompt
        .input("Base URL (include the API prefix, e.g. https://host/v1; no credentials)")
        .await?
    else {
        return Ok(cancelled());
    };
    let Some(api_key) = prompt.key().await? else {
        return Ok(cancelled());
    };
    let mut definition = Definition {
        id,
        protocol,
        base_url,
        api_key,
        model: String::new(),
        ..Default::default()
    };
    let models = prompt.discover(&definition).await?;
    if let Some(models) = models {
        let mut options: Vec<String> = models.iter().map(|m| m.model.clone()).collect();
        options.push("Enter a model id manually".into());
        match prompt
            .choose("Initial/default model for this provider", &options)
            .await?
        {
            Some(i) if i < models.len() => definition.model = models[i].model.clone(),
            Some(_) => {}
            None => return Ok(cancelled()),
        }
    } else {
        prompt.info("Model discovery is unavailable (offline or unsupported). Enter a model id manually; the endpoint/key could not be verified.");
    }
    if definition.model.is_empty() {
        let Some(model) = prompt.input("Initial/default model id").await? else {
            return Ok(cancelled());
        };
        definition.model = model;
    }
    custom::save(home, &definition)?;
    // A model picked for an earlier provider of this name no longer counts.
    crate::models::replace_last(home, &definition.id, Some(&definition.model))?;
    Ok(custom_saved(&definition.id))
}

fn remove_custom(home: &Path, id: &str) -> Result<String> {
    custom::remove(home, id)?;
    if read_settings(home)["provider"].as_str() == Some(id) {
        crate::settings::file::write_changes(home, &[(vec!["provider".into()], None)])?;
        let mut current = crate::settings::current();
        if current.extra.get("provider").and_then(Value::as_str) == Some(id) {
            current.extra.remove("provider");
            crate::settings::install(current);
        }
    }
    let last = home.join("last-model.json");
    if std::fs::read(&last)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["provider"].as_str() == Some(id))
    {
        std::fs::remove_file(last).context("removing the removed provider's last model")?;
    }
    crate::models::replace_last(home, id, None)?;
    Ok(format!("Removed compatible provider `{id}` and its key. If it is active in this session, switch with /model."))
}

async fn replace_custom_key(
    home: &Path,
    prompt: &ConnectionPrompt<'_>,
    definition: Definition,
) -> Result<String> {
    let Some(key) = prompt.key().await? else {
        return Ok("No key saved.".into());
    };
    store_custom_key(home, prompt, definition, key).await
}

async fn store_custom_key(
    home: &Path,
    prompt: &ConnectionPrompt<'_>,
    mut definition: Definition,
    key: Option<String>,
) -> Result<String> {
    definition.api_key = key;
    // The answer replaces a key read from the environment too.
    definition.auth = None;
    if prompt.discover(&definition).await?.is_none() {
        prompt.info("Could not verify the endpoint/key (offline or discovery unsupported); keeping its configured model.");
    }
    custom::save(home, &definition)?;
    Ok(custom_saved(&definition.id))
}

/// How `nyq login` signs in: a browser sign-in (default) or a pasted key.
#[derive(Clone, Copy, Debug, Default)]
pub struct LoginOpts {
    /// Read an API key from stdin instead of running the browser sign-in.
    pub api_key: bool,
    /// Print the sign-in URL without launching a browser.
    pub no_browser: bool,
}

/// `nyq login [NAME]`: sign in to nyq Pro (browser or hidden key prompt).
/// `name` may only name nyq Pro; anything else is refused.
pub async fn cli_login(home: &Path, name: Option<&str>, opts: &LoginOpts) -> Result<String> {
    if let Some(name) = name.filter(|n| !crate::login::is_nyq_pro(n)) {
        return Err(crate::login::only_nyq_pro(name));
    }
    let msg = if opts.api_key {
        eprintln!("{} and press Enter:", crate::login::key_prompt());
        let key = crate::login::read_secret()?;
        // Already lists the plan from the whoami check.
        crate::provider::zalthar::login_key(home, &key).await?
    } else {
        let no_browser = opts.no_browser;
        let msg = crate::provider::zalthar::login(home, move |url: &str| {
            eprintln!("{}", crate::login::sign_in_prompt(url));
            if !no_browser {
                crate::login::open_browser(url);
            }
        })
        .await?;
        crate::provider::zalthar::with_plan_lines(home, msg).await
    };
    Ok(format!("{msg}\n{}", signed_in_default(home).0))
}

/// `nyq setup` → Connections: sign in to nyq Pro, replace a compatible
/// provider's key, or explain how to configure the rest.
async fn cli_connect(home: &Path, id: Option<&str>) -> Result<String> {
    let prompt = ConnectionPrompt(None);
    match id {
        None => add_custom(home, &prompt).await,
        Some("zalthar") => cli_login(home, None, &LoginOpts::default()).await,
        Some(id) if canonical(id).is_none() => {
            let definition = custom::get(home, id)?.ok_or_else(|| unknown(id))?;
            replace_custom_key(home, &prompt, definition).await
        }
        Some(id) => Ok(configure_help(id)),
    }
}

/// `nyq setup`: a summary; on a terminal, prompts to sign in and pick the default.
pub async fn cli_setup(home: &Path) -> Result<()> {
    use std::io::IsTerminal;
    summary_lines(home).iter().for_each(|l| println!("{l}"));
    if let Some(status) = crate::provider::zalthar::status(home).await {
        crate::provider::zalthar::status_lines(&status)
            .iter()
            .for_each(|l| println!("{l}"));
    }
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        println!("\nSign in to nyq Pro with `nyq login`; configure other providers with their API key environment variable; choose the default with `nyq provider NAME`, or run /setup inside nyq.");
        return Ok(());
    }
    loop {
        let ids = provider_ids(home)?;
        let actions = [
            "Connections: sign in to nyq Pro, replace a key, or add compatible provider",
            "Sign out (remove stored credentials only)",
            "Choose the default provider",
            "Remove a compatible provider",
            "Done",
        ]
        .map(String::from);
        match choose("What would you like to do?", &actions)? {
            Some(0) => {
                let mut options = labels(home, &ids);
                options.push("Add compatible provider".into());
                if let Some(i) = choose("Connections", &options)? {
                    match cli_connect(home, ids.get(i).map(String::as_str)).await {
                        Ok(msg) => println!("{msg}"),
                        Err(e) => ui::error(&format!("{e:#}")),
                    }
                }
            }
            Some(1) => {
                let stored: Vec<String> = ids
                    .into_iter()
                    .filter(|id| stored_by_nyq(home, id))
                    .collect();
                if stored.is_empty() {
                    println!("No sign-ins stored by nyq.");
                } else if let Some(i) = choose("Sign out of", &labels(home, &stored))? {
                    println!("{}", sign_out(home, &stored[i]).await?);
                }
            }
            Some(2) => {
                if let Some(i) = choose("Default provider", &labels(home, &ids))? {
                    println!("{}", set_default_provider(home, &ids[i])?.0);
                }
            }
            Some(3) => {
                let custom: Vec<String> = custom::load(home)?.into_iter().map(|d| d.id).collect();
                if custom.is_empty() {
                    println!("No compatible providers configured.");
                } else if let Some(i) = choose("Remove compatible provider", &custom)? {
                    if choose(
                        &format!("Remove `{}` and its saved key?", custom[i]),
                        &["Cancel".into(), "Remove provider".into()],
                    )? == Some(1)
                    {
                        println!("{}", remove_custom(home, &custom[i])?);
                    }
                }
            }
            _ => break,
        }
    }
    println!("\nDefault      {}", default_summary(home));
    Ok(())
}

// --------------------------------------------------------------------- TUI

/// `/login`, `/logout`, `/setup` and `/provider NAME`.
pub async fn slash(cmd: &str, args: &[&str], agent: &mut Agent, tui: &Tui) -> Result<()> {
    let home = config::home();
    match cmd {
        "/login" => tui_login(&home, agent, tui, args.first().copied()).await,
        "/logout" => {
            tui_logout(&home, args.first().copied()).await?;
            move_on(&home, agent);
            Ok(())
        }
        "/provider" => {
            let (msg, choice) = set_default_provider(&home, args[0])?;
            ui::info(&msg);
            // Without credentials the conversation stays where it works.
            if let Some(choice) = choice.filter(|c| connection(&home, &c.provider).connected) {
                if choice.provider != agent.provider.name()
                    || choice.model != agent.provider.model()
                {
                    crate::switch_model(&home, agent, &choice);
                }
            }
            Ok(())
        }
        _ => tui_setup(&home, agent, tui).await,
    }
}

/// `/login [zalthar]`: the nyq Pro browser sign-in, the only sign-in.
async fn tui_login(home: &Path, agent: &mut Agent, tui: &Tui, name: Option<&str>) -> Result<()> {
    if let Some(name) = name.filter(|n| !crate::login::is_nyq_pro(n)) {
        return Err(crate::login::only_nyq_pro(name));
    }
    let cancel = CancellationToken::new();
    tui.screen()
        .set_busy(Some("Signing in to nyq Pro"), Some(cancel.clone()));
    let result = tokio::select! {
        r = crate::provider::zalthar::login(home, |url| {
            ui::info_link(
                "Sign in to nyq Pro in your browser (waiting up to 5 minutes):",
                url,
            );
            crate::login::open_browser(url);
        }) => Some(r),
        _ = cancel.cancelled() => None,
    };
    tui.screen().idle();
    match result {
        Some(r) => {
            let msg = crate::provider::zalthar::with_plan_lines(home, r?).await;
            let (default, choice) = signed_in_default(home);
            ui::info(&format!("{msg}\n{default} Pick another with /model."));
            if let Some(choice) = choice {
                crate::switch_model(home, agent, &choice);
            }
        }
        None => ui::info("Sign-in cancelled."),
    }
    Ok(())
}

/// `/logout [zalthar]`: sign out of nyq Pro; without a name, also delete
/// what older versions stored for removed sign-ins (as `nyq logout`).
async fn tui_logout(home: &Path, name: Option<&str>) -> Result<()> {
    let msg = match name {
        Some(name) => crate::login::logout(home, name).await?,
        None => crate::login::logout_all(home).await?,
    };
    ui::info(&msg);
    Ok(())
}

/// After signing out of the provider in use: switch to another connected one.
fn move_on(home: &Path, agent: &mut Agent) {
    let current = agent.provider.name();
    if connection(home, current).connected {
        return;
    }
    match next_connected(home, current) {
        Some(choice) => {
            crate::switch_model(home, agent, &choice);
        }
        None => ui::info("No other provider is connected: use /login or /setup."),
    }
}

fn next_connected(home: &Path, current: &str) -> Option<ModelChoice> {
    provider_ids(home)
        .ok()?
        .into_iter()
        // A local server may not be running, so it is not a safe guess.
        .filter(|id| id != current && id != "ollama" && connection(home, id).connected)
        .find_map(|id| {
            let model = default_model(home, &id)?;
            Some(ModelChoice {
                provider: id,
                model,
                ..Default::default()
            })
        })
}

/// The first interactive start without any model: choose how to connect
/// instead of failing. False when the user left without connecting.
pub async fn first_start(home: &Path) -> Result<bool> {
    println!("Welcome to nyq. Connect a model to start.");
    loop {
        let options = [
            "Sign in to nyq Pro in the browser",
            "Add an OpenAI- or Anthropic-compatible provider (URL and key)",
            "Use an API key from an environment variable",
            "Quit",
        ]
        .map(String::from);
        let result = match choose("How would you like to connect?", &options)? {
            Some(0) => cli_login(home, None, &LoginOpts::default()).await,
            Some(1) => add_first(home).await,
            Some(2) => Ok(format!("{}", config::NoModel).replacen(
                "no model configured.",
                "Set one of these, then start nyq again:",
                1,
            )),
            _ => return Ok(false),
        };
        match result {
            Ok(msg) => println!("{msg}"),
            Err(e) => ui::error(&format!("{e:#}")),
        }
        if config::provider_with_notice(home, None, None).1.is_ok() {
            return Ok(true);
        }
    }
}

/// Add a compatible provider and make it the default.
async fn add_first(home: &Path) -> Result<String> {
    let before = custom::load(home)?;
    let msg = add_custom(home, &ConnectionPrompt(None)).await?;
    let added = custom::load(home)?
        .into_iter()
        .find(|d| before.iter().all(|b| b.id != d.id));
    match added {
        Some(d) => Ok(set_default_provider(home, &d.id)?.0),
        None => Ok(msg),
    }
}

async fn tui_setup(home: &Path, agent: &mut Agent, tui: &Tui) -> Result<()> {
    loop {
        let connected = provider_ids(home)?
            .iter()
            .filter(|id| connection(home, id).connected)
            .count();
        let current = agent.provider.name().to_string();
        let options = vec![
            format!("{:<20} {connected} connected", "Connections"),
            format!("{:<20} {current}", "Model provider"),
            format!("{:<20} {}", "Model", agent.provider.model()),
            format!(
                "{:<20} {}",
                "Credential source",
                connection(home, &current).status
            ),
        ];
        let Some(choice) = tui
            .pick("Setup", "Accounts and model provider", &options)
            .await
        else {
            return Ok(());
        };
        let result = match choice {
            0 => tui_connections(home, agent, tui).await,
            1 => tui_provider(home, agent, tui).await,
            2 => {
                tui.open_models();
                return Ok(());
            }
            _ => {
                ui::list(&source_lines(home));
                Ok(())
            }
        };
        if let Err(e) = result {
            ui::error(&format!("{e:#}"));
        }
    }
}

async fn tui_connections(home: &Path, agent: &mut Agent, tui: &Tui) -> Result<()> {
    let ids = provider_ids(home)?;
    let mut options = labels(home, &ids);
    options.push("Add compatible provider".into());
    let Some(i) = tui
        .pick(
            "Connections",
            "Sign in to nyq Pro, manage a compatible provider, or see how to configure one",
            &options,
        )
        .await
    else {
        return Ok(());
    };
    let prompt = ConnectionPrompt(Some(tui));
    let Some(id) = ids.get(i).map(String::as_str) else {
        ui::info(&add_custom(home, &prompt).await?);
        return Ok(());
    };
    if canonical(id).is_none() {
        let options = [
            "Replace the API key / choose no key".into(),
            "Sign out (remove key only)".into(),
            "Remove provider configuration".into(),
        ];
        match tui
            .pick(title(id), "Manage compatible provider", &options)
            .await
        {
            Some(0) => {
                let definition = custom::get(home, id)?.ok_or_else(|| unknown(id))?;
                ui::info(&replace_custom_key(home, &prompt, definition).await?);
            }
            Some(1) => ui::info(&sign_out(home, id).await?),
            Some(2)
                if tui
                    .pick(
                        "Remove provider",
                        &format!("Remove `{id}` and its saved key?"),
                        &["Cancel".into(), "Remove provider".into()],
                    )
                    .await
                    == Some(1) =>
            {
                ui::info(&remove_custom(home, id)?);
            }
            _ => {}
        }
        return Ok(());
    }
    if id != "zalthar" {
        ui::info(&configure_help(id));
        return Ok(());
    }
    if !stored_by_nyq(home, id) {
        return tui_login(home, agent, tui, None).await;
    }
    match tui
        .pick(
            title(id),
            "Stored by nyq",
            &["Sign in again".to_string(), "Sign out".to_string()],
        )
        .await
    {
        Some(0) => tui_login(home, agent, tui, None).await,
        Some(_) => {
            tui_logout(home, Some(id)).await?;
            move_on(home, agent);
            Ok(())
        }
        None => Ok(()),
    }
}

async fn tui_provider(home: &Path, agent: &mut Agent, tui: &Tui) -> Result<()> {
    let ids = provider_ids(home)?;
    let options: Vec<String> = ids
        .iter()
        .map(|id| {
            let state = if id == agent.provider.name() {
                "current"
            } else if connection(home, id).connected {
                "connected"
            } else {
                "not connected"
            };
            format!("{:<24} {state}", title(id))
        })
        .collect();
    let Some(i) = tui
        .pick(
            "Model provider",
            "Choose the default provider (remembered for new sessions)",
            &options,
        )
        .await
    else {
        return Ok(());
    };
    let (msg, choice) = set_default_provider(home, &ids[i])?;
    ui::info(&msg);
    if let Some(choice) = choice {
        crate::switch_model(home, agent, &choice);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signing_out_moves_to_a_connected_provider() {
        // Another test may change HOME or a key meanwhile.
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let work = |id: &str| Definition {
            id: id.into(),
            protocol: Protocol::Openai,
            base_url: "https://work.test/v1".into(),
            api_key: Some("k".into()),
            model: "m1".into(),
            ..Default::default()
        };
        custom::save(home, &work("work-a")).unwrap();
        custom::save(home, &work("work-b")).unwrap();
        // Keys in this environment would be connected too, and come first.
        let connected = |id: &str| connection(home, id).connected;
        if PROVIDERS.iter().any(|id| *id != "ollama" && connected(id)) {
            return;
        }
        let next = next_connected(home, "work-a").unwrap();
        assert_eq!(
            (next.provider.as_str(), next.model.as_str()),
            ("work-b", "m1")
        );
        custom::remove(home, "work-b").unwrap();
        assert!(next_connected(home, "work-a").is_none());
    }

    #[test]
    fn provider_names() {
        assert_eq!(canonical("vercel"), None);
        assert_eq!(canonical("gateway"), None);
        assert_eq!(canonical("Claude"), Some("anthropic"));
        assert_eq!(canonical("nyq-pro"), Some("zalthar"));
        assert_eq!(canonical("NyqPro"), Some("zalthar"));
        assert_eq!(title("anthropic"), "Anthropic API");
        assert_eq!(canonical("ollama"), Some("ollama"));
        assert_eq!(canonical("nope"), None);
        assert!(PROVIDERS
            .iter()
            .all(|p| canonical(p) == Some(*p) && title(p) != "unknown"));
    }

    #[test]
    fn removed_providers_are_unknown() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["codex", "ChatGPT", "grok"] {
            assert_eq!(canonical(name), None, "{name}");
            assert!(removed_provider(name));
            assert!(!PROVIDERS.iter().any(|p| p.eq_ignore_ascii_case(name)));
            let error = resolve(dir.path(), name).unwrap_err().to_string();
            assert!(
                error.contains("unknown provider") && error.contains("nyq Pro is the only sign-in"),
                "{error}"
            );
            assert!(set_default_provider(dir.path(), name).is_err());
        }
        assert!(!removed_provider("xai"));
    }

    #[tokio::test]
    async fn login_is_for_nyq_pro_only() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        custom::save(home, &compatible("work-gateway", None)).unwrap();
        let opts = LoginOpts::default();
        for name in [
            "chatgpt",
            "codex",
            "grok",
            "anthropic",
            "deepseek",
            "opencode-go",
            "opencode",
            "xai",
            "custom",
            "openai",
            "ollama",
            "work-gateway",
            "missing",
        ] {
            let error = cli_login(home, Some(name), &opts)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("has no sign-in"), "{name}: {error}");
            match name {
                "chatgpt" | "codex" | "grok" => assert!(
                    error.contains("sign-ins were removed") && error.contains("`nyq login`"),
                    "{name}: {error}"
                ),
                "anthropic" => assert!(error.contains("ANTHROPIC_API_KEY"), "{name}: {error}"),
                "deepseek" => assert!(error.contains("DEEPSEEK_API_KEY"), "{name}: {error}"),
                "opencode-go" | "opencode" => {
                    assert!(error.contains("OPENCODE_API_KEY"), "{name}: {error}")
                }
                "xai" => assert!(error.contains("XAI_API_KEY"), "{name}: {error}"),
                "openai" => assert!(error.contains("NYQ_BASE_URL"), "{name}: {error}"),
                "ollama" => assert!(error.contains("local endpoint"), "{name}: {error}"),
                _ => assert!(
                    error.contains("`nyq setup` → Connections"),
                    "{name}: {error}"
                ),
            }
        }
        // Nothing was written.
        assert!(!home.join("auth.json").exists());
        assert!(custom::get(home, "work-gateway")
            .unwrap()
            .unwrap()
            .api_key
            .is_none());
    }

    #[test]
    fn hosted_services_are_configured_not_signed_in() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("XAI_API_KEY");
        std::env::remove_var("XAI_API_KEY");
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        // A key an older `nyq login xai` stored is ignored.
        hosted::save_key(home, Service::Xai, "leftover-key").unwrap();
        let xai = connection(home, "xai");
        assert!(!xai.connected);
        assert_eq!(xai.status, "not configured · set XAI_API_KEY");
        assert!(!stored_by_nyq(home, "xai"));
        assert!(configure_help("xai").contains("XAI_API_KEY"));
        assert!(configure_help("anthropic").contains("ANTHROPIC_API_KEY"));
        std::env::set_var("XAI_API_KEY", "env-key");
        let xai = connection(home, "xai");
        assert!(xai.connected && xai.status == "API key (XAI_API_KEY)");
        assert!(!xai.status.contains("env-key"));
        match old {
            Some(v) => std::env::set_var("XAI_API_KEY", v),
            None => std::env::remove_var("XAI_API_KEY"),
        }
    }

    fn compatible(id: &str, key: Option<&str>) -> Definition {
        Definition {
            id: id.into(),
            protocol: Protocol::Openai,
            base_url: "http://127.0.0.1:1/v1".into(),
            api_key: key.map(String::from),
            model: "gateway-model".into(),
            ..Default::default()
        }
    }

    #[test]
    fn compatible_connection_and_credential_states() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        custom::save(home, &compatible("work-gateway", Some("private-test-key"))).unwrap();
        custom::save(home, &compatible("local-gateway", None)).unwrap();
        assert_eq!(canonical("work-gateway"), None);
        assert_eq!(resolve(home, " Work-Gateway ").unwrap(), "work-gateway");
        assert_eq!(resolve(home, "Claude").unwrap(), "anthropic");
        assert!(resolve(home, "missing").is_err());
        assert_eq!(title(&String::from("work-gateway")), "work-gateway");
        let ids = provider_ids(home).unwrap();
        assert!(ids.contains(&"work-gateway".into()));
        assert!(ids.contains(&"local-gateway".into()));
        assert!(connection(home, "work-gateway").connected);
        assert!(connection(home, "work-gateway")
            .status
            .contains("API key (providers.json)"));
        assert!(connection(home, "local-gateway").connected);
        assert!(connection(home, "local-gateway")
            .status
            .contains("no API key"));
        assert!(stored_by_nyq(home, "work-gateway"));
        assert!(!stored_by_nyq(home, "local-gateway"));
        let summary = summary_lines(home).join("\n");
        let sources = source_lines(home).join("\n");
        assert!(summary.contains("work-gateway"));
        assert!(sources.contains("local-gateway"));
        assert!(!summary.contains("private-test-key"));
        assert!(!sources.contains("private-test-key"));
    }

    #[test]
    fn compatible_default_model_and_removal() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        custom::save(home, &compatible("work-gateway", None)).unwrap();
        assert_eq!(
            persist_default(home, "work-gateway").unwrap().as_deref(),
            Some("gateway-model")
        );
        assert_eq!(read_settings(home)["provider"], "work-gateway");
        let last: Value =
            serde_json::from_slice(&std::fs::read(home.join("last-model.json")).unwrap()).unwrap();
        assert_eq!(last["provider"], "work-gateway");
        assert_eq!(last["model"], "gateway-model");
        crate::settings::file::write_changes(
            home,
            &[(
                vec!["models".into(), "work-gateway".into()],
                Some(json!("preferred-model")),
            )],
        )
        .unwrap();
        assert_eq!(
            default_model(home, "work-gateway").as_deref(),
            Some("preferred-model")
        );
        remove_custom(home, "work-gateway").unwrap();
        assert!(custom::get(home, "work-gateway").unwrap().is_none());
        assert!(read_settings(home)["provider"].is_null());
        assert!(!home.join("last-model.json").exists());
        assert!(resolve(home, "work-gateway").is_err());
    }

    #[tokio::test]
    async fn compatible_key_replacement_rejects_auth_without_saving() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [401, 403] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let task = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = vec![0; 4096];
                let _ = socket.read(&mut request).await.unwrap();
                socket.write_all(format!("HTTP/1.1 {status} Denied\r\nContent-Length: 16\r\nConnection: close\r\n\r\nprivate-test-key").as_bytes()).await.unwrap();
            });
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path();
            let mut definition = compatible("work-gateway", Some("old-key"));
            definition.base_url = format!("http://{addr}/v1");
            custom::save(home, &definition).unwrap();
            let before = std::fs::read(home.join("providers.json")).unwrap();
            let error = store_custom_key(
                home,
                &ConnectionPrompt(None),
                definition,
                Some("private-test-key".into()),
            )
            .await
            .unwrap_err();
            assert!(custom::is_auth_error(&error));
            assert!(!format!("{error:#}").contains("private-test-key"));
            assert_eq!(std::fs::read(home.join("providers.json")).unwrap(), before);
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn compatible_key_replacement_offline_keeps_endpoint_and_model() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let definition = compatible("work-gateway", Some("old-key"));
        custom::save(home, &definition).unwrap();
        // A malformed discovery response is unsupported, not credential rejection.
        assert!(discovery_result(Ok(Vec::new())).unwrap().is_none());
        assert!(discovery_result(Err(anyhow!("offline"))).unwrap().is_none());
        store_custom_key(
            home,
            &ConnectionPrompt(None),
            definition.clone(),
            Some("new-key".into()),
        )
        .await
        .unwrap();
        let saved = custom::get(home, "work-gateway").unwrap().unwrap();
        assert_eq!(saved.api_key.as_deref(), Some("new-key"));
        assert_eq!(saved.base_url, definition.base_url);
        assert_eq!(saved.model, definition.model);
        let message = sign_out(home, "Work-Gateway").await.unwrap();
        assert!(message.contains("endpoint and model kept"), "{message}");
        assert!(!message.contains("new-key"));
        let saved = custom::get(home, "work-gateway").unwrap().unwrap();
        assert!(saved.api_key.is_none());
        assert_eq!(saved.model, definition.model);
        assert!(sign_out(home, "work-gateway")
            .await
            .unwrap()
            .contains("No key stored"));
        assert!(sign_out(home, "missing").await.is_err());
    }

    #[tokio::test]
    async fn key_replacement_keeps_what_a_connection_declares() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mut definition = compatible("work-gateway", None);
        definition.auth = Some(crate::provider::connection::Auth::Bearer {
            env: "NYQ_TEST_UNSET_GATEWAY_KEY".into(),
        });
        definition.title_model = Some("small".into());
        custom::save(home, &definition).unwrap();
        assert_eq!(
            connection(home, "work-gateway").status,
            "endpoint configured · $NYQ_TEST_UNSET_GATEWAY_KEY is not set"
        );
        store_custom_key(
            home,
            &ConnectionPrompt(None),
            definition,
            Some("new-key".into()),
        )
        .await
        .unwrap();
        let saved = custom::get(home, "work-gateway").unwrap().unwrap();
        assert_eq!(saved.api_key.as_deref(), Some("new-key"));
        assert!(saved.auth.is_none());
        assert_eq!(saved.title_model.as_deref(), Some("small"));
        // A key for a public host over plain HTTP is not saved.
        let before = std::fs::read(home.join("providers.json")).unwrap();
        let mut public = saved;
        public.base_url = "http://203.0.113.9/v1".into();
        let error = store_custom_key(home, &ConnectionPrompt(None), public, Some("k-3".into()))
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("plain HTTP"), "{error:#}");
        assert_eq!(std::fs::read(home.join("providers.json")).unwrap(), before);
    }

    #[test]
    fn sign_in_makes_nyq_pro_the_default() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_HOME",
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_ZALTHAR_MODEL",
            "ZALTHAR_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "DEEPSEEK_API_KEY",
            "OPENCODE_API_KEY",
            "XAI_API_KEY",
        ];
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
        let _restore = Restore(keys.iter().map(|&k| (k, std::env::var_os(k))).collect());
        for key in keys {
            std::env::remove_var(key);
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::env::set_var("NYQ_HOME", home);
        // An older nyq's remembered Anthropic choice, then a sign-in.
        std::fs::write(
            home.join("settings.toml"),
            "provider = \"anthropic\"\nsound = \"max\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("last-model.json"),
            r#"{"provider":"anthropic","model":"claude-sonnet-4-5"}"#,
        )
        .unwrap();
        crate::config::write_private(
            &home.join("auth.json"),
            br#"{"zalthar":{"key":"test-only-key","default_model":"nyq-pro/plan-model"}}"#,
        )
        .unwrap();
        let (msg, choice) = default_to_nyq_pro(home).unwrap();
        assert_eq!(msg, "nyq Pro is now your default model.");
        let choice = choice.unwrap();
        assert_eq!(
            (choice.provider.as_str(), choice.model.as_str()),
            ("zalthar", "nyq-pro/plan-model")
        );
        let settings = read_settings(home);
        assert_eq!(
            (settings["provider"].as_str(), settings["sound"].as_str()),
            (Some("zalthar"), Some("max"))
        );
        let last: Value =
            serde_json::from_slice(&std::fs::read(home.join("last-model.json")).unwrap()).unwrap();
        assert_eq!(
            (last["provider"].as_str(), last["model"].as_str()),
            (Some("zalthar"), Some("nyq-pro/plan-model"))
        );
        // A plain `nyq` now starts on nyq Pro, with nothing skipped.
        let (notice, p) = config::provider_with_notice(home, None, None);
        assert!(notice.is_none(), "{notice:?}");
        let p = p.unwrap();
        assert_eq!((p.name(), p.model()), ("zalthar", "nyq-pro/plan-model"));
        assert_eq!(default_summary(home), "zalthar · nyq-pro/plan-model");

        // An environment override is saved past, with a hint.
        std::env::set_var("NYQ_PROVIDER", "anthropic");
        let msg = default_to_nyq_pro(home).unwrap().0;
        assert_eq!(
            msg,
            "nyq Pro is now your default model.\nNote: NYQ_PROVIDER=anthropic is set and overrides it; unset it to use nyq Pro."
        );
        std::env::set_var("NYQ_PROVIDER", "nyq-pro");
        assert_eq!(
            default_to_nyq_pro(home).unwrap().0,
            "nyq Pro is now your default model."
        );
        std::env::remove_var("NYQ_PROVIDER");
        std::env::set_var("NYQ_BASE_URL", "http://localhost:1/v1");
        assert!(default_to_nyq_pro(home)
            .unwrap()
            .0
            .ends_with("\nNote: NYQ_BASE_URL is set and overrides it; unset it to use nyq Pro."));
    }

    #[test]
    fn default_summary_shows_a_skipped_choice() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_ZALTHAR_MODEL",
            "ZALTHAR_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "DEEPSEEK_API_KEY",
            "OPENCODE_API_KEY",
            "XAI_API_KEY",
        ];
        let saved: Vec<_> = keys.iter().map(|&k| (k, std::env::var_os(k))).collect();
        for key in keys {
            std::env::remove_var(key);
        }
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(home.join("settings.toml"), "provider = \"anthropic\"\n").unwrap();
        let not_ready = default_summary(home);
        crate::config::write_private(
            &home.join("auth.json"),
            br#"{"zalthar":{"key":"test-only-key"}}"#,
        )
        .unwrap();
        let summary = default_summary(home);
        for (key, value) in saved {
            match value {
                Some(value) => std::env::set_var(key, value),
                None => std::env::remove_var(key),
            }
        }
        assert!(
            not_ready.starts_with("not ready: the Anthropic API needs an API key"),
            "{not_ready}"
        );
        let model = crate::provider::zalthar::DEFAULT_MODEL;
        assert_eq!(
            summary,
            format!("zalthar · {model}\n             Your saved model (Anthropic API) has no API key set; using nyq Pro · {model}. Run `nyq provider NAME` to change the default.")
        );
    }

    #[test]
    fn default_provider_persists() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::write(
            home.join("settings.toml"),
            "# keep me\nsound = \"max\"\nother = 1\n\n[models]\nxai = \"grok-custom\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join("last-model.json"),
            r#"{"provider":"codex","model":"old","effort":"high"}"#,
        )
        .unwrap();
        assert_eq!(
            persist_default(home, "xai").unwrap().as_deref(),
            Some("grok-custom")
        );
        let settings = read_settings(home);
        assert_eq!(settings["provider"], "xai");
        assert!(std::fs::read_to_string(home.join("settings.toml"))
            .unwrap()
            .starts_with("# keep me\n"));
        assert_eq!(
            (settings["sound"].as_str(), settings["other"].as_i64()),
            (Some("max"), Some(1))
        );
        let last: Value =
            serde_json::from_slice(&std::fs::read(home.join("last-model.json")).unwrap()).unwrap();
        assert_eq!(
            (last["provider"].as_str(), last["model"].as_str()),
            (Some("xai"), Some("grok-custom"))
        );
        assert!(last["effort"].is_null());
        // Built-in default model, then a provider without one drops last-model.json.
        assert_eq!(
            persist_default(home, "opencode").unwrap().as_deref(),
            Some(Service::Opencode.default_model().as_str())
        );
        assert_eq!(persist_default(home, "ollama").unwrap(), None);
        assert!(!home.join("last-model.json").exists());
        assert_eq!(read_settings(home)["provider"], "ollama");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(home.join("settings.toml"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(set_default_provider(home, "bogus").is_err());
    }
}
