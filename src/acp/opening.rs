//! What a client may ask for when it opens a session, beyond the working
//! directory: MCP servers, session instructions and nyq's own `_meta` fields.

use std::collections::BTreeMap;
use std::path::Path;

use agent_client_protocol as sdk;
use sdk::schema::v1 as acp;
use serde_json::Value;

use crate::mcp::{Scope, ServerConfig, Transport};

/// The largest `systemPrompt`.
const MAX_INSTRUCTIONS: usize = 64 * 1024;

/// A request with its parameters as they were sent. The typed request drops
/// what it does not know and MCP entries it cannot read.
#[derive(Clone, Debug)]
pub(super) struct Opening<T> {
    pub(super) request: T,
    pub(super) params: Value,
}

impl<T: sdk::JsonRpcMessage> sdk::JsonRpcMessage for Opening<T> {
    fn matches_method(method: &str) -> bool {
        T::matches_method(method)
    }

    fn method(&self) -> &str {
        self.request.method()
    }

    fn to_untyped_message(&self) -> Result<sdk::UntypedMessage, sdk::Error> {
        sdk::UntypedMessage::new(self.method(), &self.params)
    }

    fn parse_message(method: &str, params: &impl serde::Serialize) -> Result<Self, sdk::Error> {
        let params = serde_json::to_value(params)
            .map_err(|e| sdk::Error::invalid_params().data(e.to_string()))?;
        Ok(Self {
            request: T::parse_message(method, &params)?,
            params,
        })
    }
}

impl<T: sdk::JsonRpcRequest> sdk::JsonRpcRequest for Opening<T> {
    type Response = T::Response;
}

fn invalid(why: impl Into<String>) -> sdk::Error {
    sdk::Error::invalid_params().data(why.into())
}

/// The MCP servers of a session.
#[derive(Debug)]
pub(super) struct Servers {
    /// The ones the client passed.
    pub(super) client: Vec<ServerConfig>,
    /// Whether the user's own servers start too (`_meta.nyq.profileMcpServers`).
    pub(super) profile: bool,
}

pub(super) fn servers(
    params: &Value,
    parsed: &[acp::McpServer],
    cwd: &Path,
) -> Result<Servers, sdk::Error> {
    let sent = params["mcpServers"].as_array().map_or(0, Vec::len);
    if sent != parsed.len() {
        return Err(invalid(
            "mcpServers has an entry that is not a stdio, http or sse server",
        ));
    }
    let mut client: Vec<ServerConfig> = Vec::new();
    for server in parsed {
        let config = server_config(server, cwd).map_err(invalid)?;
        if client.iter().any(|c| c.name == config.name) {
            return Err(invalid(format!(
                "two MCP servers are named `{}`",
                config.name
            )));
        }
        client.push(config);
    }
    Ok(Servers {
        client,
        profile: params["_meta"]["nyq"]["profileMcpServers"] != false,
    })
}

/// An MCP server the client passed.
fn server_config(server: &acp::McpServer, cwd: &Path) -> Result<ServerConfig, String> {
    let headers = |all: &[acp::HttpHeader]| -> BTreeMap<String, String> {
        all.iter()
            .map(|h| (h.name.clone(), h.value.clone()))
            .collect()
    };
    let (name, transport) = match server {
        acp::McpServer::Stdio(s) => {
            // A bare name is looked up in PATH, since clients pass on what
            // their users typed.
            let bare = s.command.components().count() == 1 && !s.command.starts_with(".");
            if !s.command.is_absolute() && !bare {
                return Err(format!(
                    "MCP server `{}`: command must be an absolute path: {}",
                    s.name,
                    s.command.display()
                ));
            }
            (
                &s.name,
                Transport::Stdio {
                    command: s.command.to_string_lossy().into_owned(),
                    args: s.args.clone(),
                    env: s
                        .env
                        .iter()
                        .map(|e| (e.name.clone(), e.value.clone()))
                        .collect(),
                    cwd: Some(cwd.to_path_buf()),
                },
            )
        }
        acp::McpServer::Http(s) => (
            &s.name,
            Transport::Http {
                url: s.url.clone(),
                headers: headers(&s.headers),
            },
        ),
        acp::McpServer::Sse(s) => (
            &s.name,
            Transport::Sse {
                url: s.url.clone(),
                headers: headers(&s.headers),
            },
        ),
        #[allow(unreachable_patterns)]
        _ => return Err("unsupported MCP server transport".into()),
    };
    if name.trim().is_empty() {
        return Err("an MCP server has no name".into());
    }
    if let Transport::Http { url, .. } | Transport::Sse { url, .. } = &transport {
        if !usable_url(url) {
            return Err(format!(
                "MCP server `{name}`: url must be https, or http on this machine or a private network"
            ));
        }
    }
    Ok(ServerConfig::new(name.clone(), transport, Scope::Profile))
}

