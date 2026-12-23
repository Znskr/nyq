//! Run shell commands via `bash -c` (falling back to `sh`) in a new session
//! without a controlling terminal, with a timeout, cancellation, and merged output.

use std::io;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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

/// Report a degraded .git mount policy once on the user's stderr; the helper's
/// per-command copy is stripped from model-visible output.
static GIT_DEGRADED_NOTED: AtomicBool = AtomicBool::new(false);

fn note_git_degraded(bytes: &[u8]) {
    const MARK: &[u8] = b"nyq sandbox: .git metadata stays writable:";
    if !bytes.windows(MARK.len()).any(|w| w == MARK)
        || GIT_DEGRADED_NOTED.swap(true, Ordering::Relaxed)
    {
        return;
    }
    crate::ui::error(
        "sandbox: .git metadata protection is degraded in this environment; failed pins lose rename protection and failed read-only paths stay writable. Run `nyq doctor` for the exact enforcement state.",
    );
}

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

/// Remaining time in the owning turn's soft budget, or the refusal to start
/// more work once it is effectively spent.
pub(crate) fn turn_time_left(deadline: Instant) -> Result<Duration, &'static str> {
    let now = Instant::now();
    let Some(remaining) = deadline.checked_duration_since(now) else {
        return Err(
            "the turn's wall-clock budget is exhausted; do not start another command. Finish with the current workspace state.",
        );
    };
    if remaining < Duration::from_secs(1) {
        return Err(
            "less than one second remains in the turn's wall-clock budget; do not start another command. Finish with the current workspace state.",
        );
    }
    Ok(remaining)
}

#[async_trait::async_trait]
impl Tool for Bash {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: "Run a command with bash -c in the workspace; returns stdout, stderr and the exit status. \
                A non-zero exit is reported as \"exit code N\" output, not as a tool failure: use it to decide what \
                to do next. Long output keeps its start and end (the rest via read_tool_result). Timeout in seconds: \
                default 120, max 600. run_in_background (servers, watchers) returns an id at once: read with \
                bash_output, stop with kill_shell; process_wait and process_write via load_tools."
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
        summary_of(args.get("command").and_then(Value::as_str).unwrap_or(""))
    }

    fn preview(&self, args: &Value, _ctx: &ToolCtx) -> Option<String> {
        args.get("command")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string)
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
        if let Some(deadline) = ctx.deadline {
            if let Err(error) = turn_time_left(deadline) {
                return ToolOutput::err(format!("bash: {error}"));
            }
        }
        if args.get("run_in_background").and_then(Value::as_bool) == Some(true) {
            let interactive = args
                .get("interactive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::sandbox::cache::warm(&ctx.sandbox, &ctx.cwd, command).await;
            return super::background::started_message(
                command,
                &ctx.cwd,
                &ctx.sandbox,
                interactive,
            );
        }
        let mut timeout = Duration::from_secs(
            args.get("timeout_secs")
                .and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f as u64)))
                .or_else(crate::profiles::command_timeout)
                .unwrap_or(DEFAULT_TIMEOUT)
                .clamp(1, MAX_TIMEOUT),
        );
        // `ask --timeout` limits what the model may ask for.
        if let Some(cap) = COMMAND_CAP.get() {
            timeout = timeout.min(*cap);
        }
        let mut capped_by_turn = false;
        if let Some(deadline) = ctx.deadline {
            let remaining = match turn_time_left(deadline) {
                Ok(remaining) => remaining,
                Err(error) => return ToolOutput::err(format!("bash: {error}")),
            };
            if remaining < timeout {
                timeout = remaining;
                capped_by_turn = true;
            }
        }

        let store = Some((
            crate::config::home(),
            super::artifacts::session_key(ctx.session_id.as_deref()),
        ));
        let mut out = run_command(
            command,
            &ctx.cwd,
            &ctx.sandbox,
            &ctx.cancel,
            Some(timeout),
            store,
            Some(&ctx.file_ledger),
            ctx.steering.as_deref(),
            ctx.line.as_deref(),
            Some(&ctx.exit),
        )
        .await;
        if capped_by_turn && out.content.contains("command timed out after") {
            push_line(
                &mut out.content,
                "The timeout was shortened because the turn's wall-clock budget is nearly exhausted. Do not start another long command; finish with the current workspace state.",
            );
        }
        out
    }
}

