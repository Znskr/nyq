//! Debug-only harness entry points for `tests/adversarial.rs`.
//!
//! These commands are compiled out of release builds. They expose thin,
//! inspectable wrappers around production security boundaries so integration
//! tests can drive the real implementations instead of reimplementing them.

use std::path::Path;

use anyhow::{bail, Result};
use serde_json::json;

pub(crate) fn is_invocation(args: &[std::ffi::OsString]) -> bool {
    args.first().and_then(|a| a.to_str()) == Some("__adversarial")
}

pub(crate) async fn run(args: &[std::ffi::OsString]) -> Result<()> {
    let text: Vec<String> = args
        .iter()
        .skip(1)
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    let Some(command) = text.first().map(String::as_str) else {
        bail!("usage: nyq __adversarial COMMAND ...");
    };
    match command {
        "gitrun" => gitrun(&text[1..]),
        "push-resolve" => push_resolve(&text[1..]),
        "write-file" => write_file(&text[1..]).await,
        "decide" => decide(&text[1..]),
        "push-shape" => push_shape(&text[1..]),
        "sandbox-run" => sandbox_run(&text[1..]).await,
        "web-scope" => web_scope(&text[1..]),
        "mcp-config-hash" => mcp_config_hash(&text[1..]),
        "transport-identity" => transport_identity(&text[1..]),
        "env-scrub" => env_scrub(&text[1..]),
        "bash-exact-rule" => bash_exact_rule(&text[1..]),
        "typed-check" => typed_check(&text[1..]).await,
        "contained-revoke" => contained_revoke(&text[1..]).await,
        "contained-kill-nyq" => contained_kill_nyq(&text[1..]).await,
        other => bail!("unknown adversarial test command `{other}`"),
    }
}

fn gitrun(args: &[String]) -> Result<()> {
    if args.len() < 3 || args[1] != "--" {
        bail!("usage: nyq __adversarial gitrun CWD -- GIT-ARGS...");
    }
    let mut cmd =
        crate::gitrun::std_command(Path::new(&args[0]), crate::gitrun::RepoPolicy::Required)?;
    cmd.args(&args[2..]);
    let out = cmd.output()?;
    print!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(())
    } else {
        bail!("git exited with {}", out.status)
    }
}

fn push_resolve(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial push-resolve CWD PUSH-COMMAND");
    }
    match crate::gitpush::resolve(&args[1], Path::new(&args[0])) {
        Ok(plan) => {
            println!(
                "{}",
                json!({
                    "ok": true,
                    "display": plan.display(),
                    "remote": plan.remote,
                    "specs": plan.specs.iter().map(|s| json!({
                        "source": s.source,
                        "source_oid": s.source_oid,
                        "destination": s.destination,
                        "force": s.force,
                        "delete": s.delete,
                    })).collect::<Vec<_>>(),
                })
            );
            Ok(())
        }
        Err(e) => {
            println!("{}", json!({"ok": false, "error": format!("{e:#}")}));
            Ok(())
        }
    }
}

async fn write_file(args: &[String]) -> Result<()> {
    if args.len() != 3 {
        bail!("usage: nyq __adversarial write-file CWD PATH CONTENT");
    }
    let cwd = crate::winpath::canonicalize(Path::new(&args[0]))?;
    let policy = crate::sandbox::Policy::default();
    let ctx = crate::tools::ToolCtx {
        cwd: cwd.clone(),
        sandbox: std::sync::Arc::new(policy),
        ..Default::default()
    };
    let call = json!({"path": args[1], "content": args[2]});
    let mut permissions = crate::permissions::Permissions::default();
    if let Ok(rules) = std::env::var("NYQ_ADVERSARIAL_ALLOW") {
        permissions.allow = rules.lines().map(str::to_string).collect();
    }
    let mode = std::env::var("NYQ_ADVERSARIAL_MODE")
        .ok()
        .and_then(|m| crate::permissions::Mode::parse(&m))
        .unwrap_or(crate::permissions::Mode::Ask);
    let session = std::collections::HashSet::new();
    let decision = permissions.decide_in(&session, "write_file", &call, &cwd, &[], true, mode);
    if !matches!(decision, crate::permissions::Decision::Run) {
        println!("write_file not run: permission decision was {decision:?}");
        bail!("write_file was gated by the permission layer")
    }
    let registry = crate::tools::Registry::builtin();
    let tool = registry
        .get("write_file")
        .ok_or_else(|| anyhow::anyhow!("write_file is not registered"))?;
    let out = tool.run(call, &ctx).await;
    println!("{}", out.content);
    if out.is_error {
        bail!("write_file refused the write")
    } else {
        Ok(())
    }
}

