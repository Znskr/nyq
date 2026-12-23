//! How servers are started, kept running, stopped and signed in to.

use super::tests::{fake_http_server, http_cfg, python, until};
use super::*;
use serde_json::json;

/// A server whose behaviour the first argument picks; every start adds a
/// line to `starts` in its folder.
const SERVER: &str = r#"
import json, os, sys, time
mode, here = sys.argv[1], os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(here, "starts"), "a") as f:
    f.write(str(os.getpid()) + "\n")
starts = len(open(os.path.join(here, "starts")).readlines())
def send(m):
    print(json.dumps(m), flush=True)
def text(t):
    return {"content": [{"type": "text", "text": t}]}
if mode == "dies" and starts > 1:
    sys.exit(1)
first = True
for line in sys.stdin:
    m = json.loads(line)
    method, id, params = m.get("method"), m.get("id"), m.get("params", {})
    if mode == "strict" and first and method != "initialize":
        sys.exit(1)
    first = False
    if id is None:
        continue
    r = None
    if method == "server/discover" and mode == "modern":
        r = {"resultType": "complete", "supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}},
             "serverInfo": {"name": "new", "version": "2"}, "ttlMs": 0, "cacheScope": "private"}
    elif method == "initialize":
        r = {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
             "serverInfo": {"name": "old", "version": "1"}}
    elif method == "tools/list":
        r = {"tools": [{"name": n, "inputSchema": {"type": "object"}} for n in ("go", "exit", "slow", "hang", "form")]}
        if mode == "modern":
            r.update({"resultType": "complete", "ttlMs": 0, "cacheScope": "private"})
    elif method == "tools/call":
        name = params["name"]
        if name == "exit":
            sys.exit(1)
        if name == "hang":
            continue
        if name == "slow":
            for i in range(6):
                time.sleep(0.04)
                send({"jsonrpc": "2.0", "method": "notifications/progress",
                      "params": {"progressToken": params["_meta"]["progressToken"], "progress": i}})
        r = text("done")
        if name == "form":
            given = params.get("inputResponses")
            if given is None:
                r = {"resultType": "input_required", "requestState": "s1", "inputRequests": {"who": {
                    "method": "elicitation/create", "params": {"mode": "form", "message": "Who?",
                    "requestedSchema": {"type": "object", "properties": {"n": {"type": "string"}}}}}}}
            else:
                r = text(json.dumps([given["who"]["content"], params.get("requestState")]))
        if mode == "modern" and "resultType" not in r:
            r["resultType"] = "complete"
    if r is None:
        send({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "unknown"}})
    else:
        send({"jsonrpc": "2.0", "id": id, "result": r})
"#;

struct Fixture {
    dir: tempfile::TempDir,
    mcp: McpManager,
    cfg: ServerConfig,
    tools: crate::tools::Registry,
}

impl Fixture {
    async fn new(mode: &str, options: ServerOptions) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("server.py");
        std::fs::write(&script, SERVER).unwrap();
        let mut cfg = ServerConfig::new(
            "srv",
            Transport::Stdio {
                command: python(),
                args: vec![script.display().to_string(), mode.into()],
                env: BTreeMap::new(),
                cwd: None,
            },
            Scope::Profile,
        );
        cfg.options = options;
        let mcp = McpManager::new(dir.path().into());
        let mut tools = crate::tools::Registry::default();
        mcp.attach(&mut tools);
        mcp.start_background(vec![cfg.clone()], false);
        until(|| mcp.status("srv") == Some(Status::Ready)).await;
        tools.refresh();
        Self {
            dir,
            mcp,
            cfg,
            tools,
        }
    }

    async fn call(&self, tool: &str) -> ToolOutput {
        let ctx = ToolCtx {
            cwd: self.dir.path().into(),
            ..Default::default()
        };
        let tool = self.tools.get(&format!("mcp__srv__{tool}")).unwrap();
        tool.run(json!({}), &ctx).await
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(self.dir.path().join("starts"))
            .unwrap()
            .lines()
            .count()
    }
}

#[tokio::test]
async fn a_stopped_server_comes_back_by_itself() {
    let f = Fixture::new("old", ServerOptions::default()).await;
    assert_eq!(f.starts(), 1);
    let out = f.call("exit").await;
    assert!(out.is_error, "{}", out.content);
    until(|| f.mcp.status("srv") == Some(Status::Ready) && f.starts() == 2).await;
    assert_eq!(f.call("go").await.content, "done");
}

