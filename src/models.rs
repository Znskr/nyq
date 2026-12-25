//! Model catalog across providers, for the `/model` switcher.

use std::path::Path;

use anyhow::{Context, Result};

use crate::provider::Provider;

/// One selectable model.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelChoice {
    /// Provider group shown as a tab: "ollama", "openai", a hosted service
    /// ("zalthar", "opencode-go", "opencode", "xai", …) or a custom id.
    pub provider: String,
    pub model: String,
    /// Tokens, when the provider reports it.
    pub context_window: Option<u64>,
    /// Supported reasoning efforts, lowest first (empty if not adjustable).
    pub efforts: Vec<String>,
    /// Price summary, when known (e.g. `$1.4/$4.4 per 1M`).
    pub price: Option<String>,
}

/// Choices matching a search: those containing every word of `query` in
/// `provider/model`; failing that, those whose model id contains the
/// query's letters and digits in order (`gpt55` finds `gpt-5.5`).
pub fn search<'a>(
    choices: impl IntoIterator<Item = &'a ModelChoice>,
    query: &str,
) -> Vec<&'a ModelChoice> {
    let choices: Vec<&ModelChoice> = choices.into_iter().collect();
    let query = query.to_lowercase();
    let words: Vec<&str> = query.split_whitespace().collect();
    let worded: Vec<_> = choices
        .iter()
        .copied()
        .filter(|c| {
            let hay = format!("{}/{}", c.provider, c.model).to_lowercase();
            words.iter().all(|w| hay.contains(w))
        })
        .collect();
    if !worded.is_empty() || words.is_empty() {
        return worded;
    }
    let wanted: Vec<char> = query.chars().filter(|c| c.is_alphanumeric()).collect();
    choices
        .into_iter()
        .filter(|c| {
            let model = c.model.to_lowercase();
            let mut hay = model.chars();
            wanted.iter().all(|w| hay.any(|h| h == *w))
        })
        .collect()
}

/// `/model` arguments: a model id or search, then an optional reasoning
/// effort and `fast` or `normal`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModelArgs {
    pub query: String,
    pub effort: Option<String>,
    pub fast: Option<bool>,
}

pub(crate) const EFFORT_WORDS: [&str; 9] = [
    "auto", "none", "off", "minimal", "low", "medium", "high", "xhigh", "max",
];

pub fn parse_args(args: &[&str]) -> ModelArgs {
    let mut parsed = ModelArgs::default();
    let mut rest = args.to_vec();
    while rest.len() > 1 {
        let last = rest[rest.len() - 1].to_ascii_lowercase();
        match last.as_str() {
            "fast" | "normal" if parsed.fast.is_none() => parsed.fast = Some(last == "fast"),
            e if parsed.effort.is_none() && EFFORT_WORDS.contains(&e) => parsed.effort = Some(last),
            _ => break,
        }
        rest.pop();
    }
    parsed.query = rest.join(" ");
    parsed
}

/// The models `query` picks: an exact id (`model` or `provider/model`,
/// preferring `provider` when several providers list it), else [`search`].
pub fn find<'a>(choices: &'a [ModelChoice], query: &str, provider: &str) -> Vec<&'a ModelChoice> {
    let q = query.trim().to_lowercase();
    let exact: Vec<_> = choices
        .iter()
        .filter(|c| {
            c.model.to_lowercase() == q || format!("{}/{}", c.provider, c.model).to_lowercase() == q
        })
        .collect();
    match exact.iter().find(|c| c.provider == provider) {
        Some(c) => vec![*c],
        None if !exact.is_empty() => exact,
        None => search(choices, &q),
    }
}

/// Check a requested effort and fast mode against what `choice` offers.
pub fn check_options(choice: &ModelChoice, effort: Option<&str>, fast: Option<bool>) -> Result<()> {
    if let Some(e) = effort.filter(|e| *e != "auto") {
        anyhow::ensure!(
            !choice.efforts.is_empty(),
            "{} has no adjustable reasoning effort",
            choice.model
        );
        anyhow::ensure!(
            choice.efforts.iter().any(|x| x == e),
            "{} supports reasoning effort {} (not {e})",
            choice.model,
            choice.efforts.join(", ")
        );
    }
    if fast == Some(true) {
        anyhow::ensure!(
            crate::provider::listed_fast(&choice.provider, &choice.model),
            "{} does not offer fast mode",
            choice.model
        );
    }
    Ok(())
}

