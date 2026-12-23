//! What a saved connection (`providers.json`, see [`super::custom`]) can
//! declare beyond its URL, key and model: where credentials come from, extra
//! headers, timeouts, helper models, and what is known about each model.

use std::time::Duration;

use anyhow::{bail, ensure, Result};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{
    de::{MapAccess, Visitor},
    ser::SerializeMap,
    Deserialize, Deserializer, Serialize, Serializer,
};
use serde_json::{Map, Value};

use super::custom::{Definition, Protocol};

/// Most models a connection can declare.
const MAX_MODELS: usize = 256;
/// Most effort levels a model can declare.
const MAX_EFFORTS: usize = 16;
/// Most extra headers on a connection.
const MAX_HEADERS: usize = 16;
/// Bounds on one set of extra request fields.
const MAX_FIELDS: usize = 32;
const MAX_FIELDS_BYTES: usize = 16 * 1024;
/// Longest configurable timeout: one day.
const MAX_TIMEOUT_MS: u64 = 86_400_000;

/// A JSON object that keeps its order and refuses repeated keys.
#[derive(Clone, Debug, PartialEq)]
pub struct Ordered<T>(pub Vec<(String, T)>);

impl<T> Default for Ordered<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> Ordered<T> {
    pub fn get(&self, key: &str) -> Option<&T> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.iter().map(|(k, _)| k.as_str())
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl<T: Serialize> Serialize for Ordered<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, value) in &self.0 {
            map.serialize_entry(key, value)?;
        }
        map.end()
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Ordered<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries<T>(std::marker::PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for Entries<T> {
            type Value = Ordered<T>;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, T)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, T>()? {
                    if entries.iter().any(|(known, _)| *known == key) {
                        return Err(serde::de::Error::custom("repeated key"));
                    }
                    entries.push((key, value));
                }
                Ok(Ordered(entries))
            }
        }
        deserializer.deserialize_map(Entries(std::marker::PhantomData))
    }
}

/// Where a connection's credential comes from, instead of a stored `api_key`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
pub enum Auth {
    /// The endpoint takes no key.
    None {},
    /// `Authorization: Bearer`, read from an environment variable.
    Bearer { env: String },
}

/// A header value read from an environment variable for each request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FromEnv {
    pub env: String,
    /// The value itself, for a connection an embedding program describes in
    /// code. Never read from or written to a file.
    #[serde(skip)]
    pub value: Option<String>,
}

/// How long one request may wait. Unset fields keep nyq's global limits.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields, default)]
pub struct Timeouts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub first_response_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stall_ms: Option<u64>,
}

impl Timeouts {
    pub fn connect(&self) -> Option<Duration> {
        self.connect_ms.map(Duration::from_millis)
    }
    pub fn first_response(&self) -> Option<Duration> {
        self.first_response_ms.map(Duration::from_millis)
    }
    pub fn stall(&self) -> Option<Duration> {
        self.stall_ms.map(Duration::from_millis)
    }
}

/// Whether requests with tools say `tool_choice: auto`.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ToolChoiceMode {
    #[default]
    Omit,
    Send,
}

/// The Chat Completions field that carries the output limit.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputLimitField {
    #[default]
    MaxTokens,
    MaxCompletionTokens,
}

impl OutputLimitField {
    pub fn name(self) -> &'static str {
        match self {
            Self::MaxTokens => "max_tokens",
            Self::MaxCompletionTokens => "max_completion_tokens",
        }
    }
}

/// What a connection declares about a model. Unset means "not known".
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct ModelOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_limit_field: Option<OutputLimitField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_use: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    /// Effort levels, in order, each with the request fields that choose it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Ordered<Map<String, Value>>>,
    /// Fields added to every request for the model.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Map<String, Value>>,
}

impl ModelOptions {
    /// These options, with unset fields taken from `defaults`.
    fn or(&self, defaults: &Self) -> Self {
        let own = self.clone();
        Self {
            context_window: own.context_window.or(defaults.context_window),
            max_output_tokens: own.max_output_tokens.or(defaults.max_output_tokens),
            output_limit_field: own.output_limit_field.or(defaults.output_limit_field),
            supports_tool_use: own.supports_tool_use.or(defaults.supports_tool_use),
            supports_vision: own.supports_vision.or(defaults.supports_vision),
            reasoning_efforts: own
                .reasoning_efforts
                .or_else(|| defaults.reasoning_efforts.clone()),
            request: own.request.or_else(|| defaults.request.clone()),
        }
    }

