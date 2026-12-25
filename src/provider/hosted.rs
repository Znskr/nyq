//! API-key model services: Zalthar (nyq Pro), OpenCode Go, OpenCode Zen,
//! xAI, the Anthropic API and DeepSeek. OpenCode speaks OpenAI-compatible
//! chat completions and serves some models over the Responses or Anthropic
//! Messages protocol (per model, from models.dev); xAI is used through the
//! Responses API; Anthropic (or any Anthropic-compatible endpoint, via
//! `ANTHROPIC_BASE_URL`) through the Messages API; DeepSeek through its own
//! Messages adapter — also picked when an Anthropic-compatible endpoint
//! lives on a `deepseek.com` host. Zalthar speaks OpenAI-compatible chat
//! completions (see [`crate::provider::zalthar`]).
//!
//! API keys come from the service's environment variable (for Anthropic
//! also `ANTHROPIC_AUTH_TOKEN`, sent as a bearer token). Zalthar (nyq Pro),
//! the one service nyq signs in to, falls back to nyq's own
//! `<home>/auth.json` written by `nyq login`; entries other services left
//! there by older versions of nyq are ignored.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use super::{
    anthropic::{self, AnthropicProvider},
    deepseek::{self, DeepSeekProvider},
    openai::OpenAiProvider,
    responses::ResponsesProvider,
    EventSink, Provider,
};
use crate::{
    catalog::{ModelMeta, Models, Protocol},
    models::ModelChoice,
    types::{Request, Response},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Service {
    Zalthar,
    OpencodeGo,
    Opencode,
    Xai,
    Anthropic,
    DeepSeek,
}

/// The Anthropic API, unless `ANTHROPIC_BASE_URL` points elsewhere.
pub const ANTHROPIC_URL: &str = "https://api.anthropic.com/v1";

/// Holds a bearer token for Anthropic-compatible gateways.
pub const ANTHROPIC_AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";

impl Service {
    pub const ALL: [Service; 6] = [
        Service::Zalthar,
        Service::OpencodeGo,
        Service::Opencode,
        Service::Xai,
        Service::Anthropic,
        Service::DeepSeek,
    ];

    /// Provider id, as used by `--provider`, the switcher tab and models.dev.
    pub fn id(self) -> &'static str {
        match self {
            Service::Zalthar => "zalthar",
            Service::OpencodeGo => "opencode-go",
            Service::Opencode => "opencode",
            Service::Xai => "xai",
            Service::Anthropic => "anthropic",
            Service::DeepSeek => "deepseek",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "zalthar" | "nyq-pro" | "nyqpro" => Some(Service::Zalthar),
            "opencode-go" | "go" => Some(Service::OpencodeGo),
            "opencode" | "zen" | "opencode-zen" => Some(Service::Opencode),
            "xai" => Some(Service::Xai),
            "anthropic" | "claude" => Some(Service::Anthropic),
            "deepseek" => Some(Service::DeepSeek),
            _ => None,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Service::Zalthar => "Zalthar (nyq Pro)",
            Service::OpencodeGo => "OpenCode Go",
            Service::Opencode => "OpenCode Zen",
            Service::Xai => "xAI",
            Service::Anthropic => "Anthropic API",
            Service::DeepSeek => "DeepSeek API",
        }
    }

    /// The environment variable holding the API key.
    pub fn key_env(self) -> &'static str {
        match self {
            Service::Zalthar => "ZALTHAR_API_KEY",
            Service::OpencodeGo | Service::Opencode => "OPENCODE_API_KEY",
            Service::Xai => "XAI_API_KEY",
            Service::Anthropic => "ANTHROPIC_API_KEY",
            Service::DeepSeek => "DEEPSEEK_API_KEY",
        }
    }

    /// The model a service starts with (for Anthropic, `ANTHROPIC_MODEL`
    /// when set, as compatible endpoints document it).
    pub fn default_model(self) -> String {
        match self {
            Service::Zalthar => env("NYQ_ZALTHAR_MODEL")
                .unwrap_or_else(|| crate::provider::zalthar::DEFAULT_MODEL.into()),
            Service::OpencodeGo => "glm-5.3".into(),
            Service::Opencode => "claude-sonnet-5-5".into(),
            Service::Xai => "grok-4.7".into(),
            Service::Anthropic => {
                env("ANTHROPIC_MODEL").unwrap_or_else(|| "claude-opus-5-5".into())
            }
            Service::DeepSeek => env("DEEPSEEK_MODEL").unwrap_or_else(|| "deepseek-v4-pro".into()),
        }
    }

    /// API base URL; `NYQ_<SERVICE>_BASE_URL` overrides it (for Anthropic
    /// also `ANTHROPIC_BASE_URL`, for DeepSeek also `DEEPSEEK_BASE_URL`,
    /// each given with or without the `/v1`). Overrides are honoured only
    /// when they are secure URLs (https, or http to a loopback host). For
    /// Zalthar, the `base_url` stored by `nyq login zalthar` takes
    /// precedence when a profile is known — see
    /// [`crate::provider::zalthar::chat_base_url`].
    pub fn base_url(self) -> String {
        let (var, default) = match self {
            Service::Zalthar => {
                return crate::http::secure_env("NYQ_ZALTHAR_BASE_URL").unwrap_or_else(|| {
                    format!(
                        "{}/v1",
                        crate::provider::zalthar::api_url().trim_end_matches('/')
                    )
                })
            }
            Service::OpencodeGo => ("NYQ_OPENCODE_GO_BASE_URL", "https://opencode.ai/zen/go/v1"),
            Service::Opencode => ("NYQ_OPENCODE_BASE_URL", "https://opencode.ai/zen/v1"),
            Service::Xai => ("NYQ_XAI_BASE_URL", "https://api.x.ai/v1"),
            Service::Anthropic => {
                return match crate::http::secure_env("NYQ_ANTHROPIC_BASE_URL")
                    .or_else(|| crate::http::secure_env("ANTHROPIC_BASE_URL"))
                {
                    Some(url) => anthropic_base(&url),
                    None => ANTHROPIC_URL.into(),
                };
            }
            Service::DeepSeek => {
                return match crate::http::secure_env("NYQ_DEEPSEEK_BASE_URL")
                    .or_else(|| crate::http::secure_env("DEEPSEEK_BASE_URL"))
                {
                    Some(url) => anthropic_base(&url),
                    None => anthropic_base("https://api.deepseek.com/anthropic"),
                };
            }
        };
        crate::http::secure_env(var).unwrap_or_else(|| default.into())
    }

    /// The models.dev provider whose catalog describes (and prices) this
    /// service's models. An Anthropic-compatible endpoint of a known vendor
    /// uses that vendor's catalog.
    pub fn catalog_id(self) -> &'static str {
        if self != Service::Anthropic {
            return self.id();
        }
        let base = self.base_url();
        let is = |domain: &str| host_is(&base, domain);
        if is("deepseek.com") {
            "deepseek"
        } else if is("moonshot.ai") || is("moonshot.cn") {
            "moonshotai"
        } else if is("minimax.io") || is("minimaxi.com") {
            "minimax"
        } else if is("z.ai") {
            "zai"
        } else if is("bigmodel.cn") {
            "zhipuai"
        } else {
            "anthropic"
        }
    }
}