/// Models of every hosted service that has an API key. Services without a
/// key are skipped silently; failures become short warnings.
async fn hosted(home: &Path) -> (Vec<ModelChoice>, Vec<String>) {
    use crate::provider::hosted::{api_key, HostedProvider, Service};
    let configured: Vec<_> = Service::ALL
        .into_iter()
        .filter(|s| api_key(home, *s).is_some())
        .collect();
    if configured.is_empty() {
        return (Vec::new(), Vec::new());
    }
    crate::catalog::refresh(home).await;
    let lists = futures::future::join_all(configured.iter().map(|&service| async move {
        let provider = HostedProvider::configured(home, service, service.default_model(), None)?;
        anyhow::Ok(provider.list_models_report().await)
    }))
    .await;
    let (mut choices, mut warnings) = (Vec::new(), Vec::new());
    for (service, report) in configured.into_iter().zip(lists) {
        let (list, warning) = match report {
            Ok(report) => report,
            Err(e) => {
                warnings.push(format!("{}: {}", service.id(), short(&format!("{e:#}"))));
                continue;
            }
        };
        warnings.extend(warning.map(|warning| format!("{}: {warning}", service.id())));
        match list {
            Ok(models) => choices.extend(models),
            Err(e) => warnings.push(format!("{}: {}", service.id(), short(&format!("{e:#}")))),
        }
    }
    (choices, warnings)
}

/// User-named endpoints are independent of hosted-service and environment keys.
async fn custom(home: &Path) -> (Vec<ModelChoice>, Vec<String>) {
    use crate::provider::custom;
    let definitions = match custom::load(home) {
        Ok(definitions) => definitions,
        Err(e) => {
            return (
                Vec::new(),
                vec![format!("custom providers: {}", short(&format!("{e:#}")))],
            )
        }
    };
    let lists = futures::future::join_all(definitions.iter().map(custom::models)).await;
    let (mut choices, mut warnings) = (Vec::new(), Vec::new());
    for (definition, (models, warning)) in definitions.iter().zip(lists) {
        choices.extend(models);
        warnings.extend(warning.map(|why| format!("{}: {}", definition.id, short(&why))));
    }
    (choices, warnings)
}

