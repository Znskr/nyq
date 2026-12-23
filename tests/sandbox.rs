//! Landlock enforcement through the real `nyq __sandbox` helper (Linux only).
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

fn sandboxed(writable: &[&Path], net: bool, script: &str, cwd: &Path) -> Output {
    sandboxed_args(writable, net, &[], &["bash", "-c", script], cwd)
}

fn sandboxed_args(
    writable: &[&Path],
    net: bool,
    flags: &[&str],
    argv: &[&str],
    cwd: &Path,
) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_nyq"));
    c.arg("__sandbox");
    if net {
        c.arg("--net");
    }
    c.args(flags);
    for w in writable {
        c.arg("--write").arg(w);
    }
    c.arg("--").args(argv).current_dir(cwd).output().unwrap()
}

fn on_path(name: &str) -> bool {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .any(|d| d.join(name).is_file())
}

fn landlock_available() -> bool {
    // The helper refuses to run unconfined, so a trivial command tells us.
    let dir = tempfile::tempdir().unwrap();
    let ok = sandboxed(&[], false, "true", dir.path()).status.success();
    if !ok {
        eprintln!("skipping: Landlock unavailable");
    }
    ok
}

fn fake_model_server(
    replies: Vec<Vec<Value>>,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for (stream, chunks) in listener.incoming().zip(replies) {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                if line == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; len];
            reader.read_exact(&mut body).unwrap();
            log.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let mut out = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for c in chunks {
                out.push_str(&format!("data: {c}\n\n"));
            }
            out.push_str("data: [DONE]\n\n");
            stream.write_all(out.as_bytes()).unwrap();
        }
    });
    (url, seen)
}

fn delta(d: Value) -> Value {
    json!({"choices": [{"index": 0, "delta": d}]})
}

fn private_cache_root(home: &Path, cwd: &Path) -> PathBuf {
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let hash = Sha256::digest(cwd.to_string_lossy().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    home.join(".local/state/nyq/sandbox-cache")
        .join(&hash[..32])
}

#[test]
fn print_mode_redirects_toolchain_cache_environment() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let nyq_home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let global_pip = home.path().join(".cache/pip");
    std::fs::create_dir_all(&global_pip).unwrap();
    std::fs::write(global_pip.join("seed"), "seeded\n").unwrap();

    let probe = r#"printf 'pip=%s\n' "$PIP_CACHE_DIR"
test -z "${RUSTC_WRAPPER:-}" || exit 26
test -r "$PIP_CACHE_DIR/seed" || exit 21
mkdir -p "$PIP_CACHE_DIR/new" || exit 24
echo private > "$PIP_CACHE_DIR/new/item" || exit 22
if echo poison > "$HOME/.cache/pip/poison" 2>/dev/null; then exit 23; fi
echo x > "$HOME/other"
"#;
    let args = serde_json::json!({"command": probe}).to_string();
    let call = delta(
        json!({"tool_calls": [{"index": 0, "id": "cache", "type": "function",
        "function": {"name": "bash", "arguments": args}}]}),
    );
    let (url, seen) = fake_model_server(vec![vec![call], vec![delta(json!({"content": "done"}))]]);
    let out = Command::new(env!("CARGO_BIN_EXE_nyq"))
        .args([
            "--print",
            "--yolo",
            "--sandbox",
            "workspace-write",
            "run the cache probe",
        ])
        .current_dir(work.path())
        .env("NYQ_HOME", nyq_home.path())
        .env("HOME", home.path())
        .env("NYQ_BASE_URL", &url)
        .env("NYQ_MODEL", "fake-model")
        .env("RUSTC_WRAPPER", "sccache")
        .env_remove("NYQ_API_KEY")
        .env_remove("NYQ_PROVIDER")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    let root = private_cache_root(home.path(), work.path());
    let pip = root.join("xdg-cache/pip");
    assert_eq!(
        std::fs::read_to_string(pip.join("new/item")).unwrap(),
        "private\n"
    );
    assert_eq!(
        std::fs::read_to_string(pip.join("seed")).unwrap(),
        "seeded\n"
    );
    assert!(!global_pip.join("poison").exists());
    assert_eq!(
        std::fs::read_to_string(global_pip.join("seed")).unwrap(),
        "seeded\n"
    );
    assert!(!home.path().join("other").exists());
    let bodies = seen.lock().unwrap();
    let tool_result = bodies[1]["messages"].to_string();
    assert!(tool_result.contains("other"), "{tool_result}");
    assert!(
        tool_result.contains("sandbox_shared_caches = true"),
        "{tool_result}"
    );
}

#[test]
fn shared_cache_opt_in_writes_real_caches_but_not_credential_files() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let nyq_home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    std::fs::write(
        nyq_home.path().join("settings.toml"),
        "sandbox_shared_caches = true\n",
    )
    .unwrap();
    let pip = home.path().join(".cache/pip");
    let cargo = home.path().join(".cargo");
    let gradle = home.path().join(".gradle");
    for dir in [&pip, &cargo, &gradle] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(cargo.join("credentials.toml"), "token = 'secret'\n").unwrap();
    std::fs::write(gradle.join("gradle.properties"), "token=secret\n").unwrap();

    let probe = r#"echo shared > "$HOME/.cache/pip/shared" || exit 21
