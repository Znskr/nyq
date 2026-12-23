//! User-named, credential-isolated connections: endpoints that speak OpenAI
//! Chat Completions, OpenAI Responses or Anthropic Messages. What a
//! connection can declare beyond its URL, key and model is in
//! [`super::connection`].

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    anthropic::{self, AnthropicProvider},
    binding,
    connection::{
        self, Auth, Credentials, FromEnv, Identity, Info, ModelOptions, Ordered, Timeouts,
        ToolChoiceMode,
    },
    openai::OpenAiProvider,
    responses, sse, EventSink, Provider,
};
use crate::{
    models::ModelChoice,
    types::{Request, Response},
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    /// Chat Completions.
    #[default]
    #[serde(alias = "openai-chat-completions")]
    Openai,
    #[serde(rename = "openai-responses")]
    Responses,
    /// Messages.
    #[serde(alias = "anthropic-messages")]
    Anthropic,
}

impl Protocol {
    /// The path of model requests under the base URL.
    fn path(self) -> &'static str {
        match self {
            Protocol::Openai => "/chat/completions",
            Protocol::Responses => "/responses",
            Protocol::Anthropic => "/messages",
        }
    }
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Definition {
    pub id: String,
    pub protocol: Protocol,
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    /// Instead of `api_key`: no key, or one from the environment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
    #[serde(default, skip_serializing_if = "Ordered::is_empty")]
    pub headers: Ordered<FromEnv>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub timeouts: Timeouts,
    #[serde(default, skip_serializing_if = "is_default")]
    pub tool_choice_mode: ToolChoiceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_model: Option<String>,
    /// Ask the server for its models. Unset: only when none are declared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_models: Option<bool>,
    #[serde(default, skip_serializing_if = "is_default")]
    pub model_defaults: ModelOptions,
    #[serde(default, skip_serializing_if = "Ordered::is_empty")]
    pub model_metadata: Ordered<ModelOptions>,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

impl Definition {
    /// Where the key comes from, for status lines. Never the key.
    pub fn key_source(&self) -> KeySource<'_> {
        match (&self.auth, &self.api_key) {
            (Some(Auth::Bearer { env }), _) => KeySource::Env {
                name: env,
                set: std::env::var(env).is_ok_and(|v| !v.trim().is_empty()),
            },
            (None, Some(_)) => KeySource::Stored,
            _ => KeySource::None,
        }
    }

    /// Whether every credential and header the connection needs is there.
    pub fn is_ready(&self) -> bool {
        Credentials::read(self).is_ok()
    }

    /// Environment variables the connection reads.
    fn env_names(&self) -> impl Iterator<Item = &str> {
        let auth = match &self.auth {
            Some(Auth::Bearer { env }) => Some(env.as_str()),
            _ => None,
        };
        auth.into_iter().chain(
            self.headers
                .0
                .iter()
                .filter(|(_, from)| from.value.is_none())
                .map(|(_, from)| from.env.as_str()),
        )
    }
}

pub enum KeySource<'a> {
    None,
    /// `api_key` in providers.json.
    Stored,
    Env {
        name: &'a str,
        set: bool,
    },
}

/// Every environment variable a saved connection reads a credential or
/// header from. Empty when providers.json cannot be read.
pub fn env_names(home: &Path) -> Vec<String> {
    load(home)
        .unwrap_or_default()
        .iter()
        .flat_map(|d| d.env_names().map(str::to_owned).collect::<Vec<_>>())
        .collect()
}

impl std::fmt::Debug for Definition {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Definition")
            .field("id", &self.id)
            .field("protocol", &self.protocol)
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key.as_ref().map(|_| "[redacted]"))
            .field("model", &self.model)
            .finish()
    }
}

/// Canonical ids cannot collide with built-ins, aliases, or command selectors.
pub fn normalize_id(id: &str) -> Result<String> {
    ensure!(
        !id.chars().any(char::is_control),
        "provider id must not contain controls"
    );
    let id = id.trim().to_ascii_lowercase();
    ensure!(
        !id.is_empty() && id.len() <= 64
            && id.as_bytes()[0].is_ascii_alphanumeric()
            && id.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')),
        "provider id must be 1–64 ASCII letters, digits, hyphens or underscores, starting with a letter or digit"
    );
    ensure!(
        !matches!(
            id.as_str(),
            "codex"
                | "chatgpt"
                | "grok"
                | "zalthar"
                | "nyq-pro"
                | "nyqpro"
                | "openai"
                | "ollama"
                | "anthropic"
                | "claude"
                | "opencode-go"
                | "go"
                | "opencode"
                | "zen"
                | "opencode-zen"
                | "xai"
                | "custom"
                | "all"
        ),
        "provider id is reserved; choose a unique name"
    );
    Ok(id)
}

fn normalize(definition: &Definition, require_model: bool) -> Result<Definition> {
    let mut d = definition.clone();
    // Reject controls before trimming, including newlines a URL parser might ignore.
    ensure!(
        !d.id.chars().any(char::is_control),
        "provider id must not contain controls"
    );
    d.id = normalize_id(&d.id)?;
    ensure!(
        !d.base_url.chars().any(char::is_control),
        "base URL must not contain controls"
    );
    let mut url = reqwest::Url::parse(d.base_url.trim())
        .map_err(|_| anyhow::anyhow!("base URL must be an absolute HTTP or HTTPS URL"))?;
    ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
        "base URL must use HTTP or HTTPS and have a host"
    );
    let authority = d
        .base_url
        .trim()
        .split_once("://")
        .map(|(_, rest)| rest.split(['/', '?', '#']).next().unwrap_or_default())
        .unwrap_or_default();
    ensure!(
        url.username().is_empty() && url.password().is_none() && !authority.contains('@'),
        "base URL must not contain credentials"
    );
    ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "base URL must not contain a query or fragment"
    );
    let path = url.path().trim_end_matches('/');
    let mut path = path
        .strip_suffix(d.protocol.path())
        .unwrap_or(path)
        .trim_end_matches('/')
        .to_owned();
    // Anthropic's origin takes /v1. Non-root gateway paths are authoritative:
    // appending /v1 there can break proxies exposing their own Messages route.
    // This is idempotent when a normalized definition is saved and reloaded.
    if d.protocol == Protocol::Anthropic && path.is_empty() {
        path.push_str("/v1");
    }
    url.set_path(&path);
    d.base_url = url.to_string().trim_end_matches('/').to_owned();
    d.api_key = match d.api_key {
        Some(key) => {
            ensure!(
                !key.chars().any(char::is_control),
                "API key must not contain controls"
            );
            let key = key.trim().to_owned();
            ensure!(
                key.is_empty() || reqwest::header::HeaderValue::from_str(&key).is_ok(),
                "API key is not a valid HTTP header value"
            );
            (!key.is_empty()).then_some(key)
        }
        None => None,
    };
    d.model = d.model.trim().to_owned();
    ensure!(
        !d.model.chars().any(char::is_control),
        "model must not contain controls"
    );
    ensure!(
        !require_model || !d.model.is_empty(),
        "provider needs a model"
    );
    connection::check(&d)?;
    Ok(d)
}