/// The longest any command of this process may run (`ask --timeout`).
static COMMAND_CAP: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();

pub fn cap_commands(secs: u64) {
    let _ = COMMAND_CAP.set(Duration::from_secs(secs));
}

/// A command's first line, as its row shows it.
fn summary_of(command: &str) -> String {
    let first = command.lines().next().unwrap_or("");
    first.chars().take(120).collect()
}

fn trim_path_token(token: &str) -> &str {
    token.trim_matches(|c| {
        matches!(
            c,
            '\'' | '"' | '`' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>' | ',' | ';' | ':'
        )
    })
}

fn writable_or_scratch(
    path: &std::path::Path,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
) -> bool {
    path.starts_with(cwd)
        || sandbox.writable.iter().any(|root| path.starts_with(root))
        || path.starts_with("/tmp")
        || path.starts_with("/var/tmp")
        || path.starts_with("/private/tmp")
        || path.starts_with("/private/var/tmp")
}

fn credential_shaped(path: &std::path::Path) -> bool {
    let text = path.to_string_lossy();
    text.contains("/.ssh")
        || text.contains("/.aws")
        || text.contains("/.gnupg")
        || text.contains("/.nyq")
        || text.ends_with("/.npmrc")
        || text.ends_with("/.pypirc")
        || text.ends_with("/.netrc")
        || text.ends_with("/credentials")
        || text.ends_with("/credentials.toml")
        || text.ends_with("/gradle.properties")
        || text.ends_with("/settings.xml")
        || text.ends_with("/settings-security.xml")
}

/// Best-effort extraction of the path named by a failed tool. Tools report
/// the failing path either on the permission-error line itself or a few
/// lines above it (notably cargo's `Caused by:` format).
fn denied_path(
    content: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
) -> Option<std::path::PathBuf> {
    use std::path::Path;
    let re = regex::Regex::new(r#"/[^\s'"`]+"#).ok()?;
    let lines: Vec<&str> = content.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let permission = [
            "Permission denied",
            "Read-only file system",
            "Operation not permitted",
        ]
        .iter()
        .any(|needle| line.contains(needle));
        if !permission {
            continue;
        }
        let first = i.saturating_sub(4);
        for j in (first..=i).rev() {
            let matches: Vec<_> = re.find_iter(lines[j]).collect();
            for m in matches.iter().rev() {
                let raw = trim_path_token(m.as_str());
                if raw.len() <= 1 {
                    continue;
                }
                let path = Path::new(raw);
                if !writable_or_scratch(path, cwd, sandbox) {
                    return Some(path.to_path_buf());
                }
            }
        }
    }
    None
}

fn sandbox_hint(content: &str, cwd: &std::path::Path, sandbox: &crate::sandbox::Policy) -> String {
    if let Some(path) = denied_path(content, cwd, sandbox) {
        if credential_shaped(&path) {
            return format!(
                "(The sandbox blocked `{}`: credential stores stay read-masked and unwritable even when a cache directory is writable.)",
                path.display()
            );
        }
        if crate::sandbox::cache::still_preparing(sandbox, cwd, &path) {
            return format!(
                "(This workspace's private copy of the cache at `{}` was not ready for writing yet. It is being prepared now: run the command again.)",
                path.display()
            );
        }
        let cache = if sandbox.shared_caches {
            "`sandbox_shared_caches` is already on"
        } else {
            "set `sandbox_shared_caches = true` in `~/.nyq/settings.toml` only if you accept sharing mutable toolchain caches across projects"
        };
        return format!(
            "(Sandbox blocked the write to `{}` outside the workspace. For a toolchain cache, {cache}; otherwise use a reviewed `--add-dir` or `--sandbox off` (`--allow-network` for network).)",
            path.display()
        );
    }
    "(Sandbox blocked a write outside the workspace or network access. Toolchain cache writes normally go to a per-workspace cache; use `sandbox_shared_caches = true` only for shared-cache risk, `--add-dir`/`--sandbox off` for reviewed paths, or `--allow-network` for network.)".to_string()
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
    run_command(
        command, cwd, sandbox, cancel, timeout, None, None, None, None, None,
    )
    .await
}

