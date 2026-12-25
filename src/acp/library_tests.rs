use super::super::tests::{harness_opts, Harness, Step};
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

/// The program's side of the pipe, as raw JSON-RPC.
struct Host {
    write: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    lines: tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    /// Everything received that `answer` and `until` passed over.
    seen: Vec<Value>,
    next: i64,
    cwd: tempfile::TempDir,
    session: String,
}

fn say(text: &str) -> Step {
    Step::Reply(vec![Item::Assistant { text: text.into() }])
}

fn call(id: &str, name: &str, args: Value) -> Step {
    Step::Reply(vec![Item::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args.to_string(),
    }])
}

fn options() -> Options {
    let tool = |name: &str, read_only: bool| crate::embed::HostTool {
        name: name.into(),
        description: "d".into(),
        input_schema: json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
        needs_approval: false,
        read_only,
    };
    Options {
        sandbox: Some(sandbox::Mode::Off),
        embedded: true,
        host_tools: vec![tool("add", false), tool("look", true)],
        ..Options::default()
    }
}

async fn host(h: Harness, meta: Value) -> (Host, Harnessed) {
    let (read, write) = tokio::io::split(h.client);
    let mut host = Host {
        write,
        lines: tokio::io::BufReader::new(read).lines(),
        seen: Vec::new(),
        next: 0,
        cwd: tempfile::tempdir().unwrap(),
        session: String::new(),
    };
    let init = json!({"protocolVersion": 1, "clientCapabilities": {}});
    host.request("initialize", init).await.unwrap();
    let new = json!({"cwd": host.cwd.path(), "mcpServers": [], "_meta": {"nyq": meta}});
    let answer = host.request("session/new", new).await.unwrap();
    host.session = answer["sessionId"].as_str().unwrap().into();
    let rest = Harnessed {
        state: h.state,
        started: h.started,
        asked: h.asked,
        home: h.home,
    };
    (host, rest)
}

struct Harnessed {
    state: Arc<State>,
    started: Arc<tokio::sync::Notify>,
    asked: Arc<Mutex<Vec<String>>>,
    home: tempfile::TempDir,
}

async fn started(steps: Vec<Step>) -> (Host, Harnessed) {
    let home = tempfile::tempdir().unwrap();
    host(harness_opts(steps, options(), home), json!({})).await
}

impl Host {
    async fn write(&mut self, message: Value) {
        let line = format!("{message}\n");
        self.write.write_all(line.as_bytes()).await.unwrap();
    }

