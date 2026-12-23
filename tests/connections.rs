//! What a saved connection can declare, through the real CLI against a local
//! stub server: protocols, model metadata, efforts, request fields, headers,
//! keys from the environment, timeouts, helper models and changed connections.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};

const KEY: &str = "stub-key-5f2a9c";
const ORG: &str = "stub-org-77d1";

#[derive(Clone, Debug)]
struct Seen {
    /// Request line and headers, lowercased.
    head: String,
    body: Value,
}

struct Stub {
    base: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Stub {
    /// Answer every request with what `reply` writes, one thread each.
    fn new(reply: impl Fn(&Seen, &mut TcpStream) + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let seen: Arc<Mutex<Vec<Seen>>> = Arc::default();
        let (log, reply) = (seen.clone(), Arc::new(reply));
        thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, log, reply) = (stream.unwrap(), log.clone(), reply.clone());
                thread::spawn(move || {
                    let Some(request) = read(&stream) else { return };
                    log.lock().unwrap().push(request.clone());
                    reply(&request, &mut stream);
                });
            }
        });
        Self { base, seen }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The only request, or a failure listing them.
    fn only(&self) -> Seen {
        let seen = self.seen();
        assert_eq!(seen.len(), 1, "{seen:#?}");
        seen[0].clone()
    }
}

fn read(stream: &TcpStream) -> Option<Seen> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let (mut head, mut length) = (String::new(), 0);
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        if line == "\r\n" {
            break;
        }
        let line = line.to_ascii_lowercase();
        if let Some(v) = line.strip_prefix("content-length:") {
            length = v.trim().parse().ok()?;
        }
        head.push_str(&line);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    Some(Seen {
        head,
        body: serde_json::from_slice(&body).unwrap_or(Value::Null),
    })
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status} Stub\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("data: {e}\n\n")).collect()
}

fn chat(text: &str) -> String {
    sse(&[
        json!({"choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 40}}),
    ])
}

fn responses(text: &str) -> String {
    sse(&[
        json!({"type": "response.output_text.delta", "delta": text}),
        json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "content": [{"type": "output_text", "text": text}]}}),
        json!({"type": "response.completed", "response": {"usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
    ])
}

fn messages(text: &str) -> String {
    sse(&[
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}}),
        json!({"type": "message_stop"}),
    ])
}

/// A home with one connection, `work`, and a folder to run in.
struct Setup {
    home: tempfile::TempDir,
    cwd: tempfile::TempDir,
}

impl Setup {
    fn new(base: &str, extra: Value) -> Self {
        let setup = Self {
            home: tempfile::tempdir().unwrap(),
            cwd: tempfile::tempdir().unwrap(),
        };
        setup.connect(base, extra);
        setup
    }

    fn connect(&self, base: &str, extra: Value) {
        let mut d =
            json!({"id": "work", "protocol": "openai", "base_url": base, "model": "main-model"});
        for (k, v) in extra.as_object().unwrap() {
            d[k] = v.clone();
        }
        self.write(&json!([d]));
    }

    fn write(&self, definitions: &Value) {
        std::fs::write(self.home().join("providers.json"), definitions.to_string()).unwrap();
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn run(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let out = Command::new(env!("CARGO_BIN_EXE_nyq"))
            .args(args)
            .current_dir(self.cwd.path())
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.home())
            .env("NYQ_HOME", self.home())
            .env("NO_COLOR", "1")
            .env("NYQ_REQUEST_RETRIES_AFTER_SEND", "0")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let text = both(&out);
        assert!(!text.contains(KEY) && !text.contains(ORG), "{text}");
        out
    }

    fn ask(&self, extra: &[&str], env: &[(&str, &str)]) -> Output {
        let mut args = vec![
            "--print",
            "--yolo",
            "--sandbox",
            "off",
            "--provider",
            "work",
        ];
        args.extend(extra);
        args.push("say hello");
        self.run(&args, env)
    }

    fn sessions(&self) -> Value {
        serde_json::from_slice(&self.run(&["sessions", "--json"], &[]).stdout).unwrap()
    }
}