fn env(var: &str) -> Option<String> {
    std::env::var(var)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Whether `base_url`'s host is `domain` or a subdomain of it.
pub fn host_is(base_url: &str, domain: &str) -> bool {
    let host = reqwest::Url::parse(base_url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    host == domain || host.ends_with(&format!(".{domain}"))
}

/// A Messages API base ending in `/v1`: SDK-style bases
/// (`https://api.deepseek.com/anthropic`) get it appended; a pasted
/// `…/v1/messages` loses the endpoint.
pub fn anthropic_base(url: &str) -> String {
    let url = url.trim().trim_end_matches('/');
    let url = url
        .strip_suffix("/messages")
        .unwrap_or(url)
        .trim_end_matches('/');
    if url.ends_with("/v1") {
        url.to_owned()
    } else {
        format!("{url}/v1")
    }
}

fn own_auth(home: &Path) -> PathBuf {
    home.join("auth.json")
}

fn read_key(path: &Path, id: &str) -> Option<String> {
    let v: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    v[id]["key"]
        .as_str()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
}

/// The API key for `service`, or None when it is not configured: its
/// environment variable (Anthropic: then `ANTHROPIC_AUTH_TOKEN`); for
/// Zalthar, then nyq's own sign-in in `auth.json`.
pub fn api_key(home: &Path, service: Service) -> Option<String> {
    if let Some(key) = crate::embed::keys::hosted(service) {
        return Some(key);
    }
    if let Some(key) = env(service.key_env()) {
        return Some(key);
    }
    if service == Service::Anthropic {
        if let Some(token) = env(ANTHROPIC_AUTH_TOKEN) {
            return Some(token);
        }
    }
    stored_key(home, service)
}

/// nyq's own stored key for `service`. Only the nyq Pro sign-in is read;
/// keys older versions stored for other services are ignored.
fn stored_key(home: &Path, service: Service) -> Option<String> {
    (service == Service::Zalthar)
        .then(|| read_key(&own_auth(home), service.id()))
        .flatten()
}

/// Where `service`'s key comes from (same precedence as [`api_key`]): its
/// environment variable, or nyq's `auth.json` (nyq Pro only).
pub fn key_source(home: &Path, service: Service) -> Option<String> {
    if env(service.key_env()).is_some() {
        return Some(service.key_env().into());
    }
    if bearer(service) {
        return Some(ANTHROPIC_AUTH_TOKEN.into());
    }
    stored_key(home, service).map(|_| "stored by nyq".into())
}

/// Whether [`api_key`] is a bearer token (`ANTHROPIC_AUTH_TOKEN`, used when
/// `ANTHROPIC_API_KEY` is unset) rather than an `x-api-key` key.
pub fn bearer(service: Service) -> bool {
    service == Service::Anthropic
        && crate::embed::keys::hosted(service).is_none()
        && env(service.key_env()).is_none()
        && env(ANTHROPIC_AUTH_TOKEN).is_some()
}

pub(crate) fn read_own(home: &Path) -> Result<serde_json::Map<String, Value>> {
    match std::fs::read(own_auth(home)) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("parsing auth.json"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Default::default()),
        Err(e) => Err(e).context("reading auth.json"),
    }
}

/// Store `key` for `service` in `<home>/auth.json` (mode 0600). Only the
/// nyq Pro key is read back (see [`api_key`]).
pub fn save_key(home: &Path, service: Service, key: &str) -> Result<()> {
    let key = key.trim();
    anyhow::ensure!(!key.is_empty(), "the API key is empty");
    let mut all = read_own(home)?;
    all.insert(service.id().into(), json!({"type":"api","key":key}));
    crate::config::write_private(&own_auth(home), &serde_json::to_vec_pretty(&all)?)
}

/// Remove nyq's stored key for `service`; false if there was none.
pub fn remove_key(home: &Path, service: Service) -> Result<bool> {
    let mut all = read_own(home)?;
    if all.remove(service.id()).is_none() {
        return Ok(false);
    }
    crate::config::write_private(&own_auth(home), &serde_json::to_vec_pretty(&all)?)?;
    Ok(true)
}

/// A provider has no key or sign-in yet. Says how to get one.
#[derive(Debug)]
pub struct MissingKey(String);

impl std::fmt::Display for MissingKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for MissingKey {}

pub struct HostedProvider {
    pub service: Service,
    pub base_url: String,
    pub api_key: String,
    /// Send the key as a bearer token (Anthropic: `ANTHROPIC_AUTH_TOKEN`).
    pub bearer: bool,
    pub model: String,
    pub effort: Option<String>,
    /// Fast mode was asked for; it applies while the model offers it.
    fast: bool,
    session: String,
    models: Arc<Models>,
    /// models.dev provider id for metadata and prices.
    catalog: String,
    /// Wire state DeepSeek remembers between requests of a conversation.
    deepseek: Arc<Mutex<deepseek::State>>,
}

/// Whether the Messages API at `base_url` offers fast mode for `model`: only
/// Anthropic's own is known to.
fn fast_at(base_url: &str, model: &str) -> bool {
    host_is(base_url, "anthropic.com") && anthropic::offers_fast(model)
}

/// [`Provider::supports_fast`] for a hosted model that is not in use.
pub(crate) fn offers_fast(provider: &str, model: &str) -> bool {
    provider == Service::Anthropic.id() && fast_at(&Service::Anthropic.base_url(), model)
}

impl HostedProvider {
    pub fn new(
        service: Service,
        base_url: String,
        api_key: String,
        model: String,
        effort: Option<String>,
        models: Arc<Models>,
    ) -> Self {
        Self {
            service,
            base_url,
            api_key,
            bearer: false,
            model,
            effort: effort.filter(|e| e != "auto"),
            fast: false,
            session: uuid::Uuid::new_v4().to_string(),
            models,
            catalog: service.id().into(),
            deepseek: Arc::new(Mutex::new(deepseek::State::default())),
        }
    }

    /// Build from the environment and profile: key, base URL, models.dev data.
    pub fn configured(
        home: &Path,
        service: Service,
        model: String,
        effort: Option<String>,
    ) -> Result<Self> {
        let key = api_key(home, service).ok_or_else(|| MissingKey(match service {
            Service::Zalthar => format!(
                "nyq Pro needs a sign-in: run `nyq login` (or set {})",
                service.key_env()
            ),
            Service::Anthropic => format!(
                "the Anthropic API needs an API key: set ANTHROPIC_API_KEY (or {ANTHROPIC_AUTH_TOKEN} for a bearer token)"
            ),
            _ => format!("{} needs an API key: set {}", service.title(), service.key_env()),
        }))?;
        let catalog = service.catalog_id();
        let models = crate::catalog::load(home, catalog);
        // Zalthar's sign-in stores the gateway's `base_url`/`default_model`;
        // they win over the compiled defaults (the env overrides still win).
        let (base_url, model) = if service == Service::Zalthar {
            (
                crate::provider::zalthar::chat_base_url(home),
                if model == service.default_model() {
                    crate::provider::zalthar::default_model(home)
                } else {
                    model
                },
            )
        } else {
            (service.base_url(), model)
        };
        let mut provider = Self::new(service, base_url, key, model, effort, Arc::new(models));
        provider.bearer = bearer(service);
        provider.catalog = catalog.into();
        Ok(provider)
    }

    /// The key to send: the embedding program's for this request, if any.
    fn key(&self) -> Option<String> {
        crate::embed::keys::current(self.service.id(), Some(&self.api_key))
    }

    fn meta(&self) -> Option<&ModelMeta> {
        self.models.get(&self.model)
    }

    /// What the Models API said about the current model (Anthropic only).
    fn info(&self) -> Option<anthropic::ModelInfo> {
        (self.service == Service::Anthropic)
            .then(|| anthropic::known(&self.base_url, &self.model).flatten())
            .flatten()
    }

    /// What the model listing said (DeepSeek only).
    fn deepseek_info(&self) -> Option<deepseek::ListedModel> {
        self.is_deepseek()
            .then(|| deepseek::known(&self.base_url, &self.model).flatten())
            .flatten()
    }

    /// Streams through the DeepSeek adapter: the DeepSeek service, or an
    /// Anthropic service pointed at a `deepseek.com` endpoint.
    fn is_deepseek(&self) -> bool {
        self.service == Service::DeepSeek
            || (self.service == Service::Anthropic && host_is(&self.base_url, "deepseek.com"))
    }

    pub fn protocol(&self) -> Protocol {
        match self.service {
            Service::Zalthar => Protocol::Chat,
            Service::Xai => Protocol::Responses,
            Service::Anthropic | Service::DeepSeek => Protocol::Anthropic,
            // A missing catalog used to force chat completions for every model.
            Service::OpencodeGo | Service::Opencode => self
                .meta()
                .map_or_else(|| infer_protocol(&self.model), ModelMeta::protocol),
        }
    }

    fn headers(&self) -> Vec<(String, String)> {
        let mut headers = vec![(
            "User-Agent".to_string(),
            crate::config::USER_AGENT.to_string(),
        )];
        match self.service {
            Service::OpencodeGo | Service::Opencode => {
                headers.push(("x-opencode-session".into(), self.session.clone()))
            }
            // Routes a conversation to the same cache.
            Service::Xai => headers.push(("x-grok-conv-id".into(), self.session.clone())),
            // DeepSeek sends its conversation id on the request itself.
            Service::Zalthar | Service::Anthropic | Service::DeepSeek => {}
        }
        headers
    }

    fn chat(&self) -> OpenAiProvider {
        OpenAiProvider {
            effort: self.effort.clone(),
            headers: self.headers(),
            reasoning_field: self.meta().and_then(|m| m.interleaved.clone()),
            ..OpenAiProvider::with_label(
                self.service.id().into(),
                self.base_url.clone(),
                self.key(),
                self.model.clone(),
            )
        }
    }

    /// Models from `GET {base}/models`, described with models.dev metadata.
    /// Image, video and embedding models, and models served over protocols
    /// nyq does not speak, are left out.
    pub async fn list_models(&self) -> Result<Vec<ModelChoice>> {
        let (id, own) = (self.service.id(), Some(self.api_key.as_str()));
        crate::embed::keys::for_request(id, &self.model, own, self.fetch_models()).await
    }

    async fn fetch_models(&self) -> Result<Vec<ModelChoice>> {
        if self.service == Service::Zalthar {
            return self.list_zalthar_report().await.0;
        }
        if self.is_deepseek() {
            return self.list_deepseek().await;
        }
        if self.service == Service::Anthropic {
            return self.list_anthropic().await;
        }
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            self.chat().list_models_detailed(),
        )
        .await
        .context("timed out listing models")??;
        super::remember_listing(
            self.service.id(),
            listed.iter().map(|m| m.id.clone()).collect(),
            Vec::new(),
        );
        Ok(listed
            .into_iter()
            .filter_map(|m| {
                let meta = self.models.get(&m.id);
                if meta.is_some_and(|meta| {
                    !meta.text_output || meta.npm.as_deref() == Some("@ai-sdk/google")
                }) {
                    return None;
                }
                Some(ModelChoice {
                    provider: self.service.id().into(),
                    context_window: m.context_window.or(meta.and_then(|x| x.context)),
                    efforts: meta.map(|x| x.efforts.clone()).unwrap_or_default(),
                    price: meta.and_then(ModelMeta::price),
                    model: m.id,
                })
            })
            .collect())
    }

    /// The model list plus a warning when a deliberate partial fallback was used.
    pub async fn list_models_report(&self) -> (Result<Vec<ModelChoice>>, Option<String>) {
        if self.service == Service::Zalthar {
            return self.list_zalthar_report().await;
        }
        (self.list_models().await, None)
    }
}

