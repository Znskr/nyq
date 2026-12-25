//! Credentials and connections the embedding program supplies: kept in
//! memory for the life of the engine, never written to nyq's files.

use std::future::Future;
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result};

use crate::provider::custom::Definition;
use crate::provider::hosted::Service;

/// What [`super::Config`] says about providers.
#[derive(Clone, Default)]
pub struct Supplied {
    /// The provider `key` and `base_url` belong to.
    pub provider: Option<String>,
    pub key: Option<String>,
    /// For the `openai` provider.
    pub base_url: Option<String>,
    /// Connections in place of (or next to) those in providers.json.
    pub connections: Vec<Definition>,
    /// Ask the program for the key of every request.
    pub ask: bool,
}

/// Asks the program for a key.
#[async_trait::async_trait]
pub trait Asker: Send + Sync {
    /// None: use the configured key.
    async fn key(
        &self,
        provider: &str,
        session: Option<&str>,
        model: &str,
    ) -> Result<Option<String>>;
}

/// Stands in for the key of a provider that has none until it is asked for.
/// It is never sent (see [`for_request`]).
const ASKED_LATER: &str = "\u{0}asked for each request";

static SUPPLIED: RwLock<Option<Arc<Supplied>>> = RwLock::new(None);
static ASKER: RwLock<Option<Arc<dyn Asker>>> = RwLock::new(None);

tokio::task_local! {
    /// The provider and key of the request being sent.
    static REQUEST: (String, Option<String>);
    /// The conversation the running turn belongs to.
    static SESSION: String;
}

fn read<T: Clone>(lock: &RwLock<Option<T>>) -> Option<T> {
    lock.read().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn supply(supplied: Option<Supplied>) {
    *SUPPLIED.write().unwrap_or_else(|e| e.into_inner()) = supplied.map(Arc::new);
    set_asker(None);
}

pub(crate) fn set_asker(asker: Option<Arc<dyn Asker>>) {
    *ASKER.write().unwrap_or_else(|e| e.into_inner()) = asker;
}

/// The program's key for a hosted service, if it gave or will give one.
pub(crate) fn hosted(service: Service) -> Option<String> {
    let s = read(&SUPPLIED)?;
    if s.provider.as_deref().and_then(Service::parse) != Some(service) {
        return None;
    }
    s.key.clone().or_else(|| s.ask.then(|| ASKED_LATER.into()))
}

/// The program's base URL and key for the `openai` provider.
pub(crate) fn openai() -> (Option<String>, Option<String>) {
    match read(&SUPPLIED) {
        Some(s) if s.provider.as_deref() == Some("openai") => (s.base_url.clone(), s.key.clone()),
        _ => (None, None),
    }
}

/// Put the program's connections before the saved ones in `saved`.
pub(crate) fn with_connections(mut saved: Vec<Definition>) -> Vec<Definition> {
    if let Some(s) = read(&SUPPLIED).filter(|s| !s.connections.is_empty()) {
        saved.retain(|d| !s.connections.iter().any(|own| own.id == d.id));
        saved.splice(0..0, s.connections.iter().cloned());
    }
    saved
}

/// Run a turn of `session`: keys asked for meanwhile name it.
pub(crate) async fn in_session<T>(session: &str, turn: impl Future<Output = T>) -> T {
    SESSION.scope(session.to_string(), turn).await
}

/// Run one request of `provider` with the key it should use: the program's
/// answer where it wants to be asked, else `own`. Inside, [`current`] returns
/// that key. Nested requests of the same provider do not ask again.
pub(crate) async fn for_request<T>(
    provider: &str,
    model: &str,
    own: Option<&str>,
    request: impl Future<Output = Result<T>>,
) -> Result<T> {
    let same = REQUEST.try_with(|(p, _)| p == provider).unwrap_or(false);
    let Some(asker) = read(&ASKER).filter(|_| !same) else {
        return request.await;
    };
    let session = SESSION.try_with(Clone::clone).ok();
    let asked = asker
        .key(provider, session.as_deref(), model)
        .await
        .with_context(|| format!("asking the program for the {provider} key"))?
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty());
    let key = asked.or_else(|| own.filter(|k| *k != ASKED_LATER).map(str::to_string));
    if key.is_none() && own.is_some() {
        return Err(super::Coded::new(
            "auth",
            format!("the program has no key for {provider}; nothing was sent"),
        )
        .into());
    }
    REQUEST.scope((provider.to_string(), key), request).await
}

/// The key a request of `provider` sends (see [`for_request`]).
pub(crate) fn current(provider: &str, own: Option<&str>) -> Option<String> {
    match REQUEST.try_with(|(p, key)| (p == provider).then(|| key.clone())) {
        Ok(Some(key)) => key,
        _ => own.filter(|k| *k != ASKED_LATER).map(str::to_string),
    }
}

/// Check the connections given in code, as providers.json entries are.
pub(crate) fn check(connections: &[Definition]) -> Result<Vec<Definition>> {
    let mut checked: Vec<Definition> = Vec::new();
    for d in connections {
        let d = crate::provider::custom::checked(d)?;
        anyhow::ensure!(
            !checked.iter().any(|known| known.id == d.id),
            "providers: `{}` is listed twice",
            d.id
        );
        checked.push(d);
    }
    Ok(checked)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Option<&'static str>);

    #[async_trait::async_trait]
    impl Asker for Fixed {
        async fn key(
            &self,
            provider: &str,
            session: Option<&str>,
            _: &str,
        ) -> Result<Option<String>> {
            // Other tests' requests meanwhile get no key from here.
            let mine = provider == "keys-test" && session == Some("s1");
            Ok(self.0.filter(|_| mine).map(str::to_string))
        }
    }

    /// One test: the asker is shared by the process.
    #[tokio::test]
    async fn a_request_uses_the_programs_key() {
        let sent = |own: Option<&'static str>| {
            in_session(
                "s1",
                for_request("keys-test", "m", own, async move {
                    // A provider nested in this one, and another provider.
                    let other = current("other", Some("theirs"));
                    assert_eq!(other.as_deref(), Some("theirs"));
                    let nested = async { Ok(current("keys-test", own)) };
                    for_request("keys-test", "m", own, nested).await
                }),
            )
        };
        assert_eq!(sent(Some("own")).await.unwrap().as_deref(), Some("own"));
        set_asker(Some(Arc::new(Fixed(Some(" fresh ")))));
        assert_eq!(sent(Some("own")).await.unwrap().as_deref(), Some("fresh"));
        set_asker(Some(Arc::new(Fixed(None))));
        assert_eq!(sent(Some("own")).await.unwrap().as_deref(), Some("own"));
        // The stand-in is never sent.
        let refused = sent(Some(ASKED_LATER)).await.unwrap_err();
        set_asker(None);
        assert!(refused.to_string().contains("nothing was sent"));
        assert_eq!(current("keys-test", Some(ASKED_LATER)), None);
    }
}