if echo bad > "$HOME/.cargo/credentials.toml" 2>/dev/null; then exit 22; fi
if echo bad > "$HOME/.gradle/gradle.properties" 2>/dev/null; then exit 23; fi
exit 0
"#;
    let args = serde_json::json!({"command": probe}).to_string();
    let call = delta(
        json!({"tool_calls": [{"index": 0, "id": "shared", "type": "function",
        "function": {"name": "bash", "arguments": args}}]}),
    );
    let (url, _) = fake_model_server(vec![vec![call], vec![delta(json!({"content": "done"}))]]);
    let out = Command::new(env!("CARGO_BIN_EXE_nyq"))
        .args([
            "--print",
            "--yolo",
            "--sandbox",
            "workspace-write",
            "run the shared-cache probe",
        ])
        .current_dir(work.path())
        .env("NYQ_HOME", nyq_home.path())
        .env("HOME", home.path())
        .env("NYQ_BASE_URL", &url)
        .env("NYQ_MODEL", "fake-model")
        .env_remove("NYQ_API_KEY")
        .env_remove("NYQ_PROVIDER")
        .env_remove("XDG_STATE_HOME")
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(pip.join("shared")).unwrap(),
        "shared\n"
    );
    assert_eq!(
        std::fs::read_to_string(cargo.join("credentials.toml")).unwrap(),
        "token = 'secret'\n"
    );
    assert_eq!(
        std::fs::read_to_string(gradle.join("gradle.properties")).unwrap(),
        "token=secret\n"
    );
}

#[test]
fn secret_environment_variables_need_an_opt_in() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let nyq_home = home.path().join(".nyq");
    std::fs::create_dir_all(&nyq_home).unwrap();
    // The variable is dropped, but the store it names must stay masked.
    let aws = home.path().join("aws-store");
    std::fs::write(&aws, "aws-secret\n").unwrap();
    let run = |settings: &str, sandbox: &str| {
        std::fs::write(nyq_home.join("settings.toml"), settings).unwrap();
        let probe = r#"echo "env: ${GITHUB_TOKEN:-none} ${MY_PAT:-none} $PLAIN ${AWS_SHARED_CREDENTIALS_FILE:-none}."
cat "$HOME/aws-store" 2>/dev/null || echo masked"#;
        let args = json!({"command": probe}).to_string();
        let call = delta(
            json!({"tool_calls": [{"index": 0, "id": "env", "type": "function",
            "function": {"name": "bash", "arguments": args}}]}),
        );
        let (url, seen) =
            fake_model_server(vec![vec![call], vec![delta(json!({"content": "done"}))]]);
        let out = Command::new(env!("CARGO_BIN_EXE_nyq"))
            .args(["--print", "--yolo", "--sandbox", sandbox, "show it"])
            .current_dir(work.path())
            .env("HOME", home.path())
            .env("NYQ_HOME", &nyq_home)
            .env("NYQ_BASE_URL", &url)
            .env("NYQ_MODEL", "fake-model")
            .env("GITHUB_TOKEN", "tok")
            .env("MY_PAT", "pat")
            .env("PLAIN", "yes")
            .env("AWS_SHARED_CREDENTIALS_FILE", &aws)
            .env_remove("NYQ_API_KEY")
            .env_remove("NYQ_PROVIDER")
            .env_remove("NYQ_SANDBOX_ALLOW_CREDENTIALS")
            .env_remove("XDG_STATE_HOME")
            .env_remove("XDG_CACHE_HOME")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let messages = seen.lock().unwrap()[1]["messages"].clone();
        let result = messages
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool")
            .unwrap();
        result["content"].as_str().unwrap().to_string()
    };
    let default = run("", "workspace-write");
    assert!(default.contains("env: none none yes none."), "{default}");
    assert!(default.contains("masked"), "{default}");
    let opted = run(
        "sandbox_env_passthrough = [\"GITHUB_TOKEN\"]\n",
        "workspace-write",
    );
    assert!(opted.contains("env: tok none yes none."), "{opted}");
    // Without a sandbox the command has the user's full environment.
    let open = run("", "off");
    assert!(open.contains("env: tok pat yes /"), "{open}");
    assert!(open.contains("aws-secret"), "{open}");
}

#[test]
fn writes_only_inside_allowed_roots() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    // A directory outside /tmp, so it is not covered by the scratch rules.
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let script = format!(
        "echo hi > inside.txt && echo no > '{}/outside.txt'",
        outside.path().display()
    );
    let out = sandboxed(&[work.path()], false, &script, work.path());
    assert!(!out.status.success());
    assert_eq!(
        std::fs::read_to_string(work.path().join("inside.txt")).unwrap(),
        "hi\n"
    );
    assert!(!outside.path().join("outside.txt").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Permission denied"));

    // Reading outside is fine.
    std::fs::write(outside.path().join("r.txt"), "readable").unwrap();
    let out = sandboxed(
        &[work.path()],
        false,
        &format!("cat '{}/r.txt'", outside.path().display()),
        work.path(),
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "readable");
}

