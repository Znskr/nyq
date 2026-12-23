//! Locating the profile directory and choosing a model provider.
//!
//! Profile directory: `$NYQ_HOME`, else `~/.nyq`.
//!
//! Provider resolution, first match wins:
//! 1. `--provider` flag or `NYQ_PROVIDER` (`zalthar` | `anthropic` |
//!    `deepseek` | `openai` | `ollama` | `opencode-go` | `opencode` | `xai`
//!    or a saved compatible provider id)
//! 2. `NYQ_BASE_URL` set → `openai`
//! 3. last-model.json (unless explicit model/provider flags or env are set;
//!    a saved ChatGPT or Grok choice, whose sign-ins were removed, is skipped
//!    with a notice)
//! 4. `settings.toml` `provider`
//! 5. `model.json` present → `openai`
//! 6. a nyq Pro sign-in (`nyq login`, or `ZALTHAR_API_KEY`) → `zalthar`
//! 7. an API key in the environment for a hosted service (OpenCode Go,
//!    OpenCode Zen, xAI, Anthropic: `ANTHROPIC_API_KEY` or
//!    `ANTHROPIC_AUTH_TOKEN`, DeepSeek) → that service
//!
//! A remembered choice (3, or 4 without explicit flags or env) naming a hosted
//! service with no key, or nyq Pro without a sign-in, is skipped with a notice
//! when a later step finds a usable provider; if none does, its own
//! missing-key error is reported. Endpoint-based choices (`openai`, `ollama`,
//! compatible providers) are never skipped.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::provider::{
    hosted::{HostedProvider, Service},
    openai::OpenAiProvider,
    Provider,
};

/// Client identification sent to hosted model APIs.
pub const USER_AGENT: &str = concat!("nyq/", env!("CARGO_PKG_VERSION"));

/// Atomically replace `path` with `bytes`, readable only by the user (0600).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    crate::tools::safeio::write_private_atomic(path, bytes)
        .with_context(|| format!("writing {}", path.display()))
}

static DEBUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turn on developer-only features for this run (`--debug` or `NYQ_DEBUG=1`).
pub fn set_debug(on: bool) {
    DEBUG.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// Whether developer-only features (for now the `/tools` menu) are shown.
pub fn debug() -> bool {
    DEBUG.load(std::sync::atomic::Ordering::Relaxed)
}

/// `NYQ_DEBUG` set to anything but empty, `0`, `false` or `off`.
pub fn debug_from_env() -> bool {
    std::env::var("NYQ_DEBUG").is_ok_and(|v| {
        !matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "off" | "no"
        )
    })
}

/// Set by an embedding host in place of `NYQ_HOME`.
static HOME: std::sync::RwLock<Option<PathBuf>> = std::sync::RwLock::new(None);

pub(crate) fn set_home(dir: Option<PathBuf>) {
    *HOME.write().unwrap_or_else(|e| e.into_inner()) = dir;
}

pub fn home() -> PathBuf {
    if let Some(h) = HOME.read().unwrap_or_else(|e| e.into_inner()).clone() {
        return h;
    }
    if let Some(h) = std::env::var_os("NYQ_HOME") {
        return PathBuf::from(h);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".nyq")
}