fn both(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

fn answered(out: &Output, text: &str) {
    assert!(
        out.status.success() && String::from_utf8_lossy(&out.stdout).contains(text),
        "{}",
        both(out)
    );
}

fn failed(out: &Output, expected: &[&str]) {
    let text = both(out);
    assert!(!out.status.success(), "{text}");
    for e in expected {
        assert!(text.contains(e), "missing {e:?} in: {text}");
    }
}

#[test]
fn a_plain_connection_sends_what_it_always_did() {
    let stub = Stub::new(|_, s| respond(s, 200, &chat("hi there")));
    let setup = Setup::new(&stub.base, json!({"api_key": KEY}));
    answered(&setup.ask(&[], &[]), "hi there");
    let seen = stub.only();
    assert!(seen.head.starts_with("post /v1/chat/completions "));
    assert!(seen
        .head
        .contains(&format!("authorization: bearer {KEY}\r\n")));
    let mut fields: Vec<&str> = seen
        .body
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    fields.sort_unstable();
    assert_eq!(
        fields,
        ["messages", "model", "stream", "stream_options", "tools"]
    );
    // An effort from settings still goes out as `reasoning_effort`.
    answered(&setup.ask(&["--set", "effort=high"], &[]), "hi there");
    assert_eq!(stub.seen()[1].body["reasoning_effort"], "high");
}

#[test]
fn a_responses_connection() {
    let stub = Stub::new(|_, s| respond(s, 200, &responses("from responses")));
    let setup = Setup::new(
        &stub.base,
        json!({
            "protocol": "openai-responses",
            "auth": {"type": "bearer", "env": "WORK_CREDENTIAL"},
            "model_metadata": {
                "main-model": {"max_output_tokens": 900, "context_window": 50_000},
                "thinker": {"reasoning_efforts": {"deep": {"reasoning": {"effort": "high"}}}}
            }
        }),
    );
    let env = [("WORK_CREDENTIAL", KEY)];
    answered(&setup.ask(&[], &env), "from responses");
    let seen = stub.only();
    assert!(seen.head.starts_with("post /v1/responses "));
    assert!(seen.head.contains(&format!("authorization: bearer {KEY}")));
    assert_eq!(seen.body["store"], false);
    assert_eq!(seen.body["max_output_tokens"], 900);
    for absent in [
        "include",
        "tool_choice",
        "parallel_tool_calls",
        "reasoning",
        "max_tokens",
    ] {
        assert!(seen.body.get(absent).is_none(), "{absent}");
    }
    // Encrypted reasoning is only asked of a model that declares levels.
    answered(
        &setup.ask(&["--model", "thinker", "--effort", "deep"], &env),
        "from responses",
    );
    let body = &stub.seen()[1].body;
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["reasoning"], json!({"effort": "high"}));
}

#[test]
fn a_responses_reply_cut_at_the_output_limit_continues() {
    let cut = |s: &mut TcpStream| {
        respond(
            s,
            200,
            &sse(&[
                json!({"type": "response.output_text.delta", "delta": "half an ans"}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "status": "incomplete", "content": [{"type": "output_text", "text": "half an ans"}]}}),
                json!({"type": "response.output_item.done", "output_index": 1, "item": {"type": "function_call", "status": "incomplete", "call_id": "c", "name": "bash", "arguments": "{\"comm"}}),
                json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "max_output_tokens"}, "usage": {"input_tokens": 1, "output_tokens": 2}}}),
            ]),
        )
    };
    let stub = Stub::new(move |seen, s| {
        if !seen.body.to_string().contains("[Output limit]") {
            return cut(s);
        }
        respond(
            s,
            200,
            &sse(&[
                json!({"type": "response.output_text.delta", "delta": "wer"}),
                json!({"type": "response.output_item.done", "output_index": 0, "item": {"type": "message", "content": [{"type": "output_text", "text": "wer"}]}}),
                json!({"type": "response.completed", "response": {"usage": {"input_tokens": 1, "output_tokens": 2}}}),
            ]),
        )
    });
    let setup = Setup::new(&stub.base, json!({"protocol": "openai-responses"}));
    let out = setup.ask(&["--json"], &[]);
    answered(&out, "half an answer");
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run["final_output"], "half an answer");
    assert_eq!(run["stop_reason"], "done");
    assert_eq!(run["tool_calls"], json!([]));
    assert!(run["notices"].to_string().contains("output limit"), "{run}");

    // Cut again and again: an error, not a finished answer.
    let stub = Stub::new(move |_, s| cut(s));
    let setup = Setup::new(&stub.base, json!({"protocol": "openai-responses"}));
    let out = setup.ask(&["--json"], &[]);
    assert_eq!(out.status.code(), Some(1));
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run["stop_reason"], "output_limit");
    assert_eq!(stub.seen().len(), 3);

    // The content filter is a refusal, and the request is not sent again.
    let stub = Stub::new(|_, s| {
        respond(
            s,
            200,
            &sse(&[
                json!({"type": "response.incomplete", "response": {"incomplete_details": {"reason": "content_filter"}}}),
            ]),
        )
    });
    let setup = Setup::new(&stub.base, json!({"protocol": "openai-responses"}));
    failed(&setup.ask(&[], &[]), &["content filter", "rephrase"]);
    assert_eq!(stub.seen().len(), 1);
}