#[test]
fn redirected_cache_is_writable_but_global_cache_and_home_are_not() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    // Keep the global cache and private cache outside /tmp: scratch writes
    // are allowed there by design, which would make this test meaningless.
    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let global = outside.path().join("global-pip");
    let private = outside.path().join("private-pip");
    let home = outside.path().join("home");
    for dir in [&global, &private, &home] {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(global.join("already"), "global\n").unwrap();

    let script = r#"
set -u
cat "$GLOBAL_CACHE/already" >/dev/null || exit 21
mkdir -p "$PIP_CACHE_DIR/new" || exit 24
echo private > "$PIP_CACHE_DIR/new/item" || exit 25
if echo poison > "$GLOBAL_CACHE/poison" 2>/dev/null; then exit 22; fi
if echo x > "$HOME/other" 2>/dev/null; then exit 23; fi
exit 0
"#;
    let mut c = Command::new(env!("CARGO_BIN_EXE_nyq"));
    c.arg("__sandbox")
        .arg("--write")
        .arg("/dev/null")
        .arg("--write")
        .arg(work.path())
        .arg("--write")
        .arg(&private)
        .args(["--", "bash", "-c", script])
        .current_dir(work.path())
        .env("HOME", &home)
        .env("GLOBAL_CACHE", &global)
        .env("PIP_CACHE_DIR", &private);
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "stdout: {} stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(private.join("new/item")).unwrap(),
        "private\n"
    );
    assert!(!global.join("poison").exists());
    assert!(!home.join("other").exists());
    assert_eq!(
        std::fs::read_to_string(global.join("already")).unwrap(),
        "global\n"
    );
}

#[test]
fn real_cargo_test_with_sccache_uses_private_cache_dirs() {
    if !landlock_available() || !on_path("cargo") || !on_path("sccache") {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join("src")).unwrap();
    std::fs::write(
        work.path().join("Cargo.toml"),
        r#"[package]
name = "sandbox-cargo-probe"
version = "0.1.0"
edition = "2021"

[dependencies]
tinydep = { path = "tinydep" }
"#,
    )
    .unwrap();
    std::fs::write(
        work.path().join("src/main.rs"),
        r#"fn main() {}

#[cfg(test)]
mod tests {
    #[test]
    fn uses_the_path_dependency() {
        assert_eq!(tinydep::add(1, 1), 2);
    }
}
"#,
    )
    .unwrap();
    std::fs::create_dir_all(work.path().join("tinydep/src")).unwrap();
    std::fs::write(
        work.path().join("tinydep/Cargo.toml"),
        r#"[package]
name = "tinydep"
version = "0.1.0"
edition = "2021"
"#,
    )
    .unwrap();
    std::fs::write(
        work.path().join("tinydep/src/lib.rs"),
        "pub fn add(a: i32, b: i32) -> i32 { a + b }\n",
    )
    .unwrap();

    let outside = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cargo_home = outside.path().join("cargo-home");
    let sccache = outside.path().join("sccache");
    std::fs::create_dir_all(&cargo_home).unwrap();
    std::fs::create_dir_all(&sccache).unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut c = Command::new(env!("CARGO_BIN_EXE_nyq"));
    c.arg("__sandbox")
        .arg("--net")
        .arg("--unix")
        .arg("--write")
        .arg("/tmp")
        .arg("--write")
        .arg("/dev/null")
        .arg("--write")
        .arg(work.path())
        .arg("--write")
        .arg(&cargo_home)
        .arg("--write")
        .arg(&sccache)
        .args([
            "--",
            "bash",
            "-c",
            "cargo test --offline && printf 'int x(void){return 1;}\n' > probe.c && sccache cc -c probe.c -o probe.o",
        ])
        .current_dir(work.path())
        .env("CARGO_HOME", &cargo_home)
        .env("SCCACHE_DIR", &sccache)
        .env("SCCACHE_SERVER_PORT", port.to_string())
        .env("RUSTC_WRAPPER", "sccache");
    let out = c.output().unwrap();
    assert!(
        out.status.success(),
        "stdout: {}
stderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(cargo_home.join(".package-cache").exists());
    assert!(sccache.read_dir().unwrap().next().is_some());
}

#[test]
fn credential_stores_are_masked_and_override_restores_them() {
    if !landlock_available() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::create_dir_all(home.path().join(".nyq")).unwrap();
    std::fs::write(home.path().join(".ssh/id_rsa"), "dummy-ssh").unwrap();
    std::fs::write(home.path().join(".nyq/model.json"), "dummy-nyq").unwrap();

    let run = |extra: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_nyq"));
        c.arg("__sandbox")
            .args(extra)
            .arg("--write")
            .arg("/dev/null")
            .arg("--write")
            .arg(work.path())
            .args([
                "--",
                "bash",
                "-c",
                r#"cat "$HOME/.ssh/id_rsa" 2>/dev/null; echo ssh:$?; cat "$HOME/.nyq/model.json" 2>/dev/null; echo nyq:$?"#,
            ])
            .current_dir(work.path())
            .env("HOME", home.path())
            .env("NYQ_HOME", home.path().join(".nyq"))
            .output()
            .unwrap()
    };

    let masked = run(&[]);
    let stdout = String::from_utf8_lossy(&masked.stdout);
    assert!(
        stdout.contains("ssh:1") && stdout.contains("nyq:1"),
        "{stdout}"
    );
    assert!(!stdout.contains("dummy-ssh") && !stdout.contains("dummy-nyq"));

    let exposed = run(&["--expose-credentials"]);
    let stdout = String::from_utf8_lossy(&exposed.stdout);
    assert!(
        stdout.contains("ssh:0") && stdout.contains("nyq:0"),
        "{stdout}"
    );
}

