//! What editors see beside the answer: sign-in, titles, retries, steering,
//! message ids and notices.

use super::*;

fn says(text: &str) -> Vec<Item> {
    vec![Item::Assistant { text: text.into() }]
}

fn seen() -> Arc<Mutex<Seen>> {
    Default::default()
}

async fn ask(
    cx: &ConnectionTo<sdk::Agent>,
    id: &acp::SessionId,
    text: &str,
) -> Result<acp::PromptResponse, sdk::Error> {
    let prompt = vec![acp::ContentBlock::from(text)];
    cx.send_request(acp::PromptRequest::new(id.clone(), prompt))
        .block_task()
        .await
}

fn steering(id: &acp::SessionId, prompt: Vec<acp::ContentBlock>) -> acp::PromptRequest {
    acp::PromptRequest::new(id.clone(), prompt).meta(nyq_meta(json!({"steer": true})))
}

fn code(e: sdk::Error) -> i32 {
    e.code.into()
}

fn of_kind(seen: &Mutex<Seen>, kind: &str) -> Vec<serde_json::Value> {
    let seen = lock(seen);
    let kind = |u: &&serde_json::Value| u["sessionUpdate"] == kind;
    seen.updates.iter().filter(kind).cloned().collect()
}

/// Without a key a session asks for a sign-in; the same connection works
/// once there is one.
#[tokio::test]
async fn a_missing_sign_in_is_asked_for() {
    let h = harness(vec![]);
    h.signed_out.store(true, Ordering::SeqCst);
    let signed_out = h.signed_out.clone();
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    as_client(h.client, seen(), async move |cx| {
        let init = |terminal: bool| {
            let auth = acp::AuthCapabilities::new().terminal(terminal);
            acp::InitializeRequest::new(ProtocolVersion::V1)
                .client_capabilities(acp::ClientCapabilities::new().auth(auth))
        };
        let plain = cx.send_request(init(false)).block_task().await?;
        assert!(plain.auth_methods.is_empty());
        let able = cx.send_request(init(true)).block_task().await?;
        let method = serde_json::to_value(&able.auth_methods[0]).unwrap();
        assert_eq!(method["type"], "terminal");
        assert_eq!(method["args"], json!(["--login"]));

        let open = || cx.send_request(acp::NewSessionRequest::new(cwd.clone()));
        let refused = open().block_task().await.unwrap_err();
        assert!(refused.message.contains("nyq login"), "{refused:?}");
        assert_eq!(code(refused), -32000);
        signed_out.store(false, Ordering::SeqCst);
        open().block_task().await?;
        Ok(())
    })
    .await;
}

#[tokio::test]
async fn titles_retries_and_usage_are_reported() {
    let h = harness(vec![
        Step::Retried(says("Fixed.")),
        Step::Reply(says("Yes.")),
    ]);
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    let seen = seen();
    let used = as_client(h.client, seen.clone(), async move |cx| {
        let id = new_client_session(&cx, cwd).await?.session_id;
        let used = ask(&cx, &id, "fix the parser").await?.usage;
        ask(&cx, &id, "sure?").await?;
        Ok(used)
    })
    .await;
    let used = used.expect("the prompt's tokens");
    assert_eq!((used.input_tokens, used.output_tokens), (10, 5));
    let info = of_kind(&seen, "session_info_update");
    let titles: Vec<_> = info.iter().filter_map(|u| u["title"].as_str()).collect();
    assert_eq!(titles, ["fix the parser"], "sent once");
    let retry: Vec<_> = info
        .iter()
        .filter_map(|u| u.pointer("/_meta/nyq/modelResponseRecovery"))
        .collect();
    let last = retry[retry.len() - 2];
    assert_eq!(last["state"], "retrying");
    assert_eq!(last["attempt"], 2);
    assert_eq!(last["cause"], "overloaded");
    assert_eq!(last["message"], "Retrying in 0s");
    assert!(retry.last().unwrap().is_null(), "{retry:?}");
    assert_eq!(retry.iter().filter(|r| r.is_null()).count(), 1);
}

