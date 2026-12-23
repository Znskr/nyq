//! Off-task drift: the turn keeps fetching, installing or poking around
//! outside the workspace without changing anything in it.
//!
//! This extends the W9 stall handling (`task.rs`) to plain turns. Every tool
//! call is classified ([`classify`]): did it write a file inside the
//! workspace, was it environment setup, and was it off-site (fetching upstream
//! code or patches, a web tool, or reading another tree)? Dependency setup is
//! part of the work while it leads to code running; a long install loop counts
//! as off-site after [`SETUP_GRACE`] setup calls without such feedback. After
//! [`QUIET_ROUNDS`] consecutive tool rounds without a workspace write, with
//! enough of their calls off-site, the turn gets a steer back to the code. In
//! a typed task the steer is a [`StallReason::OffTask`] stall, so the
//! escalation ladder handles it like any other; in a plain turn it is sent
//! as a note directly. A change the shell made in a git workspace (an edit
//! with `sed -i`, a generated file) counts as a write, so a turn editing
//! through the shell is not interrupted.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use super::{Agent, Ui};
use crate::task::StallReason;
use crate::tools::{Concurrency, ToolOutput};
use crate::types::Item;

/// Consecutive tool rounds without a workspace write before a steer.
pub(crate) const QUIET_ROUNDS: usize = 8;
/// Off-site calls those rounds must include (and at least a third of them).
const MIN_OFFSITE: usize = 4;
/// Steers per turn.
const MAX_STEERS: usize = 3;
/// Environment setup calls tolerated before they count as an install loop.
const SETUP_GRACE: usize = 4;
/// Environment-setup rounds before one advisory batching hint.
const SETUP_NUDGE_AT: usize = 2;
/// Consecutive failed setup/install/build attempts before a specific steer.
/// Successful setup breaks the streak: installing several missing dependencies
/// one after another is ordinary environment preparation, not a spiral.
const SETUP_FAILURE_LIMIT: usize = 2;

// Combined setup intervention rule: a second setup round whose results are
// successful or mixed gets the advisory efficiency hint once per turn. If two
// consecutive setup attempts fail, the stronger failure steer is the only
// intervention for that situation; sending it also consumes the unused
// efficiency hint so nyq cannot tell the agent to stop environment repair and
// later encourage more setup in the same turn. A hint already emitted for
// earlier, mostly successful setup does not suppress a later failure steer:
// the repeated failures are new evidence, not a double-fire.
const SETUP_EFFICIENCY_NOTE: &str = "[Setup efficiency] Inspect dependency declarations and batch remaining installs \
into one command, then run the narrow check. Avoid repeated rebuilds and one-package installs; if setup still fails, use \
the strongest local check and report it.";

/// Per-turn drift state (reset at the start of each turn).
#[derive(Default)]
pub struct Drift {
    /// Tool rounds since the last workspace write.
    quiet: usize,
    /// Calls in those rounds, and how many were off-site.
    calls: usize,
    offsite: usize,
    /// The current round so far.
    round_wrote: bool,
    round_calls: usize,
    round_offsite: usize,
    steers: usize,
    /// Environment setup calls since code last ran or the workspace changed.
    setup: usize,
    /// Setup rounds counted for the one-time efficiency hint. Parallel setup
    /// calls in one round count once.
    setup_rounds: usize,
    /// Whether the current round included environment setup.
    round_setup: bool,
    /// Whether the efficiency hint was sent, or consumed by the stronger
    /// failure steer before it could be sent.
    setup_nudged: bool,
    /// Failed setup/install/build attempts since one last succeeded. A
    /// successful dependency installation is progress; repeated failures are
    /// the spiral the general quiet-round detector tends to notice too late.
    setup_failures: usize,
    /// `git status`/`git diff` fingerprint at the start of the quiet stretch
    /// (None: not a git workspace, or not taken yet).
    baseline: Option<u64>,
}