    pub fn effort_names(&self) -> Option<Vec<String>> {
        self.reasoning_efforts
            .as_ref()
            .map(|levels| levels.keys().map(str::to_owned).collect())
    }

    fn check(&self, protocol: Protocol, path: &str) -> Result<()> {
        for (name, value) in [
            ("context_window", self.context_window),
            ("max_output_tokens", self.max_output_tokens),
        ] {
            ensure!(value != Some(0), "{path}.{name}: must be at least 1");
        }
        if let (Some(window), Some(output)) = (self.context_window, self.max_output_tokens) {
            ensure!(
                output < window,
                "{path}.max_output_tokens: must be smaller than context_window ({window})"
            );
        }
        ensure!(
            self.output_limit_field.is_none() || protocol == Protocol::Openai,
            "{path}.output_limit_field: only for Chat Completions connections; remove it"
        );
        if let Some(fields) = &self.request {
            check_fields(fields, protocol, &format!("{path}.request"))?;
        }
        if let Some(levels) = &self.reasoning_efforts {
            let path = format!("{path}.reasoning_efforts");
            ensure!(
                levels.0.len() <= MAX_EFFORTS,
                "{path}: at most {MAX_EFFORTS} levels"
            );
            for (i, (level, fields)) in levels.0.iter().enumerate() {
                ensure!(
                    !level.is_empty()
                        && level.len() <= 64
                        && !level.chars().any(|c| c.is_control() || c.is_whitespace()),
                    "{path}: level names are 1-64 characters without spaces"
                );
                ensure!(
                    !level.eq_ignore_ascii_case("auto"),
                    "{path}.{level}: `auto` means no level; pick another name"
                );
                ensure!(
                    !levels.0[..i]
                        .iter()
                        .any(|(known, _)| known.eq_ignore_ascii_case(level)),
                    "{path}.{level}: this level is declared twice"
                );
                check_fields(fields, protocol, &format!("{path}.{level}"))?;
            }
        }
        Ok(())
    }
}

/// Request fields nyq writes itself, per protocol.
fn reserved(protocol: Protocol) -> &'static [&'static str] {
    match protocol {
        Protocol::Openai => &[
            "max_completion_tokens",
            "max_tokens",
            "messages",
            "model",
            "parallel_tool_calls",
            "response_format",
            "stream",
            "stream_options",
            "tool_choice",
            "tools",
        ],
        Protocol::Responses => &[
            "include",
            "input",
            "instructions",
            "max_output_tokens",
            "model",
            "parallel_tool_calls",
            "store",
            "stream",
            "text",
            "tool_choice",
            "tools",
        ],
        Protocol::Anthropic => &[
            "max_tokens",
            "messages",
            "model",
            "stream",
            "system",
            "tool_choice",
            "tools",
        ],
    }
}

fn check_fields(fields: &Map<String, Value>, protocol: Protocol, path: &str) -> Result<()> {
    for name in fields.keys() {
        if reserved(protocol).contains(&name.as_str()) {
            let instead = match name.as_str() {
                "max_tokens" | "max_completion_tokens" | "max_output_tokens" => {
                    "; use max_output_tokens in the model's metadata"
                }
                "tool_choice" => "; use tool_choice_mode on the connection",
                _ => "",
            };
            bail!("{path}.{name}: nyq writes this field itself; remove it{instead}");
        }
    }
    ensure!(
        fields.len() <= MAX_FIELDS,
        "{path}: at most {MAX_FIELDS} fields"
    );
    ensure!(
        serde_json::to_vec(fields)?.len() <= MAX_FIELDS_BYTES,
        "{path}: at most {} KiB of JSON",
        MAX_FIELDS_BYTES / 1024
    );
    Ok(())
}