/// `steering` leaves the command running in the background once a message
/// from the user waits.
#[allow(clippy::too_many_arguments)]
async fn run_command(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    cancel: &tokio_util::sync::CancellationToken,
    timeout: Option<Duration>,
    store: Option<(std::path::PathBuf, String)>,
    file_ledger: Option<&std::sync::Arc<super::fs::FileLedger>>,
    steering: Option<&dyn crate::agent::Steering>,
    line: Option<&crate::mcp_call::Line>,
    exit_slot: Option<&std::sync::Mutex<Option<super::CommandExit>>>,
) -> ToolOutput {
    if let Some(error) = ci_network_git_block(command) {
        return ToolOutput::err(error);
    }
    // Simple shell reads count for the read-before-edit ledger. Stamp them
    // (content hashes) before the command starts; they are committed only
    // after it succeeds.
    let shell_reads: Vec<_> = if file_ledger.is_some() {
        crate::command_effect::simple_file_reads(command, cwd)
            .into_iter()
            .filter_map(|p| super::fs::FileLedger::stamp(&p).map(|hash| (p, hash)))
            .collect()
    } else {
        Vec::new()
    };
    crate::sandbox::cache::warm(sandbox, cwd, command).await;
    // Records the .git symlinks a sandboxed command could swap; finish()
    // after the wait (Drop on the early-return paths) reverts a swap.
    let mut git_guard = crate::sandbox::GitLinkGuard::watch(sandbox, cwd);
    let child = match spawn(command, cwd, sandbox, false, line) {
        Ok((child, job)) => (child, job),
        Err(e) => return ToolOutput::err(format!("bash: {e}")),
    };
    let job = child.1;
    let mut child = child.0;
    let pid = child.id().unwrap_or(0);
    let started = std::time::Instant::now();

    let live = LiveKey {
        instance: crate::instance::current(),
        session: store.as_ref().map(|(_, key)| key.clone()),
        summary: summary_of(command),
        member: crate::team::MEMBER.try_with(|m| m.name.clone()).ok(),
        started,
    };
    let tail = std::sync::Arc::new(std::sync::Mutex::new(Capture {
        store,
        ..Capture::default()
    }));
    let _running = Running::new(live, &tail);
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
        Steered,
    }
    let timed_out = async {
        match timeout {
            Some(timeout) => tokio::time::sleep(timeout).await,
            None => std::future::pending().await,
        }
    };
    let steered = async {
        match steering {
            Some(s) => s.waiting().await,
            None => std::future::pending().await,
        }
        // With the table full it stays in the foreground.
        if super::background::room().is_err() {
            std::future::pending().await
        }
    };
    let outcome = tokio::select! {
        status = child.wait() => Outcome::Exit(match status {
            Ok(s) => s,
            Err(e) => return ToolOutput::err(format!("bash: waiting for the command: {e}")),
        }),
        _ = cancel.cancelled() => Outcome::Cancelled,
        _ = timed_out => Outcome::TimedOut,
        _ = steered => Outcome::Steered,
    };

    let (status, timed_out) = match outcome {
        Outcome::Exit(status) => {
            reap_leftovers(&mut child, pid, job.as_ref()).await;
            (Some(status), false)
        }
        Outcome::Cancelled => {
            // Stop it, but keep what it printed: the model needs to know how
            // far it got, and the command may have changed things already.
            let secs = started.elapsed().as_secs_f32();
            let stopped = if terminate(&mut child, pid, job.as_ref()).await.is_some() {
                "its process group was terminated"
            } else {
                "nyq signalled its process group but could not confirm that it exited"
            };
            let link_warnings = git_guard.finish();
            finish_pumps(pumps).await;
            let mut capture = tail.lock().unwrap_or_else(|e| e.into_inner());
            capture.finish();
            let mut content = crate::sandbox::first_notes_only(capture.render());
            content.truncate(content.trim_end().len());
            for warning in &link_warnings {
                push_line(&mut content, warning);
            }
            push_line(
                &mut content,
                &format!(
                    "{INTERRUPTED_RUN}{secs:.1}s while this command was running; {stopped}. \
                     It may have partly completed: check its effects before running it again.]"
                ),
            );
            return ToolOutput::err(content);
        }
        Outcome::TimedOut => (terminate(&mut child, pid, job.as_ref()).await, true),
        Outcome::Steered => {
            let moved = super::background::Moved {
                child,
                pid,
                job,
                git_guard,
                pumps,
                started,
            };
            let (id, output) = super::background::adopt(moved, command, cwd, cancel, |id| {
                let mut capture = tail.lock().unwrap_or_else(|e| e.into_inner());
                capture.finish();
                // What it prints from here on goes to the background process.
                capture.forward = Some(id);
                capture.render()
            });
            let mut content = crate::sandbox::first_notes_only(output);
            push_line(
                &mut content,
                &format!(
                    "[The user sent a message, so this command moved to the background as process {id}. It is still \
                     running and has no result yet. Deal with the message first; then read the command's new output with \
                     bash_output {{\"id\": {id}}} or stop it with kill_shell {{\"id\": {id}}}.]"
                ),
            );
            return ToolOutput {
                moved: true,
                ..ToolOutput::ok(content)
            };
        }
    };

    if !timed_out && status.as_ref().is_some_and(|s| s.success()) {
        if let Some(ledger) = file_ledger {
            for (path, hash) in shell_reads {
                ledger.note_stamp(&path, hash);
            }
        }
    }
    // The child is dead (exit or kill): revert any .git symlink swap it
    // made before the output is rendered.
    let link_warnings = git_guard.finish();
    finish_pumps(pumps).await;
    let mut capture = tail.lock().unwrap_or_else(|e| e.into_inner());
    capture.finish();
    let bytes = capture.render();
    drop(capture);
    note_git_degraded(bytes.as_bytes());
    let exit = status.as_ref().and_then(exit_note).map(|note| {
        match status
            .as_ref()
            .and_then(|s| s.code())
            .and_then(|code| benign_exit(command, code))
        {
            Some(meaning) => format!("{note} ({meaning})"),
            None => note,
        }
    });
    // A command that ran and returned a status is a successful tool call even
    // when that status is non-zero: test failures, grep misses, repro scripts
    // and shell diagnostics are data the model is supposed to reason about.
    // The tool itself fails when it cannot run, times out, is cancelled, or
    // detects sandbox tampering.
    if let Some(exit) = exit_slot {
        *exit.lock().unwrap_or_else(|e| e.into_inner()) = Some(super::CommandExit {
            code: status.as_ref().and_then(|s| s.code()),
            timed_out,
        });
    }
    let mut is_error = timed_out;
    let mut content = crate::sandbox::first_notes_only(bytes);
    if timed_out {
        let secs = timeout.map(|d| d.as_secs()).unwrap_or(0);
        push_line(
            &mut content,
            &format!("command timed out after {secs}s (process group terminated)"),
        );
    }
    if content.is_empty() {
        content = "(no output)".into();
    }
    let sandbox_denied =
        status.as_ref().is_some_and(|s| !s.success()) && sandbox_denied(sandbox, &content);
    if sandbox_denied {
        let hint = sandbox_hint(&content, cwd, sandbox);
        push_line(&mut content, &hint);
    }
    for warning in &link_warnings {
        push_line(&mut content, warning);
    }
    // A swap the sandbox helper already reverted shows up in its stderr —
    // flag it as an error too so the tamper cannot pass as a clean run.
    if !link_warnings.is_empty() || content.contains("nyq sandbox: SECURITY") {
        is_error = true;
    }
    // Keep the machine-readable status as the final output line; validators
    // and agents can rely on it even when explanatory notes were added.
    if let Some(note) = &exit {
        push_line(&mut content, note);
    }
    ToolOutput {
        content,
        is_error,
        display: None,
        images: Vec::new(),
        changed: false,
        sandbox_denied,
        ..ToolOutput::default()
    }
}