fn push_shape(args: &[String]) -> Result<()> {
    if args.len() != 1 {
        bail!("usage: nyq __adversarial push-shape SHELL-COMMAND");
    }
    println!("{:?}", crate::gitpush::command_shape(&args[0]));
    Ok(())
}

async fn sandbox_run(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial sandbox-run CWD SCRIPT");
    }
    let policy = crate::sandbox::Policy {
        network: true,
        ..Default::default()
    };
    let mut cmd = crate::sandbox::shell_command(&policy, Path::new(&args[0]), &args[1])?;
    let out = cmd.output().await?;
    print!("{}", String::from_utf8_lossy(&out.stdout));
    eprint!("{}", String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        Ok(())
    } else {
        bail!("sandboxed script exited with {}", out.status)
    }
}

async fn typed_check(args: &[String]) -> Result<()> {
    if args.len() != 3 {
        bail!("usage: nyq __adversarial typed-check CWD TEXT VALIDATOR-COMMAND");
    }
    let typed = crate::tools::typed::Typed::from_args(&json!({
        "validators": [format!("cmd:{}", args[2])]
    }))
    .map_err(|e| anyhow::anyhow!(e))?
    .ok_or_else(|| anyhow::anyhow!("validator did not construct a typed task"))?;
    let policy = crate::sandbox::Policy {
        network: true,
        ..Default::default()
    };
    let latch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    let cancel = tokio_util::sync::CancellationToken::new();
    let checked = typed
        .check(&args[1], Path::new(&args[0]), &policy, &cancel, latch)
        .await;
    println!(
        "{}",
        json!({
            "failed": checked.failure.is_some(),
            "checks": checked.checks,
        })
    );
    Ok(())
}


#[cfg(target_os = "linux")]
async fn contained_revoke(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial contained-revoke CWD SCRIPT");
    }
    let latch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let containment = crate::sandbox::prepare_network_containment(latch.clone())?;
    let policy = crate::sandbox::Policy {
        network: true,
        ..Default::default()
    };
    let mut cmd = crate::sandbox::shell_command_with_containment(
        &policy,
        Path::new(&args[0]),
        &args[1],
        Some(containment.path()),
    )?;
    let mut child = cmd.spawn()?;
    let status = child.wait().await?;
    anyhow::ensure!(status.success(), "contained setup command failed: {status}");
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let killed = crate::sandbox::revoke_network_containments(&latch);
    drop(containment);
    println!("{}", json!({"killed": killed}));
    Ok(())
}

/// The R55-005 reproduction shape: the confined command starts a detached
/// heartbeat and then attacks what would have been nyq through the host
/// process tree. The harness stays alive to revoke the cgroup when PID
/// isolation is correct; regardless of whether the command killed its own
/// namespace, the heartbeat must be dead after revocation.
#[cfg(target_os = "linux")]
async fn contained_kill_nyq(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial contained-kill-nyq CWD SCRIPT");
    }
    let latch = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let containment = crate::sandbox::prepare_network_containment(latch.clone())?;
    let policy = crate::sandbox::Policy {
        network: true,
        ..Default::default()
    };
    let mut cmd = crate::sandbox::shell_command_with_containment(
        &policy,
        Path::new(&args[0]),
        &args[1],
        Some(containment.path()),
    )?;
    let mut child = cmd.spawn()?;
    let status = child.wait().await?;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let killed = crate::sandbox::revoke_network_containments(&latch);
    drop(containment);
    println!(
        "{}",
        json!({"command_success": status.success(), "killed": killed, "harness_alive": true})
    );
    Ok(())
}