/// The operating system's per-user configuration directory for secrets that
/// must not live in the session-file trust domain.
///
/// This deliberately does not follow `NYQ_HOME`: sessions live under it, so a
/// process or project allowed to write session files must not also control the
/// key that authenticates them. An attacker who can write anywhere else in the
/// user's home or user configuration directory can still pre-seed or replace
/// paths here; that broader home-directory write access remains a residual
/// risk and is outside the session-file threat model.
pub(crate) fn key_dir() -> PathBuf {
    if let Some(config) = dirs::config_dir() {
        return config.join("nyq");
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config")
        .join("nyq")
}

/// True when `cwd`'s `.nyq` is the profile directory itself (nyq started in
/// the home directory): its project files are the user's own, so they are
/// not read a second time as a project's.
pub fn workspace_is_profile(cwd: &Path) -> bool {
    let dir = cwd.join(".nyq");
    let home = home();
    match (dir.canonicalize(), home.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => dir == home,
    }
}

#[derive(Default, Deserialize)]
struct Settings {
    provider: Option<String>,
    #[serde(default)]
    models: std::collections::BTreeMap<String, String>,
    effort: Option<String>,
}

#[derive(Default, Deserialize)]
struct ModelFile {
    base_url: Option<String>,
    model: Option<String>,
    api_key: Option<String>,
}

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct LastModel {
    pub provider: String,
    pub model: String,
    pub effort: Option<String>,
    /// The last model picked for each provider.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
}

/// The last model picked for `provider`, by `/model` or a switch.
pub(crate) fn last_model_for(home: &Path, provider: &str) -> Option<String> {
    let last: LastModel = read_json(&home.join("last-model.json")).ok()?;
    last.models
        .get(provider)
        .cloned()
        .or_else(|| (last.provider == provider).then_some(last.model))
        .filter(|m| !m.trim().is_empty())
}

/// Nothing says which model to use: nyq was not set up yet.
#[derive(Debug)]
pub struct NoModel;
impl std::fmt::Display for NoModel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("no model configured.\n  • nyq Pro ($10/month, DeepSeek Flash V4.1): run `nyq login`\n  • Anthropic API (or a compatible endpoint): set ANTHROPIC_API_KEY [ANTHROPIC_BASE_URL=…]\n  • DeepSeek API: set DEEPSEEK_API_KEY\n  • OpenCode Go/Zen or xAI: set OPENCODE_API_KEY or XAI_API_KEY\n  • Any OpenAI-compatible API: export NYQ_BASE_URL=… NYQ_MODEL=… [NYQ_API_KEY=…]\n  • A named compatible endpoint: `nyq setup` → Connections → Add compatible provider")
    }
}
impl std::error::Error for NoModel {}

pub(crate) fn openai_config(
    home: &Path,
) -> Result<(Option<String>, Option<String>, Option<String>)> {
    let file: ModelFile = read_json(&home.join("model.json"))?;
    let settings = user_settings(home)?;
    let (url, key) = crate::embed::keys::openai();
    Ok((
        url.or_else(|| env("NYQ_BASE_URL")).or(file.base_url),
        key.or_else(|| env("NYQ_API_KEY")).or(file.api_key),
        env("NYQ_MODEL")
            .or(file.model)
            .or_else(|| settings.models.get("openai").cloned()),
    ))
}

pub(crate) fn ollama_url() -> String {
    ollama_url_from(
        env("OLLAMA_HOST")
            .as_deref()
            .unwrap_or("http://127.0.0.1:11434"),
    )
}

fn ollama_url_from(host: &str) -> String {
    let host = host.trim().trim_end_matches('/');
    let url = if host.contains("://") {
        host.to_owned()
    } else {
        format!("http://{host}")
    };
    if url.ends_with("/v1") {
        url
    } else {
        format!("{url}/v1")
    }
}

/// The provider keys of the user's settings file.
fn user_settings(home: &Path) -> Result<Settings> {
    let map = crate::settings::file::read_user(home).map_err(anyhow::Error::msg)?;
    // Wrong values were reported when the settings were loaded.
    let (mut map, _) = crate::settings::drop_invalid(map);
    for key in ["provider", "models", "effort"] {
        if let Some(value) = crate::settings::cli_override(key) {
            map.insert(key.into(), value);
        }
    }
    serde_json::from_value(serde_json::Value::Object(map)).with_context(|| {
        format!(
            "parsing {}",
            crate::settings::file::user_path(home).display()
        )
    })
}

fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> Result<T> {
    match std::fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

/// The error for a provider name nyq does not know, which may come from a
/// flag, the environment, or a saved setting (settings.toml, last-model.json).
pub fn unknown_provider(name: &str) -> anyhow::Error {
    unknown_provider_in(name, ChoiceSource::None)
}

/// Where an unknown provider name came from, so the repair is specific.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChoiceSource {
    None,
    Flag,
    Env,
    Settings,
    LastModel,
}

fn unknown_provider_in(name: &str, source: ChoiceSource) -> anyhow::Error {
    let place = match source {
        ChoiceSource::None => "",
        ChoiceSource::Flag => " in --provider",
        ChoiceSource::Env => " in NYQ_PROVIDER",
        ChoiceSource::Settings => " in settings.toml",
        ChoiceSource::LastModel => " in last-model.json",
    };
    let removed = if crate::account::removed_provider(name) {
        " ChatGPT (codex) and Grok sign-ins were removed; nyq Pro is the only sign-in (`nyq login`)."
    } else {
        ""
    };
    let repair = match source {
        ChoiceSource::Env => " Unset NYQ_PROVIDER or set it to a supported provider.",
        ChoiceSource::Settings | ChoiceSource::LastModel => {
            " Run `nyq provider NAME` to replace the saved choice."
        }
        ChoiceSource::None | ChoiceSource::Flag => {
            " Run `nyq provider` for supported provider names."
        }
    };
    anyhow::anyhow!("unknown provider `{name}`{place}.{removed}{repair}")
}