#[test]
fn an_anthropic_connection_with_its_key_in_a_header() {
    let stub = Stub::new(|_, s| respond(s, 200, &messages("from messages")));
    let setup = Setup::new(
        &stub.base,
        json!({
            "protocol": "anthropic-messages",
            "auth": {"type": "none"},
            "headers": {"x-api-key": {"env": "K"}, "anthropic-version": {"env": "V"}},
            "tool_choice_mode": "send",
            "model_defaults": {
                "max_output_tokens": 2000,
                "reasoning_efforts": {"high": {"thinking": {"type": "enabled", "budget_tokens": 1024}}}
            }
        }),
    );
    let env = [("K", KEY), ("V", "2099-01-01")];
    answered(&setup.ask(&["--effort", "high"], &env), "from messages");
    let seen = stub.only();
    assert!(seen.head.starts_with("post /v1/messages "));
    assert!(seen.head.contains(&format!("x-api-key: {KEY}\r\n")));
    assert!(!seen.head.contains("authorization:"));
    assert!(
        seen.head.contains("anthropic-version: 2099-01-01\r\n")
            && !seen.head.contains("2023-06-01"),
        "{}",
        seen.head
    );
    assert_eq!(seen.body["max_tokens"], 2000);
    assert_eq!(seen.body["thinking"]["budget_tokens"], 1024);
    assert_eq!(seen.body["tool_choice"], json!({"type": "auto"}));
}

#[test]
fn metadata_efforts_and_request_fields_shape_the_request() {
    let stub = Stub::new(|_, s| respond(s, 200, &chat("ok then")));
    let setup = Setup::new(
        &stub.base,
        json!({
            "tool_choice_mode": "send",
            "model_defaults": {"context_window": 60_000, "output_limit_field": "max_completion_tokens"},
            "model_metadata": {
                "main-model": {
                    "max_output_tokens": 4000,
                    "request": {"temperature": 0.2, "top_p": 0.9},
                    "reasoning_efforts": {
                        "quick": {"thinking_budget": 0},
                        "deep": {"thinking_budget": 9000, "temperature": 1}
                    }
                },
                "no-tools": {"supports_tool_use": false}
            }
        }),
    );
    answered(&setup.ask(&["--effort", "deep"], &[]), "ok then");
    let body = stub.only().body;
    assert_eq!(body["max_completion_tokens"], 4000);
    assert_eq!(body["thinking_budget"], 9000);
    // The level's value wins over the model's; the rest is kept.
    assert_eq!(body["temperature"], 1);
    assert_eq!(body["top_p"], 0.9);
    assert_eq!(body["tool_choice"], "auto");
    assert!(body.get("max_tokens").is_none() && body.get("reasoning_effort").is_none());

    answered(&setup.ask(&["--model", "no-tools"], &[]), "ok then");
    let body = &stub.seen()[1].body;
    assert!(body.get("tools").is_none() && body.get("tool_choice").is_none());

    // An undeclared level from the settings is left out, and said once.
    let out = setup.ask(&["--set", "effort=xhigh", "--json"], &[]);
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    let notices = run["notices"].to_string();
    assert_eq!(notices.matches("`xhigh` is not a level").count(), 1);
    assert!(notices.contains("quick, deep"), "{notices}");
    let body = &stub.seen()[2].body;
    assert!(body.get("thinking_budget").is_none() && body.get("reasoning_effort").is_none());
    // As a flag it is refused before anything is sent.
    failed(
        &setup.ask(&["--effort", "xhigh"], &[]),
        &["auto, quick, deep"],
    );
    assert_eq!(stub.seen().len(), 3);
}

