//! Run shell commands via `bash -c` (falling back to `sh`) in a new session
//! without a controlling terminal, with a timeout, cancellation, and merged output.

use std::io;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Child;

use super::{Registry, Tool, ToolCtx, ToolOutput};
use crate::types::ToolSpec;

pub(super) const MAX_OUTPUT: usize = 30_000;
const DEFAULT_TIMEOUT: u64 = 120;
const MAX_TIMEOUT: u64 = 600;
/// How long to wait after the child exits for its output pipes to close, and
/// how long a terminated process group gets before we SIGKILL it.
pub(super) const GRACE: Duration = Duration::from_secs(2);

struct Bash;

/// CI does not infer permission to use repo-persisted git credentials from a
/// general sandbox network allowance. The user must opt in explicitly.
pub(super) fn ci_network_git_block(command: &str) -> Option<String> {
    (crate::profiles::is_ci()
        && !crate::profiles::network_git_allowed()
        && crate::command_effect::uses_network_git(command))
    .then(|| {
        "bash: network git operations are disabled in the CI profile; set `ci_allow_network_git = true` in the user settings to allow them".to_string()
    })
}

#[async_trait::async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a command with bash -c in the workspace; returns stdout and stderr. Long output keeps \
                its start and end (the rest via read_tool_result). A non-zero exit is an error (\"exit code N\"). \
                Timeout in seconds: default 120, max 600. run_in_background (servers, watchers) returns an id at \
                once: read with bash_output, stop with kill_shell; process_wait and process_write via load_tools."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_secs": {"type": "integer"},
                    "run_in_background": {"type": "boolean"},
                    "interactive": {"type": "boolean", "description": "Background only: keep stdin open for process_write."}
                },
                "required": ["command"]
            }),
        }
    }

    fn needs_approval(&self, _args: &Value) -> bool {
        true
    }

    fn effects(&self, _args: &Value) -> super::Effects {
        super::Effects {
            reads: false,
            writes: super::Writes::Unknown,
            exec: true,
            net: false,
        }
    }

    /// A read-only pipeline is `ReadFs`; anything else runs alone as `Exec`.
    fn concurrency_in(
        &self,
        args: &Value,
        cwd: &std::path::Path,
        extra: &[std::path::PathBuf],
    ) -> super::Concurrency {
        match self
            .shell_command(args)
            .and_then(|c| crate::command_effect::read_only(&c, cwd, extra))
        {
            Some(_) => super::Concurrency::ReadFs,
            None => super::Concurrency::Exec,
        }
    }

    /// The command to run, unless it goes to the background table.
    fn shell_command(&self, args: &Value) -> Option<String> {
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        args.get("command")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    fn summary(&self, args: &Value) -> String {
        let cmd = args.get("command").and_then(Value::as_str).unwrap_or("");
        cmd.lines().next().unwrap_or("").chars().take(120).collect()
    }

    fn preview(&self, args: &Value, ctx: &ToolCtx) -> Option<String> {
        let command = args.get("command").and_then(Value::as_str)?;
        if command.is_empty() {
            return None;
        }
        match crate::gitpush::command_shape(command) {
            crate::gitpush::PushCommandShape::Evidence => Some(format!(
                "{command}\n\nThis shell text could execute git push outside nyq's exactly resolved per-action push path, so nyq refuses to run it. Run one standalone `git push …` command instead. If you intended a chained workflow such as `git push … && gh pr create …`, split it into separate actions: first run the standalone push, then create the PR in a second command after the push succeeds."
            )),
            crate::gitpush::PushCommandShape::Exact => {
                match crate::gitpush::resolve(command, &ctx.cwd) {
                    Ok(plan) => {
                        let display = plan.display();
                        *ctx.approval_plan.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Box::new(crate::gitpush::PushApproval::Resolved(plan)));
                        Some(format!("{command}\n\n{display}"))
                    }
                    Err(e) => {
                        *ctx.approval_plan.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some(Box::new(crate::gitpush::PushApproval::Unresolved));
                        Some(format!(
                            "{command}\n\nThis push cannot be approved because its target cannot be resolved exactly: {e:#}"
                        ))
                    }
                }
            }
            crate::gitpush::PushCommandShape::None => Some(command.to_string()),
        }
    }

    fn handles_cancel(&self) -> bool {
        true
    }

    async fn run(&self, args: Value, ctx: &ToolCtx) -> ToolOutput {
        let Some(command) = args
            .get("command")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
        else {
            return ToolOutput::err("bash: missing required argument `command`.");
        };
        if let Some(error) = ci_network_git_block(command) {
            return ToolOutput::err(error);
        }
        let mut mediated_push = None;
        match crate::gitpush::command_shape(command) {
            crate::gitpush::PushCommandShape::Evidence => {
                return ToolOutput::err(
                    "bash: this shell text could execute git push outside nyq's exactly resolved per-action push path, so it was not run. Run one standalone `git push …` command instead. If you intended a chained workflow such as `git push … && gh pr create …`, split it into separate actions: first run the standalone push, then create the PR in a second command after the push succeeds.",
                );
            }
            crate::gitpush::PushCommandShape::Exact => {
                if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
                    return ToolOutput::err(
                        "bash: git push runs only as the approved foreground action, not in the background process table",
                    );
                }
                let current = match crate::gitpush::resolve(command, &ctx.cwd) {
                    Ok(plan) => plan,
                    Err(e) => {
                        return ToolOutput::err(format!(
                            "bash: this push was not run because its target cannot be resolved exactly: {e:#}"
                        ));
                    }
                };
                let shown = ctx
                    .approval_plan
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .and_then(|plan| plan.downcast::<crate::gitpush::PushApproval>().ok())
                    .map(|plan| *plan);
                match shown {
                    Some(crate::gitpush::PushApproval::Resolved(shown)) if shown == current => {}
                    Some(crate::gitpush::PushApproval::Resolved(_)) => {
                        return ToolOutput::err(
                            "bash: the push target changed after approval, so nothing was pushed. Inspect the repository and make the push again.",
                        );
                    }
                    Some(crate::gitpush::PushApproval::Unresolved) => {
                        return ToolOutput::err(
                            "bash: the approved push target was not resolvable, so nothing was pushed. Inspect the repository and make the push again.",
                        );
                    }
                    None => {}
                }
                match current.hardened_execution() {
                    Ok(execution) => mediated_push = Some(execution),
                    Err(e) => return ToolOutput::err(format!("bash: {e:#}")),
                }
            }
            crate::gitpush::PushCommandShape::None => {}
        }
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            let interactive = args
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            return super::background::started_message(
                command,
                &ctx.cwd,
                &ctx.sandbox,
                interactive,
                ctx.network_latch.clone(),
            );
        }
        let exact_exec = if args.get("run_in_background").and_then(Value::as_bool) == Some(true)
            || mediated_push.is_some()
        {
            None
        } else {
            let mut rules: Vec<String> = ctx.allowed.iter().cloned().collect();
            rules.extend(ctx.permissions.allow.iter().cloned());
            rules.extend(ctx.permissions.local.iter().cloned());
            crate::agent::bash_exact_exec_for_rules(rules.iter(), command, &ctx.cwd)
        };
        let timeout = Duration::from_secs(
            args.get("timeout_secs")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                .or_else(crate::profiles::command_timeout)
                .unwrap_or(DEFAULT_TIMEOUT)
                .clamp(1, MAX_TIMEOUT),
        );

        let store = Some((
            crate::config::home(),
            super::artifacts::session_key(ctx.session_id.as_deref()),
        ));
        run_command_full(
            command,
            &ctx.cwd,
            &ctx.sandbox,
            &ctx.cancel,
            Some(timeout),
            store,
            exact_exec,
            mediated_push,
            Some(ctx.network_latch.clone()),
        )
        .await
    }
}

