//! `nyq doctor mcp`: connect to every approved server for a moment.

use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};

use futures::StreamExt;

use super::{check, info, Check};
use crate::mcp::{self, McpManager, Scope, ServerConfig, Status};

/// Shared by all servers, so many slow ones cannot hold up the report.
const LIMIT: Duration = Duration::from_secs(5);

pub(super) async fn checks(home: &Path, cwd: &Path) -> Vec<Check> {
    let (servers, errors) = mcp::load_configs(home, cwd);
    let mut checks = vec![check(
        "MCP config",
        errors.is_empty(),
        if errors.is_empty() {
            "configs parse".to_string()
        } else {
            errors.join("; ")
        },
        "check mcp.json and .mcp.json syntax and referenced environment variables",
    )];
    checks.extend(
        connect(
            home,
            &servers,
            &crate::mcp_cli::trusted_project(home, cwd),
            LIMIT,
        )
        .await,
    );
    checks
}

/// One check per server. A project server that is not trusted never starts.
async fn connect(
    home: &Path,
    servers: &[ServerConfig],
    trusted: &HashSet<String>,
    limit: Duration,
) -> Vec<Check> {
    let manager = McpManager::new(home.to_path_buf());
    let deadline = Instant::now() + limit;
    let at_once = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(4, 16));
    let one = |server: &ServerConfig| {
        let (manager, server) = (manager.clone(), server.clone());
        async move {
            if server.scope == Scope::Project && !trusted.contains(&server.name) {
                return info(
                    server.name.clone(),
                    false,
                    "not started: this project's server is not trusted",
                    format!("nyq mcp trust approve {}", server.name),
                );
            }
            if !server.options.enabled {
                return info(server.name.clone(), true, "turned off in the config", "");
            }
            let started = Instant::now();
            let left = deadline.saturating_duration_since(started);
            if left.is_zero() {
                return info(
                    server.name.clone(),
                    false,
                    format!(
                        "not checked: the {} s for all servers were over",
                        limit.as_secs()
                    ),
                    "nyq mcp list --connect waits longer",
                );
            }
            let result = tokio::time::timeout(left, manager.connect(&server)).await;
            let took = started.elapsed().as_secs_f32();
            match result {
                Ok(Ok(tools)) => {
                    let names: Vec<_> = tools.iter().map(|t| t.spec().name).collect();
                    let prefix = mcp::tool_prefix(&server.name);
                    let mut names: Vec<_> = names
                        .iter()
                        .map(|n| n.strip_prefix(&prefix).unwrap_or(n))
                        .collect();
                    let more = names.len().saturating_sub(8);
                    names.truncate(8);
                    let mut detail = format!("connected in {took:.1} s · {} tools", tools.len());
                    if !names.is_empty() {
                        detail.push_str(&format!(": {}", names.join(", ")));
                    }
                    if more > 0 {
                        detail.push_str(&format!(" and {more} more"));
                    }
                    check(server.name.clone(), true, detail, "")
                }
                Ok(Err(_))
                    if matches!(manager.status(&server.name), Some(Status::NeedsAuth(..))) =>
                {
                    info(
                        server.name.clone(),
                        false,
                        "needs sign-in",
                        format!("nyq mcp login {}", server.name),
                    )
                }
                Ok(Err(e)) => check(
                    server.name.clone(),
                    false,
                    format!("{e:#} (after {took:.1} s)"),
                    "check its command or URL in the MCP config",
                ),
                Err(_) => check(
                    server.name.clone(),
                    false,
                    format!("no answer in {took:.1} s"),
                    "nyq mcp list --connect waits longer",
                ),
            }
        }
    };
    let checks = futures::stream::iter(servers.iter().map(one))
        .buffered(at_once)
        .collect()
        .await;
    // A server that does not stop when asked must not hold up the report.
    let _ = tokio::time::timeout(Duration::from_secs(2), manager.shutdown()).await;
    checks
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::mcp::Transport;

    fn stdio(name: &str, script: &str, scope: Scope) -> ServerConfig {
        let transport = Transport::Stdio {
            command: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            cwd: None,
        };
        ServerConfig::new(name, transport, scope)
    }

    #[tokio::test]
    async fn approved_servers_are_started_and_others_never() {
        let home = tempfile::tempdir().unwrap();
        let mark = home.path().join("started");
        let answer = r#"read l; echo '{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"s","version":"1"}}}'; read l; read l; echo '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"hello","inputSchema":{"type":"object"}}]}}'; read l"#;
        let servers = [
            stdio("good", answer, Scope::Profile),
            stdio("gone", "exit 3", Scope::Profile),
            stdio(
                "theirs",
                &format!("touch {}", mark.display()),
                Scope::Project,
            ),
        ];
        let limit = Duration::from_secs(5);
        let checks = connect(home.path(), &servers, &HashSet::new(), limit).await;
        assert!(checks[0].ok, "{checks:?}");
        assert!(checks[0].detail.ends_with("1 tools: hello"), "{checks:?}");
        assert!(!checks[1].ok && checks[1].required, "{checks:?}");
        assert!(
            checks[2].hint.contains("trust approve theirs"),
            "{checks:?}"
        );
        assert!(!mark.exists());
        // With no time left nothing starts.
        let checks = connect(home.path(), &servers[..1], &HashSet::new(), Duration::ZERO).await;
        assert!(checks[0].detail.starts_with("not checked"), "{checks:?}");
    }
}