    async fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next += 1;
        let id = self.next;
        self.write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await;
        id
    }

    async fn read(&mut self) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(60), self.lines.next_line());
        let line = line.await.expect("no message").unwrap().expect("closed");
        serde_json::from_str(&line).unwrap()
    }

    async fn until(&mut self, found: impl Fn(&Value) -> bool) -> Value {
        if let Some(i) = self.seen.iter().position(&found) {
            return self.seen.remove(i);
        }
        loop {
            let message = self.read().await;
            if found(&message) {
                return message;
            }
            self.seen.push(message);
        }
    }

    async fn answer(&mut self, id: i64) -> Result<Value, Value> {
        let mut m = self
            .until(|m| m["id"] == id && m.get("method").is_none())
            .await;
        match m.get("error") {
            Some(e) => Err(e.clone()),
            None => Ok(m["result"].take()),
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value, Value> {
        let id = self.send(method, params).await;
        self.answer(id).await
    }

    /// A request about the session, with more fields.
    async fn ask(&mut self, method: &str, mut fields: Value) -> Result<Value, Value> {
        fields["sessionId"] = self.session.clone().into();
        self.request(method, fields).await
    }

    async fn prompt(&mut self, text: &str, meta: Value) -> i64 {
        let params = json!({
            "sessionId": self.session,
            "prompt": [{"type": "text", "text": text}],
            "_meta": {"nyq": meta},
        });
        self.send("session/prompt", params).await
    }

    fn steer(&self, id: &str, text: &str) -> Value {
        json!({"messageId": id, "sessionId": self.session, "prompt": [{"type": "text", "text": text}]})
    }

    fn updates(&self, kind: &str) -> Vec<Value> {
        self.seen
            .iter()
            .map(|m| &m["params"]["update"])
            .filter(|u| u["sessionUpdate"] == kind)
            .cloned()
            .collect()
    }
}

/// The first line of each request's newest user message: nyq adds notes.
fn asked(h: &Harnessed) -> Vec<String> {
    let first = |text: &String| text.lines().next().unwrap_or_default().to_string();
    lock(&h.asked).iter().map(first).collect()
}

fn nyq(answer: &Value) -> &Value {
    &answer["_meta"]["nyq"]
}

#[tokio::test]
async fn prompts_queue_in_order_and_cancel_one_at_a_time() {
    let (mut host, h) = started(vec![Step::Hang, say("two"), say("four")]).await;
    let one = host.prompt("one", json!({})).await;
    let two = host.prompt("two", json!({})).await;
    let three = host.prompt("three", json!({})).await;
    let four = host.prompt("four", json!({})).await;
    h.started.notified().await;
    // A waiting prompt is cancelled without running, before the first ends.
    host.write(
        json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": three}}),
    )
    .await;
    let answer = host.answer(three).await.unwrap();
    assert_eq!(answer["stopReason"], "cancelled");
    // `session/cancel` stops the running one alone.
    let cancel = json!({"sessionId": host.session});
    host.write(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": cancel}))
        .await;
    assert_eq!(host.answer(one).await.unwrap()["stopReason"], "cancelled");
    assert_eq!(host.answer(two).await.unwrap()["stopReason"], "end_turn");
    let last = host.answer(four).await.unwrap();
    assert_eq!(nyq(&last)["usage"]["inputTokens"], 10);
    assert_eq!(nyq(&last)["usage"]["outputTokens"], 5);
    assert_eq!(asked(&h), ["one", "two", "four"]);
}

#[tokio::test]
async fn a_message_steers_the_running_turn() {
    let (mut host, h) = started(vec![Step::Partial("half an ans"), say("done")]).await;
    let idle = host.steer("s0", "early");
    assert_eq!(
        host.request("_nyq/steer", idle).await.unwrap()["steered"],
        false
    );
    let turn = host
        .prompt("go", json!({"messageId": "m1", "turnId": "t1"}))
        .await;
    h.started.notified().await;
    let steer = host.steer("s1", "the other way");
    let answer = host.request("_nyq/steer", steer).await.unwrap();
    assert_eq!(answer["steered"], true);
    let answer = host.answer(turn).await.unwrap();
    assert_eq!(answer["stopReason"], "end_turn");
    assert!(lock(&h.asked)[1].contains("the other way"));
    // Sent twice: the first answer again, and no other request.
    let again = host.prompt("go", json!({"messageId": "m1"})).await;
    let again = host.answer(again).await.unwrap();
    assert_eq!(nyq(&again)["repeated"], true);
    assert_eq!(nyq(&again)["text"], "half an ansdone");
    assert_eq!(lock(&h.asked).len(), 2);
    let placed = host.updates("user_message_chunk");
    assert_eq!(placed[0]["_meta"]["nyq"]["messageId"], "s1");
    let states: Vec<_> = host
        .seen
        .iter()
        .filter(|m| m["method"] == "_nyq/turn")
        .collect();
    assert_eq!(states[0]["params"]["state"], "started");
    assert_eq!(states[1]["params"]["state"], "accepted");
    assert_eq!(states[1]["params"]["turnId"], "t1");
    let withdrawn = host.ask("_nyq/withdraw", json!({"messageId": "s1"})).await;
    assert_eq!(withdrawn.unwrap()["result"], "already_placed");
}

/// Tool calls hold a turn at a known point: the program answers when it likes.
#[tokio::test]
async fn a_message_waits_for_a_tool_and_can_be_withdrawn() {
    let steps = vec![call("c1", "add", json!({"n": "40"})), say("ok"), Step::Hang];
    let (mut host, h) = started(steps).await;
    let turn = host.prompt("go", json!({})).await;
    let tool = host.until(|m| m["method"] == "_nyq/tool_call").await;
    // The model wrote the number as text.
    assert_eq!(tool["params"]["arguments"], json!({"n": 40}));
    assert_eq!(tool["params"]["callId"], "c1");
    for id in ["s1", "s2"] {
        let steer = host.steer(id, id);
        host.request("_nyq/steer", steer).await.unwrap();
    }
    let answer = host.ask("_nyq/withdraw", json!({"messageId": "s1"})).await;
    assert_eq!(answer.unwrap()["result"], "withdrawn");
    let big = host.steer("s3", &"x".repeat(STEER_BYTES));
    let refused = host.request("_nyq/steer", big).await.unwrap_err();
    assert_eq!(refused["data"]["code"], "input_too_large");
    let result = json!({"content": "41"});
    host.write(json!({"jsonrpc": "2.0", "id": tool["id"], "result": result}))
        .await;
    host.answer(turn).await.unwrap();
    assert_eq!(asked(&h), ["go", "s2"]);

    let card = &host.updates("tool_call")[0];
    assert_eq!(card["rawInput"], json!({"n": 40}));
    assert_eq!(card["_meta"]["nyq"], json!({"tool": "add", "callId": "c1"}));
    let ended = host.updates("tool_call_update").pop().unwrap();
    assert_eq!(ended["_meta"]["nyq"]["output"], "41");
    assert_eq!(ended["_meta"]["nyq"]["isError"], false);

    // Messages a cancelled turn never took are named.
    let turn = host.prompt("again", json!({})).await;
    h.started.notified().await;
    let cancel = json!({"sessionId": host.session});
    host.write(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": cancel}))
        .await;
    assert_eq!(host.answer(turn).await.unwrap()["stopReason"], "cancelled");
}

#[tokio::test]
async fn read_only_tools_run_together_and_hear_of_a_cancel() {
    let both = vec![
        Item::ToolCall {
            id: "a".into(),
            name: "look".into(),
            arguments: "{\"n\":1}".into(),
        },
        Item::ToolCall {
            id: "b".into(),
            name: "look".into(),
            arguments: "{\"n\":2}".into(),
        },
    ];
    let (mut host, _h) = started(vec![Step::Reply(both)]).await;
    let turn = host.prompt("go", json!({})).await;
    // The second is called while the first still runs.
    let first = host.until(|m| m["method"] == "_nyq/tool_call").await;
    let second = host.until(|m| m["method"] == "_nyq/tool_call").await;
    let cancel = json!({"sessionId": host.session});
    host.write(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": cancel}))
        .await;
    for call in [first, second] {
        host.until(|m| m["method"] == "$/cancel_request" && m["params"]["requestId"] == call["id"])
            .await;
    }
    assert_eq!(host.answer(turn).await.unwrap()["stopReason"], "cancelled");
}

const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

#[tokio::test]
async fn images_are_checked_in_prompts_and_results() {
    let steps = vec![call("c1", "add", json!({})), say("seen")];
    let (mut host, h) = started(steps).await;
    let image = |mime: &str, data: &str| json!({"type": "image", "mimeType": mime, "data": data});
    for bad in [image("image/jpeg", PNG), image("image/png", "???")] {
        let refused = host.ask("session/prompt", json!({"prompt": [bad]})).await;
        assert_eq!(refused.unwrap_err()["data"]["code"], "invalid_image");
    }
    let many = vec![image("image/png", PNG); PROMPT_IMAGES + 1];
    assert!(host
        .ask("session/prompt", json!({"prompt": many}))
        .await
        .is_err());
    let huge = "x".repeat(PROMPT_BYTES + 1);
    let refused = host.ask(
        "session/prompt",
        json!({"prompt": [{"type": "text", "text": huge}]}),
    );
    let refused = refused.await.unwrap_err();
    assert_eq!(refused["data"]["limit"], PROMPT_BYTES);
    assert!(lock(&h.asked).is_empty());

    let mut named = image("image/png", PNG);
    named["uri"] = "app://photo/7".into();
    let params = json!({"sessionId": host.session, "prompt": [named]});
    let turn = host.send("session/prompt", params).await;
    let tool = host.until(|m| m["method"] == "_nyq/tool_call").await;
    let result = json!({"content": "", "images": [{"mimeType": "image/png", "data": PNG}]});
    host.write(json!({"jsonrpc": "2.0", "id": tool["id"], "result": result}))
        .await;
    host.answer(turn).await.unwrap();
    assert!(lock(&h.asked)[0].contains("app://photo/7"));
    let live = h
        .state
        .get(&acp::SessionId::new(host.session.clone()))
        .unwrap();
    let inner = live.inner.lock().await;
    let images = inner
        .agent
        .items
        .iter()
        .filter(|i| matches!(i, Item::User { images, .. } if images.len() == 1));
    assert_eq!(images.count(), 2);
}

/// Open the session of `host` again, as another process would after `h` died.
async fn reopened(host: Host, h: Harnessed, steps: Vec<Step>) -> (Host, Harnessed) {
    let (session, cwd) = (host.session.clone(), host.cwd.path().to_path_buf());
    let kept = host.cwd;
    drop(host.write);
    drop(host.lines);
    let sessions: Vec<_> = lock(&h.state.sessions).drain().collect();
    for (_, live) in sessions {
        live.inner.lock().await.agent.session = None;
    }
    let (mut host, h) = self::host(harness_opts(steps, options(), h.home), json!({})).await;
    let params = json!({"sessionId": session, "cwd": cwd, "mcpServers": []});
    host.request("session/resume", params).await.unwrap();
    host.session = session;
    host.cwd = kept;
    (host, h)
}

#[tokio::test]
async fn a_turn_goes_on_in_another_process_after_yielding() {
    let (mut host, h) = started(vec![call("c1", "add", json!({"n": 1}))]).await;
    let turn = host.prompt("go", json!({"messageId": "m1"})).await;
    let tool = host.until(|m| m["method"] == "_nyq/tool_call").await;
    assert_eq!(
        host.ask("_nyq/yield", json!({})).await.unwrap()["running"],
        true
    );
    host.write(json!({"jsonrpc": "2.0", "id": tool["id"], "result": {"content": "2"}}))
        .await;
    let answer = host.answer(turn).await.unwrap();
    assert_eq!(nyq(&answer)["yielded"], true);

    let (mut host, h) = reopened(host, h, vec![say("it is 2")]).await;
    // The same message again picks the turn up instead of asking twice.
    let turn = host.prompt("go", json!({"messageId": "m1"})).await;
    let answer = host.answer(turn).await.unwrap();
    assert_eq!(nyq(&answer)["repeated"], true);
    assert_eq!(
        host.updates("agent_message_chunk")[0]["content"]["text"],
        "it is 2"
    );
    let live = h
        .state
        .get(&acp::SessionId::new(host.session.clone()))
        .unwrap();
    let users = |items: &[Item]| {
        items
            .iter()
            .filter(|i| matches!(i, Item::User { .. }))
            .count()
    };
    assert_eq!(users(&live.inner.lock().await.agent.items), 1);
    // Finished: nothing to go on with, and a repeat has the old answer.
    let answer = host.ask("_nyq/resume", json!({})).await.unwrap();
    assert_eq!(nyq(&answer)["idle"], true);
    drop(live);
    let (mut host, h) = reopened(host, h, Vec::new()).await;
    let turn = host.prompt("go", json!({"messageId": "m1"})).await;
    let answer = host.answer(turn).await.unwrap();
    assert_eq!(nyq(&answer)["text"], "it is 2");
    assert!(lock(&h.asked).is_empty());
}

/// nyq stopped after noting the message and before the prompt was saved.
#[tokio::test]
async fn a_message_whose_prompt_was_not_saved_runs_when_sent_again() {
    let (mut host, h) = started(vec![say("one")]).await;
    let first = host.prompt("first", json!({"messageId": "m1"})).await;
    host.answer(first).await.unwrap();
    let path = h
        .state
        .sessions_dir()
        .join(format!("{}.jsonl", host.session));
    let record = json!({"type": "message", "id": "m2", "at": length(&path)});
    session::append_meta(&path, &record, false).unwrap();
    let (mut host, h) = reopened(host, h, vec![say("two")]).await;
    let second = host.prompt("second", json!({"messageId": "m2"})).await;
    let answer = host.answer(second).await.unwrap();
    assert!(nyq(&answer)["repeated"].is_null(), "{answer}");
    assert_eq!(lock(&h.asked).len(), 1);
}

#[tokio::test]
async fn a_turn_that_keeps_crashing_is_not_resumed_again() {
    let (mut host, h) = started(Vec::new()).await;
    let live = h
        .state
        .get(&acp::SessionId::new(host.session.clone()))
        .unwrap();
    let path = {
        let mut inner = live.inner.lock().await;
        inner.agent.push(Item::user("go"));
        inner.agent.session.as_ref().unwrap().path.clone()
    };
    drop(live);
    let trace = events::Trace {
        path: events::path_for(&path),
        agent: "root".into(),
        parent_call: None,
    };
    events::record(&trace, "turn_start", json!({}));
    let (mut host2, h) = reopened(host, h, vec![say("back")]).await;
    let answer = host2.ask("_nyq/resume", json!({})).await.unwrap();
    assert_eq!(answer["stopReason"], "end_turn");
    assert_eq!(host2.updates("agent_message_chunk").len(), 1);

    let live = h
        .state
        .get(&acp::SessionId::new(host2.session.clone()))
        .unwrap();
    live.inner.lock().await.agent.push(Item::user("more"));
    for _ in 0..CRASHES {
        events::record(&trace, "turn_start", json!({}));
    }
    let refused = host2.ask("_nyq/resume", json!({})).await.unwrap_err();
    assert_eq!(refused["data"]["code"], "crash_loop");
    host = host2;
    assert!(!host.session.is_empty());
}

#[tokio::test]
async fn sessions_take_an_id_instructions_and_a_checkpoint() {
    let (mut host, h) = started(vec![say("blue")]).await;
    let turn = host.prompt("my colour is blue", json!({})).await;
    host.answer(turn).await.unwrap();
    let saved = host.ask("_nyq/checkpoint", json!({})).await.unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let options = json!({
        "sessionId": id,
        "checkpoint": saved["checkpoint"],
        "instructions": ["Be brief.", "Say please."],
        "effort": "high",
    });
    let new = |options: &Value| json!({"cwd": host.cwd.path(), "mcpServers": [], "_meta": {"nyq": options}});
    let (first, again) = (new(&options), new(&json!({"sessionId": id})));
    let effort = new(&json!({"effort": "extreme"}));
    let typo = new(&json!({"modle": "x"}));
    let broken = new(&json!({"checkpoint": "{}"}));
    let answer = host.request("session/new", first).await.unwrap();
    assert_eq!(answer["sessionId"], id);
    assert!(answer["_meta"]["nyq"].get("checkpointMismatch").is_none());
    let live = h.state.get(&acp::SessionId::new(id)).unwrap();
    {
        let mut inner = live.inner.lock().await;
        assert_eq!(inner.agent.items.len(), 2);
        assert_eq!(inner.agent.provider.effort(), Some("high"));
        assert!(inner.agent.system.ends_with("Be brief.\n\nSay please."));
        // Kept when the prompt is rebuilt.
        inner.sync_prompt();
        assert!(inner.agent.system.ends_with("Say please."));
    }
    for (params, code) in [
        (again, "session_exists"),
        (effort, "unsupported_effort"),
        (typo, "invalid_params"),
        (broken, "invalid_checkpoint"),
    ] {
        let refused = host.request("session/new", params).await.unwrap_err();
        assert_eq!(refused["data"]["code"], code, "{refused}");
    }
}

#[tokio::test]
async fn effort_changes_between_turns() {
    let (mut host, h) = started(vec![say("a")]).await;
    let set = host
        .ask("_nyq/session", json!({"effort": "low"}))
        .await
        .unwrap();
    assert_eq!(set["effort"], "low");
    for (change, code) in [
        (json!({"effort": "none"}), "unsupported_effort"),
        (json!({"fast": true}), "unsupported_fast"),
    ] {
        let refused = host.ask("_nyq/session", change).await.unwrap_err();
        assert_eq!(refused["data"]["code"], code);
    }
    let live = h
        .state
        .get(&acp::SessionId::new(host.session.clone()))
        .unwrap();
    assert_eq!(live.inner.lock().await.agent.provider.effort(), Some("low"));
}

#[tokio::test]
async fn stored_updates_replay_from_a_cursor() {
    let mut opts = options();
    opts.library.stream_log = true;
    let home = tempfile::tempdir().unwrap();
    let harness = harness_opts(vec![say("one"), say("two")], opts, home);
    let (mut host, h) = host(harness, json!({})).await;
    let turn = host.prompt("a", json!({})).await;
    host.answer(turn).await.unwrap();
    let first = host.ask("_nyq/stream", json!({})).await.unwrap();
    let events = first["events"].as_array().unwrap();
    assert_eq!(events[0]["turn"]["state"], "started");
    assert_eq!(events[0]["turn"]["text"], "a");
    assert_eq!(events.last().unwrap()["turn"]["state"], "ended");
    assert_eq!(first["running"], false);
    let next = first["next"].as_u64().unwrap();
    // Ask first; the answer comes with the next turn.
    let wait = json!({"sessionId": host.session, "after": next, "waitMs": 30_000});
    let waiting = host.send("_nyq/stream", wait).await;
    let turn = host.prompt("b", json!({})).await;
    host.answer(turn).await.unwrap();
    let more = host.answer(waiting).await.unwrap();
    assert_eq!(more["events"][0]["seq"], next + 1);
    // Numbers go on after a restart that cut a line short.
    let session = h
        .state
        .sessions_dir()
        .join(format!("{}.jsonl", host.session));
    let path = stream_path(&session);
    let (all, _) = read_stream(&path, 0, usize::MAX);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    file.write_all(b"{\"seq\": 99").unwrap();
    StreamLog::open(&session).write("turn", json!({}));
    let last = read_stream(&path, 0, usize::MAX).0.pop().unwrap();
    assert_eq!(last["seq"], all.len() as u64 + 1);
}

#[tokio::test]
async fn unknown_methods_and_sessions_have_codes() {
    let (mut host, _h) = started(Vec::new()).await;
    let unknown = host.request("_nyq/nothing", json!({})).await.unwrap_err();
    assert_eq!(unknown["code"], -32601);
    host.session = "gone".into();
    let turn = host.prompt("x", json!({})).await;
    let refused = host.answer(turn).await.unwrap_err();
    assert_eq!(refused["data"]["code"], "unknown_session");
}

/// Editors get none of this.
#[tokio::test]
async fn an_editor_has_no_library_requests() {
    let opts = Options {
        embedded: false,
        ..options()
    };
    let home = tempfile::tempdir().unwrap();
    let (mut host, _h) = host(
        harness_opts(vec![say("a")], opts, home),
        json!({"effort": "nope"}),
    )
    .await;
    let refused = host.ask("_nyq/checkpoint", json!({})).await.unwrap_err();
    assert_eq!(refused["code"], -32601);
    let turn = host.prompt("a", json!({})).await;
    assert!(host.answer(turn).await.unwrap().get("_meta").is_none());
}