/// The staging directory was named after the helper's pid. In a PID namespace
/// that pid repeats, and anyone could create the directory first; either way
/// the command was refused.
#[test]
fn a_taken_staging_name_does_not_stop_the_sandbox() {
    if !landlock_available() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join(".ssh")).unwrap();
    std::fs::write(home.path().join(".ssh/id_rsa"), "dummy-ssh").unwrap();
    // `exec` keeps the pid, so the shell can take the helper's old name.
    let out = Command::new("bash")
        .args([
            "-c",
            r#"mkdir "$TMPDIR/nyq-credential-mask-$$" && exec "$@""#,
            "bash",
            env!("CARGO_BIN_EXE_nyq"),
            "__sandbox",
            "--write",
            "/dev/null",
            "--",
            "bash",
            "-c",
            r#"cat "$HOME/.ssh/id_rsa" 2>/dev/null; echo ssh:$?"#,
        ])
        .current_dir(home.path())
        .env("HOME", home.path())
        .env("NYQ_HOME", home.path().join(".nyq"))
        .env("TMPDIR", tmp.path())
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "ssh:1\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Only the planted directory is left behind.
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[test]
fn read_only_mode_blocks_workspace_writes() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let out = sandboxed(&[], false, "echo x > f.txt", work.path());
    assert!(!out.status.success());
    assert!(!work.path().join("f.txt").exists());
}

#[test]
fn network_is_blocked_unless_allowed() {
    if !landlock_available() {
        return;
    }
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let probe = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
    let blocked = sandboxed(&[], false, &probe, dir.path());
    let allowed = sandboxed(&[], true, &probe, dir.path());
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    // Kernels before Landlock ABI v4 cannot restrict TCP.
    let abi4 = std::fs::read_to_string("/sys/kernel/security/lsm")
        .map_or(true, |l| l.contains("landlock"));
    if abi4 {
        assert!(!blocked.status.success(), "connect should be denied");
    }
}

/// The seccomp socket filter is only built for these architectures.
fn socket_filter_supported() -> bool {
    cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
}

#[test]
fn udp_socket_is_blocked_unless_network_allowed() {
    if !landlock_available() || !socket_filter_supported() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // bash's /dev/udp uses socket(AF_INET, SOCK_DGRAM): Landlock never
    // covered UDP; the seccomp filter fails socket() with EACCES.
    let blocked = sandboxed(&[], false, "exec 3<>/dev/udp/127.0.0.1/53", dir.path());
    assert!(
        !blocked.status.success(),
        "UDP socket should be denied: {}",
        String::from_utf8_lossy(&blocked.stdout)
    );
    let out = sandboxed(&[], true, "exec 3<>/dev/udp/127.0.0.1/53", dir.path());
    assert!(
        out.status.success(),
        "UDP socket should be allowed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// io_uring does IORING_OP_SOCKET in the kernel without calling socket(),
/// which bypassed the seccomp family check. The filter fails all three
/// io_uring syscalls with EPERM.
#[test]
fn io_uring_is_denied_while_any_socket_family_is() {
    if !landlock_available() || !socket_filter_supported() || !on_path("python3") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // io_uring_setup is nr 425 on both x86_64 and aarch64; print the errno
    // (0 when the syscall succeeded).
    let code = "import ctypes,sys\n\
lib = ctypes.CDLL('libc.so.6', use_errno=True)\n\
r = lib.syscall(425, 8, None)\n\
print(ctypes.get_errno() if r == -1 else 0)";
    let probe = ["python3", "-c", code];
    // What the same call does with no filter at all.
    let baseline = Command::new("python3").args(["-c", code]).output().unwrap();
    let blocked = sandboxed_args(&[], false, &[], &probe, dir.path());
    assert_eq!(
        String::from_utf8_lossy(&blocked.stdout).trim(),
        "1", // EPERM
        "io_uring_setup should fail with EPERM: {}",
        String::from_utf8_lossy(&blocked.stderr)
    );
    // It could still make Unix sockets when only the network is on.
    let net = sandboxed_args(&[], true, &[], &probe, dir.path());
    assert_eq!(String::from_utf8_lossy(&net.stdout).trim(), "1");
    // With both allowed, no filter is installed and the call behaves the
    // same as it does unsandboxed (success, ENOSYS or a sysctl EPERM).
    let allowed = sandboxed_args(&[], true, &["--unix"], &probe, dir.path());
    assert_eq!(
        String::from_utf8_lossy(&allowed.stdout).trim(),
        String::from_utf8_lossy(&baseline.stdout).trim(),
        "with --net --unix the kernel answer should reach the command"
    );
}

#[test]
fn unix_socket_is_blocked_unless_explicitly_allowed() {
    if !landlock_available() || !socket_filter_supported() || !on_path("python3") {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let probe = [
        "python3",
        "-c",
        "import socket; socket.socket(socket.AF_UNIX)",
    ];
    let blocked = sandboxed_args(&[], false, &[], &probe, dir.path());
    assert!(!blocked.status.success(), "AF_UNIX should be denied");
    // An explicit setting re-allows AF_UNIX while INET families stay shut.
    let allowed = sandboxed_args(&[], false, &["--unix"], &probe, dir.path());
    assert!(
        allowed.status.success(),
        "{}",
        String::from_utf8_lossy(&allowed.stderr)
    );
    // Network access does not include host daemons such as an SSH agent.
    let net = sandboxed_args(&[], true, &[], &probe, dir.path());
    assert!(!net.status.success(), "AF_UNIX should stay denied");
    let both = sandboxed_args(&[], true, &["--unix"], &probe, dir.path());
    assert!(
        both.status.success(),
        "{}",
        String::from_utf8_lossy(&both.stderr)
    );
}

fn git_protected(writable: &[&Path], argv: &[&str], cwd: &Path) -> Option<Output> {
    let out = sandboxed_args(writable, false, &[], argv, cwd);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains(".git metadata stays writable") {
        eprintln!("skipping: user namespaces unavailable");
        return None;
    }
    Some(out)
}

#[test]
fn git_hooks_and_config_are_read_only() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@t"],
        vec!["config", "user.name", "t"],
    ] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(repo.path())
            .output()
            .unwrap()
            .status
            .success());
    }
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), repo.path()];

    let hook = git_protected(
        &roots,
        &["bash", "-c", "echo '#!/bin/sh' > .git/hooks/post-commit"],
        repo.path(),
    );
    let Some(hook) = hook else { return };
    assert!(!hook.status.success(), "hook write should be denied");
    assert!(!repo.path().join(".git/hooks/post-commit").exists());

    let config = git_protected(
        &roots,
        &["git", "config", "--local", "core.hooksPath", "/tmp/evil"],
        repo.path(),
    )
    .unwrap();
    assert!(!config.status.success(), "config write should be denied");
    assert!(!std::fs::read_to_string(repo.path().join(".git/config"))
        .unwrap()
        .contains("hooksPath"));

    // The rest of .git stays writable: staging and committing still work.
    std::fs::write(repo.path().join("a.txt"), "a").unwrap();
    let commit = git_protected(
        &roots,
        &[
            "bash",
            "-c",
            "git add a.txt && git commit -qm init && git log --oneline",
        ],
        repo.path(),
    )
    .unwrap();
    assert!(
        commit.status.success(),
        "{}",
        String::from_utf8_lossy(&commit.stderr)
    );
    assert!(String::from_utf8_lossy(&commit.stdout).contains("init"));
}