/// Fetching upstream source or patches, rather than installing dependencies.
static UPSTREAM_FETCH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)\b(
            curl | wget | aria2c
          | git \s+ (clone|fetch|pull)
          | (pip3?|python[0-9.]*\s+-m\s+pip) \s+ (download|wheel)
        )\b",
    )
    .expect("upstream fetch regex")
});
/// Creating or filling the project's build/test environment, or probing
/// package versions for it.
static SETUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?x)\b(
            (pip3?|python[0-9.]*\s+-m\s+pip) \s+ (install|index)
          | python[0-9.]*\s+-m\s+(ensurepip|venv|virtualenv)
          | uv \s+ (pip\s+install|add|venv|tool\s+install|python\s+install)
          | (npm|pnpm) \s+ (i|install|ci|add) | yarn \s+ (add|install)
          | cargo \s+ install | go \s+ (get|install)
          | (apt-get|apt|dnf|yum|brew|conda|mamba) \s+ (install|update)
        )\b",
    )
    .expect("setup regex")
});
/// Failure evidence in the tail of a setup command's output. This catches
/// package/build failures even when the shell pipeline hid the command's exit
/// status (`pip install ... 2>&1 | tail`, a common way to trim build logs).
static SETUP_FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?im)(^\s*(?:error|e):|\bfailed (?:building|to build)\b|\bno matching distribution\b|\bcould not find a version\b|\bcommand not found\b|\bfailed to run command\b|\bunable to locate package\b|\bcould not open lock\b|\btimed out\b|\berror [0-9]+\b|\bnpm err!)",
    )
    .expect("setup failure regex")
});

fn output_tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(4000);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

fn setup_failed(out: &ToolOutput) -> bool {
    // Tool-level rejections (permission, validation, an unselected MCP tool)
    // are not evidence that the setup command itself failed. Use the command's
    // own exit/output instead; timeouts are matched above.
    let tail = output_tail(out.content.as_str());
    let nonzero_exit = tail.lines().any(|line| {
        line.strip_prefix("exit code ")
            .and_then(|rest| {
                rest.split(|c: char| !c.is_ascii_digit() && c != '-')
                    .next()
                    .and_then(|n| n.parse::<i32>().ok())
            })
            .is_some_and(|code| code != 0)
            || line.starts_with("killed by signal ")
    });
    nonzero_exit || SETUP_FAILURE.is_match(tail)
}

/// Commands that read or search files (as opposed to executing them).
static INSPECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(cat|sed|grep|rg|find|ls|head|tail|awk|perl|tar|unzip|zipinfo|du|stat|readlink)\b",
    )
    .expect("inspect regex")
});
/// A dependency installation tree, including a virtualenv inside the workspace.
static SITE_PACKAGES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|/)(site|dist)-packages(?:/|$)").expect("packages regex"));
/// `cd` into an absolute directory, or a search from the filesystem root.
static CD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"(?:^|[\s;&|(])cd\s+["']?(/[^\s;&|)"']*)"#).expect("cd regex"));
static ROOT_FIND: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bfind\s+/(?:\s|$)").expect("find regex"));
/// Absolute paths a command mentions.
static ABS_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?:^|[\s'"=:;|&(<>])(/[A-Za-z0-9_.@+~-][^\s'";|&)<>]*)"#).expect("path regex")
});

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Classified {
    pub wrote: bool,
    pub offsite: bool,
    pub setup: bool,
}

fn command_position(command: &str, pos: usize) -> bool {
    let before = &command[..pos];
    let start = before
        .rfind([';', '&', '|', '\n'])
        .map(|i| i + 1)
        .unwrap_or(0);
    before[start..].split_whitespace().all(|w| {
        (w.contains('=') && !w.starts_with('-'))
            || matches!(
                w,
                "timeout" | "time" | "env" | "nice" | "stdbuf" | "sudo" | "command" | "exec"
            )
            || w.starts_with('-')
            || w.chars().next().is_some_and(|c| c.is_ascii_digit())
    })
}

fn redirection_target(command: &str, pos: usize) -> bool {
    command[..pos].trim_end().ends_with('>')
}