/// [`provider_with_notice`] without the notice (tests).
#[cfg(test)]
pub fn provider(
    home: &Path,
    provider_flag: Option<&str>,
    model_flag: Option<&str>,
) -> Result<Box<dyn Provider>> {
    provider_with_notice(home, provider_flag, model_flag).1
}

/// [`provider`], plus a one-line notice for the user when a remembered
/// choice (last-model.json or settings.toml) was skipped: it names a sign-in
/// nyq no longer has (ChatGPT or Grok), or a hosted service with no API key
/// while another provider is available. A removed sign-in's notice is
/// returned even when no other model is configured, so the caller can show
/// it before the setup guidance.
pub fn provider_with_notice(
    home: &Path,
    provider_flag: Option<&str>,
    model_flag: Option<&str>,
) -> (Option<String>, Result<Box<dyn Provider>>) {
    let mut skipped = None;
    let result = resolve(home, provider_flag, model_flag, &mut skipped);
    let notice = skipped.and_then(|skipped| match (skipped, &result) {
        (Skipped::Removed(label), Ok(p)) => Some(format!(
            "Your saved model ({label}) is no longer available; using {} · {}. nyq Pro is the sign-in: `nyq login`.",
            p.name(),
            p.model()
        )),
        (Skipped::Removed(label), Err(_)) => Some(format!(
            "Your saved model ({label}) is no longer available. nyq Pro is the sign-in: `nyq login`."
        )),
        (Skipped::NoKey(service), Ok(p)) => Some(format!(
            "Your saved model ({}) {}; using {} · {}. Run `nyq provider NAME` to change the default.",
            service.title(),
            if service == Service::Zalthar {
                "is not signed in"
            } else {
                "has no API key set"
            },
            provider_label(p.name()),
            p.model()
        )),
        // The saved service's own missing-key error says what to do.
        (Skipped::NoKey(_), Err(_)) => None,
    });
    (notice, result)
}

/// Print `notice` to stderr, at most once per process.
pub fn show_notice(notice: Option<&str>) {
    static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if let Some(notice) = notice {
        if !SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) {
            eprintln!("{notice}");
        }
    }
}

/// A remembered provider choice that startup skipped.
#[derive(Clone, Copy)]
enum Skipped {
    /// A removed sign-in (ChatGPT or Grok), by its user-facing name.
    Removed(&'static str),
    /// A hosted service with no API key (nyq Pro: no sign-in).
    NoKey(Service),
}

/// The user-facing name of a removed sign-in provider.
fn removed_label(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "grok" => "Grok",
        _ => "ChatGPT",
    }
}

/// How a resolved provider is named in the skipped-choice notice.
fn provider_label(name: &str) -> &str {
    match Service::parse(name) {
        Some(Service::Zalthar) => "nyq Pro",
        _ => crate::account::title(name),
    }
}

/// The hosted service a remembered choice names, when it has no usable
/// credentials. Endpoint-based providers (`openai`, `ollama`, compatible
/// providers) are never "missing" one: they may need no key at all.
fn keyless_service(home: &Path, name: &str) -> Option<Service> {
    Service::parse(name.trim()).filter(|s| crate::provider::hosted::api_key(home, *s).is_none())
}

/// The provider a last-model.json entry names.
fn build_last(home: &Path, last: LastModel) -> Result<Box<dyn Provider>> {
    // A stale custom id in last-model.json is reported where it came from;
    // hosted services, openai and ollama are built below.
    if Service::parse(&last.provider).is_none()
        && !matches!(last.provider.as_str(), "openai" | "ollama")
        && crate::provider::custom::find(home, &last.provider)?.is_none()
    {
        return Err(unknown_provider_in(&last.provider, ChoiceSource::LastModel));
    }
    crate::models::build(
        home,
        &crate::models::ModelChoice {
            provider: last.provider,
            model: last.model,
            ..Default::default()
        },
        last.effort,
    )
}

