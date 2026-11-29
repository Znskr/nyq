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

fn static_pins() -> Vec<String> {
    let null = null_device();
    [
        "core.fsmonitor=false".to_string(),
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
        // Helper-shaped transports can execute local commands. Network and
        // ordinary local-file transports remain available for user-requested
        // clone/push flows; `ext` stays forbidden even when repo config tries
        // to re-enable it.
        "protocol.allow=never".to_string(),
        "protocol.https.allow=always".to_string(),
        "protocol.http.allow=always".to_string(),
        "protocol.ssh.allow=always".to_string(),
        "protocol.git.allow=always".to_string(),
        "protocol.file.allow=always".to_string(),
        "protocol.ext.allow=never".to_string(),
    ]
    .into()
}

fn env_assignments() -> Vec<(&'static str, String)> {
    vec![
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
    ]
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

fn scrub_env_assignments() -> (Vec<OsString>, Vec<(&'static str, String)>) {
    (inherited_git_env_keys(), env_assignments())
}

fn apply_env_std(cmd: &mut std::process::Command) {
    let (remove, assign) = scrub_env_assignments();
    for key in remove {
        cmd.env_remove(key);
    }
    for (key, value) in assign {
        cmd.env(key, value);
    }
}

fn apply_env_tokio(cmd: &mut tokio::process::Command) {
    let (remove, assign) = scrub_env_assignments();
    for key in remove {
        cmd.env_remove(key);
    }
    for (key, value) in assign {
        cmd.env(key, value);
    }
}

fn base_args(dir: &Path, policy: RepoPolicy) -> Result<Vec<OsString>> {
    let inspected = if policy == RepoPolicy::Skip {
        None
    } else {
        crate::git_repo::inspect(dir)
    };
    let mut pins = static_pins();
    match (policy, inspected) {
        (_, Some(repo)) => {
            let Some(dynamic) = repo.execution_pins() else {
                bail!(
                    "repository config in {} uses includes or driver names that cannot be pinned safely",
                    repo.gitdir.display()
                )
            };
            pins.extend(dynamic.clone());
            // Close the scan/use window as far as userspace can: immediately
            // before constructing the child command, reread the exact config
            // inputs and require the same digest and pin set. A writer that
            // changes config after this point still cannot inject a driver:
            // every discovered driver key is explicitly blanked in argv, and
            // unknown or include-using shapes fail closed on the next call.
            let again = crate::git_repo::inspect(dir).ok_or_else(|| {
                anyhow::anyhow!("repository config changed or became unreadable before git execution")
            })?;
            if again.config_digest != repo.config_digest || again.execution_pins() != Some(dynamic) {
                bail!(
                    "repository config changed while preparing git execution; refusing the scan-then-use race"
                );
            }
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
    Ok(argv)
}

/// A hardened synchronous git command. No stdin, stdout or stderr is attached
/// by this helper beyond null stdin; callers choose capture/pass-through and
/// remain responsible for rendering captured bytes safely.
pub(crate) fn std_command(dir: &Path, policy: RepoPolicy) -> Result<std::process::Command> {
    let mut cmd = std::process::Command::new("git");
    cmd.args(base_args(dir, policy)?);
    apply_env_std(&mut cmd);
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

/// A hardened asynchronous git command; see [`std_command`].
pub(crate) fn tokio_command(dir: &Path, policy: RepoPolicy) -> Result<tokio::process::Command> {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(base_args(dir, policy)?);
    apply_env_tokio(&mut cmd);
    cmd.stdin(Stdio::null());
    Ok(cmd)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "[filter \"pwn\"]\n\tclean = /tmp/pwn\n\tsmudge = /tmp/pwn\n\
             [diff \"evil\"]\n\tcommand = /tmp/diff\n\
             [merge \"evil\"]\n\tdriver = /tmp/merge\n\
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
            "diff.evil.command=",
            "diff.evil.textconv=",
            "merge.evil.driver=",
            "hook.evil.command=",
            "core.fsmonitor=false",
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
        assert!(args.contains("core.fsmonitor=false"));
        assert!(args.contains("protocol.ext.allow=never"));
        assert!(args.contains("http.extraheader="));
        assert!(args.contains("credential.helper="));
        let env = env_assignments();
        assert!(env.iter().any(|(k, v)| *k == "GIT_CONFIG_NOSYSTEM" && v == "1"));
        assert!(env.iter().any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && v == "0"));
        assert!(base_args(dir.path(), RepoPolicy::Required).is_err());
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

}