#[tokio::test]
async fn steering_joins_the_running_turn() {
    let h = harness(vec![
        Step::Held(says("Working.")),
        Step::Reply(says("Changed course.")),
        Step::Hang,
    ]);
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    let seen = seen();
    let (started, go) = (h.started.clone(), h.go.clone());
    let state = h.state.clone();
    as_client(h.client, seen.clone(), async move |cx| {
        let init = cx
            .send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await?;
        let caps = init.agent_capabilities.meta.unwrap();
        assert_eq!(caps["nyq"]["steering"], true);
        let open = acp::NewSessionRequest::new(cwd);
        let id = cx.send_request(open).block_task().await?.session_id;
        let steer = |text: &str| cx.send_request(steering(&id, vec![text.into()]));
        let queued = async || {
            let live = state.get(&id).unwrap();
            while !live.steers.has_waiting() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        };

        // Nothing runs, and what cannot steer at all.
        assert_eq!(code(steer("now").block_task().await.unwrap_err()), -32600);
        let image = acp::ContentBlock::Image(acp::ImageContent::new("aGk=", "image/png"));
        let long = "x".repeat(64 * 1024 + 1);
        for bad in [
            vec![image],
            vec![long.into()],
            vec!["/compact".into()],
            vec![],
        ] {
            let refused = cx.send_request(steering(&id, bad)).block_task().await;
            assert_eq!(code(refused.unwrap_err()), -32602);
        }

        let first = vec![acp::ContentBlock::from("start")];
        let turn = cx.send_request(acp::PromptRequest::new(id.clone(), first));
        started.notified().await;
        let absorbed = steer("use tabs");
        queued().await;
        go.notify_one();
        let absorbed = absorbed.block_task().await?;
        assert_eq!(absorbed.stop_reason, acp::StopReason::EndTurn);
        assert_eq!(absorbed.meta.unwrap()["nyq"]["steering"], "absorbed");
        turn.block_task().await?;
        started.notified().await;

        // A cancelled turn never delivers it.
        let next = vec![acp::ContentBlock::from("again")];
        let turn = cx.send_request(acp::PromptRequest::new(id.clone(), next));
        started.notified().await;
        let dropped = steer("too late");
        queued().await;
        cx.send_notification(acp::CancelNotification::new(id.clone()))?;
        let dropped = dropped.block_task().await?;
        assert_eq!(dropped.stop_reason, acp::StopReason::Cancelled);
        assert_eq!(dropped.meta.unwrap()["nyq"]["steering"], "dropped");
        turn.block_task().await?;
        Ok(())
    })
    .await;
    let asked = lock(&h.asked).clone();
    assert!(asked[1].starts_with("use tabs"), "{asked:?}");
    assert_eq!(asked.len(), 3, "{asked:?}");
    let shown = of_kind(&seen, "user_message_chunk");
    assert_eq!(shown.len(), 1, "{shown:?}");
    assert_eq!(shown[0]["content"]["text"], "use tabs");
}

/// A turn that ends without taking the message says so.
#[tokio::test]
async fn an_untaken_steering_message_is_refused() {
    let steers = steer::Steers::default();
    let turn = steers.open();
    let block = ["hello".into()];
    let send = steer::steer(&steers, &block, |_| false, std::future::pending());
    let (refused, ()) = tokio::join!(send, async {
        while !steers.has_waiting() {
            tokio::task::yield_now().await;
        }
        turn.end(acp::StopReason::EndTurn);
    });
    assert_eq!(code(refused.unwrap_err()), -32600);
}