/// Run a shell command, draining output into a bounded tail while it arrives.
/// `timeout` of `None` waits until the command exits or `cancel` fires.
pub(crate) async fn run_shell(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Option<Duration>,
) -> ToolOutput {
    run_command(command, cwd, sandbox, cancel, timeout, None, None, None).await
}

pub(crate) async fn run_shell_with_latch(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Option<Duration>,
    network_latch: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> ToolOutput {
    run_command(
        command,
        cwd,
        sandbox,
        cancel,
        timeout,
        None,
        None,
        Some(network_latch),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Option<Duration>,
    store: Option<(std::path::PathBuf, String)>,
    exact_exec: Option<crate::agent::BashExactExec>,
    network_latch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> ToolOutput {
    run_command_full(command, cwd, sandbox, cancel, timeout, store, exact_exec, None, network_latch).await
}

#[allow(clippy::too_many_arguments)]
async fn run_command_full(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Option<Duration>,
    store: Option<(std::path::PathBuf, String)>,
    exact_exec: Option<crate::agent::BashExactExec>,
    mediated_push: Option<crate::gitpush::PushExecution>,
    network_latch: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> ToolOutput {
    if let Some(error) = ci_network_git_block(command) {
        return ToolOutput::err(error);
    }
    // Records the .git symlinks a sandboxed command could swap; finish()
    // after the wait (Drop on the early-return paths) reverts a swap.
    let mut git_guard = crate::sandbox::GitLinkGuard::watch(sandbox, cwd);
    let upstream_write = mediated_push.as_ref().and_then(|exec| exec.upstream.clone());
    let spawned = match (exact_exec, mediated_push) {
        (None, Some(exec)) => spawn_push_execution(exec, cwd).map(|(child, job)| (child, job, None)),
        (Some(exec), None) => spawn_argv(exec, cwd, sandbox, network_latch.as_ref()),
        (None, None) => spawn(command, cwd, sandbox, false, network_latch.as_ref()),
        (Some(_), Some(_)) => unreachable!("exact and mediated execution are mutually exclusive"),
    };
    let child = match spawned {
        Ok((child, job, containment)) => (child, job, containment),
        Err(e) => return ToolOutput::err(format!("bash: {e}")),
    };
    let job = child.1;
    let _containment = child.2;
    let mut child = child.0;
    let pid = child.id().unwrap_or(0);

    let tail = std::sync::Arc::new(std::sync::Mutex::new(Capture {
        store,
        ..Capture::default()
    }));
    let _running = Running::new(&tail);
    let mut pumps = Vec::new();
    if let Some(out) = child.stdout.take() {
        let tail = tail.clone();
        pumps.push(tokio::spawn(pump(out, tail)));
    }
    if let Some(err) = child.stderr.take() {
        let tail = tail.clone();
        pumps.push(tokio::spawn(pump(err, tail)));
    }

    enum Outcome {
        Exit(std::process::ExitStatus),
        Cancelled,
        TimedOut,
    }
    let outcome = match timeout {
        Some(timeout) => tokio::select! {
            status = child.wait() => Outcome::Exit(match status {
                Ok(s) => s,
                Err(e) => return ToolOutput::err(format!("bash: waiting for the command: {e}")),
            }),
            _ = cancel.cancelled() => Outcome::Cancelled,
            _ = tokio::time::sleep(timeout) => Outcome::TimedOut,
        },
        None => tokio::select! {
            status = child.wait() => Outcome::Exit(match status {
                Ok(s) => s,
                Err(e) => return ToolOutput::err(format!("bash: waiting for the command: {e}")),
            }),
            _ = cancel.cancelled() => Outcome::Cancelled,
        },
    };

    let (status, timed_out) = match outcome {
        Outcome::Exit(status) => {
            reap_leftovers(&mut child, pid, job.as_ref()).await;
            (Some(status), false)
        }
        Outcome::Cancelled => {
            terminate(&mut child, pid, job.as_ref()).await;
            abort_pumps(pumps).await;
            tail.lock().unwrap_or_else(|e| e.into_inner()).finish();
            return ToolOutput::err("Cancelled by user.");
        }
        Outcome::TimedOut => (terminate(&mut child, pid, job.as_ref()).await, true),
    };

    // The child is dead (exit or kill): revert any .git symlink swap it
    // made before the output is rendered.
    let link_warnings = git_guard.finish();
    finish_pumps(pumps).await;
    let mut capture = tail.lock().unwrap_or_else(|e| e.into_inner());
    capture.finish();
    let bytes = capture.render();
    drop(capture);
    let (exit, failed) = match status.as_ref().and_then(exit_note) {
        Some(note) => match status
            .as_ref()
            .and_then(|s| s.code())
            .and_then(|code| benign_exit(command, code))
        {
            Some(meaning) => (Some(format!("{note} ({meaning})")), false),
            None => (Some(note), true),
        },
        None => (None, false),
    };
    let mut is_error = timed_out || failed;
    let mut content = crate::sandbox::first_notes_only(bytes);
    if !is_error && status.as_ref().is_some_and(|s| s.success()) {
        if let Some((branch, remote, merge)) = upstream_write {
        let mut upstream_error = None;
        for (key, value) in [
            (format!("branch.{branch}.remote"), remote),
            (format!("branch.{branch}.merge"), merge.clone()),
        ] {
            let result = crate::gitrun::std_command(cwd, crate::gitrun::RepoPolicy::Required)
                .map_err(|e| format!("{e:#}"))
                .and_then(|mut cmd| {
                    cmd.args(["config", &key, &value])
                        .output()
                        .map_err(|e| e.to_string())
                        .and_then(|out| {
                            out.status.success().then_some(()).ok_or_else(|| {
                                String::from_utf8_lossy(&out.stderr).trim().to_string()
                            })
                        })
                });
            if let Err(e) = result {
                upstream_error = Some(format!("{key}: {e}"));
                break;
            }
        }
        match upstream_error {
            None => push_line(&mut content, &format!("upstream configured: {branch} tracks {merge} on the push remote")),
            Some(e) => {
                is_error = true;
                push_line(&mut content, &format!("push succeeded, but writing the upstream failed closed: {e}"));
            }
        }
        }
    }
    if timed_out {
        let secs = timeout.map(|d| d.as_secs()).unwrap_or(0);
        push_line(
            &mut content,
            &format!("command timed out after {secs}s (process group terminated)"),
        );
    }
    if let Some(note) = &exit {
        push_line(&mut content, note);
    }
    if content.is_empty() {
        content = "(no output)".into();
    }
    let denied = [
        "Permission denied",
        "Read-only file system",
        "Operation not permitted",
        "Network is unreachable",
    ];
    if is_error
        && sandbox.mode != crate::sandbox::Mode::Off
        && denied.iter().any(|d| content.contains(d))
    {
        push_line(&mut content, "(The sandbox blocks writes outside the workspace and, for this command, network access. If untrusted content is in context, ask the user to approve this exact action once or save a user/workspace exact bash grant; otherwise ask the user to rerun nyq with --allow-network. For Rust builds, use cached dependencies/offline mode where possible.)");
    }
    for warning in &link_warnings {
        push_line(&mut content, warning);
    }
    // A swap the sandbox helper already reverted shows up in its stderr —
    // flag it as an error too so the tamper cannot pass as a clean run.
    if !link_warnings.is_empty() || content.contains("nyq sandbox: SECURITY") {
        is_error = true;
    }
    ToolOutput {
        content,
        is_error,
        display: None,
        images: Vec::new(),
        changed: false,
        ..ToolOutput::default()
    }
}

/// Output kept from the start and the end of a long run. Together they stay
/// under the large-result limit, so the model sees both ends directly.
const HEAD_BYTES: usize = 6 * 1024;
const TAIL_BYTES: usize = 8 * 1024;

/// A command's output: its first and last bytes in memory and, once it
/// outgrows them, the whole stream in a stored tool result.
#[derive(Default)]
struct Capture {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: usize,
    /// Home and session key for the stored result; None keeps only the ends.
    store: Option<(std::path::PathBuf, String)>,
    /// The stored result's id and redacting writer once the output overflowed
    /// (the writer is None after a write error).
    stored: Option<(String, Option<super::artifacts::OpenResult>)>,
}

impl Capture {
    fn push(&mut self, mut chunk: &[u8]) {
        if let Some((_, writer)) = &mut self.stored {
            if writer.as_mut().is_some_and(|w| w.push(chunk).is_err()) {
                *writer = None;
            }
        }
        if self.head.len() < HEAD_BYTES {
            let n = chunk.len().min(HEAD_BYTES - self.head.len());
            self.head.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
        }
        self.tail.extend_from_slice(chunk);
        if self.tail.len() > TAIL_BYTES {
            if self.stored.is_none() {
                // Everything so far is still in memory: store it, then append.
                if let Some((home, key)) = &self.store {
                    let mut all = self.head.clone();
                    all.extend_from_slice(&self.tail);
                    self.stored = Some(match super::artifacts::store_open(home, key, "bash") {
                        Ok(mut writer) => match writer.push(&all) {
                            Ok(()) => {
                                let id = writer.id().to_string();
                                (id, Some(writer))
                            }
                            Err(_) => (String::new(), None),
                        },
                        Err(_) => (String::new(), None),
                    });
                }
            }
            let extra = self.tail.len() - TAIL_BYTES;
            self.tail.drain(..extra);
            self.dropped += extra;
        }
    }

    /// Flush any partial final line through the redactor into the artifact.
    /// Called only after the output pumps have stopped.
    fn finish(&mut self) {
        if let Some((_, writer)) = &mut self.stored {
            if writer.as_mut().is_some_and(|w| w.finish().is_err()) {
                *writer = None;
            }
        }
    }

    fn render(&self) -> String {
        let head = String::from_utf8_lossy(&self.head);
        let tail = String::from_utf8_lossy(&self.tail);
        if self.dropped == 0 {
            return format!("{head}{tail}");
        }
        let note = match &self.stored {
            Some((id, Some(_))) => format!(
                "the full output is stored as tool result \"{id}\"; read it with {} {{\"id\": \"{id}\"}} (offset/limit or query)",
                super::artifacts::TOOL
            ),
            _ => "it was not kept".into(),
        };
        format!(
            "{head}\n… [{} bytes of output omitted; {note}] …\n{tail}",
            self.dropped
        )
    }
}

type SharedTail = std::sync::Arc<std::sync::Mutex<Capture>>;

/// Output of the commands running now, newest last, for the UI to show.
static RUNNING: std::sync::Mutex<Vec<SharedTail>> = std::sync::Mutex::new(Vec::new());

/// Lists a command's output in `RUNNING` while it runs.
struct Running(SharedTail);

impl Running {
    fn new(tail: &SharedTail) -> Self {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(tail.clone());
        Running(tail.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|t| !std::sync::Arc::ptr_eq(t, &self.0));
    }
}

/// The last `n` non-blank output lines of the newest running command (raw
/// text: the caller sanitizes). A carriage return keeps what was written last.
pub(crate) fn live_tail(n: usize) -> Vec<String> {
    let Some(tail) = RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last()
        .cloned()
    else {
        return Vec::new();
    };
    let capture = tail.lock().unwrap_or_else(|e| e.into_inner());
    let mut recent = if capture.dropped == 0 {
        capture.head.clone()
    } else {
        Vec::new()
    };
    recent.extend_from_slice(&capture.tail);
    tail_lines(&recent[recent.len().saturating_sub(8192)..], n)
}

fn tail_lines(bytes: &[u8], n: usize) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let mut lines: Vec<String> = text
        .lines()
        .filter_map(|l| l.split('\r').rfind(|p| !p.trim().is_empty()))
        .map(str::to_string)
        .collect();
    lines.split_off(lines.len().saturating_sub(n))
}

/// What a non-zero exit means when it is not a failure: `grep` finding no
/// match, `diff` finding differences, `test` evaluating false.
fn benign_exit(command: &str, code: i32) -> Option<&'static str> {
    if code != 1 {
        return None;
    }
    // The exit status is the last pipeline stage's (without pipefail).
    let last = command.trim().rsplit(['|', ';', '\n']).next().unwrap_or("");
    let last = last.rsplit("&&").next().unwrap_or(last);
    let program = last
        .split_whitespace()
        .find(|w| !w.contains('=') && !matches!(*w, "command" | "sudo" | "!"))
        .map(crate::agent::program_base)?;
    match program {
        "grep" | "egrep" | "fgrep" | "rg" | "ag" => Some("no matches found"),
        "diff" | "cmp" => Some("the inputs differ"),
        "test" | "[" | "[[" => Some("the condition is false"),
        _ => None,
    }
}

fn spawn_configured(mut cmd: tokio::process::Command, stdin: bool) -> io::Result<(Child, Option<WinJob>)> {
    let input = if stdin { Stdio::piped() } else { Stdio::null() };
    cmd.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        // Start a new session rather than only a new process group: setsid
        // also drops the controlling terminal, so a command cannot write to
        // or inject input into the user's tty through /dev/tty. The new
        // session leader is still the process-group leader, so the existing
        // kill(-pid) process-tree termination keeps working.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        Ok((cmd.spawn()?, None))
    }
    #[cfg(windows)]
    {
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        cmd.creation_flags(CREATE_SUSPENDED);
        let child = cmd.spawn()?;
        let Some(job) = assign_job_windows(&child) else {
            terminate_process(&child);
            return Err(io::Error::other(
                "could not assign the process to a kill-on-close job; refusing to run without process-tree termination",
            ));
        };
        if let Err(e) = resume_process(&child) {
            terminate_process(&child);
            unsafe { TerminateJobObject(job.handle, 1) };
            return Err(e);
        }
        Ok((child, Some(job)))
    }
}

type Spawned = (
    Child,
    Option<WinJob>,
    Option<crate::sandbox::NetworkContainment>,
);

fn network_containment(
    sandbox: &crate::sandbox::Policy,
    network_latch: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<Option<crate::sandbox::NetworkContainment>> {
    #[cfg(target_os = "linux")]
    {
        if sandbox.network && sandbox.mode != crate::sandbox::Mode::Off {
            if let Some(latch) = network_latch {
                if std::env::var_os("NYQ_ALLOW_UNCONTAINED_NETWORK").is_none() {
                    return crate::sandbox::prepare_network_containment(latch.clone())
                        .map(Some)
                        .map_err(|e| {
                            io::Error::other(format!(
                                "cannot contain this network-enabled command in a cgroup ({e}); refusing to run it uncontained. Set NYQ_ALLOW_UNCONTAINED_NETWORK=1 to accept the documented detached-descendant gap"
                            ))
                        });
                }
            }
        }
    }
    let _ = (sandbox, network_latch);
    Ok(None)
}

pub(super) fn spawn(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    stdin: bool,
    network_latch: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<Spawned> {
    let containment = network_containment(sandbox, network_latch)?;
    let cmd = crate::sandbox::shell_command_with_containment(
        sandbox,
        cwd,
        command,
        containment.as_ref().map(|c| c.path()),
    )
    .map_err(io::Error::other)?;
    let (child, job) = spawn_configured(cmd, stdin)?;
    Ok((child, job, containment))
}

#[cfg(target_os = "linux")]
fn same_file_identity(file: &mut std::fs::File) -> io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata()?;
    let mut hasher = Sha256::new();
    std::io::copy(file, &mut hasher)?;
    let hash: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{}:{}:{}:{}", meta.dev(), meta.ino(), meta.len(), hash))
}

#[cfg(target_os = "linux")]
fn fd_pinned_argv(exec: &crate::agent::BashExactExec) -> io::Result<(Vec<String>, Vec<std::fs::File>)> {
    use std::os::unix::io::AsRawFd;
    let mut argv = exec.argv.clone();
    let mut files = Vec::new();
    for (slot, path, expected) in &exec.fd_slots {
        let mut file = std::fs::File::open(path)?;
        if same_file_identity(&mut file)? != *expected {
            return Err(io::Error::other(
                "bash exact grant executable changed after validation; refusing to execute it",
            ));
        }
        let fd = file.as_raw_fd();
        // Rust opens files close-on-exec. For this one deliberate inheritance,
        // clear that flag so `/proc/self/fd/<n>` in the child is the same open
        // object whose bytes were hashed above.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, 0) } == -1 {
            return Err(io::Error::last_os_error());
        }
        if let Some(arg) = argv.get_mut(*slot) {
            *arg = format!("/proc/self/fd/{fd}");
            files.push(file);
        }
    }
    Ok((argv, files))
}

#[cfg(not(target_os = "linux"))]
fn fd_pinned_argv(exec: &crate::agent::BashExactExec) -> io::Result<(Vec<String>, Vec<std::fs::File>)> {
    // Non-Linux platforms fall back to the pinned canonical paths. Validation
    // and exec are adjacent, but there is a residual replacement race there.
    Ok((exec.argv.clone(), Vec::new()))
}

fn spawn_push_execution(
    exec: crate::gitpush::PushExecution,
    cwd: &std::path::Path,
) -> io::Result<(Child, Option<WinJob>)> {
    let Some((program, args)) = exec.argv.split_first() else {
        return Err(io::Error::other("mediated git push has an empty argv"));
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args).current_dir(cwd);
    for key in exec.env_remove {
        cmd.env_remove(key);
    }
    for (key, value) in exec.env {
        cmd.env(key, value);
    }
    // Deliberately no sandbox here: this is nyq's explicitly approved,
    // rebuilt push mediation path. Its argv is fixed to the approved object
    // and URL, while repo-local executable/transport configuration has
    // already failed closed during resolution.
    spawn_configured(cmd, false)
}

fn spawn_argv(
    exec: crate::agent::BashExactExec,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    network_latch: Option<&std::sync::Arc<std::sync::atomic::AtomicBool>>,
) -> io::Result<Spawned> {
    let containment = network_containment(sandbox, network_latch)?;
    let (argv, pinned_files) = fd_pinned_argv(&exec)?;
    let cmd = crate::sandbox::direct_command(
        sandbox,
        cwd,
        &argv,
        containment.as_ref().map(|c| c.path()),
    )
    .map_err(io::Error::other)?;
    let spawned = spawn_configured(cmd, false);
    drop(pinned_files);
    spawned.map(|(child, job)| (child, job, containment))
}

async fn pump<R: tokio::io::AsyncRead + Unpin>(
    mut r: R,
    tail: std::sync::Arc<std::sync::Mutex<Capture>>,
) {
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(mut tail) = tail.lock() {
                    tail.push(&buf[..n]);
                }
            }
        }
    }
}

