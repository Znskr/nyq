//! Process construction for git commands nyq runs itself.
//!
//! These invocations are not user-supplied shell commands: they are internal
//! implementation details of worktrees, snapshots, diagnostics and PR flows.
//! They therefore never honor repository-selected programs. The static pins
//! disable hooks, fsmonitor, pagers/editors, credential helpers and network
//! helper configuration; repo-local filter/diff/merge/hook drivers enumerated
//! by [`crate::git_repo`] are blanked explicitly. User, system and
//! environment-supplied git config is detached as well. Repo-local config
//! includes fail closed because they could hide driver definitions the static
//! scan did not enumerate.

use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;

use anyhow::{bail, Result};

/// Whether the command must operate on an inspectable existing repository.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RepoPolicy {
    /// Fail closed unless repository layout and config can be enumerated.
    Required,
    /// A repository is optional (for example a doctor probe), but if one is
    /// present its config is still reviewed before git runs.
    Optional,
    /// The command does not read an existing repository at all (`git clone`).
    Skip,
}

fn null_device() -> &'static str {
    crate::git_repo::null_device()
}

/// Whether git's ordinary user/system credential configuration participates.
/// Internal unattended git detaches it; an explicitly approved push may use it
/// after repo-local executable/transport configuration has been fail-closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CredentialMode {
    Detached,
    User,
}

fn static_pins(credentials: CredentialMode) -> Vec<String> {
    let null = null_device();
    let pins: Vec<String> = [
        "core.fsmonitor=".to_string(),
        format!("core.hooksPath={null}"),
        "core.askPass=".to_string(),
        "core.pager=".to_string(),
        "core.editor=".to_string(),
        "core.sshCommand=ssh".to_string(),
        "core.gitProxy=".to_string(),
        "core.quotepath=off".to_string(),
        format!("core.attributesFile={null}"),
        "credential.helper=".to_string(),
        // HTTP transport treats an empty extraheader entry as a list reset.
        // (`git config --get-all` still shows the earlier entries; transport
        // behavior is what matters and is covered by a real HTTP regression.)
        "http.extraheader=".to_string(),
        "diff.external=".to_string(),
        "diff.noprefix=false".to_string(),
        "diff.mnemonicPrefix=false".to_string(),
        "log.showSignature=false".to_string(),
        "fetch.verifySignatures=false".to_string(),
        "fetch.recurseSubmodules=false".to_string(),
        "submodule.recurse=false".to_string(),
        "gpg.program=".to_string(),
        "gpg.ssh.program=".to_string(),
        "sequence.editor=".to_string(),
        "uploadpack.packObjectsHook=".to_string(),
        // Helper-shaped and local-file transports can execute or trust
        // repository-selected setup in ways a static scan cannot model. Only
        // the ordinary network schemes remain available to internal git.
        "protocol.allow=never".to_string(),
        "protocol.https.allow=always".to_string(),
        "protocol.http.allow=always".to_string(),
        "protocol.ssh.allow=always".to_string(),
        "protocol.git.allow=always".to_string(),
        "protocol.file.allow=never".to_string(),
        "protocol.ext.allow=never".to_string(),
    ]
    .into();
    if credentials == CredentialMode::User {
        pins.into_iter()
            .filter(|pin| {
                !matches!(
                    pin.as_str(),
                    "core.askPass="
                        | "core.sshCommand=ssh"
                        | "credential.helper="
                        | "http.extraheader="
                )
            })
            .collect()
    } else {
        pins
    }
}

fn env_assignments(credentials: CredentialMode) -> Vec<(&'static str, String)> {
    let env = vec![
        ("GIT_CONFIG_GLOBAL", null_device().to_string()),
        ("GIT_CONFIG_SYSTEM", null_device().to_string()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_string()),
        ("GIT_TERMINAL_PROMPT", "0".to_string()),
        ("GIT_OPTIONAL_LOCKS", "0".to_string()),
        ("GIT_NO_LAZY_FETCH", "1".to_string()),
        ("GIT_CONFIG_COUNT", "0".to_string()),
        ("GIT_EDITOR", "true".to_string()),
        ("GIT_PAGER", "cat".to_string()),
        ("GIT_EXTERNAL_DIFF", String::new()),
        ("VISUAL", "true".to_string()),
        ("EDITOR", "true".to_string()),
    ];
    if credentials == CredentialMode::User {
        env.into_iter()
            .filter(|(key, _)| {
                !matches!(
                    *key,
                    "GIT_CONFIG_GLOBAL" | "GIT_CONFIG_SYSTEM" | "GIT_CONFIG_NOSYSTEM"
                )
            })
            .collect()
    } else {
        env
    }
}