/// `definition` as it would be saved, or what is wrong with it.
pub(crate) fn checked(definition: &Definition) -> Result<Definition> {
    normalize(definition, true)
}

/// Every connection: the saved ones, and those an embedding program gave.
pub fn load(home: &Path) -> Result<Vec<Definition>> {
    Ok(crate::embed::keys::with_connections(load_saved(home)?))
}

/// Read the private JSON array. Invalid existing data is never silently discarded.
fn load_saved(home: &Path) -> Result<Vec<Definition>> {
    let path = home.join("providers.json");
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context("reading providers.json"),
    };
    // Serde errors can quote arbitrary input, including a misplaced API key.
    let definitions: Vec<Definition> = serde_json::from_slice(&bytes).map_err(|e| {
        anyhow::anyhow!(
            "invalid providers.json at line {}, column {}; fix the file before changing providers",
            e.line(),
            e.column()
        )
    })?;
    let mut result: Vec<Definition> = Vec::new();
    for (i, definition) in definitions.iter().enumerate() {
        let d = normalize(definition, true)
            .with_context(|| format!("invalid providers.json entry {}", i + 1))?;
        ensure!(
            !result.iter().any(|known| known.id == d.id),
            "providers.json contains duplicate provider ids"
        );
        result.push(d);
    }
    Ok(result)
}

pub fn get(home: &Path, id: &str) -> Result<Option<Definition>> {
    let id = normalize_id(id)?;
    Ok(load(home)?.into_iter().find(|d| d.id == id))
}

/// [`get`] for a name that may not be a valid custom id at all (a built-in
/// alias, a removed provider, a typo): those are simply not found.
pub fn find(home: &Path, name: &str) -> Result<Option<Definition>> {
    match normalize_id(name) {
        Ok(id) => get(home, &id),
        Err(_) => Ok(None),
    }
}

fn persist(home: &Path, definitions: &[Definition]) -> Result<()> {
    crate::config::write_private(
        &home.join("providers.json"),
        &serde_json::to_vec_pretty(definitions)?,
    )
}

pub fn save(home: &Path, definition: &Definition) -> Result<()> {
    let d = normalize(definition, true)?;
    let mut definitions = load_saved(home)?;
    match definitions.iter_mut().find(|known| known.id == d.id) {
        Some(known) => *known = d,
        None => definitions.push(d),
    }
    persist(home, &definitions)
}

pub fn remove(home: &Path, id: &str) -> Result<bool> {
    let id = normalize_id(id)?;
    let mut definitions = load_saved(home)?;
    let before = definitions.len();
    definitions.retain(|d| d.id != id);
    let changed = definitions.len() != before;
    if changed {
        persist(home, &definitions)?;
    }
    Ok(changed)
}

/// Clear only this endpoint's saved key, keeping its URL, protocol and model.
pub fn logout(home: &Path, id: &str) -> Result<bool> {
    let id = normalize_id(id)?;
    let mut definitions = load_saved(home)?;
    let changed = definitions
        .iter_mut()
        .find(|d| d.id == id)
        .is_some_and(|d| d.api_key.take().is_some());
    if changed {
        persist(home, &definitions)?;
    }
    Ok(changed)
}

/// True for discovery's explicit credential rejection (never use a fallback).
pub fn is_auth_error(error: &anyhow::Error) -> bool {
    error.chain().any(|e| {
        e.downcast_ref::<sse::HttpError>()
            .is_some_and(|e| matches!(e.status, 401 | 403))
    })
}

/// True when nyq refused to send a key over plain HTTP to a public host.
pub fn is_insecure(error: &anyhow::Error) -> bool {
    error.chain().any(|e| e.is::<connection::KeyOverHttp>())
}

#[derive(Clone)]
struct Metadata {
    choice: ModelChoice,
    anthropic: Option<anthropic::ModelInfo>,
}

struct Catalog {
    id: String,
    base_url: String,
    protocol: Protocol,
    models: Vec<Metadata>,
}

// No credentials in the cache; names and protocols stay isolated even at one URL.
static CATALOGS: Mutex<Vec<Catalog>> = Mutex::new(Vec::new());

fn metadata(d: &Definition, model: &str) -> Option<Metadata> {
    CATALOGS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|c| c.id == d.id && c.base_url == d.base_url && c.protocol == d.protocol)?
        .models
        .iter()
        .find(|m| m.choice.model == model)
        .cloned()
}

/// Bound the entire discovery, including pagination. Error bodies are deliberately
/// not rendered: compatible gateways sometimes echo Authorization headers.
pub async fn discover(definition: &Definition) -> Result<Vec<ModelChoice>> {
    let d = normalize(definition, false)?;
    tokio::time::timeout(Duration::from_secs(6), discover_inner(&d))
        .await
        .map_err(|_| anyhow::anyhow!("model discovery timed out after 6 seconds"))?
}

async fn discover_inner(d: &Definition) -> Result<Vec<ModelChoice>> {
    let listed = fetch_models(d);
    crate::embed::keys::for_request(&d.id, &d.model, d.api_key.as_deref(), listed).await
}