/// How the last line of an interrupted command's output begins.
const INTERRUPTED_RUN: &str = "[Interrupted by the user after ";

/// Whether [`run_shell`]'s failed result is a command the user interrupted.
pub(crate) fn interrupted_run(content: &str) -> bool {
    content
        .lines()
        .last()
        .is_some_and(|l| l.starts_with(INTERRUPTED_RUN))
}

/// Whether a failed command's output looks like the sandbox refused a write
/// or (with the network off) a connection. curl, cargo and node word a
/// refused connection their own way.
fn sandbox_denied(sandbox: &crate::sandbox::Policy, content: &str) -> bool {
    const DENIED: &[&str] = &[
        "Permission denied",
        "Read-only file system",
        "Operation not permitted",
        "Network is unreachable",
    ];
    const NO_NETWORK: &[&str] = &[
        "failed to connect",
        "could not connect",
        "couldn't connect",
        "fetch failed",
    ];
    if sandbox.mode == crate::sandbox::Mode::Off {
        return false;
    }
    let lower = content.to_lowercase();
    DENIED.iter().any(|d| content.contains(d))
        || (!sandbox.network && NO_NETWORK.iter().any(|d| lower.contains(d)))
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
    /// The background process the command became: its output goes there.
    forward: Option<u32>,
    /// When it last wrote something.
    wrote: Option<std::time::Instant>,
}