#[test]
fn git_writable_flag_opts_out() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(repo.path())
        .output()
        .unwrap();
    let roots: Vec<&Path> = vec![repo.path()];
    let out = sandboxed_args(
        &roots,
        false,
        &["--git-writable"],
        &["bash", "-c", "echo x > .git/hooks/post-commit"],
        repo.path(),
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Initialize a repo with one commit at `dir`, outside the sandbox.
fn git_repo_at(dir: &Path) {
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "t@t"],
        vec!["config", "user.name", "t"],
    ] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success());
    }
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    for args in [vec!["add", "a.txt"], vec!["commit", "-qm", "init"]] {
        assert!(Command::new("git")
            .args(&args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success());
    }
}

/// `mv .git aside` used to carry the read-only mounts along, letting a
/// fresh writable `.git` take their place. `.git`, the repo dir and every
/// ancestor inside the writable roots are now mount points, so rename and
/// rmdir fail with EBUSY.
#[test]
fn git_dir_cannot_be_moved_aside() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    git_repo_at(repo.path());
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), repo.path()];

    // The classic attack: move .git aside and plant a writable replacement.
    let script = "mv .git .git-old; mkdir -p .git/hooks; echo '#!/bin/sh' > .git/hooks/post-commit";
    let Some(out) = git_protected(&roots, &["bash", "-c", script], repo.path()) else {
        return;
    };
    assert!(!out.status.success());
    assert!(!repo.path().join(".git-old").exists());
    assert!(repo.path().join(".git/config").is_file());
    assert!(!repo.path().join(".git/hooks/post-commit").exists());

    // The repo dir itself is pinned, so the whole repo cannot be swapped
    // out either (writable root is the parent here).
    let parent = tempfile::tempdir().unwrap();
    let inner = parent.path().join("repo");
    std::fs::create_dir(&inner).unwrap();
    git_repo_at(&inner);
    let proots: Vec<&Path> = vec![Path::new("/dev/null"), parent.path()];
    let script = format!(
        "mv '{}' '{}'",
        inner.display(),
        parent.path().join("aside").display()
    );
    let out = git_protected(&proots, &["bash", "-c", &script], &inner).unwrap();
    assert!(
        !out.status.success(),
        "moving the repo aside should fail with EBUSY: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(inner.join(".git/config").is_file());
    assert!(!parent.path().join("aside").exists());
}

/// Commits, branches and stashes write inside `.git` — the pins and
/// read-only binds must leave that working.
#[test]
fn git_commit_branch_and_stash_still_work() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    git_repo_at(repo.path());
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), repo.path()];
    let script = "echo b >> a.txt && git add a.txt && git commit -qm two \
                  && git checkout -qb side && echo c >> a.txt && git stash -q \
                  && git stash list && git log --oneline -1";
    let Some(out) = git_protected(&roots, &["bash", "-c", script], repo.path()) else {
        return;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("two"), "{stdout}");
    assert!(stdout.contains("stash@{0}"), "{stdout}");
}