/// https anywhere, or plain http on this machine or a private network.
fn usable_url(url: &str) -> bool {
    crate::http::secure_url(url)
        || reqwest::Url::parse(url).is_ok_and(|u| {
            u.scheme() == "http"
                && u.host_str().is_some_and(|host| {
                    crate::provider::connection::private_host(host) == Some(true)
                })
        })
}

/// The instructions a client adds to a new session: `systemPrompt`, or
/// `_meta.nyq.systemPrompt` for clients that cannot send that field. Either
/// is text or a list of text blocks.
pub(super) fn instructions(params: &Value) -> Result<Option<String>, sdk::Error> {
    let given = |v: &Value| (!v.is_null()).then(|| v.clone());
    let value = match (
        given(&params["systemPrompt"]),
        given(&params["_meta"]["nyq"]["systemPrompt"]),
    ) {
        (Some(_), Some(_)) => {
            return Err(invalid(
                "send either systemPrompt or _meta.nyq.systemPrompt, not both",
            ))
        }
        (one, other) => one.or(other),
    };
    let Some(value) = value else { return Ok(None) };
    let text = match &value {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => blocks
            .iter()
            .map(|b| b["text"].as_str().filter(|_| b["type"] == "text"))
            .collect::<Option<Vec<_>>>()
            .map(|texts| texts.join("\n\n")),
        _ => None,
    }
    .ok_or_else(|| invalid("systemPrompt must be text content blocks"))?;
    if text.len() > MAX_INSTRUCTIONS {
        return Err(invalid("systemPrompt may have at most 64 KiB"));
    }
    Ok(Some(text).filter(|t| !t.trim().is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn check(entries: Value) -> Result<Servers, sdk::Error> {
        let params = json!({"cwd": "/work", "mcpServers": entries});
        let req: acp::NewSessionRequest = serde_json::from_value(params.clone()).unwrap();
        servers(&params, &req.mcp_servers, Path::new("/work"))
    }

    #[test]
    fn client_servers_are_checked() {
        let stdio = |name: &str, command: &str| json!({"name": name, "command": command, "args": [], "env": []});
        let http = |url: &str| json!({"type": "http", "name": "remote", "url": url, "headers": []});
        for good in [
            json!([]),
            json!([stdio("a", "npx"), http("https://example.com/mcp")]),
            json!([http("http://127.0.0.1:9/mcp")]),
            json!([http("http://192.168.1.5:9/mcp")]),
            json!([http("http://tools.lan/mcp")]),
        ] {
            assert!(check(good.clone()).is_ok(), "{good}");
        }
        for (bad, why) in [
            (
                json!([stdio("a", "npx"), stdio("a", "node")]),
                "two MCP servers",
            ),
            (json!([stdio("a", "./server")]), "absolute"),
            (json!([stdio(" ", "npx")]), "no name"),
            (json!([http("http://example.com/mcp")]), "https"),
            (json!([http("http://8.8.8.8/mcp")]), "https"),
            (json!([http("ftp://192.168.1.5/mcp")]), "https"),
            (json!([{"type": "http", "name": "x"}]), "not a stdio"),
        ] {
            let e = check(bad.clone()).unwrap_err();
            assert_eq!(i32::from(e.code), -32602, "{bad}");
            assert!(e.data.unwrap().to_string().contains(why), "{bad}");
        }
    }

    #[test]
    fn profile_servers_can_be_left_out() {
        let ask = |meta: Value| {
            let params = json!({"cwd": "/work", "_meta": meta});
            servers(&params, &[], Path::new("/work")).unwrap().profile
        };
        assert!(ask(json!(null)));
        assert!(ask(json!({"nyq": {"profileMcpServers": true}})));
        assert!(!ask(json!({"nyq": {"profileMcpServers": false}})));
    }

    #[test]
    fn instructions_are_text_of_limited_size() {
        let blocks = json!([{"type": "text", "text": "One."}, {"type": "text", "text": "Two."}]);
        let both = |v: Value| {
            [
                instructions(&json!({"systemPrompt": v})),
                instructions(&json!({"_meta": {"nyq": {"systemPrompt": v}}})),
            ]
        };
        for got in both(blocks) {
            assert_eq!(got.unwrap().as_deref(), Some("One.\n\nTwo."));
        }
        for got in both(json!(null)).into_iter().chain(both(json!("  "))) {
            assert_eq!(got.unwrap(), None);
        }
        for bad in [
            json!([{"type": "image", "data": ""}]),
            json!({"replace": "x"}),
            json!("x".repeat(MAX_INSTRUCTIONS + 1)),
        ] {
            for got in both(bad) {
                assert_eq!(i32::from(got.unwrap_err().code), -32602);
            }
        }
        let twice = json!({"systemPrompt": "a", "_meta": {"nyq": {"systemPrompt": "b"}}});
        assert!(instructions(&twice).is_err());
    }
}