async fn fetch_models(d: &Definition) -> Result<Vec<ModelChoice>> {
    let client = crate::http::no_redirect_builder()
        .connect_timeout(Duration::from_secs(3))
        .timeout(Duration::from_secs(5))
        .build()
        .context("creating model discovery client")?;
    let credentials = Credentials::read(d)?;
    connection::check_transport(d, &credentials).await?;
    let mut models: Vec<Metadata> = Vec::new();
    let mut after: Option<String> = None;
    for page_number in 0..10 {
        let mut url = reqwest::Url::parse(&format!("{}/models", d.base_url))?;
        if d.protocol == Protocol::Anthropic {
            if let Some(after) = &after {
                url.query_pairs_mut().append_pair("after_id", after);
            }
        }
        let mut request = client
            .get(url)
            .header(reqwest::header::USER_AGENT, crate::config::USER_AGENT);
        if d.protocol == Protocol::Anthropic {
            request = request.header("anthropic-version", anthropic::VERSION);
        }
        request = authorize(request, &credentials);
        let response = request.send().await.map_err(|e| {
            if e.is_timeout() {
                anyhow::anyhow!("model discovery timed out")
            } else if e.is_connect() {
                anyhow::anyhow!("could not connect to model discovery endpoint")
            } else {
                anyhow::anyhow!("model discovery request failed")
            }
        })?;
        let status = response.status();
        if !status.is_success() {
            return Err(sse::HttpError {
                status: status.as_u16(),
                retry_after: None,
                plan_quota: false,
                message: if matches!(status.as_u16(), 401 | 403) {
                    format!(
                        "API access denied · HTTP {} · check this provider's API key",
                        status.as_u16()
                    )
                } else {
                    format!("model discovery failed · HTTP {}", status.as_u16())
                },
            }
            .into());
        }
        let bytes = crate::http::bytes_body(response, 4 * 1024 * 1024).await?;
        let page: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("model discovery returned invalid JSON"))?;
        let data = page["data"]
            .as_array()
            .context("model discovery response has no data array")?;
        for value in data {
            let Some(model) = value["id"]
                .as_str()
                .map(str::trim)
                .filter(|m| !m.is_empty() && !m.chars().any(char::is_control))
            else {
                continue;
            };
            if models.iter().any(|m| m.choice.model == model) {
                continue;
            }
            let info = match d.protocol {
                Protocol::Anthropic => anthropic::parse_model(value),
                Protocol::Openai | Protocol::Responses => {
                    if value["type"]
                        .as_str()
                        .is_some_and(|k| !matches!(k, "language" | "chat" | "model"))
                    {
                        continue;
                    }
                    None
                }
            };
            let efforts = info
                .as_ref()
                .map(|m| {
                    if m.efforts.is_empty() && m.thinking == anthropic::Thinking::Unknown {
                        anthropic::default_efforts(model)
                    } else {
                        m.efforts.clone()
                    }
                })
                .unwrap_or_default();
            let context_window = info
                .as_ref()
                .and_then(|m| m.context)
                .or_else(|| value["context_window"].as_u64().filter(|n| *n > 0));
            models.push(Metadata {
                choice: ModelChoice {
                    provider: d.id.clone(),
                    model: model.to_owned(),
                    context_window,
                    efforts,
                    ..Default::default()
                },
                anthropic: info,
            });
        }
        if d.protocol != Protocol::Anthropic || page["has_more"].as_bool() != Some(true) {
            break;
        }
        let next = page["last_id"].as_str().map(str::to_owned).or_else(|| {
            data.last()
                .and_then(|v| v["id"].as_str())
                .map(str::to_owned)
        });
        ensure!(
            !data.is_empty() && next.is_some() && next != after && page_number < 9,
            "model discovery pagination did not complete"
        );
        after = next;
    }
    ensure!(
        !models.is_empty(),
        "model discovery returned no chat models; configure a model manually"
    );
    let choices: Vec<_> = models.iter().map(|m| m.choice.clone()).collect();
    super::remember_listing(
        &d.id,
        choices.iter().map(|m| m.model.clone()).collect(),
        Vec::new(),
    );
    let mut catalogs = CATALOGS.lock().unwrap_or_else(|e| e.into_inner());
    catalogs.retain(|c| c.id != d.id || c.base_url != d.base_url || c.protocol != d.protocol);
    catalogs.push(Catalog {
        id: d.id.clone(),
        base_url: d.base_url.clone(),
        protocol: d.protocol,
        models,
    });
    Ok(choices)
}

/// The models to offer for a connection: those it declares, and the server's
/// when it lists them. Also why the server's are missing, in one line.
pub async fn models(d: &Definition) -> (Vec<ModelChoice>, Option<String>) {
    let mut declared: Vec<String> = d.model_metadata.keys().map(str::to_owned).collect();
    let declares = !declared.is_empty();
    if !declared.contains(&d.model) {
        declared.insert(0, d.model.clone());
    }
    let choices = |models: &[String]| models.iter().map(|m| choice(d, m)).collect::<Vec<_>>();
    if !d.fetch_models.unwrap_or(!declares) {
        super::remember_listing(&d.id, declared.clone(), Vec::new());
        return (choices(&declared), None);
    }
    match discover(d).await {
        Ok(listed) => {
            let mut models = if declares { declared } else { Vec::new() };
            for m in listed {
                if !models.contains(&m.model) {
                    models.push(m.model);
                }
            }
            super::remember_listing(&d.id, models.clone(), Vec::new());
            (choices(&models), None)
        }
        Err(e) => {
            let why = format!("{e:#}");
            // A rejected key: the configured model would not work either.
            if is_auth_error(&e) && !declares {
                return (Vec::new(), Some(why));
            }
            let using = if declares {
                "using the declared models"
            } else {
                "using configured model"
            };
            (choices(&declared), Some(format!("{why}; {using}")))
        }
    }
}

/// `model` as the switcher shows it: declared facts first, then the server's.
fn choice(d: &Definition, model: &str) -> ModelChoice {
    let known = metadata(d, model);
    ModelChoice {
        provider: d.id.clone(),
        model: model.to_owned(),
        context_window: connection::options(d, model)
            .context_window
            .or_else(|| known.as_ref()?.choice.context_window),
        efforts: efforts(d, model, known.as_ref()),
        ..Default::default()
    }
}

/// Effort levels of `model`, lowest first.
fn efforts(d: &Definition, model: &str, known: Option<&Metadata>) -> Vec<String> {
    if let Some(declared) = connection::options(d, model).effort_names() {
        return declared;
    }
    match (d.protocol, known) {
        // Without declared levels nyq cannot know how this server takes them.
        (Protocol::Responses, _) => Vec::new(),
        (_, Some(known)) => known.choice.efforts.clone(),
        (Protocol::Anthropic, None) => anthropic::default_efforts(model),
        (Protocol::Openai, None) => Vec::new(),
    }
}

fn authorize(
    request: reqwest::RequestBuilder,
    credentials: &Credentials,
) -> reqwest::RequestBuilder {
    // `headers` replaces, so a connection can set its own anthropic-version.
    anthropic::authorize(request, credentials.key.as_deref(), credentials.bearer)
        .headers(credentials.headers.clone())
}

