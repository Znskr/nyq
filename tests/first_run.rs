//! First-run and upgrade journeys against the real binary.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

use serde_json::{json, Value};

/// Serve one canned OpenAI-compatible SSE reply per request.
fn fake_openai(replies: Vec<Vec<Value>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    thread::spawn(move || {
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
            let mut out = String::from(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n",
            );
            for chunk in chunks {
                out.push_str(&format!("data: {chunk}\n\n"));
            }
            out.push_str("data: [DONE]\n\n");
            stream.write_all(out.as_bytes()).unwrap();
        }
    });
    url
}

/// Serve one JSON error response to a single request.
fn fake_error(status: u16, body: Value) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let body = body.to_string();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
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
        let mut discarded = vec![0; len];
        reader.read_exact(&mut discarded).unwrap();
        let out = format!(
            "HTTP/1.1 {status} ERROR\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(out.as_bytes()).unwrap();
    });
    url
}

fn answer(text: &str) -> Vec<Value> {
    vec![
        json!({"choices": [{"index": 0, "delta": {"content": text}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}),
    ]
}

fn nyq(work: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_nyq"));
    cmd.current_dir(work)
        .env("NYQ_HOME", home)
        .env("HOME", home)
        .env("NO_COLOR", "1")
        .env_remove("NYQ_PROVIDER")
        .env_remove("NYQ_BASE_URL")
        .env_remove("NYQ_MODEL")
        .env_remove("NYQ_API_KEY")
        .env_remove("ZALTHAR_API_KEY")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN")
        .env_remove("DEEPSEEK_API_KEY")
        .env_remove("OPENCODE_API_KEY")
        .env_remove("XAI_API_KEY");
    cmd
}

/// Serve one whoami reply with the given nyq Pro plan status.
fn fake_whoami(status: &str) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let body = json!({
        "org_id": "org_1",
        "org_name": "Acme",
        "key_id": "key_1",
        "scopes": ["inference", "read"],
        "plan": {
            "code": "nyq-pro",
            "name": "nyq Pro",
            "status": status,
            "windows": [{
                "name": "5h",
                "used_requests": 12,
                "limit_requests": 600,
                "used_tokens": 1234,
                "limit_tokens": 4000000,
                "resets_at": "2026-11-24T18:30:00Z"
            }]
        }
    })
    .to_string();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let out = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        stream.write_all(out.as_bytes()).unwrap();
    });
    url
}

fn run_input(cmd: &mut Command, input: &[u8]) -> (Output, String, String) {
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out, stdout, stderr)
}

fn run(cmd: &mut Command) -> (Output, String, String) {
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    (out, stdout, stderr)
}

#[test]
fn resuming_a_removed_provider_session_falls_back_without_an_error() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let url = fake_openai(vec![answer("continued")]);
    std::fs::write(
        home.path().join("auth.json"),
        serde_json::to_vec_pretty(&json!({"zalthar": {
            "type": "api",
            "key": "zk-test",
            "base_url": url,
            "default_model": "nyq-pro/deepseek-flash"
        }}))
        .unwrap(),
    )
    .unwrap();
    let sessions = home.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    let id = "oldsession";
    let header = json!({"type":"session","version":1,"id":id,
        "created":"2025-01-01T00:00:00Z","cwd":work.path(),"model":"gpt-old"});
    let user = json!({"type":"user","text":"hello"});
    let prefs = json!({"type":"prefs","provider":"codex","model":"gpt-old","fast":false});
    std::fs::write(
        sessions.join(format!("{id}.jsonl")),
        format!("{header}\n{user}\n{prefs}\n"),
    )
    .unwrap();

    let (out, stdout, stderr) = run(nyq(work.path(), home.path())
        .env("NYQ_ZALTHAR_BASE_URL", &url)
        .args(["-p", "-r", id, "continue"]));
    assert!(out.status.success(), "stderr: {stderr}\nstdout: {stdout}");
    assert_eq!(stdout.trim(), "continued");
    assert!(
        stderr.contains(
            "Saved session model (ChatGPT/Codex) is no longer available; using zalthar · nyq-pro/deepseek-flash."
        ),
        "{stderr}"
    );
    assert!(stderr.contains("Resumed oldsession"), "{stderr}");
    assert!(!stderr.contains("error:"), "{stderr}");
}