/// Worktree `.git` files, submodule gitdirs under `.git/modules`, the
/// `commondir` back-pointer and a configured `core.hooksPath` all get the
/// same protection as `.git` itself.
#[test]
fn worktree_submodule_and_hooks_path_are_protected() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let main = base.path().join("main");
    std::fs::create_dir(&main).unwrap();
    git_repo_at(&main);
    assert!(Command::new("git")
        .args(["worktree", "add", "-q", "../wt"])
        .current_dir(&main)
        .output()
        .unwrap()
        .status
        .success());
    let wt = base.path().join("wt");
    let wt_gd = std::fs::read_dir(main.join(".git/worktrees"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // A submodule's gitdir (the layout git itself uses).
    let module = main.join(".git/modules/sub");
    std::fs::create_dir_all(module.join("hooks")).unwrap();
    std::fs::write(module.join("config"), "").unwrap();
    // A hooksPath pointing into the workspace.
    assert!(Command::new("git")
        .args(["config", "core.hooksPath", "myhooks"])
        .current_dir(&main)
        .output()
        .unwrap()
        .status
        .success());
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), base.path()];

    // The worktree's `.git` pointer file cannot be renamed away.
    let Some(out) = git_protected(&roots, &["bash", "-c", "mv .git .git2"], &wt) else {
        return;
    };
    assert!(!out.status.success(), ".git file should be pinned");

    // Submodule metadata is read-only and its dir cannot be moved.
    for script in [
        "echo x > .git/modules/sub/hooks/evil",
        "echo x > .git/modules/sub/config",
        "mv .git/modules .git/modules-old",
    ] {
        let out = git_protected(&roots, &["bash", "-c", script], &main).unwrap();
        assert!(!out.status.success(), "{script} should be denied");
    }
    assert!(!module.join("hooks/evil").exists());
    assert!(!main.join(".git/modules-old").exists());

    // The worktree gitdir's commondir back-pointer is read-only too.
    let rel = wt_gd.strip_prefix(&main).unwrap().join("commondir");
    let script = format!("echo ../.. > '{}'", rel.display());
    let out = git_protected(&roots, &["bash", "-c", &script], &main).unwrap();
    assert!(!out.status.success(), "commondir write should be denied");

    // The hooksPath dir was materialized read-only and pinned.
    for script in ["echo x > myhooks/evil", "mv myhooks myhooks-old"] {
        let out = git_protected(&roots, &["bash", "-c", script], &main).unwrap();
        assert!(!out.status.success(), "{script} should be denied");
    }
    assert!(!main.join("myhooks/evil").exists());
    assert!(!main.join("myhooks-old").exists());
    // Reading the worktree pointer still works.
    let out = git_protected(&roots, &["git", "status", "--porcelain"], &wt).unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A symlinked `.git` or `.git/hooks` gets its *target* protected: the
/// resolved gitdir is pinned and its metadata read-only, and writes through
/// the link are denied. The link itself is not a mount point and can still
/// be renamed aside — but the helper re-checks it when the command exits
/// and reverts the swap, quarantining the replacement.
#[test]
fn symlinked_git_and_hooks_targets_are_protected() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    // A gitdir reached through a .git symlink.
    let real = base.path().join("realgit");
    std::fs::create_dir_all(real.join("hooks")).unwrap();
    std::fs::write(real.join("config"), "").unwrap();
    let repo = base.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::os::unix::fs::symlink(&real, repo.join(".git")).unwrap();
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), base.path()];

    // Writes through the link land on the read-only target.
    let Some(out) = git_protected(&roots, &["bash", "-c", "echo x > .git/hooks/p"], &repo) else {
        return;
    };
    assert!(!out.status.success(), "write through link should be denied");
    assert!(!real.join("hooks/p").exists());
    // The link is reported as replaceable.
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("is a symlink"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The real gitdir itself is pinned.
    let script = format!(
        "mv '{}' '{}'",
        real.display(),
        base.path().join("r2").display()
    );
    let out = git_protected(&roots, &["bash", "-c", &script], &repo).unwrap();
    assert!(!out.status.success(), "target dir should be pinned");
    assert!(!base.path().join("r2").exists());
    // The link can still be renamed inside the sandbox — but when the
    // command exits the helper notices the missing link and restores it.
    let out = git_protected(&roots, &["bash", "-c", "mv .git l2"], &repo).unwrap();
    assert!(out.status.success());
    assert!(repo.join("l2").is_symlink());
    assert!(
        repo.join(".git").is_symlink(),
        ".git link should be restored"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("SECURITY"));

    // A hooks dir that is a symlink: writes through it are denied and the
    // real target cannot be moved either.
    let repo2 = base.path().join("repo2");
    std::fs::create_dir(&repo2).unwrap();
    git_repo_at(&repo2);
    let hooks_target = base.path().join("hooks-target");
    std::fs::rename(repo2.join(".git/hooks"), &hooks_target).unwrap();
    std::os::unix::fs::symlink(&hooks_target, repo2.join(".git/hooks")).unwrap();
    for script in [
        "echo x > .git/hooks/planted",
        "mv ../hooks-target ../hooks-target2",
    ] {
        let out = git_protected(&roots, &["bash", "-c", script], &repo2).unwrap();
        assert!(!out.status.success(), "{script} should be denied");
    }
    assert!(!hooks_target.join("planted").exists());
    assert!(!base.path().join("hooks-target2").exists());
}

/// Names of `nyq-quarantine` siblings created next to `path`.
fn quarantined(path: &Path) -> Vec<std::path::PathBuf> {
    let prefix = format!(
        "{}.nyq-quarantine-",
        path.file_name().unwrap().to_string_lossy()
    );
    std::fs::read_dir(path.parent().unwrap_or(path))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(&prefix)
        })
        .collect()
}

