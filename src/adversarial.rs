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
        other => bail!("unknown adversarial test command `{other}`"),
    }
}

fn gitrun(args: &[String]) -> Result<()> {
    if args.len() < 3 || args[1] != "--" {
        bail!("usage: nyq __adversarial gitrun CWD -- GIT-ARGS...");
    }
    let mut cmd = crate::gitrun::std_command(
        Path::new(&args[0]),
        crate::gitrun::RepoPolicy::Required,
    )?;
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
