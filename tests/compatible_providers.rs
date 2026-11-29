//! Saved compatible providers through the real CLI, using local endpoints.
//! They are configuration (providers.json, /setup → Connections), not a
//! login: `nyq login` is for nyq Pro only.

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::thread;

use serde_json::{json, Value};

fn endpoint(status: u16) -> (String, thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let task = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut request = String::new();
        loop {
            let mut line = String::new();
            assert!(reader.read_line(&mut line).unwrap() > 0);
            request.push_str(&line);
            if line == "\r\n" {
                break;
            }
        }
        let body = if status == 200 {
            json!({"data":[{"id":"test-model"}]}).to_string()
        } else {
            // A gateway echoing a credential must not expose it in diagnostics.
            json!({"error":"rejected secret-test-key"}).to_string()
        };
        write!(stream, "HTTP/1.1 {status} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        request
    });
    (url, task)
}

fn cli(home: &std::path::Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_nyq"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("NYQ_HOME", home)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn success(out: &Output) {
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!String::from_utf8_lossy(&out.stdout).contains("secret-test-key"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("secret-test-key"));
}

fn save_providers(home: &std::path::Path, definitions: &Value) {
    std::fs::write(
        home.join("providers.json"),
        serde_json::to_vec_pretty(definitions).unwrap(),
    )
    .unwrap();
}

#[test]
fn saved_providers_list_models_and_become_the_default() {
    let home = tempfile::tempdir().unwrap();
    let (openai_url, openai_task) = endpoint(200);
    let (anthropic_url, anthropic_task) = endpoint(200);
    save_providers(
        home.path(),
        &json!([
            {"id":"my-openai","protocol":"openai","base_url":openai_url,"api_key":"secret-test-key","model":"configured-model"},
            {"id":"my-anthropic","protocol":"anthropic","base_url":anthropic_url,"api_key":"secret-test-key","model":"configured-model"},
        ]),
    );
    let out = cli(home.path(), &["models", "--json"], "");
    success(&out);
    let listed = String::from_utf8_lossy(&out.stdout);
    assert!(
        listed.contains("my-openai") && listed.contains("my-anthropic"),
        "{listed}"
    );
    for (task, authorization) in [
        (openai_task, "authorization: bearer secret-test-key"),
        (anthropic_task, "x-api-key: secret-test-key"),
    ] {
        let request = task.join().unwrap().to_ascii_lowercase();
        assert!(request.starts_with("get /v1/models "), "{request}");
        assert!(request.contains(authorization), "{request}");
    }
    for id in ["my-openai", "my-anthropic"] {
        success(&cli(home.path(), &["provider", id], ""));
        let last: Value =
            serde_json::from_slice(&std::fs::read(home.path().join("last-model.json")).unwrap())
                .unwrap();
        assert_eq!(last["provider"], id);
        assert_eq!(last["model"], "configured-model");
    }
}

#[test]
fn compatible_providers_have_no_login() {
    let home = tempfile::tempdir().unwrap();
    save_providers(
        home.path(),
        &json!([{"id":"my-openai","protocol":"openai","base_url":"http://127.0.0.1:1/v1","api_key":"secret-test-key","model":"m"}]),
    );
    let before = std::fs::read(home.path().join("providers.json")).unwrap();
    for args in [
        &["login", "custom"][..],
        &["login", "my-openai"],
        &["logout", "my-openai"],
    ] {
        let out = cli(home.path(), args, "1\nnew-id\nhttp://127.0.0.1:1/v1\n");
        assert!(!out.status.success(), "{args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("only nyq Pro sign-in is supported"),
            "{stderr}"
        );
        assert!(!stderr.contains("secret-test-key"));
    }
    assert_eq!(
        std::fs::read(home.path().join("providers.json")).unwrap(),
        before
    );
    // `nyq logout` cleans up sign-ins, not configuration.
    success(&cli(home.path(), &["logout"], ""));
    assert_eq!(
        std::fs::read(home.path().join("providers.json")).unwrap(),
        before
    );
}