/// The first line of an error, capped for the switcher.
fn short(error: &str) -> String {
    let line = error.lines().next().unwrap_or_default();
    match line.char_indices().nth(160) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

/// All models from every reachable provider (local Ollama, the configured
/// OpenAI-compatible endpoint, hosted services with an API key or the nyq
/// Pro sign-in, saved compatible providers).
/// Unreachable providers are skipped and reported as warnings. Never takes
/// longer than a few seconds.
pub async fn list(home: &Path) -> (Vec<ModelChoice>, Vec<String>) {
    use crate::{config, provider::openai::OpenAiProvider};
    let ollama_url = config::ollama_url();
    let ollama = async {
        let provider =
            OpenAiProvider::with_label("ollama".into(), ollama_url.clone(), None, String::new());
        provider.list_models().await.unwrap_or_default()
    };
    let openai = async {
        let (url, key, model) = config::openai_config(home)?;
        let Some(url) = url.filter(|url| !same_url(url, &ollama_url)) else {
            return Ok((Vec::new(), None));
        };
        let provider = OpenAiProvider::new(url, key, model.clone().unwrap_or_default());
        match provider.list_models().await {
            Ok(models) => Ok((models, None)),
            Err(e) => Ok((model.into_iter().collect(), Some(format!("openai: {e}")))),
        }
    };
    let (ollama, openai, hosted, custom): (_, Result<_>, _, _) =
        tokio::join!(ollama, openai, hosted(home), custom(home));
    crate::provider::remember_listing("ollama", ollama.clone(), Vec::new());
    if let Ok((models, None)) = &openai {
        crate::provider::remember_listing("openai", models.clone(), Vec::new());
    }
    let mut warnings = Vec::new();
    let mut choices = Vec::new();
    let context = std::env::var("NYQ_CONTEXT_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok());
    choices.extend(ollama.into_iter().map(|model| ModelChoice {
        provider: "ollama".into(),
        model,
        context_window: context,
        ..ModelChoice::default()
    }));
    match openai {
        Ok((models, warning)) => {
            warnings.extend(warning);
            choices.extend(models.into_iter().map(|model| ModelChoice {
                provider: "openai".into(),
                model,
                ..ModelChoice::default()
            }));
        }
        Err(e) => warnings.push(format!("openai: {e}")),
    }
    choices.extend(hosted.0);
    warnings.extend(hosted.1);
    choices.extend(custom.0);
    warnings.extend(custom.1);
    for why in &warnings {
        crate::diagnostics::catalog_failed(why);
    }
    (choices, warnings)
}

/// What asking a provider for its models says about a key and a model.
#[derive(Debug, PartialEq)]
pub enum Verified {
    /// The key works and the model is listed.
    Listed,
    /// The key works; the list does not have the model.
    NotListed,
    /// The provider refused the key.
    Refused,
    /// No usable list: nothing is known.
    Unknown(String),
}

/// Ask `provider` alone (unlike [`list`]) whether the key and `model` work.
pub async fn verify(home: &Path, provider: &str, model: &str) -> Verified {
    let listed = async {
        let ids = |list: Vec<ModelChoice>| list.into_iter().map(|c| c.model).collect::<Vec<_>>();
        if let Some(service) = crate::provider::hosted::Service::parse(provider) {
            let hosted = crate::provider::hosted::HostedProvider::configured(
                home,
                service,
                model.to_string(),
                None,
            )?;
            let (list, warning) = hosted.list_models_report().await;
            // With a warning the list is only a stand-in.
            anyhow::ensure!(warning.is_none(), "{}", warning.unwrap_or_default());
            return list.map(ids);
        }
        if matches!(provider, "openai" | "ollama") {
            use crate::{config, provider::openai::OpenAiProvider};
            let (url, key) = if provider == "ollama" {
                (config::ollama_url(), None)
            } else {
                let (url, key, _) = config::openai_config(home)?;
                (url.context("no base URL")?, key)
            };
            return OpenAiProvider::with_label(provider.into(), url, key, String::new())
                .list_models()
                .await;
        }
        let definition = crate::provider::custom::get(home, provider)?
            .ok_or_else(|| anyhow::anyhow!("no saved provider `{provider}`"))?;
        crate::provider::custom::discover(&definition)
            .await
            .map(ids)
    };
    let limit = std::time::Duration::from_secs(8);
    match tokio::time::timeout(limit, listed).await {
        // Some lists add a prefix or a tag to the id that requests use.
        Ok(Ok(ids)) if ids.is_empty() => Verified::Unknown("it lists no models".into()),
        Ok(Ok(ids)) => {
            let same = |id: &String| {
                id == model
                    || id.rsplit('/').next() == Some(model)
                    || id.strip_suffix(":latest") == Some(model)
            };
            if ids.iter().any(same) {
                Verified::Listed
            } else {
                Verified::NotListed
            }
        }
        Ok(Err(e)) if crate::provider::custom::is_auth_error(&e) => Verified::Refused,
        Ok(Err(e)) => Verified::Unknown(short(&format!("{e:#}"))),
        Err(_) => Verified::Unknown("no answer within 8 seconds".into()),
    }
}

#[allow(dead_code)] // Used by the catalog once the UI calls list.
fn same_url(a: &str, b: &str) -> bool {
    match (
        reqwest::Url::parse(a.trim_end_matches('/')),
        reqwest::Url::parse(b.trim_end_matches('/')),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => a.trim_end_matches('/') == b.trim_end_matches('/'),
    }
}

/// Build a provider for a choice. `effort` None = provider default ("auto").
pub fn build(
    home: &Path,
    choice: &ModelChoice,
    effort: Option<String>,
) -> Result<Box<dyn Provider>> {
    use crate::{config, provider::openai::OpenAiProvider};
    anyhow::ensure!(!choice.model.trim().is_empty(), "model must not be empty");
    match choice.provider.as_str() {
        "ollama" => Ok(Box::new(OpenAiProvider::with_label(
            "ollama".into(),
            config::ollama_url(),
            None,
            choice.model.clone(),
        ))),
        "openai" => {
            let (url, key, _) = config::openai_config(home)?;
            Ok(Box::new(OpenAiProvider::new(
                url.ok_or_else(|| anyhow::anyhow!("openai provider needs a configured base URL"))?,
                key,
                choice.model.clone(),
            )))
        }
        other => match crate::provider::hosted::Service::parse(other) {
            Some(service) => Ok(Box::new(
                crate::provider::hosted::HostedProvider::configured(
                    home,
                    service,
                    choice.model.clone(),
                    effort,
                )?,
            )),
            None => crate::provider::custom::build(home, other, &choice.model, effort),
        },
    }
}

/// Remember the last picked model so the next launch starts with it.
pub fn save_last(home: &Path, choice: &ModelChoice, effort: Option<&str>) -> Result<()> {
    let path = home.join("last-model.json");
    // A file that does not parse is replaced, as before.
    let before = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<crate::config::LastModel>(&b).ok())
        .unwrap_or_default();
    let mut models = before.models;
    if !before.model.is_empty() {
        models.entry(before.provider).or_insert(before.model);
    }
    models.insert(choice.provider.clone(), choice.model.clone());
    let last = crate::config::LastModel {
        provider: choice.provider.clone(),
        model: choice.model.clone(),
        effort: effort.filter(|e| *e != "auto").map(str::to_owned),
        models,
    };
    crate::config::write_private(&path, &serde_json::to_vec_pretty(&last)?)
}

/// Change or forget the model remembered for `provider`, if there is one.
pub(crate) fn replace_last(home: &Path, provider: &str, model: Option<&str>) -> Result<()> {
    let path = home.join("last-model.json");
    let Some(mut last) = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<crate::config::LastModel>(&b).ok())
    else {
        return Ok(());
    };
    if last.models.remove(provider).is_none() {
        return Ok(());
    }
    if let Some(model) = model {
        last.models.insert(provider.into(), model.into());
    }
    crate::config::write_private(&path, &serde_json::to_vec_pretty(&last)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_model_of_each_provider_is_kept() {
        let home = tempfile::tempdir().unwrap();
        let last = |p| crate::config::last_model_for(home.path(), p);
        assert_eq!(last("ollama"), None);
        // As an older nyq wrote it.
        let old = r#"{"provider": "ollama", "model": "first", "effort": null}"#;
        std::fs::write(home.path().join("last-model.json"), old).unwrap();
        assert_eq!(last("ollama").as_deref(), Some("first"));
        for (provider, model) in [("work", "big"), ("work", "small")] {
            let choice = ModelChoice {
                provider: provider.into(),
                model: model.into(),
                ..Default::default()
            };
            save_last(home.path(), &choice, None).unwrap();
        }
        assert_eq!(last("ollama").as_deref(), Some("first"));
        assert_eq!(last("work").as_deref(), Some("small"));
        assert_eq!(last("other"), None);
        // Replaced or removed providers do not keep an old choice.
        replace_last(home.path(), "ollama", Some("new")).unwrap();
        assert_eq!(last("ollama").as_deref(), Some("new"));
        replace_last(home.path(), "ollama", None).unwrap();
        assert_eq!(last("ollama"), None);
        assert_eq!(last("work").as_deref(), Some("small"));
    }

    #[tokio::test]
    async fn verify_tells_a_refused_key_from_a_missing_model() {
        use crate::provider::custom::{self, Definition, Protocol};
        let list = r#"{"data":[{"id":"vendor/small"},{"id":"big"}]}"#;
        for (status, body, model, expected) in [
            ("200 OK", list, "big", Verified::Listed),
            ("200 OK", list, "small", Verified::Listed),
            ("200 OK", list, "other", Verified::NotListed),
            ("401 Unauthorized", "{}", "big", Verified::Refused),
        ] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let (mut socket, _) = listener.accept().await.unwrap();
                let _ = socket.read(&mut [0; 2048]).await.unwrap();
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            });
            let home = tempfile::tempdir().unwrap();
            let definition = Definition {
                id: "work".into(),
                protocol: Protocol::Openai,
                base_url,
                api_key: Some("k".into()),
                model: model.into(),
                ..Default::default()
            };
            custom::save(home.path(), &definition).unwrap();
            assert_eq!(verify(home.path(), "work", model).await, expected);
        }
        let home = tempfile::tempdir().unwrap();
        let missing = verify(home.path(), "gone", "m").await;
        assert!(matches!(missing, Verified::Unknown(_)), "{missing:?}");
    }

    #[tokio::test]
    async fn custom_catalog_falls_back_except_for_rejected_credentials() {
        use crate::provider::{
            custom::{self, Definition, Protocol},
            sse::tests::server,
        };
        for status in [401, 403, 404, 500, 200] {
            let body = if status == 200 { r#"{"data":[]}"# } else { "" };
            let (url, _requests, task) = server(vec![(status, body.into())]).await;
            let home = tempfile::tempdir().unwrap();
            custom::save(
                home.path(),
                &Definition {
                    id: "catalog-test".into(),
                    protocol: Protocol::Anthropic,
                    base_url: url,
                    api_key: Some("isolated-key".into()),
                    model: "manual-model".into(),
                    ..Default::default()
                },
            )
            .unwrap();
            let (choices, warnings) = super::custom(home.path()).await;
            assert_eq!(warnings.len(), 1);
            assert!(!warnings[0].contains("isolated-key"));
            if matches!(status, 401 | 403) {
                assert!(choices.is_empty());
                assert!(warnings[0].contains("API access denied"));
            } else {
                assert_eq!(choices.len(), 1);
                assert_eq!(choices[0].provider, "catalog-test");
                assert_eq!(choices[0].model, "manual-model");
                assert!(!choices[0].efforts.is_empty());
                assert!(warnings[0].contains("using configured model"));
            }
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn custom_catalog_discovers_and_reports_malformed_config() {
        use crate::provider::{
            custom::{self, Definition, Protocol},
            sse::tests::server,
        };
        let (url, _requests, task) = server(vec![(
            200,
            r#"{"data":[{"id":"found","context_window":10000}]}"#.into(),
        )])
        .await;
        let home = tempfile::tempdir().unwrap();
        custom::save(
            home.path(),
            &Definition {
                id: "discovered-test".into(),
                protocol: Protocol::Openai,
                base_url: url,
                api_key: None,
                model: "manual-model".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let (choices, warnings) = super::custom(home.path()).await;
        assert!(warnings.is_empty());
        assert_eq!(choices[0].provider, "discovered-test");
        assert_eq!(choices[0].model, "found");
        assert_eq!(choices[0].context_window, Some(10000));
        task.await.unwrap();
        std::fs::write(home.path().join("providers.json"), "malformed").unwrap();
        let (choices, warnings) = super::custom(home.path()).await;
        assert!(choices.is_empty());
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("providers.json"));
    }

    fn choice(provider: &str, model: &str, efforts: &[&str]) -> ModelChoice {
        ModelChoice {
            provider: provider.into(),
            model: model.into(),
            efforts: efforts.iter().map(|e| e.to_string()).collect(),
            ..ModelChoice::default()
        }
    }

    #[test]
    fn model_arguments() {
        let p = |a: &[&str]| parse_args(a);
        assert_eq!(
            p(&["gpt-5.5"]),
            ModelArgs {
                query: "gpt-5.5".into(),
                ..ModelArgs::default()
            }
        );
        assert_eq!(
            p(&["gpt-5.5", "high", "fast"]),
            ModelArgs {
                query: "gpt-5.5".into(),
                effort: Some("high".into()),
                fast: Some(true)
            }
        );
        assert_eq!(
            p(&["claude", "sonnet", "Normal", "LOW"]),
            ModelArgs {
                query: "claude sonnet".into(),
                effort: Some("low".into()),
                fast: Some(false)
            }
        );
        // A lone word is always the query.
        assert_eq!(p(&["high"]).query, "high");
        assert_eq!(
            p(&["fast", "fast"]),
            ModelArgs {
                query: "fast".into(),
                fast: Some(true),
                ..ModelArgs::default()
            }
        );
    }

    #[test]
    fn finding_models() {
        let all = [
            choice("codex", "gpt-5.5", &["low", "high"]),
            choice("codex", "gpt-5.5-mini", &[]),
            choice("openai", "gpt-5.5", &[]),
            choice("opencode", "claude-sonnet-5", &[]),
            choice("opencode", "claude-opus-5", &[]),
        ];
        let ids = |found: Vec<&ModelChoice>| {
            found
                .iter()
                .map(|c| format!("{}/{}", c.provider, c.model))
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(find(&all, "GPT-5.5", "openai")), ["openai/gpt-5.5"]);
        assert_eq!(
            ids(find(&all, "gpt-5.5", "opencode")),
            ["codex/gpt-5.5", "openai/gpt-5.5"]
        );
        assert_eq!(
            ids(find(&all, "codex/gpt-5.5", "openai")),
            ["codex/gpt-5.5"]
        );
        assert_eq!(
            ids(find(&all, "sonnet", "codex")),
            ["opencode/claude-sonnet-5"]
        );
        assert_eq!(ids(find(&all, "claude 5", "codex")).len(), 2);
        assert_eq!(ids(find(&all, "mini", "codex")), ["codex/gpt-5.5-mini"]);
        // Letters in order when no word matches.
        assert_eq!(ids(find(&all, "clop", "codex")), ["opencode/claude-opus-5"]);
        assert_eq!(
            ids(find(&all, "gpt55mini", "codex")),
            ["codex/gpt-5.5-mini"]
        );
        assert!(find(&all, "llama", "codex").is_empty());
        assert_eq!(search(&all, "").len(), all.len());
    }

    #[test]
    fn checking_options() {
        let gpt = choice("codex", "gpt-options-test", &["low", "high"]);
        assert!(check_options(&gpt, Some("high"), Some(false)).is_ok());
        assert!(check_options(&gpt, Some("auto"), None).is_ok());
        let err = check_options(&gpt, Some("xhigh"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "gpt-options-test supports reasoning effort low, high (not xhigh)"
        );
        let bare = choice("ollama", "qwen", &[]);
        assert!(check_options(&bare, Some("low"), None)
            .unwrap_err()
            .to_string()
            .contains("no adjustable"));
        assert!(check_options(&gpt, None, Some(true))
            .unwrap_err()
            .to_string()
            .contains("does not offer fast mode"));
        crate::provider::remember_listing(
            "codex",
            vec!["gpt-options-test".into()],
            vec!["gpt-options-test".into()],
        );
        assert!(check_options(&gpt, None, Some(true)).is_ok());
    }

    #[test]
    fn endpoint_equivalence() {
        assert!(same_url("http://localhost:80/v1/", "http://localhost/v1"));
        assert!(!same_url("http://localhost/v1", "http://localhost/v2"));
    }

    #[test]
    fn unknown_saved_provider_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let choice = ModelChoice {
            provider: "vercel".into(),
            model: "m".into(),
            ..Default::default()
        };
        let err = build(dir.path(), &choice, None).err().unwrap().to_string();
        assert!(
            err.starts_with("unknown provider `vercel`")
                && err.contains("supported provider names"),
            "{err}"
        );
        // A last-model.json from before the ChatGPT and Grok sign-ins were
        // removed names a provider that no longer exists.
        for provider in ["codex", "grok"] {
            let choice = ModelChoice {
                provider: provider.into(),
                ..choice.clone()
            };
            let err = build(dir.path(), &choice, None).err().unwrap().to_string();
            assert!(
                err.starts_with(&format!("unknown provider `{provider}`"))
                    && err.contains("nyq Pro is the only sign-in")
                    && !err.contains("reserved"),
                "{err}"
            );
        }
    }

    #[test]
    fn last_model_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let choice = ModelChoice {
            provider: "codex".into(),
            model: "test".into(),
            context_window: Some(42),
            efforts: vec!["low".into()],
            price: None,
        };
        save_last(dir.path(), &choice, Some("low")).unwrap();
        let read = || {
            serde_json::from_slice::<serde_json::Value>(
                &std::fs::read(dir.path().join("last-model.json")).unwrap(),
            )
            .unwrap()
        };
        assert_eq!(
            read(),
            serde_json::json!({
                "provider":"codex","model":"test","effort":"low","models":{"codex":"test"}
            })
        );
        save_last(dir.path(), &choice, None).unwrap();
        assert!(read()["effort"].is_null());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let invalid = ModelChoice {
            provider: "unknown".into(),
            ..choice
        };
        assert!(build(dir.path(), &invalid, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn last_model_refuses_a_symlinked_profile_path() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        let alias = dir.path().join("alias");
        std::fs::create_dir(&real).unwrap();
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let choice = ModelChoice {
            provider: "codex".into(),
            model: "test".into(),
            context_window: None,
            efforts: Vec::new(),
            price: None,
        };
        assert!(save_last(&alias, &choice, None).is_err());
        assert!(!real.join("last-model.json").exists());
    }
}
