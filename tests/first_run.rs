//! First-run and upgrade journeys against the real binary.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};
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