pub fn build(
    home: &Path,
    id: &str,
    model: &str,
    effort: Option<String>,
) -> Result<Box<dyn Provider>> {
    let d = find(home, id)?.ok_or_else(|| crate::config::unknown_provider(id))?;
    let model = if model.trim().is_empty() {
        d.model.clone()
    } else {
        model.trim().to_owned()
    };
    ensure!(
        !model.chars().any(char::is_control),
        "model must not contain controls"
    );
    Ok(Box::new(CustomProvider::new(home, d, model, effort)))
}

/// For resuming a session: when the connection it was on has changed or is
/// gone, a provider that sends nothing and says why, and that message.
/// None when the session may go on.
pub fn blocked(
    home: &Path,
    prefs: Option<&crate::session::Prefs>,
) -> Option<(Box<dyn Provider>, String)> {
    let prefs = prefs?;
    let blocked = Blocked {
        home: home.to_path_buf(),
        id: prefs.provider.clone(),
        model: prefs.model.clone(),
        effort: prefs.effort.clone(),
        was: prefs.connection.clone()?,
    };
    let why = format!("{:#}", blocked.check().err()?);
    Some((Box::new(blocked), why))
}

/// Whether the saved connection behind `provider` is still the one it was
/// built from. True for every other provider.
pub fn is_current(home: &Path, provider: &dyn Provider) -> bool {
    provider.connection().is_none_or(|c| {
        find(home, provider.name())
            .is_ok_and(|now| c.identity.verify(provider.name(), now.as_ref()).is_ok())
    })
}

/// Stands in for a connection a session cannot use any more, keeping the
/// session's model settings. Works again once the connection is changed back.
struct Blocked {
    home: PathBuf,
    id: String,
    model: String,
    effort: Option<String>,
    was: Identity,
}

impl Blocked {
    fn check(&self) -> Result<Definition> {
        let now = find(&self.home, &self.id)?;
        self.was.verify(&self.id, now.as_ref())?;
        now.context("the connection was removed")
    }
}

#[async_trait::async_trait]
impl Provider for Blocked {
    fn name(&self) -> &str {
        &self.id
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn set_model(&mut self, model: String) {
        self.model = model;
    }
    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }
    fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort.filter(|e| e != "auto");
    }
    fn connection(&self) -> Option<Info> {
        Some(Info {
            identity: self.was.clone(),
            reviewer_model: None,
            title_model: None,
            vision_model: None,
            image_input: None,
        })
    }
    fn fork(&self) -> Box<dyn Provider> {
        Box::new(Self {
            home: self.home.clone(),
            id: self.id.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            was: self.was.clone(),
        })
    }
    async fn stream(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let d = self.check()?;
        CustomProvider::new(&self.home, d, self.model.clone(), self.effort.clone())
            .stream(req, on_event)
            .await
    }
}

struct CustomProvider {
    home: PathBuf,
    definition: Definition,
    model: String,
    effort: Option<String>,
    /// What the connection declares about `model`.
    options: ModelOptions,
    /// Output limit asked for after the server's own default ran out.
    raised: Option<u64>,
    /// Notices already given, shared with forks.
    noticed: Arc<Mutex<HashSet<String>>>,
}

impl CustomProvider {
    fn new(home: &Path, d: Definition, model: String, effort: Option<String>) -> Self {
        Self {
            home: home.to_path_buf(),
            options: connection::options(&d, &model),
            definition: d,
            model,
            effort: effort.filter(|e| e != "auto"),
            raised: None,
            noticed: Arc::default(),
        }
    }

    /// Whether efforts are the connection's to define. Otherwise the
    /// protocol's own effort field is used, as nyq always did.
    fn declares_efforts(&self) -> bool {
        self.options.reasoning_efforts.is_some() || self.definition.protocol == Protocol::Responses
    }