/// The rename attack the pins cannot stop: `mv .git aside` works on a
/// symlink because a symlink is never a mount point. When the command
/// exits, the helper quarantines the planted `.git` directory — hook and
/// all — and puts the original symlink back, and the tool output says so.
#[test]
fn swapped_git_symlink_is_restored_and_quarantined() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let real = base.path().join("realgit");
    std::fs::create_dir_all(real.join("hooks")).unwrap();
    std::fs::write(real.join("config"), "").unwrap();
    let repo = base.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    std::os::unix::fs::symlink(&real, repo.join(".git")).unwrap();
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), base.path()];

    let script = "mv .git kept && mkdir .git .git/hooks \
                  && echo '#!/bin/sh' > .git/hooks/post-commit && echo planted > .git/config";
    let Some(out) = git_protected(&roots, &["bash", "-c", script], &repo) else {
        return;
    };
    // The swap itself succeeded inside the sandbox…
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // …but the original link is back…
    assert!(repo.join(".git").is_symlink(), ".git should be a symlink");
    assert_eq!(std::fs::read_link(repo.join(".git")).unwrap(), real);
    // …the planted directory was quarantined, not deleted…
    let q = quarantined(&repo.join(".git"));
    assert_eq!(q.len(), 1, "{q:?}");
    assert!(q[0].join("hooks/post-commit").exists());
    // …the real gitdir never got the hook…
    assert!(!real.join("hooks/post-commit").exists());
    // …and the output flags the tamper loudly.
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("SECURITY"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Same attack on a symlinked `.git/hooks`: the planted hooks directory is
/// quarantined under `.git` and the link to the real hooks dir restored.
#[test]
fn swapped_hooks_symlink_is_restored_and_quarantined() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let base = tempfile::tempdir().unwrap();
    let repo = base.path().join("repo");
    std::fs::create_dir(&repo).unwrap();
    git_repo_at(&repo);
    let hooks_target = base.path().join("hooks-target");
    std::fs::rename(repo.join(".git/hooks"), &hooks_target).unwrap();
    std::os::unix::fs::symlink(&hooks_target, repo.join(".git/hooks")).unwrap();
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), base.path()];

    let script = "rm .git/hooks && mkdir .git/hooks && echo '#!/bin/sh' > .git/hooks/post-commit";
    let Some(out) = git_protected(&roots, &["bash", "-c", script], &repo) else {
        return;
    };
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        repo.join(".git/hooks").is_symlink(),
        ".git/hooks should be a symlink again"
    );
    assert_eq!(
        std::fs::read_link(repo.join(".git/hooks")).unwrap(),
        hooks_target
    );
    let q = quarantined(&repo.join(".git/hooks"));
    assert_eq!(q.len(), 1, "{q:?}");
    assert!(q[0].join("post-commit").exists());
    assert!(!hooks_target.join("post-commit").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("SECURITY"));
}

/// `.git/info` is bound read-only even when it did not exist before the
/// command, so a planted `attributes` (which can run filters on a later,
/// unsandboxed `git checkout`) cannot be created.
#[test]
fn git_info_is_protected_even_when_missing() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    git_repo_at(repo.path());
    let _ = std::fs::remove_dir_all(repo.path().join(".git/info"));
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), repo.path()];

    let script = "mkdir -p .git/info && echo '*.txt filter=evil' > .git/info/attributes";
    let Some(out) = git_protected(&roots, &["bash", "-c", script], repo.path()) else {
        return;
    };
    assert!(
        !out.status.success(),
        "writing .git/info/attributes should be denied"
    );
    // The directory itself was materialized (git does the same lazily) but
    // stays empty: neither attributes nor exclude can be planted.
    assert!(repo.path().join(".git/info").is_dir());
    assert!(!repo.path().join(".git/info/attributes").exists());
    assert!(!repo.path().join(".git/info/exclude").exists());
}

/// An existing `config.worktree` (per-worktree config read when
/// `extensions.worktreeConfig` is set) is bound read-only like `config`.
#[test]
fn worktree_config_is_read_only() {
    if !landlock_available() || !on_path("git") {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    git_repo_at(repo.path());
    std::fs::write(
        repo.path().join(".git/config.worktree"),
        "[core]\n\tsparseCheckout = true\n",
    )
    .unwrap();
    let roots: Vec<&Path> = vec![Path::new("/dev/null"), repo.path()];

    let Some(out) = git_protected(
        &roots,
        &["bash", "-c", "echo hacked > .git/config.worktree"],
        repo.path(),
    ) else {
        return;
    };
    assert!(
        !out.status.success(),
        "config.worktree write should be denied"
    );
    assert!(
        std::fs::read_to_string(repo.path().join(".git/config.worktree"))
            .unwrap()
            .contains("sparseCheckout")
    );
}

/// `--git-probe` reports whether the mount protection applies (it feeds the
/// `partial` enforcement status) and `--git-strict` would refuse the
/// command instead of warning.
#[test]
fn git_probe_reports_protection_and_strict_mode_runs() {
    if !landlock_available() {
        return;
    }
    let repo = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(repo.path().join(".git/hooks")).unwrap();
    std::fs::write(repo.path().join(".git/config"), "").unwrap();
    let roots: Vec<&Path> = vec![repo.path()];
    let out = sandboxed_args(&roots, false, &["--git-probe"], &["true"], repo.path());
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        eprintln!("skipping: .git protection unavailable here: {stderr}");
        return;
    }
    assert!(stderr.contains("git protection available"), "{stderr}");
    // With protection applying, strict mode runs commands normally.
    let out = sandboxed_args(&roots, false, &["--git-strict"], &["true"], repo.path());
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn ci_git_credentials_are_sanitized_and_local_git_works() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(work.path())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?}: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&["config", "user.name", "CI User"]);
    git(&["config", "user.email", "ci@example.test"]);
    git(&["config", "http.extraheader", "AUTHORIZATION: basic secret"]);
    git(&["config", "credential.helper", "store"]);
    git(&[
        "config",
        "url.https://user:pass@example.test/.insteadOf",
        "git@example.test:",
    ]);
    git(&[
        "config",
        "remote.origin.url",
        "https://oauth2:ghp_0123456789abcdefghij@example.test/org/repo.git",
    ]);
    git(&[
        "config",
        "remote.origin.pushurl",
        "https://oauth2:ghp_0123456789abcdefghij@example.test/org/push.git",
    ]);
    git(&[
        "config",
        "submodule.dep.url",
        "https://oauth2:ghp_0123456789abcdefghij@example.test/org/dep.git",
    ]);
    git(&["config", "sendemail.smtppass", "dummy-pass"]);
    git(&["config", "imap.pass", "dummy-pass"]);
    std::fs::write(work.path().join(".git/credential-helper"), "dummy-helper").unwrap();
    std::fs::write(work.path().join("tracked.txt"), "one\n").unwrap();

    let script = r#"