impl Capture {
    fn push(&mut self, mut chunk: &[u8]) {
        self.wrote = Some(std::time::Instant::now());
        if let Some(id) = self.forward {
            return super::background::push_output(id, chunk);
        }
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

/// Output of the commands running now and the conversation each belongs to,
/// newest last, for the UI to show.
static RUNNING: std::sync::Mutex<Vec<(LiveKey, SharedTail)>> = std::sync::Mutex::new(Vec::new());

/// Which conversation a running command belongs to.
struct LiveKey {
    instance: crate::instance::Id,
    /// The session's artifact key, for hosts that run several sessions in
    /// one instance (`nyq acp`).
    session: Option<String>,
    summary: String,
    /// The subagent that runs it.
    member: Option<String>,
    started: std::time::Instant,
}

/// Lists a command's output in `RUNNING` while it runs.
struct Running(SharedTail);

impl Running {
    fn new(key: LiveKey, tail: &SharedTail) -> Self {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((key, tail.clone()));
        Running(tail.clone())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(_, t)| !std::sync::Arc::ptr_eq(t, &self.0));
    }
}

/// The commands subagent `member` runs that have written nothing for `quiet`:
/// when each began, what it is, and since when it is silent.
pub(crate) fn quiet_commands(
    member: &str,
    quiet: std::time::Duration,
) -> Vec<(std::time::Instant, String, std::time::Duration)> {
    let here = crate::instance::current();
    RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|(key, _)| key.instance == here && key.member.as_deref() == Some(member))
        .filter_map(|(key, tail)| {
            let capture = tail.lock().unwrap_or_else(|e| e.into_inner());
            let silent = capture.wrote.unwrap_or(key.started).elapsed();
            (silent >= quiet && capture.forward.is_none())
                .then(|| (key.started, key.summary.clone(), silent))
        })
        .collect()
}

/// The last `n` non-blank output lines of `of`'s newest running command (raw
/// text: the caller sanitizes). A carriage return keeps what was written last.
pub(crate) fn live_tail(of: crate::instance::Id, n: usize) -> Vec<String> {
    newest_tail(|key| key.instance == of, n)
}

/// The same for the newest command of session `session` that the tool
/// reports as `summary`.
pub(crate) fn live_tail_of(session: &str, summary: &str, n: usize) -> Vec<String> {
    let session = super::artifacts::session_key(Some(session));
    newest_tail(
        |key| key.session.as_ref() == Some(&session) && key.summary == summary,
        n,
    )
}