impl HostedProvider {
    /// `GET {base}/models` on the Zalthar gateway; the configured model
    /// alone when the listing is empty or unreachable (a refused key still
    /// fails). Listed models default to the bundled model's context.
    async fn list_zalthar_report(&self) -> (Result<Vec<ModelChoice>>, Option<String>) {
        let choice = |id: String, context: Option<u64>| ModelChoice {
            provider: self.service.id().into(),
            context_window: Some(context.unwrap_or(crate::provider::zalthar::CONTEXT_WINDOW)),
            price: Some("included in nyq Pro".into()),
            model: id,
            ..Default::default()
        };
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            self.chat().list_models_detailed(),
        )
        .await
        .context("timed out listing models");
        let error = match listed {
            Ok(Ok(models)) if !models.is_empty() => {
                super::remember_listing(
                    self.service.id(),
                    models.iter().map(|m| m.id.clone()).collect(),
                    Vec::new(),
                );
                return (
                    Ok(models
                        .into_iter()
                        .map(|m| choice(m.id, m.context_window))
                        .collect()),
                    None,
                );
            }
            Ok(Ok(_)) => anyhow::anyhow!("the endpoint lists no models"),
            Ok(Err(e)) => e,
            Err(e) => e,
        };
        // A refused key is not something the default model can paper over.
        if error.chain().any(|c| {
            c.downcast_ref::<super::sse::HttpError>()
                .is_some_and(|e| matches!(e.status, 401 | 403))
        }) {
            return (Err(error), None);
        }
        (
            Ok(vec![choice(self.model.clone(), None)]),
            Some("could not load the live model catalog; showing the configured model only".into()),
        )
    }

    /// The Models API's list; when the endpoint has none (many compatible
    /// ones), the models.dev catalog for it plus the current model.
    async fn list_anthropic(&self) -> Result<Vec<ModelChoice>> {
        let choice = |id: String, context: Option<u64>, efforts: Vec<String>| {
            let meta = self.models.get(&id);
            ModelChoice {
                provider: self.service.id().into(),
                context_window: context.or(meta.and_then(|m| m.context)),
                efforts: if efforts.is_empty() {
                    self.efforts_for(&id, None)
                } else {
                    efforts
                },
                price: meta.and_then(ModelMeta::price),
                model: id,
            }
        };
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            anthropic::list_models(&self.base_url, self.key().as_deref(), self.bearer),
        )
        .await
        .context("timed out listing models");
        let error = match listed {
            Ok(Ok(models)) if !models.is_empty() => {
                super::remember_listing(
                    self.service.id(),
                    models.iter().map(|m| m.id.clone()).collect(),
                    Vec::new(),
                );
                return Ok(models
                    .into_iter()
                    .map(|m| choice(m.id, m.context, m.efforts))
                    .collect());
            }
            Ok(Ok(_)) => anyhow::anyhow!("the endpoint lists no models"),
            Ok(Err(e)) => e,
            Err(e) => e,
        };
        // A refused key is not something the catalog can paper over.
        if error.chain().any(|c| {
            c.downcast_ref::<super::sse::HttpError>()
                .is_some_and(|e| matches!(e.status, 401 | 403))
        }) {
            return Err(error);
        }
        let mut ids: Vec<String> = self
            .models
            .iter()
            .filter(|(_, m)| m.text_output)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        if !ids.contains(&self.model) {
            ids.insert(0, self.model.clone());
        }
        Ok(ids
            .into_iter()
            .map(|id| choice(id, None, Vec::new()))
            .collect())
    }

    /// DeepSeek's `GET {origin}/models`; when the endpoint has none, the
    /// catalog's text models plus the two stock ones and the current model.
    async fn list_deepseek(&self) -> Result<Vec<ModelChoice>> {
        let choice = |id: String, listed: Option<&deepseek::ListedModel>| {
            let meta = self.models.get(&id);
            ModelChoice {
                provider: self.service.id().into(),
                context_window: Some(deepseek::context_window(
                    &id,
                    listed,
                    meta,
                    deepseek::is_official(&self.base_url),
                )),
                efforts: meta
                    .map(|m| m.efforts.clone())
                    .filter(|e| !e.is_empty())
                    .unwrap_or_else(|| deepseek::EFFORTS.map(String::from).to_vec()),
                price: meta.and_then(ModelMeta::price),
                model: id,
            }
        };
        let listed = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            deepseek::list_models(&self.base_url, self.key().as_deref()),
        )
        .await
        .context("timed out listing models");
        let error = match listed {
            Ok(Ok(models)) if !models.is_empty() => {
                super::remember_listing(
                    self.service.id(),
                    models.iter().map(|m| m.id.clone()).collect(),
                    Vec::new(),
                );
                return Ok(models
                    .into_iter()
                    .map(|m| choice(m.id.clone(), Some(&m)))
                    .collect());
            }
            Ok(Ok(_)) => anyhow::anyhow!("the endpoint lists no models"),
            Ok(Err(e)) => e,
            Err(e) => e,
        };
        // A refused key is not something the catalog can paper over.
        if error.chain().any(|c| {
            c.downcast_ref::<super::sse::HttpError>()
                .is_some_and(|e| matches!(e.status, 401 | 403))
        }) {
            return Err(error);
        }
        let mut ids: Vec<String> = self
            .models
            .iter()
            .filter(|(_, m)| m.text_output)
            .map(|(id, _)| id.clone())
            .collect();
        for known in ["deepseek-v4-pro", "deepseek-flash"] {
            if !ids.iter().any(|id| id == known) {
                ids.push(known.into());
            }
        }
        ids.sort();
        if !ids.contains(&self.model) {
            ids.insert(0, self.model.clone());
        }
        Ok(ids.into_iter().map(|id| choice(id, None)).collect())
    }

    /// Efforts for `id`: the Models API's, else the catalog's, else the
    /// defaults for how the model thinks.
    fn efforts_for(&self, id: &str, info: Option<&anthropic::ModelInfo>) -> Vec<String> {
        if let Some(info) =
            info.filter(|i| i.thinking != anthropic::Thinking::Unknown || !i.efforts.is_empty())
        {
            return info.efforts.clone();
        }
        match self
            .models
            .get(id)
            .map(|m| m.efforts.clone())
            .filter(|e| !e.is_empty())
        {
            Some(efforts) => efforts,
            None => anthropic::default_efforts(id),
        }
    }

    async fn stream_anthropic(
        &self,
        req: Request<'_>,
        on_event: EventSink<'_>,
    ) -> Result<Response> {
        let info = anthropic::describe(
            &self.base_url,
            self.key().as_deref(),
            self.bearer,
            &self.model,
        )
        .await;
        let mut provider = AnthropicProvider::new(
            self.service.id().into(),
            self.base_url.clone(),
            self.key(),
            self.model.clone(),
        );
        provider.bearer = self.bearer;
        provider.effort = self.effort.clone();
        provider.headers = self.headers();
        provider.think_by_default = true;
        provider.fast = self.fast();
        provider.thinking = info
            .as_ref()
            .map_or(anthropic::Thinking::Unknown, |i| i.thinking);
        if let Some(output) = info
            .as_ref()
            .and_then(|i| i.max_output)
            .or_else(|| self.meta().and_then(|m| m.output))
        {
            provider.max_tokens = output.clamp(1_024, 64_000);
        }
        if let Some(n) = deepseek::configured_max_output() {
            provider.max_tokens = n;
        }
        provider.stream(req, on_event).await
    }

    async fn stream_deepseek(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let listed = deepseek::describe(&self.base_url, self.key().as_deref(), &self.model).await;
        let mut provider = DeepSeekProvider::new(
            self.service.id().into(),
            self.base_url.clone(),
            self.key(),
            self.model.clone(),
        );
        provider.effort = self.effort.clone();
        provider.headers = self.headers();
        provider.caps = deepseek::capabilities(&self.model, listed.as_ref(), self.meta());
        let official = deepseek::is_official(&self.base_url);
        provider.max_tokens = deepseek::max_tokens(listed.as_ref(), self.meta(), official);
        provider.context_window =
            deepseek::context_window(&self.model, listed.as_ref(), self.meta(), official);
        provider.session = Some(self.session.clone());
        provider.state = Arc::clone(&self.deepseek);
        provider.stream(req, on_event).await
    }
}