pub(super) async fn finish_pumps(pumps: Vec<tokio::task::JoinHandle<()>>) {
    let deadline = tokio::time::Instant::now() + GRACE;
    for mut handle in pumps {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if tokio::time::timeout(left, &mut handle).await.is_err() {
            handle.abort();
            let _ = handle.await;
        }
    }
}

async fn abort_pumps(pumps: Vec<tokio::task::JoinHandle<()>>) {
    for handle in pumps {
        handle.abort();
        let _ = handle.await;
    }
}

/// SIGTERM (then SIGKILL) the whole process group and reap the child.
/// On Windows the job object kills every process assigned to it.
async fn terminate(
    child: &mut Child,
    pid: u32,
    job: Option<&WinJob>,
) -> Option<std::process::ExitStatus> {
    kill_group(pid, "TERM", job);
    if let Ok(status) = tokio::time::timeout(GRACE, child.wait()).await {
        return status.ok();
    }
    kill_group(pid, "KILL", job);
    let _ = child.kill().await;
    child.wait().await.ok()
}

pub(super) fn kill_group(pid: u32, signal: &str, job: Option<&WinJob>) {
    #[cfg(unix)]
    {
        let _ = job;
        if let Ok(pgid) = i32::try_from(pid) {
            if pgid > 0 {
                let sig = if signal == "KILL" {
                    libc::SIGKILL
                } else {
                    libc::SIGTERM
                };
                // SAFETY: plain syscall; a negative pid addresses the process group.
                unsafe { libc::kill(-pgid, sig) };
            }
        }
    }
    #[cfg(windows)]
    {
        let _ = (pid, signal);
        if let Some(job) = job {
            // SAFETY: `job.handle` is a live job object we own.
            unsafe { TerminateJobObject(job.handle, 1) };
        }
    }
}