    /// The request fields of the chosen level, when the model declares it.
    fn level(&self) -> Option<&serde_json::Map<String, Value>> {
        let effort = self.effort.as_deref()?;
        let levels = self.options.reasoning_efforts.as_ref()?;
        levels
            .0
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(effort))
            .map(|(_, fields)| fields)
    }

    fn anthropic(&self) -> AnthropicProvider {
        let d = &self.definition;
        let mut provider =
            AnthropicProvider::new(d.id.clone(), d.base_url.clone(), None, self.model.clone());
        if let Some(info) = metadata(d, &self.model).and_then(|m| m.anthropic) {
            provider.thinking = info.thinking;
            if let Some(max) = info.max_output {
                provider.max_tokens = super::usable_output_limit(max, self.context_window());
            }
        }
        if let Some(max) = self.options.max_output_tokens {
            provider.max_tokens = max;
        } else if let Some(window) = self.options.context_window {
            // The protocol requires a limit; leave room for the prompt.
            provider.max_tokens = provider.max_tokens.min((window / 2).max(1));
        }
        if !self.declares_efforts() {
            provider.set_effort(self.effort.clone());
        }
        provider
    }

    fn body(&self, req: Request<'_>) -> Value {
        let d = &self.definition;
        let mut req = req;
        if self.options.supports_tool_use == Some(false) {
            req.tools = &[];
        }
        let send_choice = d.tool_choice_mode == ToolChoiceMode::Send && !req.tools.is_empty();
        let max_output = self.options.max_output_tokens.or(self.raised);
        let mut body = match d.protocol {
            Protocol::Openai => {
                let mut provider = OpenAiProvider::with_label(
                    d.id.clone(),
                    d.base_url.clone(),
                    None,
                    self.model.clone(),
                );
                if !self.declares_efforts() {
                    provider.set_effort(self.effort.clone());
                }
                let mut body = provider.body(req);
                if let Some(max) = max_output {
                    let field = self.options.output_limit_field.unwrap_or_default();
                    body[field.name()] = max.into();
                }
                if send_choice {
                    body["tool_choice"] = "auto".into();
                }
                body
            }
            Protocol::Responses => {
                let reasons = self
                    .options
                    .reasoning_efforts
                    .as_ref()
                    .is_some_and(|levels| !levels.is_empty());
                let mut body = responses::body(&self.model, None, req);
                if let Some(fields) = body.as_object_mut() {
                    // Fields a plain Responses server may not know.
                    fields.remove("parallel_tool_calls");
                    if !send_choice {
                        fields.remove("tool_choice");
                    }
                    if req.tools.is_empty() {
                        fields.remove("tools");
                    }
                    // Models that do not reason refuse both directions.
                    if !reasons {
                        fields.remove("include");
                        if let Some(input) = fields.get_mut("input").and_then(Value::as_array_mut) {
                            input.retain(|item| item["type"] != "reasoning");
                        }
                    }
                }
                if let Some(max) = max_output {
                    body["max_output_tokens"] = max.into();
                }
                body
            }
            Protocol::Anthropic => {
                let mut body = self.anthropic().body(req);
                if send_choice {
                    body["tool_choice"] = serde_json::json!({"type": "auto"});
                }
                body
            }
        };
        // The connection's fields, then the level's, which win.
        if let Some(fields) = body.as_object_mut() {
            for (name, value) in self.options.request.iter().flatten() {
                fields.entry(name).or_insert_with(|| value.clone());
            }
            for (name, value) in self.level().into_iter().flatten() {
                fields.insert(name.clone(), value.clone());
            }
        }
        body
    }

    async fn send(
        &self,
        credentials: &Credentials,
        req: Request<'_>,
        on_event: EventSink<'_>,
    ) -> Result<Response> {
        let body = self.body(req);
        if self.definition.protocol != Protocol::Anthropic {
            return self.send_body(credentials, &body, on_event).await;
        }
        match self.send_body(credentials, &body, on_event).await {
            Err(e) if binding::refused(&e, &body) => {
                self.send_body(credentials, &self.body(req), on_event).await
            }
            done => done,
        }
    }

    async fn send_body(
        &self,
        credentials: &Credentials,
        body: &Value,
        on_event: EventSink<'_>,
    ) -> Result<Response> {
        let d = &self.definition;
        connection::check_transport(d, credentials).await?;
        // Keys and headers must never follow a redirect to another host.
        let mut client = crate::http::no_redirect_builder();
        if let Some(limit) = d.timeouts.connect() {
            client = client.connect_timeout(limit);
        }
        let client = client.build().context("creating the HTTP client")?;
        let mut request = client.post(format!("{}{}", d.base_url, d.protocol.path()));
        if d.protocol != Protocol::Openai {
            request = request.header("accept", "text/event-stream");
        }
        if d.protocol == Protocol::Anthropic {
            request = request.header("anthropic-version", anthropic::VERSION);
        }
        let (request, default_limit) = super::json_request(request, body)?;
        let limit = d.timeouts.first_response().unwrap_or(default_limit);
        let mut http =
            crate::http::send_with_header_timeout(authorize(request, credentials), limit)
                .await
                .map_err(|e| self.explain_timeout(e))?;
        if let Some(stall) = d.timeouts.stall() {
            http.extensions_mut().insert(sse::StallLimit(stall));
        }
        let result = match d.protocol {
            Protocol::Openai => OpenAiProvider::read_stream(http, on_event).await,
            Protocol::Responses => responses::read_stream(http, &d.id, on_event).await,
            Protocol::Anthropic => {
                let reply = anthropic::read_stream(http, &d.id, on_event).await;
                if let Ok(reply) = &reply {
                    binding::Prefix::of(body).bind(&reply.items);
                }
                reply
            }
        };
        result.map_err(|e| self.explain_timeout(e))
    }

    /// Name the connection and the setting behind a wait that ran out.
    fn explain_timeout(&self, error: anyhow::Error) -> anyhow::Error {
        let t = &self.definition.timeouts;
        let first = error.chain().any(|e| e.is::<crate::http::HeaderTimeout>());
        let connect = error.chain().any(|e| {
            e.downcast_ref::<reqwest::Error>()
                .is_some_and(|e| e.is_connect() && e.is_timeout())
        });
        let stall = error.chain().any(|e| {
            matches!(
                e.downcast_ref::<sse::StreamError>(),
                Some(sse::StreamError::Idle { .. })
            )
        });
        let (what, setting, limit) = if first {
            ("no response", "first_response_ms", t.first_response_ms)
        } else if connect {
            ("not connected", "connect_ms", t.connect_ms)
        } else if stall {
            ("the response went silent", "stall_ms", t.stall_ms)
        } else {
            return error;
        };
        let after = limit
            .map(|ms| format!(" after {ms} ms"))
            .unwrap_or_default();
        let id = &self.definition.id;
        error.context(format!(
            "connection `{id}`: {what}{after}; raise its timeouts.{setting} in providers.json if it needs longer"
        ))
    }
}