#[test]
fn removed_provider_env_error_names_the_repair() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _stdout, stderr) = run(nyq(work.path(), home.path())
        .env("NYQ_PROVIDER", "codex")
        .args(["-p", "hello"]));
    assert!(!out.status.success());
    assert!(
        stderr.contains("unknown provider `codex` in NYQ_PROVIDER")
            && stderr.contains("ChatGPT (codex) and Grok sign-ins were removed")
            && stderr.contains("Unset NYQ_PROVIDER or set it to a supported provider"),
        "{stderr}"
    );
    assert!(!stderr.contains("/model"), "{stderr}");
}

#[test]
fn fresh_setup_guidance_names_the_cli_setup_command() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _stdout, stderr) = run(nyq(work.path(), home.path()).args(["-p", "hello"]));
    assert!(!out.status.success());
    assert!(stderr.contains("no model configured"), "{stderr}");
    assert!(stderr.contains("run `nyq login`"), "{stderr}");
    assert!(
        stderr.contains("`nyq setup` → Connections → Add compatible provider"),
        "{stderr}"
    );
}

#[test]
fn pasted_key_login_warns_when_the_plan_is_inactive() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = fake_whoami("inactive");
    let (out, stdout, _stderr) = run_input(
        nyq(work.path(), home.path())
            .env("NYQ_ZALTHAR_API_URL", &api)
            .env("NYQ_ZALTHAR_APP_URL", &api)
            .args(["login", "--api-key"]),
        b"zk-test\n",
    );
    assert!(out.status.success(), "stdout: {stdout}");
    let billing = format!("manage or renew it at {api}/billing");
    assert!(
        stdout.contains("plan: nyq Pro (inactive)") && stdout.contains(&billing),
        "{stdout}"
    );
}

#[test]
fn standalone_reports_use_stdout() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    for (args, needle) in [
        (vec!["usage"], "Usage by provider:"),
        (vec!["status"], "provider:"),
        (vec!["models"], "No models found"),
    ] {
        let (out, stdout, _stderr) = run(nyq(work.path(), home.path())
            .env("OLLAMA_HOST", "127.0.0.1:9")
            .args(&args));
        assert!(out.status.success(), "{args:?}: {stdout}");
        assert!(stdout.contains(needle), "{args:?} stdout: {stdout}");
    }
    let (out, stdout, stderr) = run(nyq(work.path(), home.path()).args(["doctor"]));
    assert!(!out.status.success());
    assert!(stdout.contains("model configuration:"), "stdout: {stdout}");
    assert!(
        stderr.contains("doctor found failing checks"),
        "stderr: {stderr}"
    );
}

#[test]
fn logout_notes_an_environment_key_that_still_applies() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, stdout, _stderr) = run(nyq(work.path(), home.path())
        .env("ZALTHAR_API_KEY", "zk-env-test")
        .args(["logout"]));
    assert!(out.status.success());
    assert!(stdout.contains("No sign-ins stored by nyq."), "{stdout}");
    assert!(
        stdout.contains("ZALTHAR_API_KEY is still set")
            && stdout.contains("unset it to stop using nyq Pro")
            && !stdout.contains("zk-env-test"),
        "{stdout}"
    );
}

#[test]
fn login_other_provider_error_is_short_and_specific() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let (out, _stdout, stderr) = run(nyq(work.path(), home.path()).args(["login", "anthropic"]));
    assert!(!out.status.success());
    assert!(
        stderr.contains("`anthropic` has no sign-in: set ANTHROPIC_API_KEY"),
        "{stderr}"
    );
    assert!(!stderr.contains("DEEPSEEK_API_KEY"), "{stderr}");
    assert!(stderr.len() < 220, "len {}: {stderr}", stderr.len());
}