/// Backstop when models.dev has no row for this id.
fn infer_protocol(model: &str) -> Protocol {
    let id = model.to_ascii_lowercase();
    if id.starts_with("claude") {
        Protocol::Anthropic
    } else if id.starts_with("grok") || id.starts_with("gpt") {
        Protocol::Responses
    } else {
        Protocol::Chat
    }
}

#[async_trait::async_trait]
impl Provider for HostedProvider {
    fn name(&self) -> &str {
        self.service.id()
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
    fn endpoint(&self) -> Option<String> {
        Some(self.base_url.clone())
    }
    fn pricing_provider(&self) -> &str {
        &self.catalog
    }
    fn efforts(&self) -> Vec<String> {
        if self.is_deepseek() {
            return self
                .meta()
                .map(|m| m.efforts.clone())
                .filter(|e| !e.is_empty())
                .unwrap_or_else(|| deepseek::EFFORTS.map(String::from).to_vec());
        }
        if self.service == Service::Anthropic {
            return self.efforts_for(&self.model, self.info().as_ref());
        }
        self.meta().map(|m| m.efforts.clone()).unwrap_or_default()
    }
    fn context_window(&self) -> Option<u64> {
        if self.service == Service::Zalthar {
            return Some(
                self.meta()
                    .and_then(|m| m.context)
                    .unwrap_or(crate::provider::zalthar::CONTEXT_WINDOW),
            );
        }
        if self.is_deepseek() {
            return Some(deepseek::context_window(
                &self.model,
                self.deepseek_info().as_ref(),
                self.meta(),
                deepseek::is_official(&self.base_url),
            ));
        }
        self.info()
            .and_then(|i| i.context)
            .or_else(|| self.meta().and_then(|m| m.context))
    }
    fn max_output_tokens(&self) -> Option<u64> {
        // Matches the cap `stream_deepseek` / `stream_anthropic` sends, so
        // compaction keeps room for it; other protocols send none. Zalthar's
        // cap is server-side but compaction should still keep room for it.
        if self.service == Service::Zalthar {
            return Some(crate::provider::zalthar::MAX_OUTPUT_TOKENS);
        }
        if self.is_deepseek() {
            return Some(deepseek::max_tokens(
                self.deepseek_info().as_ref(),
                self.meta(),
                deepseek::is_official(&self.base_url),
            ));
        }
        (self.service == Service::Anthropic).then(|| {
            deepseek::configured_max_output().unwrap_or_else(|| {
                self.info()
                    .and_then(|i| i.max_output)
                    .or_else(|| self.meta().and_then(|m| m.output))
                    .map_or(32_000, |o| o.clamp(1_024, 64_000))
            })
        })
    }
    fn set_conversation(&mut self, id: &str) {
        if self.session != id {
            // Another conversation (`/new`, `/resume`): DeepSeek's remembered
            // system and tool baselines belong to the old one.
            *self.deepseek.lock().unwrap_or_else(|e| e.into_inner()) = deepseek::State::default();
        }
        self.session = id.to_string();
    }
    fn fast(&self) -> bool {
        self.fast && self.supports_fast()
    }
    fn set_fast(&mut self, fast: bool) {
        self.fast = fast;
    }
    fn supports_fast(&self) -> bool {
        self.service == Service::Anthropic && fast_at(&self.base_url, &self.model)
    }
    fn fork(&self) -> Box<dyn Provider> {
        let mut fork = Self::new(
            self.service,
            self.base_url.clone(),
            self.api_key.clone(),
            self.model.clone(),
            self.effort.clone(),
            Arc::clone(&self.models),
        );
        fork.session = uuid::Uuid::new_v4().to_string();
        fork.bearer = self.bearer;
        fork.fast = self.fast;
        fork.catalog = self.catalog.clone();
        Box::new(fork)
    }
    async fn stream(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        let (id, own) = (self.service.id(), Some(self.api_key.as_str()));
        let sent = self.stream_as_is(req, on_event);
        crate::embed::keys::for_request(id, &self.model, own, sent).await
    }
}

impl HostedProvider {
    async fn stream_as_is(&self, req: Request<'_>, on_event: EventSink<'_>) -> Result<Response> {
        if self.is_deepseek() {
            return self.stream_deepseek(req, on_event).await;
        }
        if self.service == Service::Anthropic {
            return self.stream_anthropic(req, on_event).await;
        }
        let label = self.service.id().to_string();
        match self.protocol() {
            Protocol::Chat => self.chat().stream(req, on_event).await,
            Protocol::Responses => {
                let provider = ResponsesProvider {
                    label,
                    base_url: self.base_url.clone(),
                    api_key: self.key(),
                    model: self.model.clone(),
                    effort: self.effort.clone(),
                    headers: self.headers(),
                };
                provider.send(req, on_event).await
            }
            Protocol::Anthropic => {
                let mut provider = AnthropicProvider::new(
                    label,
                    self.base_url.clone(),
                    self.key(),
                    self.model.clone(),
                );
                provider.effort = self.effort.clone();
                provider.headers = self.headers();
                if let Some(output) = self.meta().and_then(|m| m.output) {
                    provider.max_tokens = output.clamp(1_024, 64_000);
                }
                provider.stream(req, on_event).await
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::{
        catalog::ModelMeta,
        provider::sse::tests::{events, server, ENV},
        types::Item,
    };

    fn models() -> Arc<Models> {
        let meta = |npm: Option<&str>| ModelMeta {
            npm: npm.map(str::to_owned),
            text_output: true,
            ..ModelMeta::default()
        };
        let mut models = Models::new();
        models.insert(
            "glm".into(),
            ModelMeta {
                interleaved: Some("reasoning_content".into()),
                efforts: vec!["low".into(), "high".into()],
                context: Some(1000),
                cost: Some((1.0, 2.0)),
                ..meta(None)
            },
        );
        models.insert("grok".into(), meta(Some("@ai-sdk/openai")));
        models.insert(
            "claude".into(),
            ModelMeta {
                output: Some(128_000),
                ..meta(Some("@ai-sdk/anthropic"))
            },
        );
        models.insert("gemini".into(), meta(Some("@ai-sdk/google")));
        models.insert(
            "imagine".into(),
            ModelMeta {
                text_output: false,
                ..meta(None)
            },
        );
        Arc::new(models)
    }

    fn provider(service: Service, url: &str, model: &str) -> HostedProvider {
        HostedProvider::new(
            service,
            url.into(),
            "sk-test".into(),
            model.into(),
            None,
            models(),
        )
    }

    fn body_of(request: &str) -> Value {
        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    #[test]
    fn protocol_selection() {
        let p = |s, m| provider(s, "http://unused", m).protocol();
        assert_eq!(p(Service::OpencodeGo, "glm"), Protocol::Chat);
        assert_eq!(p(Service::OpencodeGo, "grok"), Protocol::Responses);
        assert_eq!(p(Service::Opencode, "claude"), Protocol::Anthropic);
        assert_eq!(p(Service::Opencode, "unknown"), Protocol::Chat);
        let bare = |model: &str| {
            HostedProvider::new(
                Service::Opencode,
                "http://unused".into(),
                "k".into(),
                model.into(),
                None,
                Arc::new(Models::new()),
            )
            .protocol()
        };
        assert_eq!(bare("claude-sonnet-4"), Protocol::Anthropic);
        assert_eq!(bare("Claude-Opus"), Protocol::Anthropic);
        assert_eq!(bare("gpt-5.5"), Protocol::Responses);
        assert_eq!(bare("grok-4"), Protocol::Responses);
        assert_eq!(bare("glm-5"), Protocol::Chat);
        assert_eq!(p(Service::Xai, "anything"), Protocol::Responses);
        assert_eq!(p(Service::DeepSeek, "deepseek-v4-pro"), Protocol::Anthropic);
        assert!(Service::parse("vercel").is_none());
        assert!(Service::parse("grok").is_none());
        assert!(Service::parse("Grok").is_none());
        assert!(Service::parse("codex").is_none());
        for s in Service::ALL {
            assert_eq!(Service::parse(s.id()), Some(s));
        }
    }

    #[tokio::test]
    async fn each_protocol_sends_session_and_user_agent() {
        let chat = events(&[
            json!({"choices":[{"index":0,"delta":{"content":"a"},"finish_reason":"stop"}]}),
        ]);
        let responses = events(&[
            json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","content":[{"type":"output_text","text":"b"}]}}),
            json!({"type":"response.completed","response":{}}),
        ]);
        let messages = events(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"c"}}),
            json!({"type":"message_stop"}),
        ]);
        let (url, mut requests, task) =
            server(vec![(200, chat), (200, responses), (200, messages)]).await;
        let base = format!("{url}/zen/go/v1");
        let mut p = provider(Service::OpencodeGo, &base, "glm");
        p.set_conversation("conv-1");
        p.set_effort(Some("high".into()));
        let items = [
            Item::user("hi"),
            Item::Reasoning {
                id: None,
                summary: "r".into(),
                encrypted: None,
            },
            Item::Assistant { text: "x".into() },
            Item::user("again"),
        ];
        let mut texts = Vec::new();
        for model in ["glm", "grok", "claude"] {
            p.set_model(model.into());
            let r = p
                .stream(
                    Request {
                        system: "s",
                        items: &items,
                        tools: &[],
                    },
                    &mut |_| {},
                )
                .await
                .unwrap();
            texts.push(r.items);
        }
        assert_eq!(
            texts,
            ["a", "b", "c"].map(|t| vec![Item::Assistant { text: t.into() }])
        );
        let version = format!("user-agent: nyq/{}", env!("CARGO_PKG_VERSION"));
        for (path, auth) in [
            ("/chat/completions", "authorization: bearer sk-test"),
            ("/responses", "authorization: bearer sk-test"),
            ("/messages", "x-api-key: sk-test"),
        ] {
            let request = requests.recv().await.unwrap();
            let lower = request.to_lowercase();
            assert!(
                lower.starts_with(&format!("post /zen/go/v1{path} ")),
                "{lower}"
            );
            for header in [auth, "x-opencode-session: conv-1", &version] {
                assert!(lower.contains(header), "{path}: {header}");
            }
            let body = body_of(&request);
            match path {
                "/chat/completions" => {
                    assert_eq!(body["reasoning_effort"], "high");
                    assert_eq!(body["messages"][2]["reasoning_content"], "r");
                }
                "/responses" => assert_eq!(body["reasoning"]["effort"], "high"),
                _ => {
                    assert_eq!(body["max_tokens"], 64_000);
                    assert_eq!(body["thinking"]["type"], "adaptive");
                }
            }
        }
        task.await.unwrap();
        // Forks get their own conversation id.
        let fork = p.fork();
        assert_eq!(
            (fork.name(), fork.model(), fork.effort()),
            ("opencode-go", "claude", Some("high"))
        );
    }