#[async_trait::async_trait]
impl Provider for CustomProvider {
    fn name(&self) -> &str {
        &self.definition.id
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn endpoint(&self) -> Option<String> {
        Some(format!("{}/models", self.definition.base_url))
    }
    // Never infer a hosted vendor (or a different wire protocol) from a URL/model.
    fn pricing_provider(&self) -> &str {
        self.name()
    }
    fn effort(&self) -> Option<&str> {
        self.effort.as_deref()
    }
    fn set_effort(&mut self, effort: Option<String>) {
        self.effort = effort.filter(|e| e != "auto");
    }
    fn context_window(&self) -> Option<u64> {
        self.options.context_window.or_else(|| {
            metadata(&self.definition, &self.model).and_then(|m| m.choice.context_window)
        })
    }
    fn max_output_tokens(&self) -> Option<u64> {
        match self.definition.protocol {
            Protocol::Anthropic => Some(self.anthropic().max_tokens),
            _ => self.options.max_output_tokens,
        }
    }
    fn raise_output_limit(&mut self, on: bool) -> Option<u64> {
        // Anthropic requests always carry a limit.
        let can = on
            && self.definition.protocol != Protocol::Anthropic
            && self.options.max_output_tokens.is_none();
        self.raised = can.then(|| {
            super::usable_output_limit(u64::MAX, self.context_window().or(Some(8 * 65_536)))
        });
        self.raised
    }
    fn efforts(&self) -> Vec<String> {
        let known = metadata(&self.definition, &self.model);
        efforts(&self.definition, &self.model, known.as_ref())
    }
    fn connection(&self) -> Option<Info> {
        let d = &self.definition;
        // With a vision model to ask, a model not said to read images is
        // taken not to.
        let assumed = d.vision_model.as_ref().map(|vision| *vision == self.model);
        Some(Info {
            identity: Identity::of(d),
            reviewer_model: d.reviewer_model.clone(),
            title_model: d.title_model.clone(),
            vision_model: d.vision_model.clone(),
            image_input: self.options.supports_vision.or(assumed),
        })
    }
    fn take_notice(&self) -> Option<String> {
        let effort = self.effort.as_deref()?;
        if !self.declares_efforts() || self.level().is_some() {
            return None;
        }
        let levels = self.options.effort_names().unwrap_or_default();
        let levels = if levels.is_empty() {
            "it declares none".to_owned()
        } else {
            format!("it has {}", levels.join(", "))
        };
        let notice = format!(
            "Effort `{effort}` is not a level of {} on connection `{}` ({levels}); requests go without one.",
            self.model, self.definition.id
        );
        self.noticed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(notice.clone())
            .then_some(notice)
    }
    fn set_model(&mut self, model: String) {
        self.options = connection::options(&self.definition, &model);
        self.model = model;
    }
    fn fork(&self) -> Box<dyn Provider> {
        Box::new(Self {
            home: self.home.clone(),
            definition: self.definition.clone(),
            model: self.model.clone(),
            effort: self.effort.clone(),
            options: self.options.clone(),
            raised: self.raised,
            noticed: Arc::clone(&self.noticed),
        })
    }
    async fn stream(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let d = &self.definition;
        // An open session stops when its connection is changed or removed.
        // A file that cannot be read right now (being edited) says neither.
        if let Ok(saved) = load(&self.home) {
            Identity::of(d).verify(&d.id, saved.iter().find(|s| s.id == d.id))?;
        }
        let sent = self.send_masked(req, on_event);
        crate::embed::keys::for_request(&d.id, &self.model, d.api_key.as_deref(), sent).await
    }
}

impl CustomProvider {
    /// Send the request; errors never show a credential.
    async fn send_masked(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let credentials = Credentials::read(&self.definition)?;
        self.send(&credentials, req, on_event)
            .await
            .map_err(|error| {
                let text = credentials.mask(&format!("{error:#}"));
                // Keep typed HTTP statuses so transient failures still retry.
                if let Some(http) = error
                    .chain()
                    .find_map(|e| e.downcast_ref::<sse::HttpError>())
                {
                    sse::HttpError {
                        status: http.status,
                        retry_after: http.retry_after,
                        plan_quota: http.plan_quota,
                        message: text,
                    }
                    .into()
                } else if error.chain().any(|e| {
                    e.is::<reqwest::Error>()
                        || e.is::<crate::http::HeaderTimeout>()
                        || e.is::<sse::StreamError>()
                        || e.is::<sse::EmptyStream>()
                        || e.is::<sse::IncompleteStream>()
                }) {
                    // Transport and timeout errors carry no response text, and
                    // provider base URLs are already forbidden from containing
                    // credentials. Keep their types so retry classification works
                    // through this provider's redacting wrapper.
                    error
                } else {
                    anyhow::anyhow!(text)
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{provider::sse::tests::events, types::Item};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::mpsc,
    };

    fn definition(id: &str, protocol: Protocol, base_url: &str, key: Option<&str>) -> Definition {
        Definition {
            id: id.into(),
            protocol,
            base_url: base_url.into(),
            api_key: key.map(str::to_owned),
            model: "shared".into(),
            ..Default::default()
        }
    }

    // One write per reply also lets tests close an error response without
    // requiring its untrusted body to be read by discovery.
    pub(crate) async fn server(
        replies: Vec<(u16, String)>,
    ) -> (
        String,
        mpsc::UnboundedReceiver<String>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 2048];
                    let n = socket.read(&mut buf).await.unwrap();
                    assert!(n > 0);
                    bytes.extend_from_slice(&buf[..n]);
                    if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let header = String::from_utf8_lossy(&bytes[..end]);
                        let length = header
                            .lines()
                            .find_map(|line| {
                                line.split_once(':')
                                    .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                    .map(|(_, v)| v.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if bytes.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                tx.send(String::from_utf8(bytes).unwrap()).unwrap();
                let response = format!("HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = socket.write_all(response.as_bytes()).await;
            }
        });
        (url, rx, task)
    }

    #[test]
    fn ids_urls_and_normalization() {
        for id in [
            "openai",
            "CODEX",
            "chatgpt",
            "grok",
            "go",
            "zen",
            "opencode-zen",
            "claude",
            "anthropic",
            "ollama",
            "xai",
            "custom",
            "all",
            "a/b",
            "a b",
            "../a",
            "-a",
            "a\n",
            "a\t",
            "é",
            "",
        ] {
            assert!(normalize_id(id).is_err(), "{id:?}");
        }
        assert_eq!(normalize_id(" Work_2 ").unwrap(), "work_2");
        for url in [
            "ftp://host/v1",
            "file:///tmp/models",
            "https://user:secret@host/v1",
            "https://host/v1?q=secret",
            "https://host/v1#secret",
            "https://host/\n",
            "host/v1",
        ] {
            assert!(
                normalize(&definition("work", Protocol::Openai, url, None), true).is_err(),
                "{url}"
            );
        }
        for (protocol, url, expected) in [
            (
                Protocol::Openai,
                "http://localhost:8000/gateway/v1/chat/completions/",
                "http://localhost:8000/gateway/v1",
            ),
            (
                Protocol::Openai,
                "https://example.test/api",
                "https://example.test/api",
            ),
            (
                Protocol::Anthropic,
                "https://example.test",
                "https://example.test/v1",
            ),
            (
                Protocol::Anthropic,
                "https://example.test/anthropic",
                "https://example.test/anthropic",
            ),
            (
                Protocol::Anthropic,
                "https://example.test/gateway/v1/messages/",
                "https://example.test/gateway/v1",
            ),
            (
                Protocol::Anthropic,
                "http://[::1]:1234/gateway/messages",
                "http://[::1]:1234/gateway",
            ),
        ] {
            let normalized =
                normalize(&definition("Work", protocol, url, Some(" key ")), true).unwrap();
            assert_eq!(normalized.base_url, expected);
            assert_eq!(normalized.id, "work");
            assert_eq!(normalized.api_key.as_deref(), Some("key"));
            assert_eq!(normalize(&normalized, true).unwrap().base_url, expected);
        }
        let mut d = definition(
            "work",
            Protocol::Openai,
            "http://localhost",
            Some("key\nleak"),
        );
        assert!(normalize(&d, true).is_err());
        d.api_key = Some(" ".into());
        assert!(normalize(&d, true).unwrap().api_key.is_none());
        d.model.clear();
        assert!(normalize(&d, false).is_ok());
        assert!(normalize(&d, true).is_err());
    }

    #[test]
    fn private_persistence_logout_and_removal_are_isolated() {
        let home = tempfile::tempdir().unwrap();
        let a = definition(
            "Work",
            Protocol::Openai,
            "https://a.test/v1/chat/completions",
            Some("alpha-secret"),
        );
        let b = definition(
            "personal",
            Protocol::Anthropic,
            "https://b.test/v1",
            Some("beta-secret"),
        );
        save(home.path(), &a).unwrap();
        save(home.path(), &b).unwrap();
        assert_eq!(load(home.path()).unwrap().len(), 2);
        assert!(!format!("{a:?}").contains("alpha-secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(home.path().join("providers.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        assert!(logout(home.path(), "WORK").unwrap());
        assert!(!logout(home.path(), "work").unwrap());
        let saved = get(home.path(), "work").unwrap().unwrap();
        assert!(saved.api_key.is_none());
        assert_eq!(saved.base_url, "https://a.test/v1");
        assert_eq!(saved.model, "shared");
        assert_eq!(
            get(home.path(), "personal")
                .unwrap()
                .unwrap()
                .api_key
                .as_deref(),
            Some("beta-secret")
        );
        assert!(remove(home.path(), "work").unwrap());
        assert!(!remove(home.path(), "work").unwrap());
        assert_eq!(load(home.path()).unwrap().len(), 1);
        assert_eq!(
            build(home.path(), "personal", "other", Some("high".into()))
                .unwrap()
                .model(),
            "other"
        );
    }

    #[test]
    fn malformed_existing_data_is_never_overwritten() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("providers.json");
        let d = definition("work", Protocol::Openai, "https://example.test/v1", None);
        let duplicate = serde_json::to_string(&vec![d.clone(), d.clone()]).unwrap();
        let mut invalid = d.clone();
        invalid.base_url = "https://user:secret@host/v1".into();
        for contents in [
            "not json".into(),
            "{}".into(),
            "[{\"api_key\":\"secret\",\"protocol\":\"secret\"}]".into(),
            duplicate,
            serde_json::to_string(&vec![invalid]).unwrap(),
        ] {
            std::fs::write(&path, &contents).unwrap();
            let error = load(home.path()).unwrap_err();
            assert!(!format!("{error:#}").contains("secret"));
            assert!(save(home.path(), &d).is_err());
            assert!(logout(home.path(), "work").is_err());
            assert!(remove(home.path(), "work").is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
    }

    #[test]
    fn the_output_limit_is_raised_only_where_none_was_set() {
        let home = tempfile::tempdir().unwrap();
        let req = Request {
            system: "",
            items: &[],
            tools: &[],
        };
        let mut d = definition("work", Protocol::Openai, "https://example.test/v1", None);
        d.model_defaults.context_window = Some(80_000);
        let mut p = CustomProvider::new(home.path(), d.clone(), "m".into(), None);
        let field = connection::OutputLimitField::default().name();
        assert_eq!(p.raise_output_limit(true), Some(10_000));
        assert_eq!(p.body(req)[field], 10_000);
        assert_eq!(p.raise_output_limit(false), None);
        assert!(p.body(req).get(field).is_none());

        d.model_defaults.max_output_tokens = Some(500);
        let mut p = CustomProvider::new(home.path(), d, "m".into(), None);
        assert_eq!(p.raise_output_limit(true), None);
        assert_eq!(p.body(req)[field], 500);
    }

    #[test]
    fn files_keep_their_shape() {
        let home = tempfile::tempdir().unwrap();
        // A file from before connections could declare anything.
        let old = serde_json::json!([{"id":"a","protocol":"openai","base_url":"https://a.test/v1","api_key":null,"model":"m"}]);
        // Everything a connection can declare.
        let full = serde_json::json!([{
            "id": "b", "protocol": "openai-responses", "base_url": "https://b.test/v1",
            "api_key": null, "model": "m",
            "auth": {"type": "bearer", "env": "B_KEY"},
            "headers": {"X-Org": {"env": "B_ORG"}},
            "timeouts": {"connect_ms": 1, "first_response_ms": 2, "stall_ms": 3},
            "tool_choice_mode": "send",
            "reviewer_model": "r", "title_model": "t", "vision_model": "v",
            "fetch_models": true,
            "model_defaults": {"supports_tool_use": true},
            "model_metadata": {"m": {
                "context_window": 9, "max_output_tokens": 8, "supports_vision": false,
                "reasoning_efforts": {"x": {"reasoning": {}}}, "request": {"seed": 1}
            }}
        }]);
        for file in [old, full] {
            std::fs::write(home.path().join("providers.json"), file.to_string()).unwrap();
            let loaded = load(home.path()).unwrap();
            save(home.path(), &loaded[0]).unwrap();
            let saved = std::fs::read(home.path().join("providers.json")).unwrap();
            assert_eq!(serde_json::from_slice::<Value>(&saved).unwrap(), file);
        }
        assert_eq!(env_names(home.path()), ["B_KEY", "B_ORG"]);
    }

    #[tokio::test]
    async fn a_blocked_session_works_again_once_changed_back() {
        let (url, _requests, task) = server(vec![(
            200,
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"back\"},\"finish_reason\":\"stop\"}]}\n\n".into(),
        )])
        .await;
        let home = tempfile::tempdir().unwrap();
        let d = definition("bound", Protocol::Openai, &url, None);
        save(home.path(), &d).unwrap();
        let provider = build(home.path(), "bound", "shared", None).unwrap();
        let prefs = crate::session::Prefs {
            provider: "bound".into(),
            model: "shared".into(),
            connection: provider.connection().map(|c| c.identity),
            instructions: None,
            ..Default::default()
        };
        assert!(blocked(home.path(), Some(&prefs)).is_none());
        assert!(is_current(home.path(), provider.as_ref()));
        let mut moved = d.clone();
        moved.base_url = "http://127.0.0.1:1/elsewhere".into();
        save(home.path(), &moved).unwrap();
        assert!(!is_current(home.path(), provider.as_ref()));
        let (stand_in, why) = blocked(home.path(), Some(&prefs)).unwrap();
        assert!(why.contains("base_url"), "{why}");
        // Saving the session again must not accept the change.
        assert_eq!(
            stand_in.connection().map(|c| c.identity),
            prefs.connection.clone()
        );
        let req = Request {
            system: "",
            items: &[],
            tools: &[],
        };
        for p in [&provider, &stand_in, &stand_in.fork()] {
            let error = p.stream(req, &mut |_| {}).await.unwrap_err().to_string();
            assert!(error.contains("Nothing was sent"), "{error}");
        }
        // Choosing the model again builds it from the connection as it is.
        let chosen = build(home.path(), "bound", "shared", None).unwrap();
        assert!(is_current(home.path(), chosen.as_ref()));
        // A session from before connections were recorded is not blocked.
        let mut older = prefs.clone();
        older.connection = None;
        assert!(blocked(home.path(), Some(&older)).is_none());
        save(home.path(), &d).unwrap();
        assert!(stand_in.stream(req, &mut |_| {}).await.is_ok());
        task.await.unwrap();
    }

    #[tokio::test]
    async fn discovery_and_streaming_keep_routes_protocols_and_keys_isolated() {
        let anthropic_stream = events(&[
            serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
            serde_json::json!({"type":"message_stop"}),
        ]);
        let (url, mut requests, task) = server(vec![
            (200, r#"{"data":[{"id":"shared","context_window":12345},{"id":"image","type":"image"}]}"#.into()),
            (200, r#"{"data":[{"id":"shared","max_input_tokens":98765,"max_tokens":1024,"capabilities":{"thinking":{"supported":false}}}]}"#.into()),
            (200, "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into()),
            (200, anthropic_stream),
        ]).await;
        let home = tempfile::tempdir().unwrap();
        let mut a = definition(
            "isolated-openai",
            Protocol::Openai,
            &format!("{url}/gateway/v1/chat/completions"),
            Some("alpha-secret"),
        );
        let b = definition(
            "isolated-anthropic",
            Protocol::Anthropic,
            &format!("{url}/gateway/messages"),
            Some("beta-secret"),
        );
        a.model.clear(); // Login discovers before a default model has been picked.
        let choices = discover(&a).await.unwrap();
        assert_eq!(choices.len(), 1);
        assert_eq!(choices[0].provider, "isolated-openai");
        a.model = choices[0].model.clone();
        let choices = discover(&b).await.unwrap();
        assert!(choices[0].efforts.is_empty());
        save(home.path(), &a).unwrap();
        save(home.path(), &b).unwrap();
        let mut openai = build(home.path(), &a.id, "shared", Some("low".into())).unwrap();
        let anthropic = build(home.path(), &b.id, "shared", None).unwrap();
        assert_eq!(openai.context_window(), Some(12345));
        assert_eq!(anthropic.context_window(), Some(98765));
        assert_eq!(openai.pricing_provider(), "isolated-openai");
        assert_eq!(anthropic.endpoint(), Some(format!("{url}/gateway/models")));
        openai.set_model("other".into());
        assert_eq!(openai.fork().model(), "other");
        openai.set_model("shared".into());
        for provider in [&openai, &anthropic] {
            let response = provider
                .stream(
                    Request {
                        system: "",
                        items: &[],
                        tools: &[],
                    },
                    &mut |_| {},
                )
                .await
                .unwrap();
            assert_eq!(
                response.items,
                vec![Item::Assistant {
                    text: "hello".into()
                }]
            );
        }
        task.await.unwrap();
        let mut seen = Vec::new();
        while let Ok(request) = requests.try_recv() {
            seen.push(request.to_lowercase());
        }
        assert_eq!(seen.len(), 4);
        for (i, request) in seen.iter().enumerate() {
            if i % 2 == 0 {
                assert!(request.contains("authorization: bearer alpha-secret"));
                assert!(!request.contains("beta-secret") && !request.contains("x-api-key:"));
            } else {
                assert!(request.contains("x-api-key: beta-secret"));
                assert!(request.contains("anthropic-version:"));
                assert!(!request.contains("alpha-secret") && !request.contains("authorization:"));
            }
        }
        assert!(seen[0].starts_with("get /gateway/v1/models "));
        assert!(seen[1].starts_with("get /gateway/models "));
        assert!(seen[2].starts_with("post /gateway/v1/chat/completions "));
        assert!(seen[3].starts_with("post /gateway/messages "));
        assert!(seen[3].contains("\"max_tokens\":1024"));
        assert!(!seen[3].contains("\"thinking\""));
    }

    #[tokio::test]
    async fn discovery_auth_errors_are_typed_and_never_echo_keys() {
        for protocol in [Protocol::Openai, Protocol::Anthropic] {
            for status in [401, 403, 404, 500] {
                let (url, _requests, task) = server(vec![(
                    status,
                    r#"{"error":{"message":"echo secret-key"}}"#.into(),
                )])
                .await;
                let d = definition("auth-test", protocol, &url, Some("secret-key"));
                let error = discover(&d).await.unwrap_err();
                assert_eq!(is_auth_error(&error), matches!(status, 401 | 403));
                assert!(error.to_string().contains(&format!("HTTP {status}")));
                assert!(!format!("{error:#}").contains("secret-key"));
                task.await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn discovery_paginates_anthropic_and_preserves_capabilities() {
        let (url, mut requests, task) = server(vec![
            (200, r#"{"data":[{"id":"claude-first","max_input_tokens":100000,"capabilities":{"thinking":{"supported":true,"types":{"adaptive":{"supported":true}}},"effort":{"supported":true,"low":{"supported":true},"high":{"supported":true}}}}],"has_more":true,"last_id":"a/b"}"#.into()),
            (200, r#"{"data":[{"id":"claude-second"}],"has_more":false}"#.into()),
        ]).await;
        let d = definition("paged", Protocol::Anthropic, &url, None);
        let choices = discover(&d).await.unwrap();
        assert_eq!(choices.len(), 2);
        assert_eq!(choices[0].efforts, ["low", "high"]);
        let home = tempfile::tempdir().unwrap();
        save(home.path(), &d).unwrap();
        let mut provider =
            build(home.path(), "paged", "claude-first", Some("high".into())).unwrap();
        assert_eq!(provider.context_window(), Some(100000));
        assert_eq!(provider.efforts(), ["low", "high"]);
        provider.set_model("claude-second".into());
        assert_eq!(provider.context_window(), None);
        assert!(!provider.efforts().is_empty());
        task.await.unwrap();
        assert!(requests.try_recv().unwrap().starts_with("GET /v1/models "));
        assert!(requests
            .try_recv()
            .unwrap()
            .starts_with("GET /v1/models?after_id=a%2Fb "));
    }

    #[tokio::test]
    async fn discovery_invalid_empty_and_redirect_responses_are_safe() {
        for (status, body) in [
            (200, "not JSON secret-key"),
            (200, "{}"),
            (200, "{\"data\":[]}"),
            (302, "secret-key"),
        ] {
            let (url, _requests, task) = server(vec![(status, body.into())]).await;
            let d = definition(
                "invalid-discovery",
                Protocol::Openai,
                &url,
                Some("secret-key"),
            );
            let error = discover(&d).await.unwrap_err();
            assert!(!is_auth_error(&error));
            assert!(!format!("{error:#}").contains("secret-key"));
            task.await.unwrap();
        }
    }
}