#[test]
fn reserved_and_unknown_fields_fail_to_load() {
    let setup = Setup::new(
        "http://127.0.0.1:1/v1",
        json!({"model_metadata": {"main-model": {"request": {"messages": []}}}}),
    );
    failed(
        &setup.ask(&[], &[]),
        &["work.model_metadata.main-model.request.messages: nyq writes this field itself"],
    );
    setup.connect("http://127.0.0.1:1/v1", json!({"title_modle": "x"}));
    failed(&setup.ask(&[], &[]), &["invalid providers.json at line"]);
}

#[test]
fn headers_are_sent_and_never_shown() {
    // A gateway that echoes the credentials it was given.
    let stub = Stub::new(|_, s| {
        respond(
            s,
            400,
            &json!({"error": {"message": format!("bad org {ORG} with key {KEY}")}}).to_string(),
        )
    });
    let extra = json!({
        "auth": {"type": "bearer", "env": "WORK_KEY"},
        "headers": {"X-Org-Id": {"env": "WORK_ORG"}}
    });
    let setup = Setup::new(&stub.base, extra);
    // `run` checks that neither value is printed.
    failed(
        &setup.ask(&["--debug"], &[("WORK_KEY", KEY), ("WORK_ORG", ORG)]),
        &["bad org [redacted] with key [redacted]"],
    );
    assert!(stub.only().head.contains(&format!("x-org-id: {ORG}\r\n")));

    failed(
        &setup.ask(&[], &[("WORK_KEY", KEY)]),
        &["`work`", "X-Org-Id", "WORK_ORG", "nothing was sent"],
    );
    failed(
        &setup.ask(&[], &[("WORK_ORG", ORG), ("WORK_KEY", " ")]),
        &["`work`", "its key", "WORK_KEY"],
    );
    assert_eq!(stub.seen().len(), 1);
}

#[test]
fn timeouts_name_the_connection_and_the_setting() {
    let stub = Stub::new(|seen, s| {
        if seen.body["model"] == "silent" {
            thread::sleep(Duration::from_secs(20));
            return;
        }
        let start = json!({"choices": [{"index": 0, "delta": {"content": "part"}}]});
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {start}\n\n"
        );
        thread::sleep(Duration::from_secs(20));
    });
    let setup = Setup::new(
        &stub.base,
        json!({"timeouts": {"connect_ms": 5000, "first_response_ms": 700, "stall_ms": 600}}),
    );
    let started = std::time::Instant::now();
    failed(
        &setup.ask(&["--model", "silent"], &[]),
        &["`work`", "700 ms", "timeouts.first_response_ms"],
    );
    failed(
        &setup.ask(&[], &[]),
        &["`work`", "600 ms", "timeouts.stall_ms"],
    );
    assert!(started.elapsed() < Duration::from_secs(15));
}

#[test]
fn a_title_model_names_new_sessions() {
    let stub = Stub::new(|seen, s| {
        let titled = seen.body["model"] == "small-model";
        respond(
            s,
            200,
            &chat(if titled {
                "\"Friendly Greeting Exchange.\""
            } else {
                "hello"
            }),
        )
    });
    let setup = Setup::new(&stub.base, json!({"title_model": "small-model"}));
    answered(&setup.ask(&[], &[]), "hello");
    let sessions = setup.sessions();
    assert_eq!(sessions[0]["title"], "Friendly Greeting Exchange");
    let seen = stub.seen();
    let naming = seen
        .iter()
        .find(|s| s.body["model"] == "small-model")
        .unwrap();
    assert!(naming.body.get("tools").is_none());
    assert!(naming.body["messages"].to_string().contains("say hello"));
    assert_eq!(seen.len(), 2);
    // Only the first prompt names it.
    answered(&setup.ask(&["-c"], &[]), "hello");
    assert_eq!(stub.seen().len(), 3);

    // A failing title model changes nothing else.
    let stub = Stub::new(|seen, s| match seen.body["model"].as_str() {
        Some("small-model") => respond(s, 500, "no"),
        _ => respond(s, 200, &chat("hello")),
    });
    let setup = Setup::new(&stub.base, json!({"title_model": "small-model"}));
    answered(&setup.ask(&[], &[]), "hello");
    assert_eq!(setup.sessions()[0]["title"], "say hello");
}