    #[tokio::test]
    async fn xai_uses_responses_with_conversation_id() {
        let responses = events(&[json!({"type":"response.completed","response":{}})]);
        let (url, mut requests, task) = server(vec![(200, responses)]).await;
        let mut xai = provider(Service::Xai, &url, "grok-x");
        xai.set_conversation("c");
        xai.stream(
            Request {
                system: "",
                items: &[],
                tools: &[],
            },
            &mut |_| {},
        )
        .await
        .unwrap();
        let first = requests.recv().await.unwrap();
        assert!(first.starts_with("POST /responses "));
        assert!(first.to_lowercase().contains("x-grok-conv-id: c"));
        task.await.unwrap();
    }

    #[tokio::test]
    async fn listing_uses_metadata() {
        let (url, mut requests, task) = server(vec![(
            200,
            json!({"data":[{"id":"glm"},{"id":"imagine"},{"id":"gemini"},{"id":"fresh"}]})
                .to_string(),
        )])
        .await;
        let models = provider(Service::OpencodeGo, &url, "glm")
            .list_models()
            .await
            .unwrap();
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["glm", "fresh"]
        );
        assert_eq!(models[0].efforts, ["low", "high"]);
        assert_eq!(models[0].context_window, Some(1000));
        assert_eq!(models[0].price.as_deref(), Some("$1/$2 per 1M"));
        assert_eq!(models[1].provider, "opencode-go");
        let request = requests.recv().await.unwrap().to_lowercase();
        assert!(
            request.starts_with("get /models ")
                && request.contains("authorization: bearer sk-test")
        );
        task.await.unwrap();
    }