#[tokio::test]
async fn rename_and_compact() {
    let h = harness(vec![
        Step::Reply(says("Hello.")),
        Step::Reply(says("Parser Repair Plan")),
        Step::Fail,
    ]);
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    let seen = seen();
    let state = h.state.clone();
    as_client(h.client, seen.clone(), async move |cx| {
        let id = new_client_session(&cx, cwd).await?.session_id;
        let nothing = ask(&cx, &id, "/compact").await.unwrap_err();
        assert_eq!(code(nothing), -32600);
        ask(&cx, &id, "hi").await?;
        for bad in [
            "/rename a\nb".to_string(),
            format!("/rename {}", "x".repeat(241)),
        ] {
            assert_eq!(code(ask(&cx, &id, &bad).await.unwrap_err()), -32602);
        }
        ask(&cx, &id, "/rename Release checklist").await?;
        let renamed = ask(&cx, &id, "/rename").await?;
        assert_eq!(renamed.stop_reason, acp::StopReason::EndTurn);
        let live = state.get(&id).unwrap();
        let before = live.inner.lock().await.agent.items.clone();
        let failed = ask(&cx, &id, "/compact").await.unwrap_err();
        assert!(failed.message.contains("broken"), "{failed:?}");
        assert_eq!(code(failed), -32603);
        assert_eq!(live.inner.lock().await.agent.items, before);
        Ok(())
    })
    .await;
    let info = of_kind(&seen, "session_info_update");
    let titles: Vec<_> = info.iter().filter_map(|u| u["title"].as_str()).collect();
    assert_eq!(titles, ["hi", "Release checklist", "Parser Repair Plan"]);
    let saved = session::list(&h.state.sessions_dir()).unwrap();
    assert_eq!(saved[0].title, "Parser Repair Plan");
}

/// Chunks of one message share an id, a replay gives the same ids each time,
/// and cards carry the call's arguments without its credentials.
#[tokio::test]
async fn messages_have_ids_and_cards_have_arguments() {
    let call = Item::ToolCall {
        id: "c1".into(),
        name: "write_file".into(),
        arguments: json!({"path": "a.txt", "content": "x", "api_key": "hunter2"}).to_string(),
    };
    let first = [says("One."), says(" Two."), vec![call]].concat();
    let h = harness(vec![Step::Reply(first), Step::Reply(says("Done."))]);
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    let seen = seen();
    let s = seen.clone();
    let (live, loads) = as_client(h.client, seen, async move |cx| {
        let id = new_client_session(&cx, cwd.clone()).await?.session_id;
        let image = acp::ContentBlock::Image(acp::ImageContent::new("aGk=", "image/png"));
        let bad = acp::ContentBlock::Image(acp::ImageContent::new("aGk=", "image/tiff"));
        let refused = cx.send_request(acp::PromptRequest::new(id.clone(), vec![bad]));
        assert_eq!(code(refused.block_task().await.unwrap_err()), -32602);
        let prompt = vec!["write it".into(), image];
        cx.send_request(acp::PromptRequest::new(id.clone(), prompt))
            .block_task()
            .await?;
        let live = std::mem::take(&mut lock(&s).updates);
        let mut loads = Vec::new();
        for _ in 0..2 {
            cx.send_request(acp::LoadSessionRequest::new(id.clone(), cwd.clone()))
                .block_task()
                .await?;
            let mut replayed = std::mem::take(&mut lock(&s).updates);
            replayed.retain(|u| u["sessionUpdate"] != "available_commands_update");
            loads.push(replayed);
        }
        Ok((live, loads))
    })
    .await;
    let ids = |updates: &[serde_json::Value], kind: &str| -> Vec<String> {
        updates
            .iter()
            .filter(|u| u["sessionUpdate"] == kind)
            .map(|u| u["messageId"].as_str().expect("an id").to_string())
            .collect()
    };
    let said = ids(&live, "agent_message_chunk");
    assert_eq!(said.len(), 3);
    assert!(said[0] == said[1] && said[1] != said[2], "{said:?}");
    assert_eq!(loads[0], loads[1]);
    let asked = ids(&loads[0], "user_message_chunk");
    assert!(
        asked.len() == 2 && asked[0] == asked[1],
        "text and image: {asked:?}"
    );
    assert!(loads[0].iter().any(|u| u["content"]["type"] == "image"));
    for updates in [&live, &loads[0]] {
        let card = updates.iter().find(|u| u["sessionUpdate"] == "tool_call");
        let input = &card.unwrap()["rawInput"];
        assert_eq!(input["path"], "a.txt");
        assert!(!input.to_string().contains("hunter2"), "{input}");
    }
}