/// Headers nyq or the HTTP client controls.
const BARRED_HEADERS: [&str; 15] = [
    "accept",
    "accept-encoding",
    "authorization",
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "expect",
    "host",
    "keep-alive",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// A bad name is never repeated: it may be a key pasted in the wrong place.
fn check_env_name(name: &str, path: &str) -> Result<()> {
    let mut bytes = name.bytes();
    ensure!(
        name.len() <= 128
            && bytes
                .next()
                .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "{path}: must be the name of an environment variable, not its value"
    );
    Ok(())
}

/// Check everything a connection declares. Errors name the field's path.
pub(super) fn check(d: &Definition) -> Result<()> {
    let id = &d.id;
    if let Some(auth) = &d.auth {
        ensure!(
            d.api_key.is_none(),
            "{id}: set either api_key or auth, not both"
        );
        if let Auth::Bearer { env } = auth {
            check_env_name(env, &format!("{id}.auth.env"))?;
        }
    }
    ensure!(
        d.headers.0.len() <= MAX_HEADERS,
        "{id}.headers: at most {MAX_HEADERS} headers"
    );
    for (i, (name, from)) in d.headers.0.iter().enumerate() {
        let Ok(parsed) = HeaderName::from_bytes(name.as_bytes()) else {
            bail!("{id}.headers: header {} has an invalid name", i + 1);
        };
        ensure!(
            !BARRED_HEADERS.contains(&parsed.as_str()),
            "{id}.headers.{name}: nyq sets this header itself; remove it{}",
            if parsed.as_str() == "authorization" {
                " and use auth"
            } else {
                ""
            }
        );
        ensure!(
            !(parsed.as_str() == "x-api-key"
                && d.protocol == Protocol::Anthropic
                && d.api_key.is_some()),
            "{id}.headers.{name}: api_key already sets this header; remove one of them"
        );
        ensure!(
            !d.headers.0[..i]
                .iter()
                .any(|(known, _)| known.eq_ignore_ascii_case(name)),
            "{id}.headers.{name}: this header is declared twice"
        );
        if from.value.is_none() {
            check_env_name(&from.env, &format!("{id}.headers.{name}.env"))?;
        }
    }
    for (name, value) in [
        ("connect_ms", d.timeouts.connect_ms),
        ("first_response_ms", d.timeouts.first_response_ms),
        ("stall_ms", d.timeouts.stall_ms),
    ] {
        ensure!(
            value.is_none_or(|ms| (1..=MAX_TIMEOUT_MS).contains(&ms)),
            "{id}.timeouts.{name}: must be between 1 and {MAX_TIMEOUT_MS} milliseconds"
        );
    }
    for (name, model) in [
        ("reviewer_model", &d.reviewer_model),
        ("title_model", &d.title_model),
        ("vision_model", &d.vision_model),
    ] {
        ensure!(
            model.as_deref().is_none_or(is_model_id),
            "{id}.{name}: must be a model id"
        );
    }
    d.model_defaults
        .check(d.protocol, &format!("{id}.model_defaults"))?;
    ensure!(
        d.model_metadata.0.len() <= MAX_MODELS,
        "{id}.model_metadata: at most {MAX_MODELS} models; put shared fields in model_defaults"
    );
    for (model, own) in &d.model_metadata.0 {
        ensure!(
            is_model_id(model),
            "{id}.model_metadata: every key must be a model id"
        );
        let path = format!("{id}.model_metadata.{model}");
        // The model's own fields first, so an error in them is not blamed on
        // the combination with the defaults.
        own.check(d.protocol, &path)?;
        own.or(&d.model_defaults).check(d.protocol, &path)?;
    }
    Ok(())
}

fn is_model_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.chars().any(char::is_control)
}

/// What the connection declares about `model`, defaults included.
pub(super) fn options(d: &Definition, model: &str) -> ModelOptions {
    match d.model_metadata.get(model) {
        Some(own) => own.or(&d.model_defaults),
        None => d.model_defaults.clone(),
    }
}

/// Credentials and headers for one request, read when it is sent.
pub(super) struct Credentials {
    pub key: Option<String>,
    /// Send the key as `Authorization: Bearer` on every protocol.
    pub bearer: bool,
    pub headers: HeaderMap,
    /// Every value that must not appear in a message.
    secrets: Vec<String>,
    /// Whether anything sent looks like a credential.
    has_key: bool,
}

/// Whether a header's name says it carries a credential.
fn is_key_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    [
        "key",
        "token",
        "secret",
        "auth",
        "password",
        "cookie",
        "credential",
        "signature",
    ]
    .iter()
    .any(|word| name.contains(word))
}