#[tokio::test]
async fn restarts_end_at_the_limit_and_when_disconnected() {
    let options = ServerOptions {
        restart_limit: 2,
        ..Default::default()
    };
    let f = Fixture::new("dies", options).await;
    let _ = f.call("exit").await;
    until(|| matches!(f.mcp.status("srv"), Some(Status::Failed(_)))).await;
    // The first start, then two tries (each may ask twice: new protocol, old).
    assert!((3..=5).contains(&f.starts()), "{}", f.starts());
    assert_eq!(f.mcp.attention(), ["srv failed"]);

    f.mcp.forget("srv").await;
    let before = f.starts();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert_eq!((f.mcp.status("srv"), f.starts()), (None, before));
}

#[tokio::test]
async fn an_unused_server_rests_until_the_next_call() {
    let f = Fixture::new("old", ServerOptions::default()).await;
    let generation = lock(&f.mcp.shared.servers)["srv"].generation;
    let busy = f.mcp.begin_call("srv");
    f.mcp.rest("srv", generation).await;
    assert_eq!(
        f.mcp.status("srv"),
        Some(Status::Ready),
        "a call is running"
    );
    drop(busy);
    f.mcp.rest("srv", generation).await;
    assert_eq!(f.mcp.status("srv"), Some(Status::Idle));
    assert_eq!(f.mcp.registered_names("srv").len(), 5, "tools are kept");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(f.starts(), 1, "it is not restarted for nothing");
    assert_eq!(f.call("go").await.content, "done");
    assert_eq!((f.mcp.status("srv"), f.starts()), (Some(Status::Ready), 2));
}

#[tokio::test]
async fn progress_extends_a_call_and_silence_ends_it() {
    let options = ServerOptions {
        operation_timeout: Duration::from_millis(150),
        ..Default::default()
    };
    let f = Fixture::new("old", options).await;
    assert_eq!(f.call("slow").await.content, "done", "240 ms with progress");
    let out = f.call("hang").await;
    assert!(
        out.is_error
            && out
                .content
                .contains("neither an answer nor progress for 150ms"),
        "{}",
        out.content
    );
}

#[tokio::test]
async fn a_server_that_exits_on_an_unknown_request_gets_the_older_handshake() {
    let f = Fixture::new("strict", ServerOptions::default()).await;
    assert_eq!(f.starts(), 2);
    assert_eq!(f.mcp.about("srv").unwrap().0, "old");
    f.mcp.connect(&f.cfg).await.unwrap();
    assert_eq!(f.starts(), 3, "remembered for the next start");
}

struct Name;

#[async_trait::async_trait]
impl Elicitor for Name {
    async fn form(&self, _: &str, _: &str, _: &Value) -> crate::mcp_client::Elicited {
        crate::mcp_client::Elicited::Accept(json!({"n": "Ada"}))
    }
    async fn url(&self, _: &str, _: &str, _: &str, _: &str) -> crate::mcp_client::Elicited {
        crate::mcp_client::Elicited::Decline
    }
}