fn executed_script(command: &str, pos: usize) -> bool {
    let before = command[..pos].trim_end();
    let Some(program) = before.split_whitespace().last() else {
        return false;
    };
    let program = program.rsplit('/').next().unwrap_or(program);
    program.starts_with("python")
        || program.starts_with("pypy")
        || matches!(
            program,
            "node" | "ruby" | "perl" | "php" | "julia" | "Rscript"
        )
}

fn temporary_or_home(path: &Path, cwd: &Path, home: Option<&Path>) -> bool {
    !path.starts_with(cwd)
        && (path.starts_with("/tmp")
            || path.starts_with("/var/tmp")
            || home.is_some_and(|h| path.starts_with(h) && !cwd.starts_with(path)))
}

/// Whether a shell command reads or searches outside the project. Running an
/// interpreter or test binary from a virtualenv, user site or temporary
/// directory is not off-site; reading that tree is.
fn inspects_outside(command: &str, cwd: &Path, home: Option<&Path>) -> bool {
    if ROOT_FIND.is_match(command) || !INSPECT.is_match(command) {
        return ROOT_FIND.is_match(command);
    }
    if SITE_PACKAGES.is_match(command) {
        return true;
    }
    if CD.captures_iter(command).any(|c| {
        if Path::new(&c[1]).starts_with(cwd) {
            return false;
        }
        let Some(whole) = c.get(0) else { return false };
        let rest = command[whole.end()..].trim_start();
        let rest = rest.strip_prefix("&&").unwrap_or(rest).trim_start();
        let program = rest.split_whitespace().next().unwrap_or("");
        INSPECT.is_match(program)
    }) {
        return true;
    }
    ABS_PATH.captures_iter(command).any(|c| {
        let raw = c[1].trim_end_matches([',', '.', ':']);
        let path = Path::new(raw);
        let packages = SITE_PACKAGES.is_match(raw);
        if !packages && !temporary_or_home(path, cwd, home) {
            return false;
        }
        if path.starts_with(cwd) && !packages {
            return false;
        }
        let pos = c.get(1).map(|m| m.start()).unwrap_or(0);
        let before = command[..pos].trim_end();
        if before.split_whitespace().last() == Some("cd") {
            return false;
        }
        !command_position(command, pos)
            && !redirection_target(command, pos)
            && !executed_script(command, pos)
    })
}

/// What one tool call did, for drift.
pub(crate) fn classify(
    name: &str,
    arguments: &Value,
    out: &ToolOutput,
    ran: Option<(&Concurrency, &[PathBuf])>,
    cwd: &Path,
    home: Option<&Path>,
) -> Classified {
    let inside = |p: &Path| p.starts_with(cwd);
    let wrote = !out.is_error
        && (out.changed
            || matches!(ran, Some((Concurrency::WriteFs(_), writes)) if writes.iter().any(|w| inside(w))));
    if matches!(name, "web_fetch" | "web_search") {
        return Classified {
            wrote,
            offsite: true,
            setup: false,
        };
    }
    let (offsite, setup) = if let Some(cmd) = arguments.get("command").and_then(Value::as_str) {
        let setup = SETUP.is_match(cmd) && !UPSTREAM_FETCH.is_match(cmd);
        (
            UPSTREAM_FETCH.is_match(cmd) || (!setup && inspects_outside(cmd, cwd, home)),
            setup,
        )
    } else {
        let writing = matches!(
            name,
            "write_file" | "edit_file" | "multi_edit" | "apply_patch"
        );
        let offsite = ["path", "file_path", "dir"]
            .iter()
            .filter_map(|k| arguments.get(*k).and_then(Value::as_str))
            .any(|p| {
                (!writing && SITE_PACKAGES.is_match(p))
                    || (p.starts_with('/') && !inside(Path::new(p)))
            });
        (offsite, false)
    };
    Classified {
        wrote,
        offsite,
        setup,
    }
}