/// Windows job that kills the whole process tree when closed or terminated.
/// On other platforms this is an empty placeholder.
#[cfg(windows)]
pub(super) struct WinJob {
    handle: *mut std::ffi::c_void,
}

#[cfg(not(windows))]
pub(super) struct WinJob;

#[cfg(windows)]
unsafe impl Send for WinJob {}
#[cfg(windows)]
unsafe impl Sync for WinJob {}

impl Drop for WinJob {
    fn drop(&mut self) {
        #[cfg(windows)]
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

#[cfg(windows)]
fn assign_job_windows(child: &Child) -> Option<WinJob> {
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
    #[repr(C)]
    struct BasicLimit {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }
    #[repr(C)]
    struct ExtendedLimit {
        basic: BasicLimit,
        io_counters: [u64; 6],
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn CreateJobObjectW(
            attrs: *mut std::ffi::c_void,
            name: *const u16,
        ) -> *mut std::ffi::c_void;
        fn SetInformationJobObject(
            job: *mut std::ffi::c_void,
            class: i32,
            info: *const std::ffi::c_void,
            len: u32,
        ) -> i32;
        fn AssignProcessToJobObject(
            job: *mut std::ffi::c_void,
            process: *mut std::ffi::c_void,
        ) -> i32;
    }
    let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
    if job.is_null() {
        return None;
    }
    let mut info = ExtendedLimit {
        basic: BasicLimit {
            per_process_user_time_limit: 0,
            per_job_user_time_limit: 0,
            limit_flags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            minimum_working_set_size: 0,
            maximum_working_set_size: 0,
            active_process_limit: 0,
            affinity: 0,
            priority_class: 0,
            scheduling_class: 0,
        },
        io_counters: [0; 6],
        process_memory_limit: 0,
        job_memory_limit: 0,
        peak_process_memory_used: 0,
        peak_job_memory_used: 0,
    };
    let set = unsafe {
        SetInformationJobObject(
            job,
            JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
            (&mut info as *mut ExtendedLimit).cast(),
            std::mem::size_of::<ExtendedLimit>() as u32,
        )
    };
    let assigned = set != 0
        && child
            .raw_handle()
            .is_some_and(|h| unsafe { AssignProcessToJobObject(job, h.cast()) } != 0);
    if !assigned {
        unsafe { CloseHandle(job) };
        return None;
    }
    Some(WinJob { handle: job })
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    fn TerminateJobObject(job: *mut std::ffi::c_void, exit_code: u32) -> i32;
    fn TerminateProcess(process: *mut std::ffi::c_void, exit_code: u32) -> i32;
}

#[cfg(windows)]
fn resume_process(child: &Child) -> io::Result<()> {
    let Some(handle) = child.raw_handle() else {
        return Err(io::Error::other("missing process handle"));
    };
    #[link(name = "ntdll")]
    extern "system" {
        fn NtResumeProcess(process: *mut std::ffi::c_void) -> i32;
    }
    // SAFETY: `handle` is the child process, still suspended from creation.
    let status = unsafe { NtResumeProcess(handle.cast()) };
    if status < 0 {
        Err(io::Error::other(format!(
            "could not resume the process (status {status:#x})"
        )))
    } else {
        Ok(())
    }
}

#[cfg(windows)]
fn terminate_process(child: &Child) {
    if let Some(handle) = child.raw_handle() {
        // SAFETY: `handle` is the child process we are abandoning.
        unsafe { TerminateProcess(handle.cast(), 1) };
    }
}

/// After the shell leader has exited, stop anything still in its process group.
pub(super) async fn reap_leftovers(child: &mut Child, pid: u32, job: Option<&WinJob>) {
    #[cfg(not(unix))]
    let _ = pid;
    #[cfg(unix)]
    {
        let _ = (child, job);
        if !group_alive(pid) {
            return;
        }
        kill_group(pid, "TERM", None);
        let deadline = tokio::time::Instant::now() + GRACE;
        while group_alive(pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        if group_alive(pid) {
            kill_group(pid, "KILL", None);
        }
    }
    #[cfg(windows)]
    {
        let _ = child;
        if let Some(job) = job {
            // SAFETY: `job.handle` is a live job object we own.
            unsafe { TerminateJobObject(job.handle, 1) };
        }
    }
}

#[cfg(unix)]
fn group_alive(pid: u32) -> bool {
    let Ok(pgid) = i32::try_from(pid) else {
        return false;
    };
    if pgid <= 0 {
        return false;
    }
    // SAFETY: signal 0 only probes; a negative pid addresses the process group.
    unsafe { libc::kill(-pgid, 0) == 0 }
}

/// Lossy-decode and keep only the last `MAX_OUTPUT` chars, with a note.
pub(super) fn render_output(bytes: &[u8], dropped_bytes: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let len = text.chars().count();
    let skipped = len.saturating_sub(MAX_OUTPUT);
    if dropped_bytes == 0 && skipped == 0 {
        return text.into_owned();
    }
    let kept: String = text.chars().skip(skipped).collect();
    format!("[output truncated: first {skipped} chars dropped]\n{kept}")
}

/// Appended to output when the exit status is not clean success.
pub(super) fn exit_note(status: &std::process::ExitStatus) -> Option<String> {
    if status.success() {
        return None;
    }
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(status) {
        return Some(format!("killed by signal {sig}"));
    }
    Some(format!("exit code {}", status.code().unwrap_or(-1)))
}

fn push_line(s: &mut String, line: &str) {
    if !s.is_empty() {
        s.push('\n');
    }
    s.push_str(line);
}

pub fn register(r: &mut Registry) {
    r.add(Box::new(Bash));
}

// These use POSIX commands and process groups.
#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn live_tail_keeps_the_last_lines() {
        assert_eq!(
            super::tail_lines(b"a\n\nb\r\n10%\r50%\r\nc", 3),
            ["b", "50%", "c"]
        );
        assert!(super::tail_lines(b"", 3).is_empty());
    }

    use super::*;
    use std::time::Instant;
    use tokio_util::sync::CancellationToken;

    fn make_ctx(dir: &std::path::Path, cancel: &CancellationToken) -> ToolCtx {
        // Sandbox enforcement is covered by tests/sandbox.rs, which can
        // re-exec the real binary; here the test harness is current_exe().
        let sandbox = std::sync::Arc::new(crate::sandbox::Policy {
            mode: crate::sandbox::Mode::Off,
            ..Default::default()
        });
        ToolCtx {
            cwd: dir.to_path_buf(),
            cancel: cancel.clone(),
            sandbox,
            ..Default::default()
        }
    }

    async fn run(args: Value) -> ToolOutput {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        Bash.run(args, &ctx).await
    }

    #[tokio::test]
    async fn echo_and_exit_codes() {
        let out = run(json!({"command": "echo hello; echo world"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("hello") && out.content.contains("world"));

        let out = run(json!({"command": "echo oops >&2; echo out"})).await;
        assert!(!out.is_error);
        assert!(out.content.contains("oops") && out.content.contains("out"));

        let out = run(json!({"command": "echo before; exit 3"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("before"));
        assert!(out.content.ends_with("exit code 3"));

        let out = run(json!({"command": "exit 0"})).await;
        assert!(!out.is_error);
        assert_eq!(out.content, "(no output)");
        assert!(run(json!({})).await.is_error);
        assert!(run(json!({"command": ""})).await.is_error);
    }


    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn commands_start_in_a_new_session_without_a_controlling_terminal() {
        let out = run(json!({"command": "cut -d' ' -f6 /proc/self/stat"})).await;
        assert!(!out.is_error, "{}", out.content);
        let child_sid: i32 = out
            .content
            .split_whitespace()
            .next()
            .and_then(|v| v.parse().ok())
            .expect("session id");
        // SAFETY: zero queries the current process's session.
        let parent_sid = unsafe { libc::getsid(0) };
        assert_ne!(child_sid, parent_sid);

        // With no controlling terminal, even an unsandboxed command cannot use
        // /dev/tty as a channel back to the user's terminal.
        let out = run(json!({"command": "echo terminal-write > /dev/tty"})).await;
        assert!(out.is_error, "{}", out.content);
    }

    #[tokio::test]
    async fn push_target_change_after_the_approval_preview_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "user.email", "a@example.invalid"]);
        git(&["config", "user.name", "a"]);
        std::fs::write(dir.path().join("x"), "one").unwrap();
        git(&["add", "x"]);
        git(&["commit", "-qm", "one"]);
        git(&["remote", "add", "origin", "https://example.invalid/repo.git"]);

        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let args = json!({"command": "git push origin main"});
        let preview = Bash.preview(&args, &ctx).unwrap();
        assert!(preview.contains("resolved push target"), "{preview}");

        std::fs::write(dir.path().join("x"), "two").unwrap();
        git(&["add", "x"]);
        git(&["commit", "-qm", "two"]);
        let out = Bash.run(args, &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("changed after approval"), "{}", out.content);
    }

    #[tokio::test]
    async fn compound_push_shell_text_is_refused_before_execution() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let out = Bash
            .run(
                json!({"command": "git push origin main && touch executed"}),
                &ctx,
            )
            .await;
        assert!(out.is_error);
        assert!(
            out.content.contains("outside nyq's exactly resolved per-action push path"),
            "{}",
            out.content
        );
        assert!(!dir.path().join("executed").exists());
    }

    #[tokio::test]
    async fn chained_push_pr_refusal_tells_the_model_to_split_actions() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let out = Bash
            .run(
                json!({"command": "git push origin main && gh pr create --fill"}),
                &ctx,
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("split it into separate actions"), "{}", out.content);
        assert!(out.content.contains("first run the standalone push"), "{}", out.content);
        assert!(out.content.contains("create the PR in a second command"), "{}", out.content);
    }