    #[test]
    fn key_precedence() {
        let _lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
        let keys = [
            "HOME",
            "XDG_DATA_HOME",
            "OPENCODE_API_KEY",
            "XAI_API_KEY",
            "ZALTHAR_API_KEY",
        ];
        let saved: Vec<_> = keys.iter().map(|k| (*k, std::env::var_os(k))).collect();
        let user = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", user.path());
        for k in &keys[1..] {
            std::env::remove_var(k);
        }
        let home = home.path();
        assert_eq!(api_key(home, Service::OpencodeGo), None);
        // Keys older versions stored for hosted services (`nyq login xai`, …)
        // are ignored; only the nyq Pro sign-in is read back.
        save_key(home, Service::OpencodeGo, " own-go \n").unwrap();
        save_key(home, Service::Xai, "own-xai").unwrap();
        save_key(home, Service::Zalthar, " own-pro ").unwrap();
        for service in [Service::OpencodeGo, Service::Opencode, Service::Xai] {
            assert_eq!(
                (api_key(home, service), key_source(home, service)),
                (None, None)
            );
        }
        assert_eq!(api_key(home, Service::Zalthar).as_deref(), Some("own-pro"));
        assert_eq!(
            key_source(home, Service::Zalthar).as_deref(),
            Some("stored by nyq")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(home.join("auth.json"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        // The OpenCode CLI's own login is not reused.
        #[cfg(unix)]
        {
            let cli = user.path().join(".local/share/opencode");
            std::fs::create_dir_all(&cli).unwrap();
            std::fs::write(cli.join("auth.json"), r#"{"opencode-go":{"type":"api","key":"cli-go"},"opencode":{"type":"api","key":"cli-zen"}}"#).unwrap();
        }
        let xdg = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(xdg.path().join("opencode")).unwrap();
        std::fs::write(
            xdg.path().join("opencode/auth.json"),
            r#"{"opencode-go":{"key":"xdg-go"}}"#,
        )
        .unwrap();
        std::env::set_var("XDG_DATA_HOME", xdg.path());
        assert_eq!(api_key(home, Service::OpencodeGo), None);
        assert_eq!(api_key(home, Service::Opencode), None);
        // The environment is how hosted services are configured, and wins
        // over the stored nyq Pro key too.
        std::env::set_var("OPENCODE_API_KEY", "env-key");
        std::env::set_var("XAI_API_KEY", "env-xai");
        std::env::set_var("ZALTHAR_API_KEY", "env-pro");
        assert_eq!(
            api_key(home, Service::OpencodeGo).as_deref(),
            Some("env-key")
        );
        assert_eq!(api_key(home, Service::Xai).as_deref(), Some("env-xai"));
        assert_eq!(api_key(home, Service::Zalthar).as_deref(), Some("env-pro"));
        assert_eq!(
            key_source(home, Service::Xai).as_deref(),
            Some("XAI_API_KEY")
        );
        std::env::remove_var("ZALTHAR_API_KEY");
        // Leftover entries can still be removed.
        assert!(remove_key(home, Service::Xai).unwrap());
        assert!(!remove_key(home, Service::Xai).unwrap());
        assert_eq!(
            read_key(&home.join("auth.json"), "opencode-go").as_deref(),
            Some("own-go")
        );
        assert_eq!(api_key(home, Service::Zalthar).as_deref(), Some("own-pro"));
        assert!(save_key(home, Service::Zalthar, "  ").is_err());
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    const ANTHROPIC_VARS: [&str; 11] = [
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_BASE_URL",
        "NYQ_ANTHROPIC_BASE_URL",
        "ANTHROPIC_MODEL",
        "DEEPSEEK_API_KEY",
        "DEEPSEEK_BASE_URL",
        "NYQ_DEEPSEEK_BASE_URL",
        "DEEPSEEK_MODEL",
        "HOME",
        "XDG_DATA_HOME",
    ];

    /// Clears the Anthropic variables for a test; restores them on drop.
    struct AnthropicEnv(
        Vec<(&'static str, Option<std::ffi::OsString>)>,
        #[allow(dead_code)] std::sync::MutexGuard<'static, ()>,
    );
    impl AnthropicEnv {
        fn new() -> Self {
            let lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
            let saved = ANTHROPIC_VARS
                .iter()
                .map(|k| (*k, std::env::var_os(k)))
                .collect();
            for k in ANTHROPIC_VARS {
                std::env::remove_var(k);
            }
            Self(saved, lock)
        }
    }
    impl Drop for AnthropicEnv {
        fn drop(&mut self) {
            for (k, v) in &self.0 {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    #[test]
    fn anthropic_endpoint_and_credentials() {
        let _env = AnthropicEnv::new();
        let user = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", user.path());
        assert_eq!(
            anthropic_base("https://api.deepseek.com/anthropic"),
            "https://api.deepseek.com/anthropic/v1"
        );
        assert_eq!(anthropic_base("https://api.anthropic.com/"), ANTHROPIC_URL);
        assert_eq!(
            anthropic_base("http://localhost:4000/v1/messages"),
            "http://localhost:4000/v1"
        );
        assert_eq!(Service::parse("Claude"), Some(Service::Anthropic));
        let a = Service::Anthropic;
        assert_eq!(
            (
                a.base_url().as_str(),
                a.catalog_id(),
                a.default_model().as_str()
            ),
            (ANTHROPIC_URL, "anthropic", "claude-opus-5-5")
        );
        std::env::set_var("ANTHROPIC_BASE_URL", "https://api.deepseek.com/anthropic");
        std::env::set_var("ANTHROPIC_MODEL", "deepseek-v4");
        assert_eq!(
            (
                a.base_url().as_str(),
                a.catalog_id(),
                a.default_model().as_str()
            ),
            (
                "https://api.deepseek.com/anthropic/v1",
                "deepseek",
                "deepseek-v4"
            )
        );
        std::env::set_var("ANTHROPIC_BASE_URL", "https://api.moonshot.ai/anthropic");
        assert_eq!(a.catalog_id(), "moonshotai");
        std::env::set_var("NYQ_ANTHROPIC_BASE_URL", "http://127.0.0.1:4000");
        assert_eq!(
            (a.base_url().as_str(), a.catalog_id()),
            ("http://127.0.0.1:4000/v1", "anthropic")
        );

        // ANTHROPIC_AUTH_TOKEN (bearer) < ANTHROPIC_API_KEY; a key an older
        // `nyq login anthropic` stored is ignored.
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        assert_eq!((api_key(home, a), key_source(home, a)), (None, None));
        save_key(home, a, "sk-ant-own").unwrap();
        assert_eq!((api_key(home, a), key_source(home, a)), (None, None));
        assert!(!bearer(a));
        std::env::set_var("ANTHROPIC_AUTH_TOKEN", "gateway-token");
        assert_eq!(
            (api_key(home, a).as_deref(), bearer(a)),
            (Some("gateway-token"), true)
        );
        assert_eq!(key_source(home, a).as_deref(), Some("ANTHROPIC_AUTH_TOKEN"));
        let configured = HostedProvider::configured(home, a, "m".into(), None).unwrap();
        assert!(
            configured.bearer
                && configured.endpoint().as_deref() == Some("http://127.0.0.1:4000/v1")
        );
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-env");
        assert_eq!(
            (api_key(home, a).as_deref(), bearer(a)),
            (Some("sk-ant-env"), false)
        );
        assert_eq!(key_source(home, a).as_deref(), Some("ANTHROPIC_API_KEY"));
        assert!(!bearer(Service::Xai));
    }

    #[test]
    fn deepseek_endpoint_and_credentials() {
        let _env = AnthropicEnv::new();
        let d = Service::DeepSeek;
        assert_eq!(Service::parse("deepseek"), Some(d));
        assert_eq!(
            (
                d.base_url().as_str(),
                d.catalog_id(),
                d.default_model().as_str()
            ),
            (
                "https://api.deepseek.com/anthropic/v1",
                "deepseek",
                "deepseek-v4-pro"
            )
        );
        std::env::set_var("DEEPSEEK_BASE_URL", "https://api.deepseek.com/anthropic");
        assert_eq!(d.base_url(), "https://api.deepseek.com/anthropic/v1");
        std::env::set_var("DEEPSEEK_MODEL", "deepseek-flash");
        assert_eq!(d.default_model(), "deepseek-flash");
        std::env::set_var("DEEPSEEK_BASE_URL", "http://127.0.0.1:4000/custom");
        assert_eq!(d.base_url(), "http://127.0.0.1:4000/custom/v1");

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        assert_eq!((api_key(home, d), key_source(home, d)), (None, None));
        save_key(home, d, "sk-ds-own").unwrap();
        assert_eq!(api_key(home, d), None);
        std::env::set_var("DEEPSEEK_API_KEY", "sk-ds-env");
        assert_eq!(api_key(home, d).as_deref(), Some("sk-ds-env"));
        assert_eq!(key_source(home, d).as_deref(), Some("DEEPSEEK_API_KEY"));
        assert!(!bearer(d));
    }

    #[test]
    fn insecure_base_url_overrides_are_ignored() {
        let _env = AnthropicEnv::new();
        let vars = [
            "NYQ_ZALTHAR_BASE_URL",
            "NYQ_OPENCODE_BASE_URL",
            "NYQ_OPENCODE_GO_BASE_URL",
            "NYQ_XAI_BASE_URL",
        ];
        let saved: Vec<_> = vars.iter().map(|k| (*k, std::env::var_os(k))).collect();
        for k in vars {
            std::env::remove_var(k);
        }
        let defaults: Vec<_> = Service::ALL.iter().map(|s| (*s, s.base_url())).collect();
        for bad in ["http://evil.example", "http://10.0.0.1", "not a url"] {
            for (var, service) in [
                ("NYQ_ZALTHAR_BASE_URL", Service::Zalthar),
                ("NYQ_OPENCODE_BASE_URL", Service::Opencode),
                ("NYQ_OPENCODE_GO_BASE_URL", Service::OpencodeGo),
                ("NYQ_XAI_BASE_URL", Service::Xai),
                ("NYQ_ANTHROPIC_BASE_URL", Service::Anthropic),
                ("NYQ_DEEPSEEK_BASE_URL", Service::DeepSeek),
            ] {
                let expected = &defaults.iter().find(|(s, _)| *s == service).unwrap().1;
                std::env::set_var(var, bad);
                assert_eq!(&service.base_url(), expected, "{var}={bad}");
                std::env::remove_var(var);
            }
        }
        // A cleartext override on a loopback host is still honoured.
        std::env::set_var("NYQ_XAI_BASE_URL", "http://localhost:4000/v1");
        assert_eq!(Service::Xai.base_url(), "http://localhost:4000/v1");
        for (k, v) in saved {
            match v {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }

    #[tokio::test]
    async fn deepseek_stream_uses_deepseek_wire() {
        let reply = events(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ]);
        let listing = json!({"data":[{"id":"deepseek-flash","context_window":1048576,"api_capabilities":{"anthropic_messages":{"system_prompt_update":"in-history","tool_update":"addition-only"}}}]});
        let (url, mut requests, task) =
            server(vec![(200, listing.to_string()), (200, reply)]).await;
        let mut p = provider(
            Service::DeepSeek,
            &format!("{url}/anthropic/v1"),
            "deepseek-flash",
        );
        p.set_conversation("conv-ds");
        p.set_effort(Some("low".into()));
        let tools = [crate::types::ToolSpec {
            name: "read".into(),
            description: "d".into(),
            parameters: json!({"type":"object"}),
        }];
        let r = p
            .stream(
                Request {
                    system: "sys",
                    items: &[Item::user("hi")],
                    tools: &tools,
                },
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(r.items, vec![Item::Assistant { text: "hi".into() }]);
        let lookup = requests.recv().await.unwrap().to_lowercase();
        // The model listing lives at the origin, with x-api-key.
        assert!(lookup.starts_with("get /models "), "{lookup}");
        assert!(lookup.contains("x-api-key: sk-test") && !lookup.contains("authorization"));
        let request = requests.recv().await.unwrap().to_lowercase();
        assert!(
            request.starts_with("post /anthropic/v1/messages "),
            "{request}"
        );
        assert!(request.contains("x-deepseek-harness-session-id: conv-ds"));
        let body = body_of(&request);
        // The DeepSeek wire: effort in output_config, string system; a local
        // endpoint whose listing gives no output cap gets the conservative one.
        assert_eq!(body["thinking"], json!({"type":"enabled"}));
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["max_tokens"], super::deepseek::FALLBACK_MAX_TOKENS);
        assert_eq!(body["system"], "sys");
        assert!(!body.to_string().contains("budget_tokens"));
        task.await.unwrap();
        assert_eq!(p.efforts(), ["off", "low", "high", "max"]);
        assert_eq!(p.context_window(), Some(1_048_576));
        assert_eq!(p.protocol(), Protocol::Anthropic);
    }

    #[tokio::test]
    async fn deepseek_wire_state_follows_the_conversation() {
        let reply = events(&[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":4}}),
            json!({"type":"message_stop"}),
        ]);
        let listing = json!({"data":[{"id":"deepseek-flash","api_capabilities":{"anthropic_messages":{"system_prompt_update":"in-history","tool_update":"addition-only"}}}]});
        let (url, mut requests, task) = server(vec![
            (200, listing.to_string()),
            (200, reply.clone()),
            (200, reply.clone()),
            (200, reply),
        ])
        .await;
        let mut p = provider(
            Service::DeepSeek,
            &format!("{url}/anthropic/v1"),
            "deepseek-flash",
        );
        let history = [
            Item::user("hi"),
            Item::Assistant { text: "hey".into() },
            Item::user("more"),
        ];
        async fn send(p: &HostedProvider, system: &str, items: &[Item]) {
            let req = Request {
                system,
                items,
                tools: &[],
            };
            p.stream(req, &mut |_| {}).await.unwrap();
        }
        p.set_conversation("conv-a");
        send(&p, "P1", &history[..1]).await;
        p.set_conversation("conv-a");
        send(&p, "P2", &history).await;
        // `/new` (or `/resume`) binds another conversation, here one that
        // opens with the same words, so only the new id can tell.
        p.set_conversation("conv-b");
        send(&p, "P2", &history[..1]).await;
        let _listing = requests.recv().await.unwrap();
        let bodies: Vec<Value> = [
            requests.recv().await.unwrap(),
            requests.recv().await.unwrap(),
            requests.recv().await.unwrap(),
        ]
        .iter()
        .map(|r| body_of(r))
        .collect();
        task.await.unwrap();
        let system_messages = |b: &Value| {
            b["messages"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|m| m["role"] == "system")
                .count()
        };
        // Within one conversation the leading system stays; the change rides
        // the history.
        assert_eq!(bodies[1]["system"], "P1");
        assert_eq!(system_messages(&bodies[1]), 1);
        // The new conversation leads with the current prompt, sent once.
        assert_eq!(bodies[2]["system"], "P2");
        assert_eq!(system_messages(&bodies[2]), 0);
    }

    #[tokio::test]
    async fn deepseek_listing_and_fallback() {
        let listing = json!({"data":[
            {"id":"deepseek-flash","context_window":1048576,"max_output_tokens":256000,"input_modalities":["text","image"]},
            {"id":"deepseek-v4-pro","context_window":1048576}
        ]});
        let (url, mut requests, task) = server(vec![(200, listing.to_string())]).await;
        let p = provider(Service::DeepSeek, &format!("{url}/v1"), "deepseek-flash");
        let models = p.list_models().await.unwrap();
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["deepseek-flash", "deepseek-v4-pro"]
        );
        assert_eq!(models[0].context_window, Some(1_048_576));
        assert_eq!(models[0].efforts, ["off", "low", "high", "max"]);
        assert!(models.iter().all(|m| m.provider == "deepseek"));
        let request = requests.recv().await.unwrap().to_lowercase();
        assert!(request.starts_with("get /models ") && request.contains("x-api-key: sk-test"));
        task.await.unwrap();

        // No listing endpoint: the catalog's text models, the stock pair,
        // and the current model.
        let (url, _r, task) = server(vec![(404, "nope".into())]).await;
        let p = provider(Service::DeepSeek, &format!("{url}/v1"), "deepseek-v4-pro");
        let models = p.list_models().await.unwrap();
        assert_eq!(
            models.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            [
                "claude",
                "deepseek-flash",
                "deepseek-v4-pro",
                "gemini",
                "glm",
                "grok"
            ]
        );
        task.await.unwrap();
    }

    fn anthropic(url: &str, model: &str, models: Models) -> HostedProvider {
        HostedProvider::new(
            Service::Anthropic,
            format!("{url}/v1"),
            "sk-ant".into(),
            model.into(),
            None,
            Arc::new(models),
        )
    }

    #[test]
    fn fast_mode_needs_a_model_and_an_api_that_offer_it() {
        let api = "https://api.anthropic.com";
        let mut p = anthropic(api, "claude-opus-5-5", Models::new());
        assert!(p.supports_fast() && !p.fast());
        p.set_fast(true);
        assert!(p.fast() && p.fork().fast());
        p.set_model("claude-opus-5-6".into());
        assert!(!p.supports_fast() && !p.fast());

        let mut proxy = anthropic("https://llm.example.test", "claude-opus-5-5", Models::new());
        proxy.set_fast(true);
        assert!(!proxy.supports_fast() && !proxy.fast());
    }

    #[tokio::test]
    async fn anthropic_uses_listed_capabilities() {
        let info = json!({"id":"claude-opus-x","max_input_tokens":1000000,"max_tokens":128000,"capabilities":{
            "image_input":{"supported":true},
            "thinking":{"supported":true,"types":{"enabled":{"supported":false},"adaptive":{"supported":true}}},
            "effort":{"supported":true,"low":{"supported":true},"medium":{"supported":true},"high":{"supported":true},"xhigh":{"supported":true},"max":{"supported":true}}}});
        let reply = || {
            events(&[
                json!({"type":"message_start","message":{"usage":{"input_tokens":3,"cache_read_input_tokens":2000,"cache_creation_input_tokens":100,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"hi"}}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}),
                json!({"type":"message_stop"}),
            ])
        };
        let (url, mut requests, task) = server(vec![
            (200, info.to_string()),
            (200, reply()),
            (200, reply()),
        ])
        .await;
        let mut p = anthropic(&url, "claude-opus-x", Models::new());
        p.set_effort(Some("xhigh".into()));
        let tools = [crate::types::ToolSpec {
            name: "read_file".into(),
            description: "d".into(),
            parameters: json!({"type":"object"}),
        }];
        for _ in 0..2 {
            let r = p
                .stream(
                    Request {
                        system: "sys",
                        items: &[Item::user("hi")],
                        tools: &tools,
                    },
                    &mut |_| {},
                )
                .await
                .unwrap();
            assert_eq!(r.items, vec![Item::Assistant { text: "hi".into() }]);
            let usage = r.usage.unwrap();
            assert_eq!(
                (
                    usage.input_tokens,
                    usage.cached_tokens,
                    usage.cache_write_tokens,
                    usage.output_tokens
                ),
                (2103, 2000, 100, 5)
            );
        }
        let lookup = requests.recv().await.unwrap().to_lowercase();
        assert!(
            lookup.starts_with("get /v1/models/claude-opus-x "),
            "{lookup}"
        );
        for header in ["x-api-key: sk-ant", "anthropic-version: 2023-06-01"] {
            assert!(lookup.contains(header), "{header}");
        }
        // The lookup is made once; both turns go to the Messages API.
        for _ in 0..2 {
            let request = requests.recv().await.unwrap();
            let lower = request.to_lowercase();
            assert!(
                lower.starts_with("post /v1/messages ")
                    && lower.contains("x-api-key: sk-ant")
                    && !lower.contains("authorization"),
                "{lower}"
            );
            assert!(
                lower.contains("anthropic-version: 2023-06-01")
                    && lower.contains("user-agent: nyq/")
            );
            let body = body_of(&request);
            assert_eq!(
                body["thinking"],
                json!({"type":"adaptive","display":"summarized"})
            );
            assert_eq!(body["output_config"]["effort"], "xhigh");
            assert_eq!(body["max_tokens"], 64_000);
            assert_eq!(body["stream"], true);
            assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
            assert_eq!(
                body["messages"][0]["content"][0]["cache_control"]["type"],
                "ephemeral"
            );
            assert_eq!(body["tools"][0]["name"], "read_file");
        }
        task.await.unwrap();
        assert_eq!(p.efforts(), ["low", "medium", "high", "xhigh", "max"]);
        assert_eq!(p.context_window(), Some(1_000_000));
        assert_eq!(
            (p.name(), p.pricing_provider(), p.protocol()),
            ("anthropic", "anthropic", Protocol::Anthropic)
        );
    }

    #[tokio::test]
    async fn compatible_endpoint_without_model_details() {
        let reply = events(&[json!({"type":"message_stop"})]);
        let (url, mut requests, task) = server(vec![
            (
                404,
                r#"{"error":{"type":"not_found_error","message":"no"}}"#.into(),
            ),
            (200, reply.clone()),
            (200, reply),
        ])
        .await;
        let mut p = anthropic(&url, "deepseek-v4", Models::new());
        p.bearer = true;
        p.set_effort(Some("high".into()));
        p.stream(
            Request {
                system: "",
                items: &[Item::user("hi")],
                tools: &[],
            },
            &mut |_| {},
        )
        .await
        .unwrap();
        p.set_effort(None);
        p.stream(
            Request {
                system: "",
                items: &[Item::user("hi")],
                tools: &[],
            },
            &mut |_| {},
        )
        .await
        .unwrap();
        let _lookup = requests.recv().await.unwrap();
        let first = requests.recv().await.unwrap();
        assert!(
            first
                .to_lowercase()
                .contains("authorization: bearer sk-ant")
                && !first.to_lowercase().contains("x-api-key")
        );
        // Not Claude: a thinking budget under the default output cap.
        assert_eq!(
            body_of(&first)["thinking"],
            json!({"type":"enabled","budget_tokens":16384})
        );
        // Without an effort, a budget model is not asked to think.
        assert!(body_of(&requests.recv().await.unwrap())
            .get("thinking")
            .is_none());
        task.await.unwrap();
        assert_eq!(p.efforts(), ["low", "medium", "high"]);
    }

    #[tokio::test]
    async fn anthropic_listing_pages_and_falls_back() {
        let page1 = json!({"data":[{"id":"claude-opus-x","max_input_tokens":1000000,"capabilities":{"thinking":{"supported":true,"types":{"adaptive":{"supported":true}}},"effort":{"supported":true,"low":{"supported":true},"high":{"supported":true}}}}],"has_more":true,"last_id":"claude-opus-x"});
        let page2 = json!({"data":[{"id":"kimi-k3"}],"has_more":false});
        let (url, mut requests, task) = server(vec![
            (200, page1.to_string()),
            (200, page2.to_string()),
            (404, "not here".into()),
            (401, r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}"#.into()),
        ])
        .await;
        let mut catalog = Models::new();
        catalog.insert(
            "kimi-k3".into(),
            ModelMeta {
                text_output: true,
                context: Some(256_000),
                cost: Some((0.6, 2.5)),
                ..ModelMeta::default()
            },
        );
        catalog.insert(
            "painter".into(),
            ModelMeta {
                text_output: false,
                ..ModelMeta::default()
            },
        );
        let p = anthropic(&url, "kimi-k3", catalog);
        let listed = p.list_models().await.unwrap();
        assert_eq!(
            listed.iter().map(|m| m.model.as_str()).collect::<Vec<_>>(),
            ["claude-opus-x", "kimi-k3"]
        );
        assert_eq!(
            (listed[0].efforts.clone(), listed[0].context_window),
            (vec!["low".to_string(), "high".into()], Some(1_000_000))
        );
        // Ids alone: the catalog fills in context and price.
        assert_eq!(
            (listed[1].context_window, listed[1].price.as_deref()),
            (Some(256_000), Some("$0.6/$2.5 per 1M"))
        );
        assert_eq!(listed[1].efforts, ["low", "medium", "high"]);
        assert!(listed.iter().all(|m| m.provider == "anthropic"));
        let first = requests.recv().await.unwrap().to_lowercase();
        assert!(
            first.starts_with("get /v1/models?limit=1000 ") && first.contains("x-api-key: sk-ant"),
            "{first}"
        );
        assert!(requests
            .recv()
            .await
            .unwrap()
            .starts_with("GET /v1/models?limit=1000&after_id=claude-opus-x "));
        // No Models API: the catalog's text models plus the current one.
        let fallback = p.list_models().await.unwrap();
        assert_eq!(
            fallback
                .iter()
                .map(|m| m.model.as_str())
                .collect::<Vec<_>>(),
            ["kimi-k3"]
        );
        // A refused key is reported, not hidden behind the catalog.
        let err = p.list_models().await.unwrap_err();
        assert!(format!("{err:#}").contains("invalid x-api-key"), "{err:#}");
        task.await.unwrap();
    }
}