#[test]
fn a_vision_model_reads_images_for_the_main_one() {
    let stub = Stub::new(|seen, s| {
        if seen.body["model"] == "eyes" {
            return respond(s, 200, &chat("a red square"));
        }
        let messages = seen.body["messages"].to_string();
        if messages.contains("a red square") {
            return respond(s, 200, &chat("It is red."));
        }
        let path = messages
            .split("[Image(s) attached: ")
            .nth(1)
            .and_then(|t| t.split(". The current").next())
            .expect("the image was not parked");
        let arguments = json!({"paths": [path], "question": "which colour?"}).to_string();
        respond(
            s,
            200,
            &sse(&[
                json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "v1", "type": "function", "function": {"name": "vision", "arguments": arguments}}]}, "finish_reason": "tool_calls"}]}),
            ]),
        );
    });
    let setup = Setup::new(&stub.base, json!({"vision_model": "eyes"}));
    let png = setup.cwd.path().join("shot.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nrest").unwrap();
    // The connection's own model comes before the global one.
    let env = [("NYQ_VISION_MODEL", "some-other-providers-model")];
    let out = setup.ask(&["--image", "shot.png"], &env);
    answered(&out, "It is red.");
    let seen = stub.seen();
    assert!(!seen[0].body.to_string().contains("image_url"));
    assert_eq!(seen[1].body["model"], "eyes");
    assert!(seen[1].body.to_string().contains("image_url"));

    // A model that reads images gets them itself.
    let stub = Stub::new(|_, s| respond(s, 200, &chat("seen")));
    setup.connect(
        &stub.base,
        json!({"vision_model": "eyes", "model_defaults": {"supports_vision": true}}),
    );
    answered(&setup.ask(&["--image", "shot.png"], &[]), "seen");
    assert!(stub.only().body.to_string().contains("image_url"));
}

#[test]
fn a_reviewer_model_reviews_calls_in_auto_mode() {
    let stub = Stub::new(|seen, s| {
        let body = if seen.body["model"] == "careful" {
            json!({"choices": [{"index": 0, "delta": {"content": "unusable"}, "finish_reason": "stop"}]})
        } else if seen.body["messages"].to_string().contains("\"tool\"") {
            json!({"choices": [{"index": 0, "delta": {"content": "done"}, "finish_reason": "stop"}]})
        } else {
            let arguments = json!({"command": "curl http://127.0.0.1:1/x"}).to_string();
            json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "b1", "type": "function", "function": {"name": "bash", "arguments": arguments}}]}, "finish_reason": "tool_calls"}]})
        };
        respond(s, 200, &sse(&[body]));
    });
    let setup = Setup::new(&stub.base, json!({"reviewer_model": "careful"}));
    // The connection's reviewer comes before the global classifier model.
    std::fs::write(
        setup.home().join("settings.toml"),
        "classifier_model = \"global\"\n",
    )
    .unwrap();
    setup.run(
        &[
            "--print",
            "--auto",
            "--sandbox",
            "off",
            "--provider",
            "work",
            "fetch it",
        ],
        &[],
    );
    let models: Vec<String> = stub
        .seen()
        .iter()
        .map(|s| s.body["model"].as_str().unwrap_or_default().to_owned())
        .collect();
    assert!(models.contains(&"careful".to_owned()), "{models:?}");
    assert!(!models.contains(&"global".to_owned()), "{models:?}");
}