fn newest_tail(wanted: impl Fn(&LiveKey) -> bool, n: usize) -> Vec<String> {
    let Some(tail) = RUNNING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rfind(|(key, _)| wanted(key))
        .map(|(_, tail)| tail.clone())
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

pub(super) fn spawn(
    command: &str,
    cwd: &std::path::Path,
    sandbox: &crate::sandbox::Policy,
    stdin: bool,
    line: Option<&crate::mcp_call::Line>,
) -> io::Result<(Child, Option<WinJob>)> {
    let mut cmd = crate::sandbox::shell_command(sandbox, cwd, command).map_err(io::Error::other)?;
    let input = if stdin { Stdio::piped() } else { Stdio::null() };
    cmd.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(not(unix))]
    let _ = line;
    #[cfg(unix)]
    {
        if let Some(line) = line {
            line.attach(&mut cmd);
        }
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
        // Suspended until the job assignment succeeds, so the process cannot
        // spawn a grandchild in the window before it is killable as a tree.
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

/// SIGTERM (then SIGKILL) the whole process group and reap the child.
/// On Windows the job object kills every process assigned to it.
pub(super) async fn terminate(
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

pub(crate) fn push_line(s: &mut String, line: &str) {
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

    #[test]
    fn sandbox_denials_are_recognized() {
        use crate::sandbox::{Mode, Policy};
        let closed = Policy {
            mode: Mode::WorkspaceWrite,
            network: false,
            ..Default::default()
        };
        let curl = "curl: (7) Failed to connect to crates.io port 443: Could not connect to server";
        assert!(sandbox_denied(&closed, curl));
        assert!(sandbox_denied(
            &closed,
            "touch: cannot touch '/x': Permission denied"
        ));
        let networked = Policy {
            network: true,
            ..closed.clone()
        };
        assert!(!sandbox_denied(&networked, curl));
        let off = Policy {
            mode: Mode::Off,
            ..closed.clone()
        };
        assert!(!sandbox_denied(&off, "Permission denied"));
        assert!(!sandbox_denied(&closed, "error[E0308]: mismatched types"));
    }

    /// An interrupted command keeps what it printed, and two sessions that
    /// share a process each see only their own output while it runs.
    #[tokio::test]
    async fn interrupted_commands_keep_their_output_per_session() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let run = |session: &str, word: &str| {
            let ctx = ToolCtx {
                session_id: Some(session.into()),
                ..make_ctx(dir.path(), &cancel)
            };
            let command = format!("echo out-$((6*7))-{word}; sleep 30 # same");
            tokio::spawn(async move { Bash.run(json!({ "command": command }), &ctx).await })
        };
        let (a, b) = (run("live-a", "one"), run("live-b", "two"));
        let summary =
            |word: &str| summary_of(&format!("echo out-$((6*7))-{word}; sleep 30 # same"));
        let mut seen = (Vec::new(), Vec::new());
        for _ in 0..500 {
            seen = (
                super::live_tail_of("live-a", &summary("one"), 5),
                super::live_tail_of("live-b", &summary("two"), 5),
            );
            if !seen.0.is_empty() && !seen.1.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            seen,
            (
                vec!["out-42-one".to_string()],
                vec!["out-42-two".to_string()]
            )
        );
        assert!(super::live_tail_of("live-a", &summary("two"), 5).is_empty());
        cancel.cancel();
        for (task, word) in [(a, "one"), (b, "two")] {
            let out = task.await.unwrap();
            assert!(
                out.is_error
                    && out
                        .content
                        .starts_with(&format!("out-42-{word}\n[Interrupted")),
                "{}",
                out.content
            );
        }
    }

    #[test]
    fn sandbox_hint_names_the_denied_path_and_cache_setting() {
        let cwd = std::path::Path::new("/work/project");
        let sandbox = crate::sandbox::Policy {
            mode: crate::sandbox::Mode::WorkspaceWrite,
            ..Default::default()
        };
        let output = "error: failed to create directory `/home/u/.cache/pip/wheels/ab`\n\nCaused by:\n  Permission denied (os error 13)";
        let hint = sandbox_hint(output, cwd, &sandbox);
        assert!(hint.contains("/home/u/.cache/pip/wheels/ab"), "{hint}");
        assert!(hint.contains("sandbox_shared_caches = true"), "{hint}");
        assert!(hint.contains("--add-dir"), "{hint}");
    }

    #[test]
    fn sandbox_hint_does_not_recommend_cache_writes_for_credentials() {
        let cwd = std::path::Path::new("/work/project");
        let sandbox = crate::sandbox::Policy {
            mode: crate::sandbox::Mode::WorkspaceWrite,
            ..Default::default()
        };
        let hint = sandbox_hint("open /home/u/.npmrc: Permission denied", cwd, &sandbox);
        assert!(hint.contains("/home/u/.npmrc"), "{hint}");
        assert!(hint.contains("credential"), "{hint}");
        assert!(!hint.contains("sandbox_shared_caches = true"), "{hint}");
    }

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

    #[tokio::test]
    async fn successful_simple_shell_reads_prime_the_edit_ledger() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let ctx = make_ctx(dir.path(), &cancel);
        std::fs::write(dir.path().join("seen.txt"), "one\ntwo\n").unwrap();
        let out = run_command(
            "sed -n '1,5p' seen.txt",
            dir.path(),
            &ctx.sandbox,
            &ctx.cancel,
            None,
            None,
            Some(&ctx.file_ledger),
            None,
            ctx.line.as_deref(),
            None,
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(ctx
            .file_ledger
            .check("edit_file", &dir.path().join("seen.txt"))
            .is_ok());

        std::fs::write(dir.path().join("missed.txt"), "one\n").unwrap();
        let out = run_command(
            "cat missed.txt && false",
            dir.path(),
            &ctx.sandbox,
            &ctx.cancel,
            None,
            None,
            Some(&ctx.file_ledger),
            None,
            ctx.line.as_deref(),
            None,
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.ends_with("exit code 1"), "{}", out.content);
        assert!(ctx
            .file_ledger
            .check("edit_file", &dir.path().join("missed.txt"))
            .is_err());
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
        assert!(
            !out.is_error,
            "a completed non-zero command is still a tool result"
        );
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
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("exit code"), "{}", out.content);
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
        assert!(
            super::interrupted_run(&out.content)
                && out.content.contains("process group was terminated"),
            "{}",
            out.content
        );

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
        let out = run_command(
            command,
            dir.path(),
            &ctx.sandbox,
            &ctx.cancel,
            None,
            store,
            None,
            None,
            None,
            None,
        )
        .await;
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
        let out = run_command(
            &command,
            dir.path(),
            &ctx.sandbox,
            &ctx.cancel,
            None,
            store,
            None,
            None,
            None,
            None,
        )
        .await;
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
        assert!(
            !out.is_error,
            "exit 2 is command output, not a tool failure: {}",
            out.content
        );
        assert!(out.content.ends_with("exit code 2"), "{}", out.content);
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
    async fn turn_deadline_caps_a_commands_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let mut ctx = make_ctx(dir.path(), &cancel);
        ctx.deadline = Some(Instant::now() + Duration::from_millis(1100));
        let started = Instant::now();
        let out = Bash
            .run(json!({"command": "sleep 10", "timeout_secs": 10}), &ctx)
            .await;
        assert!(out.is_error, "{}", out.content);
        assert!(out.content.contains("command timed out"), "{}", out.content);
        assert!(
            out.content
                .contains("wall-clock budget is nearly exhausted"),
            "{}",
            out.content
        );
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn an_expired_turn_deadline_rejects_a_command() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let mut ctx = make_ctx(dir.path(), &cancel);
        ctx.deadline = Some(Instant::now() - Duration::from_millis(1));
        let out = Bash.run(json!({"command": "echo no"}), &ctx).await;
        assert!(out.is_error);
        assert!(out.content.contains("wall-clock budget is exhausted"));
    }

    #[tokio::test]
    async fn an_expired_turn_deadline_rejects_a_background_command() {
        let dir = tempfile::tempdir().unwrap();
        let cancel = CancellationToken::new();
        let mut ctx = make_ctx(dir.path(), &cancel);
        ctx.deadline = Some(Instant::now() - Duration::from_millis(1));
        let out = Bash
            .run(
                json!({"command": "sleep 10", "run_in_background": true}),
                &ctx,
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("wall-clock budget is exhausted"));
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