impl Credentials {
    pub fn read(d: &Definition) -> Result<Self> {
        let env = |name: &str, what: &str| -> Result<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "connection `{}` reads {what} from the environment variable {name}, which is not set; set it and start nyq again (nothing was sent)",
                        d.id
                    )
                })
        };
        let value = |raw: &str, name: &str, what: &str| -> Result<HeaderValue> {
            let mut value = HeaderValue::from_str(raw).map_err(|_| {
                anyhow::anyhow!(
                    "connection `{}` reads {what} from the environment variable {name}, whose value cannot be sent in a header (nothing was sent)",
                    d.id
                )
            })?;
            value.set_sensitive(true);
            Ok(value)
        };
        let (key, bearer) = match &d.auth {
            Some(Auth::Bearer { env: name }) => {
                let key = env(name, "its key")?;
                value(&key, name, "its key")?;
                (Some(key), true)
            }
            Some(Auth::None {}) => (None, false),
            None => (d.api_key.clone(), d.protocol != Protocol::Anthropic),
        };
        let key = crate::embed::keys::current(&d.id, key.as_deref());
        let mut secrets: Vec<String> = key.iter().cloned().collect();
        let mut has_key = key.is_some();
        let mut headers = HeaderMap::new();
        for (header, from) in &d.headers.0 {
            let what = format!("the header {header}");
            let raw = match &from.value {
                Some(value) => value.clone(),
                None => env(&from.env, &what)?,
            };
            headers.insert(
                HeaderName::from_bytes(header.as_bytes())?,
                value(&raw, &from.env, &what)?,
            );
            has_key |= is_key_header(header);
            // Not a secret, and masking it would hide useful errors.
            if !header.eq_ignore_ascii_case("anthropic-version") {
                secrets.push(raw);
            }
        }
        // Longest first, so a value containing another is masked whole.
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        Ok(Self {
            key,
            bearer,
            headers,
            secrets,
            has_key,
        })
    }

    pub fn mask(&self, text: &str) -> String {
        const MASK: &str = "[redacted]";
        let mut text = text.to_owned();
        for secret in &self.secrets {
            if secret.len() >= 4 {
                text = text.replace(secret.as_str(), MASK);
            } else {
                text = replace_word(&text, secret, MASK);
            }
        }
        // A server's message is cut at a length limit, maybe inside a value.
        for secret in &self.secrets {
            let cut = secret
                .char_indices()
                .map(|(i, _)| i)
                .filter(|i| *i >= 4)
                .rev()
                .find(|i| text.ends_with(&secret[..*i]));
            if let Some(cut) = cut {
                text.truncate(text.len() - cut);
                text.push_str(MASK);
                break;
            }
        }
        text
    }
}

/// Replace `word` where it stands alone, not inside another word or number.
fn replace_word(text: &str, word: &str, with: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let end = at + word.len();
        let before = rest[..at].chars().next_back().or(out.chars().next_back());
        let after = rest[end..].chars().next();
        let alone = ![before, after]
            .into_iter()
            .flatten()
            .any(char::is_alphanumeric);
        out.push_str(&rest[..at]);
        out.push_str(if alone { with } else { word });
        rest = &rest[end..];
    }
    out.push_str(rest);
    out
}

/// A key that would cross a public network unencrypted. Typed, so setup can
/// tell it from an endpoint that is merely offline.
#[derive(Debug)]
pub struct KeyOverHttp {
    id: String,
    host: String,
}

impl std::fmt::Display for KeyOverHttp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "connection `{}` would send its key to {} over plain HTTP, readable by anyone on the way; nothing was sent. Change its base_url to https:// in providers.json (plain HTTP is fine for this computer and private networks)",
            self.id, self.host
        )
    }
}

impl std::error::Error for KeyOverHttp {}

/// Refuse to send a key over plain HTTP to a public host. Without a key, over
/// HTTPS, or on this machine or a private network, anything goes.
pub(super) async fn check_transport(d: &Definition, credentials: &Credentials) -> Result<()> {
    if !credentials.has_key {
        return Ok(());
    }
    let url = reqwest::Url::parse(&d.base_url)?;
    if url.scheme() != "http" {
        return Ok(());
    }
    let host = url.host_str().unwrap_or_default().to_owned();
    let private = match private_host(&host) {
        Some(known) => known,
        // A name in public DNS form may still point into a private network.
        None => match tokio::net::lookup_host((host.as_str(), 80)).await {
            Ok(found) => {
                let mut found = found.peekable();
                found.peek().is_some() && found.all(|a| private_ip(a.ip()))
            }
            Err(_) => false,
        },
    };
    if private {
        return Ok(());
    }
    Err(KeyOverHttp {
        id: d.id.clone(),
        host,
    }
    .into())
}