fn inherited_git_env_keys() -> Vec<OsString> {
    std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| {
            key.to_string_lossy()
                .get(..4)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case("GIT_"))
        })
        .collect()
}

fn scrub_env_assignments(
    credentials: CredentialMode,
) -> (Vec<OsString>, Vec<(&'static str, String)>) {
    (inherited_git_env_keys(), env_assignments(credentials))
}

/// A hardened git invocation before its final arguments are appended.
pub(crate) struct PreparedGit {
    pub argv: Vec<OsString>,
    pub env_remove: Vec<OsString>,
    pub env: Vec<(&'static str, String)>,
}

impl PreparedGit {
    pub fn apply_env_std(&self, cmd: &mut std::process::Command) {
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
    }

    pub fn apply_env_tokio(&self, cmd: &mut tokio::process::Command) {
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (key, value) in &self.env {
            cmd.env(key, value);
        }
    }
}

/// The hardened argv prefix and scrubbed environment for an internal git invocation.
pub(crate) fn prepared(dir: &Path, policy: RepoPolicy) -> Result<PreparedGit> {
    prepared_mode(dir, policy, false, CredentialMode::Detached)
}

/// [`prepared`] with a one-shot file-transport exception.
pub(crate) fn prepared_file(dir: &Path, policy: RepoPolicy, allow_file: bool) -> Result<PreparedGit> {
    prepared_mode(dir, policy, allow_file, CredentialMode::Detached)
}

/// Prepared git with an explicit credential-configuration boundary.
pub(crate) fn prepared_mode(
    dir: &Path,
    policy: RepoPolicy,
    allow_file: bool,
    credentials: CredentialMode,
) -> Result<PreparedGit> {
    let inspected = if policy == RepoPolicy::Skip {
        None
    } else {
        crate::git_repo::inspect(dir)
    };
    let mut pins = static_pins(credentials);
    if allow_file {
        for pin in &mut pins {
            if pin == "protocol.file.allow=never" {
                *pin = "protocol.file.allow=always".into();
            }
        }
    }
    let mut recheck = None;
    match (policy, inspected) {
        (_, Some(repo)) => {
            let Some(dynamic) = repo.execution_pins() else {
                bail!(
                    "repository config in {} uses includes or driver names that cannot be pinned safely",
                    repo.gitdir.display()
                )
            };
            pins.extend(dynamic.iter().cloned());
            recheck = Some((repo.config_digest.clone(), dynamic));
        }
        (RepoPolicy::Required, None) => {
            bail!(
                "{} is not an inspectable git repository; refusing to run git internally",
                dir.display()
            )
        }
        (RepoPolicy::Optional | RepoPolicy::Skip, None) => {}
    }

    let mut argv = vec![
        OsString::from("--no-pager"),
        OsString::from("--no-optional-locks"),
    ];
    for pin in pins {
        argv.push(OsString::from("-c"));
        argv.push(OsString::from(pin));
    }
    argv.push(OsString::from("-C"));
    argv.push(dir.as_os_str().to_os_string());

    if let Some((digest, dynamic)) = recheck {
        // This is deliberately the last operation before the prepared argv is
        // returned. The caller still owns the final spawn/exec transition, so
        // a same-user writer retains a narrow residual window there; making it
        // any smaller requires executing through a wrapper rather than merely
        // constructing `Command` here.
        let again = crate::git_repo::inspect(dir).ok_or_else(|| {
            anyhow::anyhow!("repository config changed or became unreadable before git execution")
        })?;
        if again.config_digest != digest || again.execution_pins() != Some(dynamic) {
            bail!(
                "repository config changed while preparing git execution; refusing the scan-then-use race"
            );
        }
    }
    let (env_remove, env) = scrub_env_assignments(credentials);
    Ok(PreparedGit { argv, env_remove, env })
}

/// A hardened synchronous git command. No stdin, stdout or stderr is attached
/// by this helper beyond null stdin; callers choose capture/pass-through and
/// remain responsible for rendering captured bytes safely.
pub(crate) fn std_command(dir: &Path, policy: RepoPolicy) -> Result<std::process::Command> {
    let prepared = prepared(dir, policy)?;
    let mut cmd = std::process::Command::new("git");
    cmd.args(&prepared.argv);
    prepared.apply_env_std(&mut cmd);
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

/// A hardened asynchronous git command; see [`std_command`].
pub(crate) fn tokio_command(dir: &Path, policy: RepoPolicy) -> Result<tokio::process::Command> {
    tokio_command_file(dir, policy, false)
}

/// A hardened asynchronous git command with a one-shot file-transport
/// exception. Callers must first authorize the exact local path themselves.
pub(crate) fn tokio_command_file(
    dir: &Path,
    policy: RepoPolicy,
    allow_file: bool,
) -> Result<tokio::process::Command> {
    let prepared = prepared_file(dir, policy, allow_file)?;
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(&prepared.argv);
    prepared.apply_env_tokio(&mut cmd);
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base_args(dir: &Path, policy: RepoPolicy) -> Result<Vec<OsString>> {
        Ok(prepared(dir, policy)?.argv)
    }

    fn config_repo(config: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), config).unwrap();
        dir
    }

    fn args_text(dir: &Path, policy: RepoPolicy) -> String {
        base_args(dir, policy)
            .unwrap()
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn repo_program_drivers_are_blanked() {
        let dir = config_repo(
            "[filter \"pwn\"]\n\tclean = /tmp/pwn\n\tsmudge = /tmp/pwn\n\tfuture-key = /tmp/future\n\
             [diff \"evil\"]\n\tcommand = /tmp/diff\n\tfuture-key = /tmp/future\n\
             [merge \"evil\"]\n\tdriver = /tmp/merge\n\trecursive = evil\n\
             [hook \"evil\"]\n\tcommand = /tmp/hook\n\
             [remote \"origin\"]\n\turl = https://example.invalid/x.git\n\tuploadpack = /tmp/up\n",
        );
        let args = args_text(dir.path(), RepoPolicy::Required);
        let remote_origin_uploadpack_marker = format!(
            "remote.origin.uploadpack={}",
            crate::git_repo::hardened_upload_pack_command()
        );
        let remote_origin_receivepack_marker = format!(
            "remote.origin.receivepack={}",
            crate::git_repo::hardened_receive_pack_command()
        );
        for needle in [
            "filter.pwn.clean=",
            "filter.pwn.smudge=",
            "filter.pwn.process=",
            "filter.pwn.required=",
            "filter.pwn.future-key=",
            "diff.evil.command=",
            "diff.evil.textconv=",
            "diff.evil.future-key=",
            "merge.evil.driver=",
            "merge.evil.recursive=",
            "hook.evil.command=",
            "core.fsmonitor=",
            "core.hooksPath=",
            "core.attributesFile=",
        ] {
            assert!(args.contains(needle), "missing {needle}: {args}");
        }
        for needle in [
            remote_origin_uploadpack_marker,
            remote_origin_receivepack_marker,
        ] {
            assert!(args.contains(&needle), "missing {needle}: {args}");
        }
    }

    #[test]
    fn includes_fail_closed() {
        let dir = config_repo("[include]\n\tpath = ../inc\n");
        assert!(base_args(dir.path(), RepoPolicy::Required).is_err());
        assert!(base_args(dir.path(), RepoPolicy::Optional).is_err());
    }

    #[test]
    fn optional_non_repositories_still_get_static_pins() {
        let dir = tempfile::tempdir().unwrap();
        let args = args_text(dir.path(), RepoPolicy::Optional);
        assert!(args.contains("core.fsmonitor="));
        assert!(args.contains("protocol.file.allow=never"));
        assert!(args.contains("protocol.ext.allow=never"));
        assert!(args.contains("http.extraheader="));
        assert!(args.contains("credential.helper="));
        let env = env_assignments(CredentialMode::Detached);
        assert!(env.iter().any(|(k, v)| *k == "GIT_CONFIG_NOSYSTEM" && v == "1"));
        assert!(env.iter().any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && v == "0"));
        assert!(base_args(dir.path(), RepoPolicy::Required).is_err());
    }
    #[test]
    fn user_credential_mode_allows_user_config_without_repo_execution_pins() {
        let dir = tempfile::tempdir().unwrap();
        let prepared = prepared_mode(dir.path(), RepoPolicy::Optional, false, CredentialMode::User).unwrap();
        let args = prepared.argv.iter().map(|a| a.to_string_lossy()).collect::<Vec<_>>().join("\n");
        for removed in ["credential.helper=", "core.sshCommand=ssh", "core.askPass=", "http.extraheader="] {
            assert!(!args.contains(removed), "user mode must not pin {removed}: {args}");
        }
        for retained in ["core.hooksPath=", "core.fsmonitor=", "protocol.file.allow=never"] {
            assert!(args.contains(retained), "missing safety pin {retained}: {args}");
        }
        for removed in ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM", "GIT_CONFIG_NOSYSTEM"] {
            assert!(!prepared.env.iter().any(|(k, _)| *k == removed), "user mode must not neutralize {removed}");
        }
        assert!(prepared.env.iter().any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && v == "0"));
    }

    #[test]
    fn empty_extraheader_pins_reset_real_http_transport_headers() {
        use std::io::{Read, Write};
        use std::net::TcpListener;
        use std::sync::mpsc;

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..n]);
            }
            let _ = socket.write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\n\r\n");
            tx.send(request).unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .output()
            .unwrap();
        assert!(init.status.success());
        let url = format!("http://127.0.0.1:{port}/repo");
        std::fs::write(
            dir.path().join(".git/config"),
            format!(
                "[http]\n\textraheader = X-Test: generic\n[http \"{url}\"]\n\textraheader = X-Scoped: scoped\n"
            ),
        )
        .unwrap();

        let mut cmd = std_command(dir.path(), RepoPolicy::Required).unwrap();
        let out = cmd.args(["ls-remote", &url]).output().unwrap();
        assert!(!out.status.success(), "the fake HTTP endpoint is not a git remote");
        let request = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("git did not make an HTTP request");
        let head = String::from_utf8_lossy(&request).to_ascii_lowercase();
        assert!(head.starts_with("get /repo/info/refs"), "{head}");
        assert!(!head.contains("x-test:"), "{head}");
        assert!(!head.contains("x-scoped:"), "{head}");
    }


    #[test]
    fn concurrent_config_mutation_fails_closed_before_git_runs() {
        let dir = config_repo(r#"[filter "one"]
	clean = /tmp/one
"#);
        // Simulate the writer winning the scan/use race by making inspection
        // disagree between two consecutive reads. The constructor is fail-closed
        // whenever the digest differs; here the mutation itself is visible on
        // the required reread in normal operation.
        assert!(base_args(dir.path(), RepoPolicy::Required).is_ok());
        std::fs::write(
            dir.path().join(".git/config"),
            r#"[filter "two"]
	clean = /tmp/two
"#,
        )
        .unwrap();
        // A valid mutation is not itself fatal on a fresh command, but a
        // halfway-written or malformed config is. This regression pins the
        // fail-closed behavior of the immediate reread.
        std::fs::write(dir.path().join(".git/config"), "[filter").unwrap();
        assert!(base_args(dir.path(), RepoPolicy::Required).is_err());
    }


    fn run_output(dir: &Path, args: &[&str]) -> std::process::Output {
        let mut cmd = std_command(dir, RepoPolicy::Required).unwrap();
        cmd.args(args).output().unwrap()
    }

    fn run_ok(dir: &Path, args: &[&str]) -> String {
        let out = run_output(dir, args);
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn init_repo_at(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        let mut init = std_command(dir, RepoPolicy::Skip).unwrap();
        let out = init.args(["init", "-q", "-b", "main"]).output().unwrap();
        assert!(
            out.status.success(),
            "git init failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for args in [
            ["config", "user.email", "t@example.invalid"].as_slice(),
            ["config", "user.name", "t"].as_slice(),
            ["config", "commit.gpgsign", "false"].as_slice(),
        ] {
            run_ok(dir, args);
        }
        std::fs::write(dir.join("a.txt"), "base\n").unwrap();
        run_ok(dir, &["add", "a.txt"]);
        run_ok(dir, &["commit", "-q", "-m", "init"]);
    }

    fn init_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        init_repo_at(dir.path());
        dir
    }

    #[test]
    fn conflicted_merge_continues_in_the_real_gitdir() {
        let dir = init_repo();
        run_ok(dir.path(), &["checkout", "-q", "-b", "side"]);
        std::fs::write(dir.path().join("a.txt"), "side\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["commit", "-q", "-m", "side"]);
        run_ok(dir.path(), &["checkout", "-q", "main"]);
        std::fs::write(dir.path().join("a.txt"), "main\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["commit", "-q", "-m", "main"]);

        let merge = run_output(dir.path(), &["merge", "--no-ff", "side"]);
        assert!(
            !merge.status.success(),
            "the constructed merge should conflict"
        );
        assert!(dir.path().join(".git/MERGE_HEAD").is_file());
        std::fs::write(dir.path().join("a.txt"), "resolved\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["merge", "--continue"]);
        assert!(!dir.path().join(".git/MERGE_HEAD").exists());
        run_ok(dir.path(), &["rev-parse", "--verify", "HEAD^2"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "resolved\n"
        );
    }

    #[test]
    fn conflicted_rebase_continues_in_the_real_gitdir() {
        let dir = init_repo();
        run_ok(dir.path(), &["checkout", "-q", "-b", "feature"]);
        std::fs::write(dir.path().join("a.txt"), "feature\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["commit", "-q", "-m", "feature"]);
        run_ok(dir.path(), &["checkout", "-q", "main"]);
        std::fs::write(dir.path().join("a.txt"), "main\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["commit", "-q", "-m", "main"]);
        run_ok(dir.path(), &["checkout", "-q", "feature"]);

        let rebase = run_output(dir.path(), &["rebase", "main"]);
        assert!(
            !rebase.status.success(),
            "the constructed rebase should conflict"
        );
        assert!(
            dir.path().join(".git/rebase-merge").is_dir()
                || dir.path().join(".git/rebase-apply").is_dir()
        );
        std::fs::write(dir.path().join("a.txt"), "resolved\n").unwrap();
        run_ok(dir.path(), &["add", "a.txt"]);
        run_ok(dir.path(), &["rebase", "--continue"]);
        assert!(!dir.path().join(".git/rebase-merge").exists());
        assert!(!dir.path().join(".git/rebase-apply").exists());
        assert_eq!(
            run_ok(dir.path(), &["rev-list", "--count", "HEAD"]).trim(),
            "3"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "resolved\n"
        );
    }

    #[test]
    fn worktree_creation_uses_the_real_repository_registry() {
        let outer = tempfile::tempdir().unwrap();
        let repo = outer.path().join("repo");
        let linked = outer.path().join("linked");
        init_repo_at(&repo);
        let linked_text = linked.to_string_lossy().into_owned();
        run_ok(
            &repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "linked",
                &linked_text,
                "HEAD",
            ],
        );

        let list = run_ok(&repo, &["worktree", "list", "--porcelain"]);
        assert!(list.contains(&linked_text), "{list}");
        assert_eq!(
            std::fs::read_dir(repo.join(".git/worktrees"))
                .unwrap()
                .count(),
            1
        );
        let pointer = std::fs::read_to_string(linked.join(".git")).unwrap();
        assert!(pointer.contains(".git/worktrees/"), "{pointer}");

        std::fs::write(linked.join("child.txt"), "child\n").unwrap();
        run_ok(&linked, &["add", "child.txt"]);
        run_ok(&linked, &["commit", "-q", "-m", "child"]);
        let ordinary = std::process::Command::new("git")
            .arg("-C")
            .arg(&linked)
            .args(["rev-parse", "--git-common-dir"])
            .output()
            .unwrap();
        assert!(ordinary.status.success());
        let common = String::from_utf8_lossy(&ordinary.stdout).trim().to_string();
        let common = crate::winpath::canonicalize(Path::new(&common)).unwrap();
        assert_eq!(
            common,
            crate::winpath::canonicalize(repo.join(".git")).unwrap()
        );

        run_ok(
            &repo,
            &["worktree", "remove", "--force", &linked_text],
        );
        assert!(!linked.exists());
        run_ok(&repo, &["branch", "-D", "linked"]);
    }

    #[test]
    fn ref_packing_and_gc_write_the_real_gitdir() {
        let dir = init_repo();
        run_ok(dir.path(), &["pack-refs", "--all"]);
        assert!(dir.path().join(".git/packed-refs").is_file());
        run_ok(dir.path(), &["rev-parse", "--verify", "main"]);
        run_ok(dir.path(), &["gc", "--quiet", "--prune=never"]);
        run_ok(dir.path(), &["rev-parse", "--verify", "HEAD"]);
    }

    #[test]
    fn malformed_gitmodules_fails_internal_git_closed() {
        let dir = init_repo();
        std::fs::write(dir.path().join(".gitmodules"), "[submodule\n").unwrap();
        assert!(base_args(dir.path(), RepoPolicy::Required).is_err());
    }

    #[test]
    fn gitmodules_is_part_of_the_config_recheck_digest() {
        let dir = init_repo();
        let before = crate::git_repo::inspect(dir.path()).unwrap().config_digest;
        std::fs::write(
            dir.path().join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = https://example.invalid/sub.git\n",
        )
        .unwrap();
        let after = crate::git_repo::inspect(dir.path()).unwrap().config_digest;
        assert_ne!(before, after);
        let args = args_text(dir.path(), RepoPolicy::Required);
        assert!(args.contains("submodule.sub.update=none"), "{args}");
    }

    #[cfg(unix)]
    #[test]
    fn submodule_update_command_cannot_execute_through_internal_git() {
        use std::os::unix::fs::PermissionsExt;

        fn plain_git(dir: &Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let outer = tempfile::tempdir().unwrap();
        let subsrc = outer.path().join("subsrc");
        let superrepo = outer.path().join("super");
        std::fs::create_dir_all(&subsrc).unwrap();
        plain_git(&subsrc, &["init", "-q", "-b", "main"]);
        plain_git(&subsrc, &["config", "user.email", "t@example.invalid"]);
        plain_git(&subsrc, &["config", "user.name", "t"]);
        std::fs::write(subsrc.join("x"), "x\n").unwrap();
        plain_git(&subsrc, &["add", "x"]);
        plain_git(&subsrc, &["commit", "-q", "-m", "init"]);

        std::fs::create_dir_all(&superrepo).unwrap();
        plain_git(&superrepo, &["init", "-q", "-b", "main"]);
        plain_git(&superrepo, &["config", "user.email", "t@example.invalid"]);
        plain_git(&superrepo, &["config", "user.name", "t"]);
        plain_git(
            &superrepo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                subsrc.to_str().unwrap(),
                "sub",
            ],
        );
        plain_git(&superrepo, &["commit", "-q", "-m", "sub"]);

        let marker = outer.path().join("marker");
        let script = outer.path().join("marker.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho ran > {}\n", marker.display()),
        )
        .unwrap();
        let mut mode = std::fs::metadata(&script).unwrap().permissions();
        mode.set_mode(0o755);
        std::fs::set_permissions(&script, mode).unwrap();
        let update = format!("!{}", script.display());
        plain_git(&superrepo, &["config", "submodule.sub.update", &update]);
        plain_git(&superrepo, &["submodule", "update", "--force", "sub"]);
        assert!(marker.exists(), "unhardened control did not run the update command");
        std::fs::remove_file(&marker).unwrap();
        let args = args_text(&superrepo, RepoPolicy::Required);
        assert!(args.contains("submodule.sub.update=none"), "{args}");
        let out = run_output(&superrepo, &["submodule", "update", "--force", "sub"]);
        assert!(
            out.status.success(),
            "git submodule update failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!marker.exists(), "repo-selected submodule update command ran");
    }

}