#[test]
fn credits_show_the_live_plan_and_usage_windows() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let api = fake_whoami("active");
    let (out, stdout, stderr) = run(nyq(work.path(), home.path())
        .env("NYQ_ZALTHAR_API_URL", &api)
        .env("ZALTHAR_API_KEY", "zk-env-test")
        .args(["credits"]));
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("Acme (org_1)"), "{stdout}");
    assert!(stdout.contains("plan: nyq Pro (active)"), "{stdout}");
    assert!(stdout.contains("5h: 12/600 requests"), "{stdout}");
    assert!(!stdout.contains("zk-env-test"), "{stdout}");

    let api = fake_whoami("active");
    let (out, stdout, _stderr) = run(nyq(work.path(), home.path())
        .env("NYQ_ZALTHAR_API_URL", &api)
        .env("ZALTHAR_API_KEY", "zk-env-test")
        .args(["credits", "--json"]));
    assert!(out.status.success());
    let json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(json["org_name"], "Acme");
    assert_eq!(json["plan"]["status"], "active");
    assert!(!stdout.contains("zk-env-test"), "{stdout}");

    let (out, _stdout, stderr) = run(nyq(work.path(), home.path()).args(["credits"]));
    assert!(!out.status.success());
    assert!(
        stderr.contains("no nyq Pro sign-in") && stderr.contains("run `nyq login`"),
        "{stderr}"
    );
}

#[test]
fn inactive_subscription_gateway_error_points_to_billing() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let url = fake_error(
        403,
        json!({"error": {"code": "subscription_inactive", "message": "subscription inactive"}}),
    );
    let api = url.strip_suffix("/v1").unwrap().to_string();
    std::fs::write(
        home.path().join("auth.json"),
        serde_json::to_vec_pretty(&json!({"zalthar": {
            "type": "api",
            "key": "zk-test",
            "base_url": url,
            "default_model": "nyq-pro/deepseek-flash"
        }}))
        .unwrap(),
    )
    .unwrap();
    let (out, _stdout, stderr) = run(nyq(work.path(), home.path())
        .env("NYQ_ZALTHAR_BASE_URL", &url)
        .env("NYQ_ZALTHAR_API_URL", &api)
        .env("NYQ_ZALTHAR_APP_URL", &api)
        .args(["-p", "hello"]));
    assert!(!out.status.success());
    assert!(
        stderr.contains("subscription_inactive: subscription inactive")
            && stderr.contains(&format!("manage or renew nyq Pro at {api}/billing")),
        "{stderr}"
    );
}

#[test]
fn models_warns_when_nyq_pro_catalog_falls_back_offline() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let down = format!("http://{}/v1", listener.local_addr().unwrap());
    drop(listener);
    std::fs::write(
        home.path().join("auth.json"),
        serde_json::to_vec_pretty(&json!({"zalthar": {
            "type": "api",
            "key": "zk-test",
            "base_url": down,
            "default_model": "nyq-pro/deepseek-flash"
        }}))
        .unwrap(),
    )
    .unwrap();
    let api = down.strip_suffix("/v1").unwrap().to_string();
    let (out, stdout, stderr) = run(nyq(work.path(), home.path())
        .env("OLLAMA_HOST", "127.0.0.1:9")
        .env("NYQ_ZALTHAR_API_URL", &api)
        .args(["models"]));
    assert!(out.status.success(), "stderr: {stderr}");
    assert!(stdout.contains("nyq-pro/deepseek-flash"), "{stdout}");
    assert!(
        stderr.contains(
            "zalthar: could not load the live model catalog; showing the configured model only"
        ),
        "{stderr}"
    );
    assert!(!stderr.contains("zk-test"), "{stderr}");
}

#[test]
fn opening_an_unreadable_old_session_names_recover() {
    let work = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let sessions = home.path().join("sessions");
    std::fs::create_dir(&sessions).unwrap();
    std::fs::write(
        sessions.join("oldbroken.jsonl"),
        "{\"type\":\"user\",\"text\":\"old format\"}\n",
    )
    .unwrap();
    let (out, _stdout, stderr) = run(nyq(work.path(), home.path()).args(["session", "oldbroken"]));
    assert!(!out.status.success());
    assert!(
        stderr.contains("saved session 'oldbroken' is unreadable or uses an older format")
            && stderr.contains("nyq session recover oldbroken"),
        "{stderr}"
    );
}