/// Whether `host` is this machine or on a private network; None when only
/// DNS can tell.
pub(crate) fn private_host(host: &str) -> Option<bool> {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
        return Some(private_ip(ip));
    }
    let name = bare.trim_end_matches('.').to_ascii_lowercase();
    let local = !name.contains('.')
        || [
            ".localhost",
            ".local",
            ".lan",
            ".internal",
            ".intranet",
            ".home.arpa",
        ]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    local.then_some(true)
}

fn private_ip(ip: std::net::IpAddr) -> bool {
    match ip.to_canonical() {
        std::net::IpAddr::V4(ip) => {
            let [a, b, ..] = ip.octets();
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                // Shared address space (100.64.0.0/10), used by VPN meshes.
                || (a == 100 && (64..128).contains(&b))
        }
        std::net::IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            ip.is_loopback()
                || ip.is_unspecified()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
        }
    }
}

/// What ties a saved session to a connection: a different endpoint, protocol
/// or kind of credential is a different connection. The URL is kept as a
/// digest, so exported session metadata does not reveal it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub protocol: Protocol,
    pub endpoint: String,
    /// `none`, `key` (stored; replacing it is not a change) or `env:NAME`.
    pub auth: String,
}

impl Identity {
    pub(super) fn of(d: &Definition) -> Self {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(d.base_url.as_bytes());
        Self {
            protocol: d.protocol,
            endpoint: digest[..8].iter().map(|b| format!("{b:02x}")).collect(),
            auth: match (&d.auth, &d.api_key) {
                (Some(Auth::Bearer { env }), _) => format!("env:{env}"),
                (None, Some(_)) => "key".into(),
                _ => "none".into(),
            },
        }
    }

    /// Error when `now` (the saved connection `id`, None if removed) is not
    /// this one.
    pub(super) fn verify(&self, id: &str, now: Option<&Definition>) -> Result<()> {
        const NEXT: &str = "Nothing was sent. Change it back, choose a model with /model to go on with that one, or start a new session";
        let Some(now) = now.map(Identity::of) else {
            bail!("connection `{id}`, which this session uses, was removed. {NEXT}");
        };
        let changed: Vec<&str> = [
            (self.protocol != now.protocol, "protocol"),
            (self.endpoint != now.endpoint, "base_url"),
            (self.auth != now.auth, "auth"),
        ]
        .into_iter()
        .filter_map(|(differs, name)| differs.then_some(name))
        .collect();
        ensure!(
            changed.is_empty(),
            "connection `{id}` has changed since this session started on it ({}). {NEXT}",
            changed.join(", ")
        );
        Ok(())
    }
}

/// What the rest of nyq needs to know about a provider that is a saved
/// connection, for its current model.
#[derive(Clone, Debug)]
pub struct Info {
    pub identity: Identity,
    /// Reviews tool calls in auto mode (over the `classifier_model` setting).
    pub reviewer_model: Option<String>,
    /// Names new sessions.
    pub title_model: Option<String>,
    /// Reads images for models that cannot.
    pub vision_model: Option<String>,
    /// Whether the current model reads images, when the connection says.
    pub image_input: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(value: Value) -> Result<Definition> {
        let d: Definition = serde_json::from_value(value)?;
        check(&d)?;
        Ok(d)
    }

    fn with(extra: Value) -> Result<Definition> {
        let mut value = serde_json::json!({
            "id": "c", "protocol": "openai", "base_url": "http://localhost/v1", "model": "m"
        });
        for (k, v) in extra.as_object().unwrap() {
            value[k] = v.clone();
        }
        load(value)
    }

    fn error(extra: Value) -> String {
        format!("{:#}", with(extra).unwrap_err())
    }