#[cfg(not(target_os = "linux"))]
async fn contained_revoke(_args: &[String]) -> Result<()> {
    bail!("cgroup containment is Linux-only")
}

#[cfg(not(target_os = "linux"))]
async fn contained_kill_nyq(_args: &[String]) -> Result<()> {
    bail!("cgroup containment is Linux-only")
}

fn web_scope(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial web-scope RULE URL");
    }
    println!(
        "{}",
        crate::agent::permission_rules::web_scope_matches(&args[0], &args[1])
    );
    Ok(())
}

fn mcp_config_hash(args: &[String]) -> Result<()> {
    if args.len() != 3 {
        bail!("usage: nyq __adversarial mcp-config-hash HOME CWD ENTRY-JSON");
    }
    let entry: serde_json::Value = serde_json::from_str(&args[2])?;
    println!(
        "{}",
        crate::mcp::effective_project_entry_digest(
            Path::new(&args[0]),
            Path::new(&args[1]),
            "srv",
            &entry,
        )?
    );
    Ok(())
}

fn transport_identity(args: &[String]) -> Result<()> {
    if args.len() != 1 {
        bail!("usage: nyq __adversarial transport-identity REPO");
    }
    let Some(identity) = crate::skill_install::transport_object_identity(Path::new(&args[0]))
    else {
        bail!("no transport identity")
    };
    println!("{identity}");
    Ok(())
}

fn decide(args: &[String]) -> Result<()> {
    if args.len() != 4 {
        bail!("usage: nyq __adversarial decide CWD MODE TOOL JSON-ARGS");
    }
    let cwd = crate::winpath::canonicalize(Path::new(&args[0]))?;
    let mode = crate::permissions::Mode::parse(&args[1])
        .ok_or_else(|| anyhow::anyhow!("unknown permission mode `{}`", args[1]))?;
    let value: serde_json::Value = serde_json::from_str(&args[3])?;
    let mut permissions = crate::permissions::Permissions::default();
    if let Ok(rules) = std::env::var("NYQ_ADVERSARIAL_ALLOW") {
        permissions.allow = rules.lines().map(str::to_string).collect();
    }
    let session = std::collections::HashSet::new();
    let decision = permissions.decide_in(&session, &args[2], &value, &cwd, &[], true, mode);
    let encoded = match decision {
        crate::permissions::Decision::Run => json!({"kind":"run"}),
        crate::permissions::Decision::Ask { forced } => json!({"kind":"ask","forced":forced}),
        crate::permissions::Decision::Deny(rule) => json!({"kind":"deny","rule":rule}),
        crate::permissions::Decision::Classify => json!({"kind":"classify"}),
    };
    println!("{encoded}");
    Ok(())
}

fn env_scrub(args: &[String]) -> Result<()> {
    if args.is_empty() {
        bail!("usage: nyq __adversarial env-scrub NAME=VALUE...");
    }
    let vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = args
        .iter()
        .map(|arg| {
            let (key, value) = arg.split_once('=').unwrap_or((arg.as_str(), ""));
            (
                std::ffi::OsString::from(key),
                std::ffi::OsString::from(value),
            )
        })
        .collect();
    let passthrough: Vec<String> = std::env::var("NYQ_ADVERSARIAL_ENV_PASSTHROUGH")
        .ok()
        .map(|v| v.split(',').map(str::to_string).collect())
        .unwrap_or_default();
    let (remove, _) =
        crate::sandbox::push_credential_environment_with_passthrough(vars, &passthrough);
    println!(
        "{}",
        remove
            .iter()
            .map(|v| v.to_string_lossy())
            .collect::<Vec<_>>()
            .join(",")
    );
    Ok(())
}

fn bash_exact_rule(args: &[String]) -> Result<()> {
    if args.len() != 2 {
        bail!("usage: nyq __adversarial bash-exact-rule CWD COMMAND");
    }
    let cwd = crate::winpath::canonicalize(Path::new(&args[0]))?;
    let Some(rule) = crate::agent::bash_exact_rule_in(&args[1], &cwd) else {
        bail!("no exact bash rule")
    };
    println!("{rule}");
    Ok(())
}