    #[tokio::test]
    async fn exact_shell_grant_executes_the_pinned_argv_directly() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = make_ctx(dir.path(), &CancellationToken::new());
        let command = "/bin/echo exact-direct";
        let rule = crate::agent::bash_exact_rule_in(command, dir.path()).unwrap();
        ctx.allowed.insert(rule);
        let out = Bash.run(json!({"command": command}), &ctx).await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content.trim(), "exact-direct");
    }

    #[tokio::test]
    async fn exact_shell_grant_revalidation_refuses_a_replaced_program() {
        let dir = tempfile::tempdir().unwrap();
        let tool = dir.path().join("tool");
        std::fs::write(&tool, "#!/bin/sh\necho approved\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = "./tool";
        let rule = crate::agent::bash_exact_rule_in(command, dir.path()).unwrap();
        assert!(crate::agent::bash_exact_matches_in(&rule, command, dir.path()));
        std::fs::write(&tool, "#!/bin/sh\necho replaced\n").unwrap();
        assert!(!crate::agent::bash_exact_matches_in(&rule, command, dir.path()));
    }

    #[tokio::test]
    async fn exact_shell_grant_revalidates_workspace_launcher_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let command = "/bin/echo exact-config";
        let rule = crate::agent::bash_exact_rule_in(command, dir.path()).unwrap();
        assert!(crate::agent::bash_exact_matches_in(&rule, command, dir.path()));
        std::fs::write(dir.path().join(".npmrc"), "script-shell=/bin/sh\n").unwrap();
        assert!(!crate::agent::bash_exact_matches_in(&rule, command, dir.path()));
    }

    #[tokio::test]
    async fn cwd_is_respected() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let out = Bash.run(json!({"command": "pwd -P"}), &ctx).await;
        assert!(!out.is_error);
        assert_eq!(
            out.content.trim(),
            dir.path().canonicalize().unwrap().display().to_string()
        );
    }

    #[tokio::test]
    async fn timeout_kills_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let started = Instant::now();
        let out = Bash
            .run(
                json!({"command": "sleep 553399 & sleep 553399 & sleep 553399", "timeout_secs": 1}),
                &ctx,
            )
            .await;
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out.is_error);
        assert!(
            out.content.contains("timed out after 1s"),
            "{}",
            out.content
        );

        // The background sleeps (same process group) died with the leader.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let pgrep = std::process::Command::new("pgrep")
            .arg("-f")
            .arg("553399")
            .output()
            .unwrap();
        assert!(
            pgrep.stdout.is_empty(),
            "leftover processes: {}",
            String::from_utf8_lossy(&pgrep.stdout)
        );
    }

    #[tokio::test]
    async fn cancellation_kills_the_process_group() {
        let cancel = CancellationToken::new();
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &cancel);
        let started = Instant::now();
        let handle = tokio::spawn(async move {
            Bash.run(json!({"command": "sleep 774411 & sleep 774411"}), &ctx)
                .await
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
        let out = handle.await.unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(out.is_error);
        assert!(out.content.contains("Cancelled"));

        tokio::time::sleep(Duration::from_millis(200)).await;
        let pgrep = std::process::Command::new("pgrep")
            .arg("-f")
            .arg("774411")
            .output()
            .unwrap();
        assert!(
            pgrep.stdout.is_empty(),
            "leftover processes: {}",
            String::from_utf8_lossy(&pgrep.stdout)
        );
    }

    #[tokio::test]
    async fn background_command_does_not_outlive_the_tool() {
        let started = Instant::now();
        let out = run(json!({"command": "sleep 664422 &"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "reap waited too long"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let pgrep = std::process::Command::new("pgrep")
            .arg("-f")
            .arg("664422")
            .output()
            .unwrap();
        assert!(
            pgrep.stdout.is_empty(),
            "leftover processes: {}",
            String::from_utf8_lossy(&pgrep.stdout)
        );
    }

    #[tokio::test]
    async fn long_output_keeps_both_ends_and_stores_the_rest() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let store = Some((home.path().to_path_buf(), "s1".to_string()));
        let command = "echo FIRST-ERROR; seq 1 20000; echo LAST-LINE";
        let out = run_command(command, dir.path(), &ctx.sandbox, &ctx.cancel, None, store, None, None).await;
        assert!(!out.is_error);
        assert!(
            out.content.starts_with("FIRST-ERROR\n1\n"),
            "{}",
            &out.content[..60]
        );
        assert!(out.content.trim_end().ends_with("LAST-LINE"));
        assert!(
            out.content.len() < super::super::artifacts::SPILL_AT,
            "{}",
            out.content.len()
        );
        let id = out
            .content
            .split("tool result \"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let full = super::super::artifacts::read(home.path(), "s1", id, 0, 1 << 20, Some("10000"))
            .unwrap();
        assert!(full.contains("10000"), "{full}");
    }

    #[tokio::test]
    async fn streamed_output_is_redacted_before_it_reaches_the_artifact() {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_ctx(dir.path(), &CancellationToken::new());
        let store = Some((home.path().to_path_buf(), "s1".to_string()));
        let secret = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
        let command =
            format!("seq 1 3000; printf 'aws_secret_access_key = %s\n' '{secret}'; seq 1 1000");
        let out = run_command(&command, dir.path(), &ctx.sandbox, &ctx.cancel, None, store, None, None).await;
        assert!(!out.is_error);
        let id = out
            .content
            .split("tool result \"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let file = home.path().join("artifacts/s1").join(format!("{id}.txt"));
        let disk = std::fs::read_to_string(file).unwrap();
        assert!(!disk.contains(secret));
        assert!(
            disk.contains("aws_secret_access_key = [redacted]"),
            "{disk}"
        );

        let exact =
            super::super::artifacts::read(home.path(), "s1", id, 0, 1 << 20, Some(secret)).unwrap();
        let wrong =
            super::super::artifacts::read(home.path(), "s1", id, 0, 1 << 20, Some("wrong-guess"))
                .unwrap();
        assert!(exact.contains("(no matches)"), "{exact}");
        assert_eq!(
            exact.split_once('\n').map(|(_, body)| body),
            wrong.split_once('\n').map(|(_, body)| body)
        );
    }

    #[tokio::test]
    async fn benign_exit_codes_are_not_errors() {
        let out = run(json!({"command": "echo a | grep zzz"})).await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("exit code 1 (no matches found)"),
            "{}",
            out.content
        );
        let out = run(json!({"command": "grep -q x /nonexistent-file-nyq"})).await;
        assert!(out.is_error, "exit 2 is a real failure: {}", out.content);
        assert_eq!(benign_exit("FOO=1 diff a b", 1), Some("the inputs differ"));
        assert_eq!(
            benign_exit("cd x && [ -f y ]", 1),
            Some("the condition is false")
        );
        assert_eq!(benign_exit("grep x | wc -l", 1), None);
        assert_eq!(benign_exit("make", 1), None);
    }

    #[tokio::test]
    async fn summary_specs_and_defaults() {
        assert!(Bash.needs_approval(&json!({"command": "ls"})));
        assert_eq!(Bash.summary(&json!({"command": "first\nsecond"})), "first");
        assert_eq!(
            Bash.summary(&json!({"command": "x".repeat(200) + "\nrest"}))
                .chars()
                .count(),
            120
        );
        assert_eq!(Bash.summary(&json!({})), "");
        let hidden = "cargo test\nrm -rf /";
        assert_eq!(Bash.summary(&json!({"command": hidden})), "cargo test");
        assert_eq!(
            Bash.preview(&json!({"command": hidden}), &ToolCtx::default())
                .as_deref(),
            Some(hidden)
        );
        let spec = Bash.spec();
        assert_eq!(spec.name, "bash");
        assert_eq!(spec.parameters["required"], json!(["command"]));
        assert_eq!(
            spec.parameters["properties"]["timeout_secs"]["type"],
            "integer"
        );
    }

    #[tokio::test]
    async fn grace_escalates_to_kill() {
        // TERM is ignored, so the SIGKILL fallback must still reap the group.
        let started = Instant::now();
        let out =
            run(json!({"command": "trap '' TERM; while :; do :; done", "timeout_secs": 1})).await;
        assert!(out.is_error);
        assert!(out.content.contains("timed out"));
        assert!(started.elapsed() < Duration::from_secs(10));
    }
}