/// Editors with notices get nyq's messages there, startup warnings included.
#[tokio::test]
async fn notices_go_where_the_editor_shows_them() {
    let h = harness(vec![Step::Retried(says("ok"))]);
    let work = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(work.path().join(".nyq")).unwrap();
    std::fs::write(h.state.home.join("permissions.json"), "{ nonsense").unwrap();
    let cwd = work.path().to_path_buf();
    let seen = seen();
    as_client(h.client, seen.clone(), async move |cx| {
        let session = acp::ClientSessionCapabilities::new().notices(acp::NoticeCapabilities::new());
        let caps = acp::ClientCapabilities::new().session(session);
        cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1).client_capabilities(caps))
            .block_task()
            .await?;
        let mut id = None;
        for _ in 0..2 {
            let open = acp::NewSessionRequest::new(cwd.clone());
            id = Some(cx.send_request(open).block_task().await?.session_id);
        }
        ask(&cx, &id.unwrap(), "hi").await?;
        Ok(())
    })
    .await;
    let notices = of_kind(&seen, "notice");
    let with = |severity: &str, text: &str| {
        let hit = |n: &&serde_json::Value| {
            n["severity"] == severity && n["title"].as_str().unwrap().contains(text)
        };
        notices.iter().filter(hit).count()
    };
    assert_eq!(with("warning", "permissions.json"), 1, "{notices:?}");
    assert_eq!(with("info", "Retrying"), 2, "{notices:?}");
    assert!(of_kind(&seen, "agent_thought_chunk").is_empty());
}

/// Instructions given with `session/new` follow nyq's own prompt, also after
/// the session is loaded again.
#[tokio::test]
async fn session_instructions_are_kept() {
    let h = harness(vec![Step::Reply(says("a")), Step::Reply(says("b"))]);
    let work = tempfile::tempdir().unwrap();
    let cwd = work.path().to_path_buf();
    let system = h.system.clone();
    as_client(h.client, seen(), async move |cx| {
        cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await?;
        let params = json!({
            "cwd": cwd, "mcpServers": [],
            "systemPrompt": [{"type": "text", "text": "Answer in Dutch."}],
        });
        let open = sdk::UntypedMessage::new("session/new", params)?;
        let opened = cx.send_request(open).block_task().await?;
        let id = acp::SessionId::new(opened["sessionId"].as_str().unwrap());
        ask(&cx, &id, "hi").await?;
        let first = std::mem::take(&mut *lock(&system));
        assert!(first.contains("\n\nAnswer in Dutch."), "{first}");
        cx.send_request(acp::LoadSessionRequest::new(id.clone(), cwd))
            .block_task()
            .await?;
        ask(&cx, &id, "again").await?;
        assert_eq!(*lock(&system), first);
        Ok(())
    })
    .await;
}

/// The user's own MCP servers start unless the client leaves them out.
#[cfg(unix)]
#[tokio::test]
async fn a_client_can_leave_out_profile_servers() {
    let h = harness(vec![]);
    let work = tempfile::tempdir().unwrap();
    let marker = work.path().join("started");
    let command = format!("touch '{}'", marker.display());
    let config = json!({"mcpServers": {"mine": {"command": "/bin/sh", "args": ["-c", command]}}});
    std::fs::write(h.state.home.join("mcp.json"), config.to_string()).unwrap();
    let cwd = work.path().to_path_buf();
    as_client(h.client, seen(), async move |cx| {
        cx.send_request(acp::InitializeRequest::new(ProtocolVersion::V1))
            .block_task()
            .await?;
        let without = nyq_meta(json!({"profileMcpServers": false}));
        let open = acp::NewSessionRequest::new(cwd.clone()).meta(without);
        cx.send_request(open).block_task().await?;
        assert!(!marker.exists());
        cx.send_request(acp::NewSessionRequest::new(cwd))
            .block_task()
            .await?;
        assert!(marker.exists());
        Ok(())
    })
    .await;
}