/// Whether the environment chooses the provider or model of this run.
pub(crate) fn env_chooses_model() -> bool {
    ["NYQ_PROVIDER", "NYQ_BASE_URL", "NYQ_MODEL"]
        .iter()
        .any(|k| env(k).is_some())
}

fn resolve(
    home: &Path,
    provider_flag: Option<&str>,
    model_flag: Option<&str>,
    skipped: &mut Option<Skipped>,
) -> Result<Box<dyn Provider>> {
    // A remembered last-model.json choice skipped for lack of credentials,
    // whose own error is reported when nothing else is configured.
    let mut keyless_last = None;
    let settings = user_settings(home)?;
    let model_file: ModelFile = read_json(&home.join("model.json"))?;
    let explicit = provider_flag.is_some()
        || model_flag.is_some()
        || env_chooses_model()
        || ["provider", "models"]
            .iter()
            .any(|k| crate::settings::cli_override(k).is_some());
    if !explicit {
        let path = home.join("last-model.json");
        if path.exists() {
            let mut last: LastModel = read_json(&path)?;
            if crate::settings::cli_override("effort").is_some() {
                last.effort = settings.effort.clone().filter(|e| e != "auto");
            }
            // A remembered ChatGPT or Grok choice from before those sign-ins
            // were removed: skip it (and its model) and detect a provider as
            // if nothing were saved. Explicit choices (flag, environment,
            // settings.toml) naming a removed provider still fail below.
            if crate::account::removed_provider(&last.provider) {
                *skipped = Some(Skipped::Removed(removed_label(&last.provider)));
            } else if let Some(service) = keyless_service(home, &last.provider) {
                // A remembered hosted service without a key (say Anthropic
                // from an older nyq, before `nyq login`): try the rest.
                *skipped = Some(Skipped::NoKey(service));
                keyless_last = Some(last);
            } else {
                return build_last(home, last);
            }
        }
    }

    let chosen = provider_flag
        .map(|p| (p.to_string(), ChoiceSource::Flag))
        .or_else(|| env("NYQ_PROVIDER").map(|p| (p, ChoiceSource::Env)))
        .or_else(|| env("NYQ_BASE_URL").map(|_| ("openai".into(), ChoiceSource::Env)));
    // settings.toml's provider is a saved choice too: without credentials it
    // gives way to detection, like last-model.json above (but not when a
    // model was asked for explicitly, which is meant for it).
    let saved = settings
        .provider
        .clone()
        .filter(|_| chosen.is_none())
        .filter(
            |name| match keyless_service(home, name).filter(|_| !explicit) {
                Some(service) => {
                    if skipped.is_none() {
                        *skipped = Some(Skipped::NoKey(service));
                    }
                    false
                }
                None => true,
            },
        )
        .map(|name| (name, ChoiceSource::Settings));
    let detected = || {
        model_file
            .base_url
            .as_ref()
            .map(|_| ("openai".to_string(), ChoiceSource::None))
            .or_else(|| {
                Service::ALL
                    .into_iter()
                    .find(|s| crate::provider::hosted::api_key(home, *s).is_some())
                    .map(|s| (s.id().into(), ChoiceSource::None))
            })
    };
    let kind = chosen.or(saved).or_else(detected).or_else(|| {
        // Nothing usable: report the skipped settings.toml choice's own
        // error (last-model.json's is reported below).
        settings
            .provider
            .clone()
            .filter(|_| keyless_last.is_none() && matches!(skipped, Some(Skipped::NoKey(_))))
            .map(|name| (name, ChoiceSource::Settings))
    });
    if kind.is_none() {
        if let Some(last) = keyless_last {
            return build_last(home, last);
        }
    }

    let (kind, source) = kind
        .as_ref()
        .map(|(name, source)| (name.as_str(), *source))
        .unzip();
    match kind {
        Some("openai") => {
            let (url, key) = crate::embed::keys::openai();
            let base_url = url
                .or_else(|| env("NYQ_BASE_URL"))
                .or(model_file.base_url)
                .context("openai provider needs NYQ_BASE_URL or base_url in model.json")?;
            let model = model_flag
                .map(str::to_string)
                .or_else(|| env("NYQ_MODEL"))
                .or(model_file.model)
                .or_else(|| settings.models.get("openai").cloned())
                .context(
                    "openai provider needs a model: --model, NYQ_MODEL, or model in model.json",
                )?;
            let api_key = key.or_else(|| env("NYQ_API_KEY")).or(model_file.api_key);
            Ok(Box::new(OpenAiProvider::new(base_url, api_key, model)))
        }
        Some("ollama") => {
            let model = model_flag
                .map(str::to_owned)
                .or_else(|| env("NYQ_MODEL"))
                .or_else(|| settings.models.get("ollama").cloned())
                .or_else(|| last_model_for(home, "ollama"))
                .context("ollama provider needs a model: --model or NYQ_MODEL")?;
            Ok(Box::new(OpenAiProvider::with_label(
                "ollama".into(),
                ollama_url(),
                None,
                model,
            )))
        }
        Some(other) => {
            if Service::parse(other).is_none() {
                let definition = crate::provider::custom::find(home, other)?.ok_or_else(|| {
                    unknown_provider_in(other, source.unwrap_or(ChoiceSource::None))
                })?;
                let model = model_flag
                    .map(str::to_owned)
                    .or_else(|| env("NYQ_MODEL"))
                    .or_else(|| settings.models.get(&definition.id).cloned())
                    .or_else(|| last_model_for(home, &definition.id))
                    .unwrap_or(definition.model);
                return crate::provider::custom::build(
                    home,
                    &definition.id,
                    &model,
                    settings.effort.filter(|e| e != "auto"),
                );
            }
            let service = Service::parse(other)
                .ok_or_else(|| unknown_provider_in(other, source.unwrap_or(ChoiceSource::None)))?;
            let model = model_flag
                .map(str::to_string)
                .or_else(|| env("NYQ_MODEL"))
                .or_else(|| settings.models.get(service.id()).cloned())
                .or_else(|| last_model_for(home, service.id()))
                .unwrap_or_else(|| service.default_model());
            let effort = settings.effort.filter(|e| e != "auto");
            Ok(Box::new(HostedProvider::configured(
                home, service, model, effort,
            )?))
        }
        None => Err(NoModel.into()),
    }
}