/// A hash of the workspace's git state (status and unstaged/staged diff), to
/// notice changes made through the shell. None outside a git work tree.
pub(super) fn fingerprint(cwd: &Path) -> Option<u64> {
    use std::hash::{Hash, Hasher};
    let run = |args: &[&str]| {
        let mut cmd = crate::gitrun::std_command(cwd, crate::gitrun::RepoPolicy::Required).ok()?;
        cmd.args(args)
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| o.stdout)
    };
    let status = run(&["status", "--porcelain=v1", "--untracked-files=all"])?;
    let diff = run(&["diff", "--no-ext-diff", "--no-textconv", "HEAD"]).unwrap_or_default();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    status.hash(&mut h);
    diff.hash(&mut h);
    Some(h.finish())
}

/// The steer, in the voice of the existing stall notes.
pub(crate) fn steer_note(quiet: usize, offsite: usize, cwd: &Path) -> String {
    format!(
        "[Steer] The last {quiet} steps changed nothing in the workspace ({}); {offsite} of their tool calls went to \
         fetching upstream code or patches, repeated environment setup without a test run, or files outside it. \
         The work is in this workspace: make your best edit to the code here now, then check it with what is \
         available locally. If something truly blocks you, say what it is instead of looking further afield.",
        cwd.display()
    )
}

/// The setup-spiral steer, sent earlier than generic off-task drift.
fn setup_steer_note(failures: usize) -> String {
    format!(
        "[Steer] Environment repair is becoming the task: the last {failures} setup, installation or build \
         attempts failed in a row. Do not start another broad environment rebuild, version search, or service \
         installation. Either apply the one dependency or version fix directly named by the latest error, or \
         continue with the strongest local check already available. Make your best code edit from the evidence \
         you have and report exactly what could not run."
    )
}

impl Agent {
    /// Start of a turn: a fresh drift state.
    pub(super) fn drift_begin(&mut self) {
        self.task.drift = Drift::default();
    }

    /// One tool call's result (next to [`Agent::task_observe`]).
    pub(super) fn drift_observe(
        &mut self,
        name: &str,
        arguments: &str,
        out: &ToolOutput,
        ran: Option<(&Concurrency, &[PathBuf])>,
    ) {
        let args: Value = serde_json::from_str(arguments).unwrap_or_default();
        let home = dirs::home_dir();
        let mut class = classify(name, &args, out, ran, &self.cwd, home.as_deref());
        let d = &mut self.task.drift;
        let command = args.get("command").and_then(Value::as_str);
        if command.is_some_and(super::diligence::runs_code) {
            d.setup = 0;
        } else if class.setup {
            d.setup += 1;
            if setup_failed(out) {
                d.setup_failures += 1;
            } else {
                d.setup_failures = 0;
            }
            if d.setup > SETUP_GRACE {
                class.offsite = true;
            }
        }
        d.round_setup |= class.setup;
        d.round_calls += 1;
        d.round_wrote |= class.wrote;
        d.round_offsite += usize::from(class.offsite);
    }