    #[test]
    fn defaults_fill_only_unset_fields() {
        let d = with(serde_json::json!({
            "model_defaults": {"context_window": 1000, "max_output_tokens": 100, "supports_vision": true},
            "model_metadata": {"m": {"context_window": 5000, "supports_vision": false}}
        }))
        .unwrap();
        let m = options(&d, "m");
        assert_eq!(
            (m.context_window, m.max_output_tokens, m.supports_vision),
            (Some(5000), Some(100), Some(false))
        );
        assert_eq!(options(&d, "other").context_window, Some(1000));
    }

    #[test]
    fn reserved_fields_are_refused_with_their_path() {
        assert_eq!(
            error(serde_json::json!({"model_metadata": {"m": {"request": {"messages": []}}}})),
            "c.model_metadata.m.request.messages: nyq writes this field itself; remove it"
        );
        let e = error(serde_json::json!({
            "model_defaults": {"reasoning_efforts": {"high": {"max_tokens": 1}}}
        }));
        assert!(
            e.starts_with("c.model_defaults.reasoning_efforts.high.max_tokens:"),
            "{e}"
        );
        // Reserved per protocol: `input` only means something on Responses.
        let request = serde_json::json!({"model_defaults": {"request": {"input": 1}}});
        assert!(with(request.clone()).is_ok());
        let mut responses = request;
        responses["protocol"] = "openai-responses".into();
        assert!(error(responses).contains("request.input"));
    }

    #[test]
    fn limits_and_bad_values_are_refused() {
        let many: Map<String, Value> = (0..33).map(|i| (format!("f{i}"), 1.into())).collect();
        let levels: Map<String, Value> = (0..17)
            .map(|i| (format!("l{i}"), serde_json::json!({})))
            .collect();
        let headers: Map<String, Value> = (0..17)
            .map(|i| (format!("X-{i}"), serde_json::json!({"env": "V"})))
            .collect();
        let models: Map<String, Value> = (0..257)
            .map(|i| (format!("m{i}"), serde_json::json!({})))
            .collect();
        for (extra, expected) in [
            (
                serde_json::json!({"model_defaults": {"request": many}}),
                "at most 32 fields",
            ),
            (
                serde_json::json!({"model_defaults": {"request": {"x": "y".repeat(17_000)}}}),
                "16 KiB",
            ),
            (
                serde_json::json!({"model_defaults": {"reasoning_efforts": levels}}),
                "at most 16 levels",
            ),
            (
                serde_json::json!({"headers": headers}),
                "at most 16 headers",
            ),
            (
                serde_json::json!({"model_metadata": models}),
                "at most 256 models",
            ),
            (
                serde_json::json!({"model_defaults": {"context_window": 10, "max_output_tokens": 10}}),
                "c.model_defaults.max_output_tokens: must be smaller",
            ),
            (
                // Only the combination with the default is wrong.
                serde_json::json!({"model_defaults": {"max_output_tokens": 50}, "model_metadata": {"m": {"context_window": 40}}}),
                "c.model_metadata.m.max_output_tokens: must be smaller",
            ),
            (
                serde_json::json!({"model_defaults": {"context_window": 0}}),
                "at least 1",
            ),
            (
                serde_json::json!({"model_defaults": {"reasoning_efforts": {"Auto": {}}}}),
                "pick another name",
            ),
            (
                serde_json::json!({"model_defaults": {"reasoning_efforts": {"a": {}, "A": {}}}}),
                "twice",
            ),
            (
                serde_json::json!({"timeouts": {"stall_ms": 0}}),
                "c.timeouts.stall_ms",
            ),
            (
                serde_json::json!({"headers": {"authorization": {"env": "V"}}}),
                "use auth",
            ),
            (
                serde_json::json!({"headers": {"Host": {"env": "V"}}}),
                "sets this header itself",
            ),
            (
                serde_json::json!({"headers": {"X-A": {"env": "V"}, "x-a": {"env": "W"}}}),
                "twice",
            ),
            (serde_json::json!({"title_model": ""}), "c.title_model"),
            (
                serde_json::json!({"api_key": "k", "auth": {"type": "none"}}),
                "not both",
            ),
            (
                serde_json::json!({"protocol": "anthropic", "model_defaults": {"output_limit_field": "max_tokens"}}),
                "only for Chat Completions",
            ),
            (
                serde_json::json!({"protocol": "anthropic", "api_key": "k", "headers": {"x-api-key": {"env": "V"}}}),
                "remove one of them",
            ),
        ] {
            let e = error(extra);
            assert!(e.contains(expected), "{expected}: {e}");
        }
        // A key pasted where a variable name belongs is not repeated.
        let e = error(serde_json::json!({"auth": {"type": "bearer", "env": "sk-secret-value"}}));
        assert!(
            e.contains("c.auth.env") && !e.contains("secret-value"),
            "{e}"
        );
    }