#[test]
fn declared_models_are_listed_and_fetching_is_a_choice() {
    let stub = Stub::new(|_, s| {
        respond(
            s,
            200,
            r#"{"data":[{"id":"big"},{"id":"served","context_window":9000}]}"#,
        )
    });
    let declared = json!({
        "zeta": {"context_window": 1000, "reasoning_efforts": {"hot": {}, "cold": {}}},
        "big": {"context_window": 200_000}
    });
    let list = |setup: &Setup| -> (Vec<String>, String) {
        let out = setup.run(&["models", "--json"], &[]);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let value: Value = serde_json::from_str(&text).unwrap();
        let models = value["models"].as_array().or(value.as_array()).unwrap();
        let ids = models
            .iter()
            .filter(|m| m["provider"] == "work")
            .map(|m| m["model"].as_str().unwrap().to_owned())
            .collect();
        (ids, both(&out))
    };
    let setup = Setup::new(&stub.base, json!({"model_metadata": declared.clone()}));
    assert_eq!(list(&setup).0, ["main-model", "zeta", "big"]);
    assert!(stub.seen().is_empty());

    setup.connect(
        &stub.base,
        json!({"model_metadata": declared.clone(), "fetch_models": true}),
    );
    assert_eq!(list(&setup).0, ["main-model", "zeta", "big", "served"]);

    // A server that will not list them: the declared ones, and why.
    let stub = Stub::new(|_, s| respond(s, 401, "{}"));
    setup.connect(
        &stub.base,
        json!({"model_metadata": declared, "fetch_models": true}),
    );
    let (ids, text) = list(&setup);
    assert_eq!(ids, ["main-model", "zeta", "big"]);
    assert!(
        text.contains("HTTP 401") && text.contains("using the declared models"),
        "{text}"
    );

    // Off, with nothing declared: just the configured model.
    setup.connect(&stub.base, json!({"fetch_models": false}));
    assert_eq!(list(&setup).0, ["main-model"]);
    assert_eq!(stub.seen().len(), 1);
}

#[test]
fn a_session_stays_on_the_connection_it_started_on() {
    let stub = Stub::new(|_, s| respond(s, 200, &chat("hello")));
    let elsewhere = Stub::new(|_, s| respond(s, 200, &chat("wrong place")));
    let setup = Setup::new(&stub.base, json!({}));
    answered(&setup.ask(&[], &[]), "hello");
    std::fs::write(setup.home().join("settings.toml"), "provider = \"other\"\n").unwrap();
    let resume = || {
        setup.run(
            &["--print", "--yolo", "--sandbox", "off", "-c", "and again"],
            &[],
        )
    };
    let other =
        json!({"id": "other", "protocol": "openai", "base_url": elsewhere.base, "model": "o"});
    let work = |base: &str, extra: Value| {
        let mut d =
            json!({"id": "work", "protocol": "openai", "base_url": base, "model": "main-model"});
        for (k, v) in extra.as_object().unwrap() {
            d[k] = v.clone();
        }
        json!([other, d])
    };
    for (definitions, expected) in [
        (work(&elsewhere.base, json!({})), "(base_url)"),
        (
            work(&stub.base, json!({"protocol": "openai-responses"})),
            "(protocol)",
        ),
        (
            work(
                &stub.base,
                json!({"auth": {"type": "bearer", "env": "SOME_KEY"}}),
            ),
            "(auth)",
        ),
        (json!([other]), "was removed"),
    ] {
        setup.write(&definitions);
        failed(&resume(), &["`work`", expected, "Nothing was sent"]);
    }
    assert_eq!(stub.seen().len(), 1);
    assert!(elsewhere.seen().is_empty());
    // Other changes apply to the session, and changing it back is enough.
    setup.write(&work(
        &stub.base,
        json!({"model_defaults": {"request": {"seed": 7}}}),
    ));
    answered(&resume(), "hello");
    assert_eq!(stub.seen()[1].body["seed"], 7);
}

#[test]
fn changing_the_connection_stops_an_open_session() {
    let home = Arc::new(Mutex::new(None::<std::path::PathBuf>));
    let place = home.clone();
    // The first reply calls a tool; the connection is gone before the second.
    let stub = Stub::new(move |_, s| {
        let home = place.lock().unwrap().clone().unwrap();
        std::fs::write(home.join("providers.json"), "[]").unwrap();
        respond(
            s,
            200,
            &sse(&[
                json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a\"}"}}]}, "finish_reason": "tool_calls"}]}),
            ]),
        );
    });
    let setup = Setup::new(&stub.base, json!({}));
    *home.lock().unwrap() = Some(setup.home().to_path_buf());
    failed(&setup.ask(&[], &[]), &["`work`", "was removed"]);
    stub.only();
}

#[test]
fn a_key_never_crosses_a_public_network_in_the_clear() {
    // A documentation address (TEST-NET-3): nothing listens there.
    let setup = Setup::new("http://203.0.113.9/v1", json!({"api_key": KEY}));
    failed(
        &setup.ask(&[], &[]),
        &["`work`", "203.0.113.9", "plain HTTP", "https://"],
    );
}