#[tokio::test]
async fn the_current_protocol_asks_for_input_in_rounds() {
    let f = Fixture::new("modern", ServerOptions::default()).await;
    assert_eq!(f.mcp.about("srv").unwrap().2, "2026-07-28");
    f.mcp.set_elicitor(Arc::new(Name));
    assert_eq!(f.call("form").await.content, r#"[{"n": "Ada"}, "s1"]"#);
}

#[cfg(unix)]
#[tokio::test]
async fn what_a_server_started_stops_with_it() {
    let f = Fixture::new("old", ServerOptions::default()).await;
    let dir = f.dir.path();
    let script = format!(
        "sleep 30 & echo $! > '{0}/child'; exec {1} '{0}/server.py' old",
        dir.display(),
        python()
    );
    let mut cfg = f.cfg.clone();
    cfg.transport = Transport::Stdio {
        command: "sh".into(),
        args: vec!["-c".into(), script],
        env: BTreeMap::new(),
        cwd: None,
    };
    f.mcp.connect(&cfg).await.unwrap();
    let child: i32 = std::fs::read_to_string(dir.join("child"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    // SAFETY: signal 0 only asks whether the process exists.
    let alive = || unsafe { libc::kill(child, 0) } == 0;
    assert!(alive());
    f.mcp.disconnect("srv").await.unwrap();
    until(|| !alive()).await;
}

fn browser(url: &str) {
    let url = url.to_string();
    tokio::spawn(async move { reqwest::get(url).await });
}

#[tokio::test]
async fn a_sign_in_the_server_refuses_saves_nothing() {
    let home = tempfile::tempdir().unwrap();
    let mcp = McpManager::new(home.path().into());
    let base = fake_http_server(true, true).await;
    let cfg = http_cfg("no", format!("{base}/mcp"), &[("X-Refuse", "1")]);
    let err = mcp.login(&cfg, None, browser, None).await.err().unwrap();
    assert!(err.to_string().contains("nothing was saved"), "{err:#}");
    assert!(!cfg.credential_file(home.path()).unwrap().exists());
}

#[tokio::test]
async fn the_address_can_be_pasted_instead() {
    let home = tempfile::tempdir().unwrap();
    let mcp = McpManager::new(home.path().into());
    let base = fake_http_server(true, true).await;
    let cfg = http_cfg("ssh", format!("{base}/mcp"), &[]);
    let (tx, rx) = std::sync::mpsc::channel();
    let shown = Arc::new(Mutex::new(rx));
    let problems = Arc::new(Mutex::new(Vec::new()));
    let seen = problems.clone();
    let paste: Paste = Box::new(move |problem| {
        lock(&seen).push(problem.clone());
        let shown = shown.clone();
        Box::pin(async move {
            if problem.is_none() {
                return Some("https://example.com/other".into());
            }
            // The browser elsewhere cannot reach the callback, so all there
            // is to go on is the address it was sent to.
            let url: String = lock(&shown).recv().unwrap();
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap();
            let sent = client.get(url).send().await.unwrap();
            Some(sent.headers()["location"].to_str().unwrap().to_string())
        })
    });
    let open = move |url: &str| tx.send(url.to_string()).unwrap();
    let tools = mcp.login(&cfg, None, open, Some(paste)).await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(lock(&problems).len(), 2, "a wrong address is asked again");
    assert!(cfg.credential_file(home.path()).unwrap().exists());
}

#[tokio::test]
async fn a_fixed_callback_port_is_used_or_reported() {
    let home = tempfile::tempdir().unwrap();
    let mcp = McpManager::new(home.path().into());
    let base = fake_http_server(true, true).await;
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = http_cfg("port", format!("{base}/mcp"), &[]);
    cfg.options.oauth.callback_port = Some(taken.local_addr().unwrap().port());
    let err = mcp.login(&cfg, None, |_| {}, None).await.err().unwrap();
    assert!(err.to_string().contains("oauth.callback_port"), "{err:#}");
}

#[test]
fn project_sign_ins_are_kept_apart() {
    let home = Path::new("/h");
    let mut cfg = http_cfg("web", "https://x.test/mcp".into(), &[]);
    let profile = cfg.credential_file(home).unwrap();
    cfg.project = Some("/a/.mcp.json".into());
    let a = cfg.credential_file(home).unwrap();
    cfg.project = Some("/b/.mcp.json".into());
    let b = cfg.credential_file(home).unwrap();
    assert!(a != b && a != profile && b != profile);
}

#[cfg(unix)]
#[test]
fn a_project_file_must_be_a_plain_small_file() {
    let (home, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let file = repo.path().join(".mcp.json");
    let text = r#"{"mcpServers": {"a": {"command": "a"}}}"#;
    let elsewhere = home.path().join("elsewhere.json");
    std::fs::write(&elsewhere, text).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    let loaded = load(home.path(), repo.path());
    assert!(loaded.servers.is_empty() && loaded.broken);
    assert!(loaded.warnings[0].contains("regular file"));
    std::fs::remove_file(&file).unwrap();
    std::fs::write(&file, format!("{text}{}", " ".repeat(1024 * 1024))).unwrap();
    assert!(load(home.path(), repo.path()).warnings[0].contains("1 MiB"));
    std::fs::write(&file, text).unwrap();
    assert_eq!(load(home.path(), repo.path()).servers.len(), 1);
}

#[test]
fn colliding_tool_names_get_a_number() {
    let tool = |name: &str| {
        serde_json::from_value(json!({"name": name, "inputSchema": {"type": "object"}})).unwrap()
    };
    let named = |tools: &[&str]| -> Vec<(String, String)> {
        unique_names("s", tools.iter().map(|t| tool(t)).collect())
            .into_iter()
            .map(|(name, t)| (t.name.to_string(), name))
            .collect()
    };
    let expected = [
        ("a.b", "mcp__s__a_b"),
        ("a/b", "mcp__s__a_b_3"),
        ("a_b", "mcp__s__a_b_4"),
        ("a_b_2", "mcp__s__a_b_2"),
    ]
    .map(|(a, b)| (a.to_string(), b.to_string()));
    assert_eq!(named(&["a_b_2", "a_b", "a/b", "a.b"]), expected);
    assert_eq!(named(&["a.b", "a/b", "a_b", "a_b_2"]), expected);
    let long = "x".repeat(80);
    let names = named(&[&long, &format!("{long}.")]);
    assert!(names.iter().all(|(_, n)| n.len() <= 64) && names[0].1 != names[1].1);
}