    #[test]
    fn unknown_fields_and_repeated_keys_are_errors() {
        for extra in [
            serde_json::json!({"titel_model": "x"}),
            serde_json::json!({"model_defaults": {"context": 1}}),
            serde_json::json!({"timeouts": {"connect": 1}}),
            serde_json::json!({"auth": {"type": "none", "env": "X"}}),
            serde_json::json!({"headers": {"X-A": {"value": "literal"}}}),
        ] {
            assert!(with(extra.clone()).is_err(), "{extra}");
        }
        assert!(serde_json::from_str::<Ordered<u8>>(r#"{"a":1,"a":2}"#).is_err());
    }

    #[test]
    fn order_survives_a_round_trip() {
        let text = r#"{"zeta":1,"alpha":2,"mid":3}"#;
        let map: Ordered<u8> = serde_json::from_str(text).unwrap();
        assert_eq!(map.keys().collect::<Vec<_>>(), ["zeta", "alpha", "mid"]);
        assert_eq!(serde_json::to_string(&map).unwrap(), text);
    }

    #[test]
    fn private_hosts() {
        for host in [
            "localhost",
            "gpubox",
            "gpubox.local",
            "llm.internal",
            "127.0.0.1",
            "10.1.2.3",
            "172.20.0.1",
            "192.168.1.5",
            "169.254.1.1",
            "100.100.1.1",
            "0.0.0.0",
            "[::1]",
            "[fd00::1]",
            "[fe80::1]",
            "[::ffff:10.0.0.1]",
        ] {
            assert_eq!(private_host(host), Some(true), "{host}");
        }
        for host in ["8.8.8.8", "172.32.0.1", "100.128.0.1", "[2001:4860::8888]"] {
            assert_eq!(private_host(host), Some(false), "{host}");
        }
        assert_eq!(private_host("models.example.com"), None);
    }

    #[tokio::test]
    async fn only_a_key_over_public_plain_http_is_refused() {
        for (url, key, ok) in [
            ("http://8.8.8.8/v1", Some("secret-key"), false),
            ("http://8.8.8.8/v1", None, true),
            ("https://8.8.8.8/v1", Some("secret-key"), true),
            ("http://192.168.1.5:8000/v1", Some("secret-key"), true),
        ] {
            let mut d = with(serde_json::json!({"base_url": url})).unwrap();
            d.api_key = key.map(str::to_owned);
            let result = check_transport(&d, &Credentials::read(&d).unwrap()).await;
            assert_eq!(result.is_ok(), ok, "{url} {key:?}");
            if let Err(e) = result {
                let text = e.to_string();
                assert!(
                    text.contains("https://") && !text.contains("secret-key"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn masking_covers_short_and_cut_off_values() {
        let c = Credentials {
            key: None,
            bearer: false,
            headers: HeaderMap::new(),
            secrets: vec!["abcdefghij-long".into(), "7".into()],
            has_key: true,
        };
        assert_eq!(c.mask("got abcdefghij-long"), "got [redacted]");
        assert_eq!(c.mask("org 7, HTTP 477"), "org [redacted], HTTP 477");
        assert_eq!(c.mask("cut abcdefghij"), "cut [redacted]");
        assert_eq!(c.mask("plain text"), "plain text");
    }

    #[test]
    fn replacing_a_stored_key_keeps_the_identity() {
        let mut d = with(serde_json::json!({"api_key": "one"})).unwrap();
        let was = Identity::of(&d);
        d.api_key = Some("two".into());
        assert!(was.verify("c", Some(&d)).is_ok());
        d.api_key = None;
        d.base_url = "http://localhost/v2".into();
        let e = was.verify("c", Some(&d)).unwrap_err().to_string();
        assert!(e.contains("(base_url, auth)"), "{e}");
        assert!(was
            .verify("c", None)
            .unwrap_err()
            .to_string()
            .contains("removed"));
        assert!(!serde_json::to_string(&was).unwrap().contains("localhost"));
    }
}