#[test]
fn status_names_the_endpoint_and_hidden_tokens_are_counted() {
    let stub = Stub::new(|_, s| respond(s, 200, &chat("hello")));
    let setup = Setup::new(
        &stub.base,
        json!({"auth": {"type": "bearer", "env": "WORK_KEY"}, "model_defaults": {"context_window": 77_000}}),
    );
    let env = [("WORK_KEY", KEY), ("NYQ_PROVIDER", "work")];
    let out = setup.run(&["status", "--json"], &env);
    let status: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["provider_endpoint"], stub.base);
    assert_eq!(status["context_window"], 77_000);
    assert!(status["auth_sources"]
        .to_string()
        .contains("work key ($WORK_KEY)"));

    // 10 in, 5 out, 40 in total: 25 more were reasoning.
    let out = setup.ask(&["--json"], &env);
    let run: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(run["usage"]["output_tokens"], 30, "{run}");
    assert_eq!(run["usage"]["reasoning_tokens"], 25, "{run}");
}

#[test]
fn a_ci_shell_does_not_see_a_connections_variables() {
    let stub = Stub::new(|seen, s| {
        if seen.body["messages"].to_string().contains("\"tool\"") {
            return respond(s, 200, &chat("done"));
        }
        let arguments = json!({"command": "env"}).to_string();
        respond(
            s,
            200,
            &sse(&[
                json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "id": "b1", "type": "function", "function": {"name": "bash", "arguments": arguments}}]}, "finish_reason": "tool_calls"}]}),
            ]),
        );
    });
    let setup = Setup::new(
        &stub.base,
        json!({"headers": {"X-Org-Id": {"env": "WORK_ORG"}}}),
    );
    std::fs::write(
        setup.home().join("settings.toml"),
        "ci_allowed_commands = [\"env\"]\n",
    )
    .unwrap();
    answered(
        &setup.ask(&["--profile", "ci", "--no-sandbox"], &[("WORK_ORG", ORG)]),
        "done",
    );
    let sent = stub.seen()[1].body["messages"].to_string();
    assert!(
        sent.contains("NYQ_HOME=") && !sent.contains("WORK_ORG"),
        "{sent}"
    );
}

/// An editor (ACP) that reopens a session on a changed connection.
#[test]
fn an_editor_session_on_a_changed_connection_sends_nothing() {
    let stub = Stub::new(|_, s| respond(s, 200, &chat("hello")));
    let elsewhere = Stub::new(|_, s| respond(s, 200, &chat("wrong place")));
    let setup = Setup::new(&stub.base, json!({}));
    answered(&setup.ask(&[], &[]), "hello");
    let sessions = setup.sessions();
    setup.connect(&elsewhere.base, json!({}));
    let mut child = Command::new(env!("CARGO_BIN_EXE_nyq"))
        .args(["acp", "--sandbox", "off", "--provider", "work"])
        .current_dir(setup.cwd.path())
        .env("HOME", setup.home())
        .env("NYQ_HOME", setup.home())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut call = |id: u64, method: &str, params: Value| -> Value {
        writeln!(
            input,
            "{}",
            json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        )
        .unwrap();
        loop {
            let line = output.next().expect("the agent stopped").unwrap();
            let message: Value = serde_json::from_str(&line).unwrap();
            if message["id"] == id && message.get("method").is_none() {
                return message;
            }
        }
    };
    call(
        1,
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    );
    let id = &sessions[0]["id"];
    let loaded = call(
        2,
        "session/load",
        json!({"sessionId": id, "cwd": sessions[0]["cwd"], "mcpServers": []}),
    );
    assert!(loaded.get("error").is_none(), "{loaded}");
    let reply = call(
        3,
        "session/prompt",
        json!({"sessionId": id, "prompt": [{"type": "text", "text": "again"}]}),
    );
    let _ = child.kill();
    let _ = child.wait();
    assert!(reply.to_string().contains("(base_url)"), "{reply}");
    // It may be asked for its model list, but gets nothing of the session.
    let seen = elsewhere.seen();
    assert!(
        seen.iter().all(|s| s.head.starts_with("get /v1/models ")),
        "{seen:?}"
    );
    stub.only();
}