pub fn context_window_for(provider: &str, reported: Option<u64>) -> u64 {
    if let Some(n) = env("NYQ_CONTEXT_WINDOW").and_then(|v| v.parse().ok()) {
        return n;
    }
    if let Some(n) = reported {
        return n;
    }
    match provider {
        "ollama" => 32_768,
        "zalthar" => crate::provider::zalthar::CONTEXT_WINDOW,
        _ => 128_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ollama_hosts() {
        for (host, expected) in [
            ("localhost:11434", "http://localhost:11434/v1"),
            ("https://example.test/", "https://example.test/v1"),
            ("http://localhost:11434/v1/", "http://localhost:11434/v1"),
        ] {
            assert_eq!(ollama_url_from(host), expected);
        }
    }

    #[test]
    fn custom_provider_startup_switching_and_restart() {
        use crate::provider::custom::{self, Definition, Protocol};
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_HOME",
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_BASE_URL",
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
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("NYQ_HOME", home.path());
        let d = Definition {
            id: "work".into(),
            protocol: Protocol::Anthropic,
            base_url: "http://localhost:4321/gateway/messages".into(),
            api_key: Some("work-key".into()),
            model: "default-model".into(),
            ..Default::default()
        };
        custom::save(home.path(), &d).unwrap();
        std::fs::write(
            home.path().join("settings.toml"),
            "provider = \"work\"\neffort = \"high\"\n[models]\nwork = \"settings-model\"\n",
        )
        .unwrap();
        let selected = provider(home.path(), None, None).unwrap();
        assert_eq!(
            (selected.name(), selected.model(), selected.effort()),
            ("work", "settings-model", Some("high"))
        );
        assert_eq!(
            selected.endpoint().as_deref(),
            Some("http://localhost:4321/gateway/models")
        );
        let switched = crate::models::ModelChoice {
            provider: "work".into(),
            model: "switched-model".into(),
            ..Default::default()
        };
        crate::models::save_last(home.path(), &switched, Some("low")).unwrap();
        let restarted = provider(home.path(), None, None).unwrap();
        assert_eq!(
            (restarted.name(), restarted.model(), restarted.effort()),
            ("work", "switched-model", Some("low"))
        );
        assert_eq!(
            provider(home.path(), Some("work"), Some("flag-model"))
                .unwrap()
                .model(),
            "flag-model"
        );
        std::env::set_var("NYQ_MODEL", "env-model");
        std::env::set_var("NYQ_BASE_URL", "https://unrelated.test/v1");
        std::env::set_var("NYQ_API_KEY", "unrelated-key");
        std::env::set_var("ANTHROPIC_API_KEY", "unrelated-anthropic-key");
        std::env::set_var("ANTHROPIC_BASE_URL", "https://unrelated.test/v1");
        let explicit = provider(home.path(), Some("work"), None).unwrap();
        assert_eq!(explicit.model(), "env-model");
        assert_eq!(explicit.endpoint(), restarted.endpoint());
        assert!(custom::logout(home.path(), "work").unwrap());
        assert!(custom::get(home.path(), "work")
            .unwrap()
            .unwrap()
            .api_key
            .is_none());
        assert!(custom::build(home.path(), "work", "", None).is_ok());
        assert!(custom::remove(home.path(), "work").unwrap());
        assert!(crate::models::build(home.path(), &switched, None).is_err());
    }

    #[test]
    fn removed_saved_provider_falls_back_to_detection() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_HOME",
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_API_KEY",
            "NYQ_ZALTHAR_MODEL",
            "ZALTHAR_API_KEY",
            "OPENCODE_API_KEY",
            "XAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_MODEL",
            "DEEPSEEK_API_KEY",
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
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        std::env::set_var("NYQ_HOME", home);
        let last = home.join("last-model.json");
        let saved = r#"{"provider":"codex","model":"gpt-5.6-luna","effort":"high"}"#;
        std::fs::write(&last, saved).unwrap();

        // Nothing else configured: the notice, then the setup guidance.
        let (notice, result) = provider_with_notice(home, None, None);
        let notice = notice.expect("a notice for the skipped saved model");
        assert!(
            notice.starts_with("Your saved model (ChatGPT) is no longer available")
                && notice.contains("`nyq login`")
                && !notice.contains('\n'),
            "{notice}"
        );
        let err = format!("{:#}", result.err().unwrap());
        assert!(
            err.starts_with("no model configured")
                && err.contains("nyq login")
                && err.contains("`nyq setup` → Connections"),
            "{err}"
        );
        // The saved file is left alone; picking a model overwrites it.
        assert_eq!(std::fs::read_to_string(&last).unwrap(), saved);

        // Signed in to nyq Pro: that is used, and the saved model is ignored.
        // (A stored sign-in, not ZALTHAR_API_KEY: other tests read that
        // variable without the environment lock.)
        write_private(
            &home.join("auth.json"),
            br#"{"zalthar":{"key":"test-only-key"}}"#,
        )
        .unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        let p = result.unwrap();
        assert_eq!(p.name(), "zalthar");
        assert_ne!(p.model(), "gpt-5.6-luna");
        assert_eq!(p.effort(), None);
        let notice = notice.unwrap();
        assert!(
            notice.contains(&format!("using zalthar · {}", p.model())),
            "{notice}"
        );
        assert_eq!(provider(home, None, None).unwrap().name(), "zalthar");

        // Grok gets its own label.
        std::fs::write(&last, r#"{"provider":"grok","model":"grok-4"}"#).unwrap();
        let notice = provider_with_notice(home, None, None).0.unwrap();
        assert!(notice.starts_with("Your saved model (Grok)"), "{notice}");

        // Explicit choices naming a removed provider still fail clearly.
        std::fs::write(&last, saved).unwrap();
        let (notice, result) = provider_with_notice(home, Some("codex"), None);
        assert!(notice.is_none());
        let err = result.err().unwrap().to_string();
        assert!(
            err.starts_with("unknown provider `codex` in --provider")
                && err.contains("nyq provider` for supported provider names"),
            "{err}"
        );
        std::env::set_var("NYQ_PROVIDER", "codex");
        let err = provider(home, None, None).err().unwrap().to_string();
        assert!(
            err.starts_with("unknown provider `codex` in NYQ_PROVIDER")
                && err.contains("Unset NYQ_PROVIDER"),
            "{err}"
        );
        std::env::remove_var("NYQ_PROVIDER");
        std::fs::write(home.join("settings.toml"), "provider = \"codex\"\n").unwrap();
        let err = provider(home, None, None).err().unwrap().to_string();
        assert!(
            err.starts_with("unknown provider `codex` in settings.toml")
                && err.contains("nyq provider NAME` to replace"),
            "{err}"
        );
        std::fs::remove_file(home.join("settings.toml")).unwrap();

        // Choosing a model replaces the stale entry.
        let choice = crate::models::ModelChoice {
            provider: "zalthar".into(),
            model: "picked".into(),
            ..Default::default()
        };
        crate::models::save_last(home, &choice, None).unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        assert!(notice.is_none());
        assert_eq!(result.unwrap().model(), "picked");
    }

    #[test]
    fn keyless_saved_provider_falls_back_to_detection() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_HOME",
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_API_KEY",
            "NYQ_ZALTHAR_MODEL",
            "ZALTHAR_API_KEY",
            "OPENCODE_API_KEY",
            "XAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_MODEL",
            "DEEPSEEK_API_KEY",
            "DEEPSEEK_MODEL",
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
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        std::env::set_var("NYQ_HOME", home);
        let last = home.join("last-model.json");
        let settings = home.join("settings.toml");
        let saved = r#"{"provider":"anthropic","model":"claude-sonnet-4-5"}"#;
        let anthropic_error = "the Anthropic API needs an API key";

        // Nothing else configured: the saved provider's own error, no notice.
        for (last_model, settings_provider) in [(true, false), (false, true), (true, true)] {
            if last_model {
                std::fs::write(&last, saved).unwrap();
            }
            if settings_provider {
                std::fs::write(&settings, "provider = \"anthropic\"\n").unwrap();
            }
            let (notice, result) = provider_with_notice(home, None, None);
            assert!(notice.is_none(), "{notice:?}");
            let err = format!("{:#}", result.err().unwrap());
            assert!(err.starts_with(anthropic_error), "{err}");
            let _ = std::fs::remove_file(&last);
            let _ = std::fs::remove_file(&settings);
        }

        // Signed in to nyq Pro (a stored sign-in, as `nyq login` leaves it):
        // the saved Anthropic choice, from last-model.json, settings.toml or
        // both, gives way to it with one notice.
        write_private(
            &home.join("auth.json"),
            br#"{"zalthar":{"key":"test-only-key"}}"#,
        )
        .unwrap();
        for (last_model, settings_provider) in [(true, false), (false, true), (true, true)] {
            if last_model {
                std::fs::write(&last, saved).unwrap();
            }
            if settings_provider {
                std::fs::write(&settings, "provider = \"anthropic\"\n").unwrap();
            }
            let (notice, result) = provider_with_notice(home, None, None);
            let p = result.unwrap();
            assert_eq!(p.name(), "zalthar");
            assert_eq!(p.model(), crate::provider::zalthar::DEFAULT_MODEL);
            let notice = notice.expect("a notice for the skipped saved model");
            assert_eq!(
                notice,
                format!(
                    "Your saved model (Anthropic API) has no API key set; using nyq Pro · {}. Run `nyq provider NAME` to change the default.",
                    p.model()
                )
            );
            // The saved files are left alone.
            if last_model {
                assert_eq!(std::fs::read_to_string(&last).unwrap(), saved);
            }
            let _ = std::fs::remove_file(&last);
            let _ = std::fs::remove_file(&settings);
        }

        // Other hosted services too; the first detected service is used.
        std::fs::write(
            &last,
            r#"{"provider":"deepseek","model":"deepseek-v4-pro"}"#,
        )
        .unwrap();
        let notice = provider_with_notice(home, None, None).0.unwrap();
        assert!(
            notice.starts_with("Your saved model (DeepSeek API) has no API key set; using nyq Pro"),
            "{notice}"
        );
        std::fs::write(&last, r#"{"provider":"xai","model":"grok-4.7"}"#).unwrap();
        assert_eq!(provider(home, None, None).unwrap().name(), "zalthar");

        // A saved nyq Pro choice without a sign-in gives way to an API key.
        std::fs::remove_file(home.join("auth.json")).unwrap();
        std::env::set_var("DEEPSEEK_API_KEY", "test-only-key");
        std::fs::write(
            &last,
            r#"{"provider":"zalthar","model":"nyq-pro/deepseek-flash"}"#,
        )
        .unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        assert_eq!(result.unwrap().name(), "deepseek");
        assert!(notice.unwrap().starts_with(
            "Your saved model (Zalthar (nyq Pro)) is not signed in; using DeepSeek API · "
        ),);

        // With its key set, the saved choice is used as before.
        std::fs::write(&last, r#"{"provider":"deepseek","model":"saved"}"#).unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        assert!(notice.is_none());
        assert_eq!(result.unwrap().model(), "saved");
        std::fs::remove_file(&last).unwrap();

        // Explicit choices are not second-guessed: they fail clearly.
        for (flag, env) in [(Some("anthropic"), None), (None, Some("anthropic"))] {
            if let Some(env) = env {
                std::env::set_var("NYQ_PROVIDER", env);
            }
            let (notice, result) = provider_with_notice(home, flag, None);
            assert!(notice.is_none());
            let err = format!("{:#}", result.err().unwrap());
            assert!(err.starts_with(anthropic_error), "{err}");
            std::env::remove_var("NYQ_PROVIDER");
        }
        // Nor is a saved provider given an explicit model.
        std::fs::write(&settings, "provider = \"anthropic\"\n").unwrap();
        let err = format!(
            "{:#}",
            provider(home, None, Some("claude-x")).err().unwrap()
        );
        assert!(err.starts_with(anthropic_error), "{err}");

        // Endpoint-based saved choices are never skipped.
        std::fs::write(&settings, "provider = \"openai\"\n").unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        assert!(notice.is_none());
        let err = format!("{:#}", result.err().unwrap());
        assert!(
            err.starts_with("openai provider needs NYQ_BASE_URL"),
            "{err}"
        );
        std::fs::remove_file(&settings).unwrap();
        std::fs::write(&last, r#"{"provider":"ollama","model":"local"}"#).unwrap();
        let (notice, result) = provider_with_notice(home, None, None);
        assert!(notice.is_none());
        assert_eq!(result.unwrap().name(), "ollama");
    }

    #[test]
    fn saved_precedence() {
        let _lock = crate::provider::sse::tests::ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let keys = [
            "NYQ_HOME",
            "NYQ_PROVIDER",
            "NYQ_BASE_URL",
            "NYQ_MODEL",
            "NYQ_CONTEXT_WINDOW",
        ];
        let old: Vec<_> = keys.iter().map(std::env::var_os).collect();
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (key, value) in &self.0 {
                    if let Some(value) = value {
                        std::env::set_var(key, value);
                    } else {
                        std::env::remove_var(key);
                    }
                }
            }
        }
        let _restore = Restore(keys.into_iter().zip(old).collect());
        for key in keys {
            std::env::remove_var(key);
        }
        let dir = tempfile::tempdir().unwrap();
        std::env::set_var("NYQ_HOME", dir.path());
        std::fs::write(dir.path().join("settings.toml"), "provider = \"openai\"\n").unwrap();
        std::fs::write(
            dir.path().join("model.json"),
            r#"{"base_url":"http://example.test/v1","model":"configured"}"#,
        )
        .unwrap();
        let choice = crate::models::ModelChoice {
            provider: "ollama".into(),
            model: "local".into(),
            ..Default::default()
        };
        crate::models::save_last(&home(), &choice, Some("high")).unwrap();
        let last: LastModel = read_json(&dir.path().join("last-model.json")).unwrap();
        assert_eq!(
            (
                last.provider.as_str(),
                last.model.as_str(),
                last.effort.as_deref()
            ),
            ("ollama", "local", Some("high"))
        );
        let p = provider(&home(), None, None).unwrap();
        assert_eq!((p.name(), p.model()), ("ollama", "local"));
        assert_eq!(
            provider(&home(), Some("openai"), None).unwrap().model(),
            "configured"
        );
        assert_eq!(
            provider(&home(), None, Some("flag")).unwrap().model(),
            "flag"
        );
        for key in ["NYQ_PROVIDER", "NYQ_BASE_URL", "NYQ_MODEL"] {
            std::env::set_var(
                key,
                match key {
                    "NYQ_PROVIDER" => "openai",
                    "NYQ_BASE_URL" => "http://example.test/v1",
                    _ => "env-model",
                },
            );
            assert_ne!(provider(&home(), None, None).unwrap().name(), "ollama");
            std::env::remove_var(key);
        }
        assert_eq!(context_window_for("ollama", None), 32768);
        assert_eq!(context_window_for("openai", Some(123)), 123);
        std::env::set_var("NYQ_CONTEXT_WINDOW", "0");
        assert_eq!(context_window_for("openai", Some(123)), 0);
    }
}