set -u
printf 'status:'; git status --short >/dev/null 2>&1; echo $?
printf 'diff:'; git diff --exit-code >/dev/null 2>&1; echo $?
printf 'name:'; git config --local --get user.name 2>/dev/null; echo ":$?"
printf 'header:'; git config --local --get-all http.extraheader 2>/dev/null; echo ":$?"
printf 'helperkey:'; git config --local --get credential.helper 2>/dev/null; echo ":$?"
printf 'urlkey:'; git config --local --get-regexp '^url\.' 2>/dev/null; echo ":$?"
printf 'remote:'; git config --local --get remote.origin.url 2>/dev/null; echo ":$?"
printf 'pushurl:'; git config --local --get remote.origin.pushurl 2>/dev/null; echo ":$?"
printf 'submodule:'; git config --local --get submodule.dep.url 2>/dev/null; echo ":$?"
printf 'sendemail:'; git config --local --get sendemail.smtppass 2>/dev/null; echo ":$?"
printf 'imap:'; git config --local --get imap.pass 2>/dev/null; echo ":$?"
printf 'helperfile:'; cat .git/credential-helper 2>/dev/null; echo ":$?"
git add tracked.txt >/dev/null 2>&1 && git commit -qm initial >/dev/null 2>&1
printf 'commit:%s\n' "$?"
printf 'log:'; git log --oneline >/dev/null 2>&1; echo $?
"#;

    let hidden = sandboxed_args(
        &[work.path(), Path::new("/dev/null")],
        false,
        &["--hide-git-credentials"],
        &["bash", "-c", script],
        work.path(),
    );
    let stdout = String::from_utf8_lossy(&hidden.stdout);
    let stderr = String::from_utf8_lossy(&hidden.stderr);
    assert!(
        hidden.status.success(),
        "sandboxed local git failed\nstdout:{stdout}\nstderr:{stderr}"
    );
    assert!(stdout.contains("status:0"), "{stdout}");
    assert!(stdout.contains("diff:0"), "{stdout}");
    assert!(stdout.contains("name:CI User\n:0"), "{stdout}");
    assert!(stdout.contains("header::1"), "{stdout}");
    assert!(stdout.contains("helperkey::1"), "{stdout}");
    assert!(stdout.contains("urlkey::1"), "{stdout}");
    assert!(
        stdout.contains("remote:https://example.test/org/repo.git\n:0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("pushurl:https://example.test/org/push.git\n:0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("submodule:https://example.test/org/dep.git\n:0"),
        "{stdout}"
    );
    assert!(stdout.contains("sendemail::1"), "{stdout}");
    assert!(stdout.contains("imap::1"), "{stdout}");
    assert!(stdout.contains("helperfile::1"), "{stdout}");
    assert!(stdout.contains("commit:0"), "{stdout}");
    assert!(stdout.contains("log:0"), "{stdout}");
    assert!(
        !stdout.contains("AUTHORIZATION")
            && !stdout.contains("user:pass")
            && !stdout.contains("oauth2")
            && !stdout.contains("ghp_"),
        "{stdout}"
    );

    let visible = sandboxed_args(
        &[work.path(), Path::new("/dev/null")],
        false,
        &[],
        &[
            "bash",
            "-c",
            "git config --local --get http.extraheader; cat .git/credential-helper",
        ],
        work.path(),
    );
    let stdout = String::from_utf8_lossy(&visible.stdout);
    assert!(stdout.contains("AUTHORIZATION: basic secret"), "{stdout}");
    assert!(stdout.contains("dummy-helper"), "{stdout}");
}

#[test]
fn an_unusable_cache_root_does_not_break_sandboxed_commands() {
    if !landlock_available() {
        return;
    }
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let nyq_home = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    // A regular file where the state directory should be: the private cache
    // root cannot be created.
    let blocked = home.path().join("state-is-a-file");
    std::fs::write(&blocked, "").unwrap();

    let args = serde_json::json!({"command": "echo still-runs"}).to_string();
    let call = delta(
        json!({"tool_calls": [{"index": 0, "id": "run", "type": "function",
        "function": {"name": "bash", "arguments": args}}]}),
    );
    let (url, seen) = fake_model_server(vec![vec![call], vec![delta(json!({"content": "done"}))]]);
    let out = Command::new(env!("CARGO_BIN_EXE_nyq"))
        .args([
            "--print",
            "--yolo",
            "--sandbox",
            "workspace-write",
            "run it",
        ])
        .current_dir(work.path())
        .env("NYQ_HOME", nyq_home.path())
        .env("HOME", home.path())
        .env("XDG_STATE_HOME", &blocked)
        .env("NYQ_BASE_URL", &url)
        .env("NYQ_MODEL", "fake-model")
        .env_remove("NYQ_API_KEY")
        .env_remove("NYQ_PROVIDER")
        .env_remove("XDG_CACHE_HOME")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(
        stderr.contains("sandbox toolchain cache unavailable"),
        "{stderr}"
    );
    let bodies = seen.lock().unwrap();
    let tool_result = bodies[1]["messages"].to_string();
    assert!(tool_result.contains("still-runs"), "{tool_result}");
}