    /// After a tool round: count it, and steer when the turn has drifted.
    pub(super) fn drift_after_round(&mut self, ui: &mut dyn Ui) {
        if self.task.time_final {
            return;
        }
        let cwd = self.cwd.clone();
        let (setup_note, failure_spiral) = {
            let d = &mut self.task.drift;
            d.setup_rounds += usize::from(d.round_setup);
            let failure_spiral = d.setup_failures >= SETUP_FAILURE_LIMIT;
            let repeated = d.round_setup
                && d.setup_rounds == SETUP_NUDGE_AT
                && !d.setup_nudged
                && !failure_spiral;
            d.setup_nudged |= repeated;
            (repeated, failure_spiral)
        };
        if setup_note {
            self.push_counted(Item::user(SETUP_EFFICIENCY_NOTE));
        }
        let d = &mut self.task.drift;
        let (wrote, calls, offsite) = (d.round_wrote, d.round_calls, d.round_offsite);
        (d.round_wrote, d.round_calls, d.round_offsite, d.round_setup) = (false, 0, 0, false);
        if wrote {
            (
                d.quiet,
                d.calls,
                d.offsite,
                d.baseline,
                d.setup,
                d.setup_failures,
            ) = (0, 0, 0, None, 0, 0);
            return;
        }
        if failure_spiral && d.steers < MAX_STEERS {
            let failures = d.setup_failures;
            (
                d.quiet,
                d.calls,
                d.offsite,
                d.baseline,
                d.setup,
                d.setup_failures,
            ) = (0, 0, 0, None, 0, 0);
            d.setup_nudged = true;
            d.steers += 1;
            let note = setup_steer_note(failures);
            crate::trace::log("task", || {
                format!("environment setup failure spiral after {failures} failed attempts")
            });
            if let Some(st) = self.task_state_mut() {
                st.stall(StallReason::OffTask, note);
            } else {
                ui.notice("Environment setup keeps failing: steering back to the code.");
                self.push_counted(Item::user(note));
            }
            return;
        }
        if d.quiet == 0 {
            d.baseline = fingerprint(&cwd);
        }
        d.quiet += 1;
        d.calls += calls;
        d.offsite += offsite;
        if d.quiet < QUIET_ROUNDS
            || d.steers >= MAX_STEERS
            || d.offsite < MIN_OFFSITE.max(d.calls.div_ceil(3))
        {
            return;
        }
        // Edits through the shell count as writes.
        let now = fingerprint(&cwd);
        let changed = now.is_some() && now != d.baseline;
        let (quiet, offsite) = (d.quiet, d.offsite);
        (d.quiet, d.calls, d.offsite, d.baseline, d.setup) = (0, 0, 0, now, 0);
        if changed {
            return;
        }
        d.steers += 1;
        let note = steer_note(quiet, offsite, &cwd);
        crate::trace::log("task", || {
            format!("off-task drift after {quiet} quiet rounds ({offsite} off-site calls)")
        });
        // A typed task climbs its escalation ladder; a plain turn gets the steer.
        if let Some(st) = self.task_state_mut() {
            st.stall(StallReason::OffTask, note);
        } else {
            ui.notice(&format!(
                "No workspace changes in {quiet} steps, mostly off-site work: steering back to the code."
            ));
            self.push_counted(Item::user(note));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok() -> ToolOutput {
        ToolOutput::ok("fine")
    }

    fn cl(wrote: bool, offsite: bool, setup: bool) -> Classified {
        Classified {
            wrote,
            offsite,
            setup,
        }
    }

    #[test]
    fn classifies_downloads_temp_dirs_and_workspace_writes() {
        let cwd = Path::new("/work/repo");
        let home = Path::new("/home/u");
        let c = |name: &str, args: Value| classify(name, &args, &ok(), None, cwd, Some(home));
        assert_eq!(
            c(
                "bash",
                json!({"command": "pip download django==3.2 -d /tmp/dl"})
            ),
            cl(false, true, false)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": "curl -sL https://example.com/x.py"})
            ),
            cl(false, true, false)
        );
        assert_eq!(
            c("bash", json!({"command": "cd /tmp/copy && grep -rn foo ."})),
            cl(false, true, false)
        );
        assert_eq!(
            c("bash", json!({"command": "find / -name '*.py'"})),
            cl(false, true, false)
        );
        assert_eq!(
            c("bash", json!({"command": "ls /home/u/.cache/pip"})),
            cl(false, true, false)
        );
        assert_eq!(
            c("web_fetch", json!({"url": "https://x"})),
            cl(false, true, false)
        );
        assert_eq!(
            c("read_file", json!({"path": "/tmp/x/models.py"})),
            cl(false, true, false)
        );
        // Ordinary work in the workspace is not off-site.
        assert_eq!(
            c(
                "bash",
                json!({"command": "python -m pytest tests/test_x.py"})
            ),
            cl(false, false, false)
        );
        assert_eq!(
            c("bash", json!({"command": "cd /work/repo/src && ls"})),
            cl(false, false, false)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": "/usr/bin/python3 setup.py build"})
            ),
            cl(false, false, false)
        );
        assert_eq!(
            c("read_file", json!({"path": "src/lib.rs"})),
            cl(false, false, false)
        );
        // Dependency installation and environment creation are setup, not
        // off-site research; reading a dependency tree still is.
        assert_eq!(
            c(
                "bash",
                json!({"command": "python -m pip install -q asgiref sqlparse"})
            ),
            cl(false, false, true)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": "python -m venv .venv && .venv/bin/pip install -e ."})
            ),
            cl(false, false, true)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": "python -m pip index versions example"})
            ),
            cl(false, false, true)
        );
        assert_eq!(
            c("bash", json!({"command": "apt-get update"})),
            cl(false, false, true)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": ".venv/bin/python -m pytest tests/test_x.py"})
            ),
            cl(false, false, false)
        );
        assert_eq!(
            c(
                "bash",
                json!({"command": "grep -rn ready_made .venv/lib/python3.12/site-packages/pkg"})
            ),
            cl(false, true, false)
        );
        assert_eq!(
            c(
                "read_file",
                json!({"path": "/work/repo/.venv/lib/python3.12/site-packages/pkg/mod.py"})
            ),
            cl(false, true, false)
        );
        // A file-tool write inside the workspace is a write.
        let writes = [PathBuf::from("/work/repo/src/lib.rs")];
        let class = Concurrency::WriteFs(writes.to_vec());
        let ran = Some((&class, &writes[..]));
        assert_eq!(
            classify(
                "edit_file",
                &json!({"path": "src/lib.rs"}),
                &ok(),
                ran,
                cwd,
                Some(home)
            ),
            cl(true, false, false)
        );
        // ...unless it failed.
        assert_eq!(
            classify(
                "edit_file",
                &json!({"path": "src/lib.rs"}),
                &ToolOutput::err("no"),
                ran,
                cwd,
                Some(home)
            ),
            cl(false, false, false)
        );
    }

    use crate::agent::test_support::*;
    use crate::agent::TurnEnd;
    use crate::types::Response;
    use tokio_util::sync::CancellationToken;

    async fn run_rounds(command: &str, rounds: usize) -> (crate::agent::Agent, Vec<String>) {
        let (tool, _) = probe("mcp__x__sh", unknown_effects, false);
        let mut script: Vec<Response> = (0..rounds)
            .map(|_| reply(vec![call("a", "mcp__x__sh", json!({"command": command}))]))
            .collect();
        script.push(Response {
            truncated: false,
            items: vec![Item::Assistant {
                text: "done".into(),
            }],
            usage: None,
        });
        let mut agent = scripted(script);
        agent.tools.add(Box::new(tool));
        agent.tools.select_mcp_for_test("mcp__x__sh");
        agent.task.step_cap = Some(None);
        let mut ui = NoticeCatch(Vec::new());
        let end = agent
            .turn(Item::user("go"), &mut ui, CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(end, TurnEnd::Done));
        (agent, ui.0)
    }

    fn user_notes(agent: &crate::agent::Agent, prefix: &str) -> usize {
        agent
            .items
            .iter()
            .filter(|i| matches!(i, Item::User { text, .. } if text.starts_with(prefix)))
            .count()
    }

    fn steers(agent: &crate::agent::Agent) -> usize {
        user_notes(agent, "[Steer]")
    }

    #[tokio::test]
    async fn quiet_off_site_rounds_get_one_steer() {
        let (agent, notices) = run_rounds(
            "curl -sL https://example.com/pkg.tar.gz -o /tmp/pkg.tgz",
            QUIET_ROUNDS + 1,
        )
        .await;
        assert_eq!(steers(&agent), 1);
        assert!(
            notices
                .iter()
                .any(|n| n.contains("steering back to the code")),
            "{notices:?}"
        );
    }

    #[tokio::test]
    async fn quiet_local_rounds_are_left_alone() {
        let (agent, _) = run_rounds("python -m pytest -q", QUIET_ROUNDS + 5).await;
        assert_eq!(steers(&agent), 0);
    }

    #[tokio::test]
    async fn a_long_install_loop_is_steered() {
        let (agent, _) = run_rounds("python -m pip install -q missing-dep", QUIET_ROUNDS + 1).await;
        assert_eq!(steers(&agent), 1);
    }

    #[tokio::test]
    async fn setup_that_runs_code_is_left_alone() {
        let (agent, _) = run_rounds(
            "python -m pip install -q missing-dep && python -m pytest -q",
            QUIET_ROUNDS + 5,
        )
        .await;
        assert_eq!(steers(&agent), 0);
    }

    #[tokio::test]
    async fn repeated_setup_gets_one_batching_hint() {
        let (agent, _) = run_rounds("python -m pip install -q missing-dep", 3).await;
        let notes = agent
            .items
            .iter()
            .filter(
                |i| matches!(i, Item::User { text, .. } if text.starts_with("[Setup efficiency]")),
            )
            .count();
        assert_eq!(notes, 1);
        assert!(results(&agent)
            .iter()
            .all(|out| !out.contains("[Setup efficiency]")));
    }

    #[tokio::test]
    async fn parallel_setup_calls_count_as_one_setup_round() {
        let command = "python -m pip install -q missing-dep";
        let round = |first: &str, second: &str| {
            reply(vec![
                call(first, "mcp__x__sh", json!({"command": command})),
                call(second, "mcp__x__sh", json!({"command": command})),
            ])
        };
        let mut script = vec![round("a", "b"), round("c", "d")];
        script.push(Response {
            truncated: false,
            items: vec![Item::Assistant {
                text: "done".into(),
            }],
            usage: None,
        });
        let (tool, _) = probe("mcp__x__sh", unknown_effects, false);
        let mut agent = scripted(script);
        agent.tools.add(Box::new(tool));
        agent.tools.select_mcp_for_test("mcp__x__sh");
        agent.task.step_cap = Some(None);
        let mut ui = NoticeCatch(Vec::new());
        agent
            .turn(Item::user("go"), &mut ui, CancellationToken::new())
            .await
            .unwrap();
        let mut results_before = None;
        let mut results_seen = 0;
        let mut notes = 0;
        for item in &agent.items {
            match item {
                Item::ToolResult { .. } => results_seen += 1,
                Item::User { text, .. } if text.starts_with("[Setup efficiency]") => {
                    notes += 1;
                    results_before = Some(results_seen);
                }
                _ => {}
            }
        }
        assert_eq!(notes, 1);
        assert_eq!(results_before, Some(4));
    }

    #[test]
    fn setup_failure_output_is_recognized_even_when_tail_hides_the_status() {
        assert!(setup_failed(&ToolOutput::ok(
            "  ERROR: Failed building editable for matplotlib
Failed to build matplotlib
error: failed-wheel-build-for-install"
        )));
        assert!(setup_failed(&ToolOutput::ok(
            "ERROR: No matching distribution found for mysqld"
        )));
        assert!(setup_failed(&ToolOutput::ok(
            "timeout: failed to run command ‘apt-get’: No such file or directory"
        )));
        assert!(setup_failed(&ToolOutput::err(
            "command timed out after 30 seconds"
        )));
        assert!(!setup_failed(&ToolOutput::ok(
            "Successfully installed example-1.0"
        )));
        assert!(!setup_failed(&ToolOutput::err(
            "`mcp__x__sh` is not callable until you select it"
        )));
    }

    struct EnvTool;

    #[async_trait::async_trait]
    impl crate::tools::Tool for EnvTool {
        fn spec(&self) -> crate::types::ToolSpec {
            crate::types::ToolSpec {
                name: "mcp__x__envsh".into(),
                description: String::new(),
                parameters: json!({}),
            }
        }
        fn mcp_origin(&self) -> Option<(String, String)> {
            Some(("x".into(), "envsh".into()))
        }
        fn effects(&self, _: &Value) -> crate::tools::Effects {
            unknown_effects(&json!({}))
        }
        fn summary(&self, _: &Value) -> String {
            String::new()
        }
        async fn run(&self, args: Value, _: &crate::tools::ToolCtx) -> ToolOutput {
            let cmd = args["command"].as_str().unwrap_or_default();
            if cmd.contains("bad-") {
                ToolOutput::ok(
                    "  ERROR: Failed building editable for example
Failed to build example
error: failed-wheel-build-for-install",
                )
            } else if cmd.contains("good-") {
                ToolOutput::ok("Successfully installed example-1.0")
            } else {
                ToolOutput::ok("done")
            }
        }
    }

    async fn run_env_script(script: Vec<Response>) -> crate::agent::Agent {
        let mut agent = scripted(script);
        agent.tools.add(Box::new(EnvTool));
        agent.tools.select_mcp_for_test("mcp__x__envsh");
        agent.task.step_cap = Some(None);
        let mut ui = NoticeCatch(Vec::new());
        let end = agent
            .turn(Item::user("go"), &mut ui, CancellationToken::new())
            .await
            .unwrap();
        assert!(matches!(end, TurnEnd::Done));
        agent
    }

    fn env_call(id: &str, command: &str) -> Response {
        reply(vec![call(id, "mcp__x__envsh", json!({"command": command}))])
    }

    fn finished(text: &str) -> Response {
        Response {
            truncated: false,
            items: vec![Item::Assistant { text: text.into() }],
            usage: None,
        }
    }

    #[tokio::test]
    async fn repeated_failed_setup_gets_a_specific_steer() {
        let agent = run_env_script(vec![
            env_call("1", "python -m pip install bad-one"),
            env_call("2", "python -m pip install bad-two"),
            env_call("3", "python -m pip install bad-three"),
            finished("blocked"),
        ])
        .await;
        assert_eq!(steers(&agent), 1);
        let note = agent
            .items
            .iter()
            .find_map(|i| match i {
                Item::User { text, .. } if text.starts_with("[Steer]") => Some(text.as_str()),
                _ => None,
            })
            .unwrap();
        assert!(
            note.contains("Environment repair is becoming the task"),
            "{note}"
        );
        assert!(note.contains("2 setup, installation or build"), "{note}");
        assert!(note.contains("strongest local check"), "{note}");
    }

    #[tokio::test]
    async fn successful_setup_breaks_the_failure_streak() {
        let agent = run_env_script(vec![
            env_call("1", "python -m pip install bad-one"),
            env_call("2", "python -m pip install good-two"),
            env_call("3", "python -m pip install bad-three"),
            finished("the install eventually succeeded"),
        ])
        .await;
        assert_eq!(steers(&agent), 0);
    }

    #[tokio::test]
    async fn the_failure_steer_preempts_the_batching_hint() {
        let mixed = run_env_script(vec![
            env_call("1", "python -m pip install bad-one"),
            env_call("2", "python -m pip install good-two"),
            finished("one install failed before the batch succeeded"),
        ])
        .await;
        assert_eq!(user_notes(&mixed, "[Setup efficiency]"), 1);
        assert_eq!(steers(&mixed), 0);

        let failing = run_env_script(vec![
            env_call("1", "python -m pip install bad-one"),
            env_call("2", "python -m pip install bad-two"),
            finished("blocked"),
        ])
        .await;
        assert_eq!(user_notes(&failing, "[Setup efficiency]"), 0);
        assert_eq!(steers(&failing), 1);

        let parallel_failures = reply(vec![
            call(
                "1a",
                "mcp__x__envsh",
                json!({"command": "python -m pip install bad-one"}),
            ),
            call(
                "1b",
                "mcp__x__envsh",
                json!({"command": "python -m pip install bad-two"}),
            ),
        ]);
        let consumed = run_env_script(vec![
            parallel_failures,
            env_call("2", "python -m pip install good-one"),
            env_call("3", "python -m pip install good-two"),
            finished("the directly named fix worked"),
        ])
        .await;
        assert_eq!(user_notes(&consumed, "[Setup efficiency]"), 0);
        assert_eq!(steers(&consumed), 1);
    }

    #[test]
    fn the_steer_names_the_workspace_and_asks_for_an_edit() {
        let note = steer_note(8, 5, Path::new("/w"));
        assert!(
            note.starts_with("[Steer]")
                && note.contains("(/w)")
                && note.contains("make your best edit")
        );
    }
}
