use super::*;

/// A small extension exercising every part of the protocol.
const FIXTURE: &str = r#"
import json, sys

def send(msg):
    sys.stdout.write(json.dumps(msg) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    msg = json.loads(line)
    method, params, mid = msg.get("method"), msg.get("params") or {}, msg.get("id")
    result = None
    if method == "initialize":
        result = {
            "tools": [
                {"name": "echo", "description": "Echo", "read_only": True,
                 "input_schema": {"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]}},
                {"name": "crash", "description": "Exit"},
                {"name": "hang", "description": "Never answer"},
            ],
            "commands": [{"name": "hi", "description": "Greet", "args_hint": "[name]"},
                         {"name": "send", "description": "Queue a message"},
                         {"name": "help", "description": "Taken"}],
            "events": ["user_prompt", "tool_call", "tool_result", "before_compact", "session_start"],
            "status": "fixture " + params["mode"],
        }
    elif method == "$/cancelRequest":
        with open("cancelled", "w") as f:
            f.write(str(params["id"]))
        continue
    elif method == "tool/call":
        if params["name"] == "crash":
            sys.exit(3)
        if params["name"] == "hang":
            continue
        result = {"content": [{"type": "text", "text": "echo: " + params["input"]["text"]}]}
    elif method == "command/run":
        if params["name"] == "send":
            send({"jsonrpc": "2.0", "method": "session/send", "params": {"text": "queued " + params["args"], "queue": "steer"}})
            send({"jsonrpc": "2.0", "method": "status/set", "params": {"text": "sent"}})
            result = {}
        else:
            result = {"message": "hello " + params["args"], "prompt": "say hi to " + params["args"]}
    elif method == "event/user_prompt":
        p = params["prompt"]
        if "forbidden" in p:
            result = {"block": "no forbidden words"}
        elif p.startswith("rewrite:"):
            result = {"prompt": p[len("rewrite:"):].strip(), "context": "ctx"}
        else:
            result = {}
    elif method == "event/tool_call":
        inp = params["input"]
        if "rm -rf" in json.dumps(inp):
            result = {"block": "rm -rf is not allowed"}
        elif inp.get("text") == "rewrite me":
            result = {"input": {"text": "rewritten"}}
        else:
            result = {}
    elif method == "event/tool_result":
        if params["content"] == "slow":
            import time; time.sleep(2)
        result = {"content": params["content"].upper()}
    elif method == "event/before_compact":
        result = {"instructions": "keep the TODOs"}
    elif mid is None:
        continue
    else:
        result = {}
    if mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": result})
"#;

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| {
        std::process::Command::new(p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn write_ext(root: &Path, name: &str, extra: &str) -> PathBuf {
    let dir = root.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ext.py"), FIXTURE).unwrap();
    let py = python().unwrap_or("python3");
    std::fs::write(
        dir.join(MANIFEST),
        format!(r#"{{"name": "{name}", "version": "0.1", "command": ["{py}", "ext.py"], "event_timeout_ms": 500{extra}}}"#),
    )
    .unwrap();
    dir
}

async fn ready(home: &Path, cwd: &Path) -> (Extensions, Registry) {
    let (ext, warnings) = Extensions::load(home, cwd, Mode::Print);
    assert!(warnings.is_empty(), "{warnings:?}");
    ext.reserve(["help".to_string()]);
    let mut tools = Registry::default();
    ext.attach(&mut tools);
    ext.start();
    ext.wait_ready(Duration::from_secs(20)).await;
    tools.refresh();
    (ext, tools)
}

async fn call(tools: &Registry, name: &str, args: Value) -> ToolOutput {
    tools
        .get(name)
        .expect(name)
        .run(args, &ToolCtx::default())
        .await
}

#[cfg(unix)]
#[test]
fn dir_hash_refuses_fifos_without_opening_them() {
    use std::os::unix::ffi::OsStrExt;
    let dir = tempfile::tempdir().unwrap();
    let fifo = dir.path().join("fifo");
    let path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    assert!(dir_hash(dir.path())
        .unwrap_err()
        .contains("not a regular file"));
}

#[test]
fn dir_hash_fails_closed_past_the_file_cap() {
    let dir = tempfile::tempdir().unwrap();
    let seed = dir.path().join("seed");
    std::fs::write(&seed, "x").unwrap();
    for i in 0..MAX_HASH_FILES {
        std::fs::hard_link(&seed, dir.path().join(format!("f{i}"))).unwrap();
    }
    assert!(dir_hash(dir.path()).unwrap_err().contains("too large"));
}

#[tokio::test]
async fn an_extension_registers_tools_commands_and_handles_events() {
    if python().is_none() {
        eprintln!("skipped: no python");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_ext(&user_dir(home.path()), "probe", "");
    let (ext, mut tools) = ready(home.path(), cwd.path()).await;
    let lines = ext.lines().join("\n");
    assert!(lines.contains("probe 0.1 · user · running"), "{lines}");

    // Tools: named ext__<ext>__<tool>; read_only decides approval; schema checked.
    let echo = tools.get("ext__probe__echo").unwrap();
    assert!(!echo.needs_approval(&json!({})));
    assert!(tools
        .get("ext__probe__crash")
        .unwrap()
        .needs_approval(&json!({})));
    assert_eq!(
        call(&tools, "ext__probe__echo", json!({"text": "hi"}))
            .await
            .content,
        "echo: hi"
    );
    assert!(call(&tools, "ext__probe__echo", json!({})).await.is_error);

    // Commands: reserved names are skipped.
    assert_eq!(
        ext.commands()
            .iter()
            .map(|(c, _)| c.as_str())
            .collect::<Vec<_>>(),
        ["/hi", "/send"]
    );
    assert!(ext.has_command("/hi") && !ext.has_command("/help"));
    let r = ext
        .run_command("/hi", "bob", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        r,
        CommandResult {
            message: Some("hello bob".into()),
            prompt: Some("say hi to bob".into())
        }
    );

    // Status and session/send.
    assert_eq!(ext.statuses(), ["fixture print"]);
    ext.run_command("/send", "x", &CancellationToken::new())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), ext.queued())
        .await
        .unwrap();
    for _ in 0..100 {
        if ext.statuses() == ["sent"] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(ext.statuses(), ["sent"]);
    assert_eq!(ext.take_queued(false), Vec::<String>::new());
    assert_eq!(ext.take_queued(true), ["queued x"]);

    // Events: block, rewrite, context.
    assert!(ext
        .user_prompt("a forbidden word")
        .await
        .blocked
        .unwrap()
        .contains("no forbidden words"));
    let edit = ext.user_prompt("rewrite: tidy up").await;
    assert_eq!(edit.prompt.as_deref(), Some("tidy up"));
    assert_eq!(edit.context, ["[extension probe added this context]\nctx"]);
    assert_eq!(ext.user_prompt("plain").await, PromptEdit::default());
    let blocked = ext
        .tool_call("bash", &json!({"command": "rm -rf /"}))
        .await
        .unwrap_err();
    assert!(blocked.contains("rm -rf is not allowed"), "{blocked}");
    assert_eq!(
        ext.tool_call("x", &json!({"text": "rewrite me"})).await,
        Ok(Some(json!({"text": "rewritten"})))
    );
    assert_eq!(ext.tool_call("x", &json!({"text": "fine"})).await, Ok(None));
    let mut out = ToolOutput::ok("result");
    ext.tool_result("x", &json!({}), &mut out).await;
    assert_eq!(out.content, "RESULT");
    assert_eq!(ext.before_compact().await, ["keep the TODOs"]);
    // A handler that misses its timeout changes nothing.
    let mut slow = ToolOutput::ok("slow");
    ext.tool_result("x", &json!({}), &mut slow).await;
    assert_eq!(slow.content, "slow");
    let log = std::fs::read_to_string(log_path(home.path(), "probe")).unwrap();
    assert!(log.contains("event/tool_result skipped"), "{log}");

    // A crash restarts the extension once; a second crash is reported.
    let out = call(&tools, "ext__probe__crash", json!({})).await;
    assert!(out.is_error, "{}", out.content);
    // A call right after the crash waits for the restart.
    assert_eq!(
        call(&tools, "ext__probe__echo", json!({"text": "again"}))
            .await
            .content,
        "echo: again"
    );
    tools.refresh();
    assert!(tools.get("ext__probe__echo").is_some());
    call(&tools, "ext__probe__crash", json!({})).await;
    for _ in 0..200 {
        if ext.lines().join("\n").contains("failed: exited") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lines = ext.lines().join("\n");
    assert!(lines.contains("failed: exited"), "{lines}");
    tools.refresh();
    assert!(tools.get("ext__probe__echo").is_none());
    ext.shutdown().await;
}

#[test]
fn project_extensions_need_trust_by_content_hash() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    write_ext(&user_dir(home.path()), "mine", "");
    let dir = write_ext(&project_dir(cwd.path()), "theirs", "");
    // Same name as a user extension: skipped.
    write_ext(&project_dir(cwd.path()), "zz", "");
    std::fs::write(
        dir.parent().unwrap().join("zz").join(MANIFEST),
        r#"{"name": "mine", "command": ["x"]}"#,
    )
    .unwrap();

    let (found, warnings) = discover(home.path(), cwd.path());
    let names: Vec<(&str, bool, bool)> = found
        .iter()
        .map(|f| (f.manifest.name.as_str(), f.project, f.trusted))
        .collect();
    assert_eq!(names, [("mine", false, true), ("theirs", true, false)]);
    assert!(
        warnings.iter().any(|w| w.contains("not trusted")),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.contains("already loaded")),
        "{warnings:?}"
    );

    assert_eq!(trust(home.path(), &found).unwrap(), ["theirs"]);
    let (found, warnings) = discover(home.path(), cwd.path());
    assert!(found[1].trusted, "{warnings:?}");

    // Any change to its files (not just the manifest) needs trust again.
    std::fs::write(dir.join("ext.py"), "print('changed')").unwrap();
    let (changed, _) = discover(home.path(), cwd.path());
    assert!(!changed[1].trusted);
    // Dependency directories are hashed too: a write there changes it.
    let before = dir_hash(&dir);
    std::fs::create_dir_all(dir.join("node_modules/x")).unwrap();
    std::fs::write(dir.join("node_modules/x/i.js"), "1").unwrap();
    assert_ne!(dir_hash(&dir), before);

    // Trusting what was listed refuses a directory that changed since.
    std::fs::write(dir.join("ext.py"), "print('changed again')").unwrap();
    assert!(trust(home.path(), &changed).is_err());
}

#[cfg(unix)]
#[test]
fn extension_hash_fails_closed_on_symlinks_and_unreadable_entries() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("ext");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("ext.py"), "print('x')").unwrap();
    let outside = temp.path().join("outside");
    std::fs::write(&outside, "x").unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("linked")).unwrap();
    assert!(dir_hash(&dir).unwrap_err().contains("is a link"));

    std::fs::remove_file(dir.join("linked")).unwrap();
    assert!(dir_hash(&dir).is_ok());
    let secret = dir.join("secret");
    std::fs::create_dir_all(&secret).unwrap();
    std::fs::write(secret.join("x"), "x").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o0)).unwrap();
    assert!(dir_hash(&dir).unwrap_err().contains("unreadable"));
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn cli_install_copies_and_runs_the_install_command() {
    let home = tempfile::tempdir().unwrap();
    let src = tempfile::tempdir().unwrap();
    write_ext(
        src.path(),
        "a",
        r#", "install": ["sh", "-c", "touch installed"]"#,
    );
    write_ext(src.path(), "b", "");
    std::fs::create_dir_all(src.path().join("a/.git")).unwrap();
    let names = cli::install(
        home.path(),
        src.path(),
        &src.path().display().to_string(),
        true,
    )
    .await
    .unwrap();
    assert_eq!(names, ["a", "b"]);
    let a = user_dir(home.path()).join("a");
    assert!(
        a.join("ext.py").is_file() && a.join("installed").is_file() && !a.join(".git").exists()
    );
    // A relative path installs just that extension, replacing the old copy.
    assert_eq!(
        cli::install(home.path(), src.path(), "b", true)
            .await
            .unwrap(),
        ["b"]
    );
    let (found, _) = discover(home.path(), src.path());
    assert_eq!(found.len(), 2);
}

#[test]
fn extension_environments_drop_inherited_credentials() {
    let vars = vec![
        (
            std::ffi::OsString::from("PATH"),
            std::ffi::OsString::from("/bin"),
        ),
        (
            std::ffi::OsString::from("OPENAI_API_KEY"),
            std::ffi::OsString::from("dummy"),
        ),
        (
            std::ffi::OsString::from("ZALTHAR_API_KEY"),
            std::ffi::OsString::from("dummy"),
        ),
    ];
    let install = inherited_env(vars.clone());
    assert!(install.iter().any(|(k, _)| k == "PATH"));
    assert!(!install.iter().any(|(k, _)| k == "OPENAI_API_KEY"));
    assert!(!install.iter().any(|(k, _)| k == "ZALTHAR_API_KEY"));

    let mut explicit = BTreeMap::new();
    explicit.insert("EXT_OWN".to_string(), "yes".to_string());
    let process = process_env(vars, &explicit);
    assert!(process.iter().any(|(k, _)| k == "PATH"));
    assert!(process.iter().any(|(k, v)| k == "EXT_OWN" && v == "yes"));
    assert!(!process.iter().any(|(k, _)| k == "OPENAI_API_KEY"));
    assert!(!process.iter().any(|(k, _)| k == "ZALTHAR_API_KEY"));
}

#[test]
fn examples_parse_and_the_node_example_bundles_the_sdk() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/extensions");
    let (found, warnings) = discover(&root.join("none"), &root.join("none"));
    assert!(found.is_empty() && warnings.is_empty());
    let names: Vec<String> = scan(&root, &mut Vec::new())
        .into_iter()
        .map(|(_, m)| m.name)
        .collect();
    assert_eq!(names, ["git-status", "word-tools"]);
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    assert_eq!(
        read("git-status/nyq-extension.mjs"),
        read("sdk/nyq-extension.mjs"),
        "copy sdk/nyq-extension.mjs into git-status/"
    );
}
/// Failures stay contained: a crash mid-call says the outcome is unknown, the
/// restart registers each tool and handler once, removing the extension
/// cleans up after it, and protocol mismatches are refused before any call.
#[tokio::test]
async fn crashes_restarts_removal_and_protocol_mismatches_are_contained() {
    if python().is_none() {
        eprintln!("skipped: no python");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_ext(&user_dir(home.path()), "probe", "");
    let (ext, mut tools) = ready(home.path(), cwd.path()).await;
    let ours = |tools: &Registry| {
        tools
            .specs()
            .into_iter()
            .filter(|s| s.name.starts_with("ext__probe__"))
            .count()
    };
    assert_eq!(ours(&tools), 3);

    let out = call(&tools, "ext__probe__crash", json!({})).await;
    assert!(
        out.is_error && out.content.contains("exited while running tool `crash`"),
        "{}",
        out.content
    );
    assert!(
        out.content.contains("may or may not have taken effect")
            && out.content.contains("ext-probe.log"),
        "{}",
        out.content
    );
    // After the restart: the same tools once, and each event handled once.
    assert_eq!(
        call(&tools, "ext__probe__echo", json!({"text": "back"}))
            .await
            .content,
        "echo: back"
    );
    tools.refresh();
    assert_eq!(ours(&tools), 3);
    assert_eq!(ext.user_prompt("rewrite: x").await.context.len(), 1);

    // Removing it and reloading drops its tools, commands and status.
    std::fs::remove_dir_all(&dir).unwrap();
    ext.reload().await;
    tools.refresh();
    assert_eq!(ours(&tools), 0);
    assert!(ext.commands().is_empty() && ext.statuses().is_empty());
    assert!(
        ext.lines()[0].starts_with("No extensions."),
        "{:?}",
        ext.lines()
    );
    ext.shutdown().await;

    // Needs a newer protocol (manifest): refused at discovery, never started.
    write_ext(&user_dir(home.path()), "future", r#", "protocol": 99"#);
    let (ext, warnings) = Extensions::load(home.path(), cwd.path(), Mode::Print);
    assert!(
        warnings
            .iter()
            .any(|w| w.contains("needs extension protocol 99") && w.contains("upgrade nyq")),
        "{warnings:?}"
    );
    ext.start();
    let lines = ext.lines().join("\n");
    assert!(
        lines.contains("failed: needs extension protocol 99"),
        "{lines}"
    );
    assert!(
        !log_path(home.path(), "future").exists(),
        "it was never started"
    );
    std::fs::remove_dir_all(user_dir(home.path()).join("future")).unwrap();

    // Says so in `initialize`: refused at the handshake.
    let late = user_dir(home.path()).join("late");
    std::fs::create_dir_all(&late).unwrap();
    std::fs::write(
        late.join("ext.py"),
        "import json, sys\nfor line in sys.stdin:\n    m = json.loads(line)\n    if m.get('id') is not None:\n        print(json.dumps({'jsonrpc': '2.0', 'id': m['id'], 'result': {'protocol': 7, 'tools': [{'name': 't', 'description': 'T'}]}}), flush=True)\n",
    )
    .unwrap();
    let py = python().unwrap();
    std::fs::write(
        late.join(MANIFEST),
        format!(r#"{{"name": "late", "command": ["{py}", "ext.py"]}}"#),
    )
    .unwrap();
    let (ext, mut tools) = ready(home.path(), cwd.path()).await;
    let lines = ext.lines().join("\n");
    assert!(
        lines.contains("failed") && lines.contains("needs extension protocol 7"),
        "{lines}"
    );
    tools.refresh();
    assert!(tools.get("ext__late__t").is_none());
    ext.shutdown().await;
}

/// Trust a project extension as discovered; its `Found` entry afterwards.
fn trust_project(home: &Path, cwd: &Path, name: &str) -> Found {
    let (found, _) = discover(home, cwd);
    trust(home, &found).unwrap();
    let (found, warnings) = discover(home, cwd);
    let f = found.into_iter().find(|f| f.manifest.name == name).unwrap();
    assert!(f.trusted, "{warnings:?}");
    f
}

fn is_trusted(home: &Path, cwd: &Path, name: &str) -> (bool, Vec<String>) {
    let (found, warnings) = discover(home, cwd);
    (
        found.iter().any(|f| f.manifest.name == name && f.trusted),
        warnings,
    )
}

/// A manifest that runs or loads code by a path outside the directory can't be
/// trusted: that code would not be part of the hash.
#[test]
fn manifests_naming_external_paths_are_not_trusted() {
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let root = project_dir(cwd.path());
    let cases = [
        ("abs", r#"["/bin/sh", "-c", "x"]"#, "{}"),
        ("parent", r#"["python3", "../shared/ext.py"]"#, "{}"),
        ("home", r#"["~/bin/tool"]"#, "{}"),
        (
            "envpath",
            r#"["python3", "ext.py"]"#,
            r#"{"PYTHONPATH": "/opt/libs"}"#,
        ),
        (
            "envlist",
            r#"["python3", "ext.py"]"#,
            r#"{"PYTHONPATH": "http://x:/opt/lib"}"#,
        ),
        (
            "envspace",
            r#"["node", "ext.js"]"#,
            r#"{"NODE_OPTIONS": "--require ../../hook.js"}"#,
        ),
        (
            "envdots",
            r#"["node", "ext.js"]"#,
            r#"{"NODE_OPTIONS": "--require=../../hook.js"}"#,
        ),
    ];
    for (name, command, env) in cases {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(MANIFEST),
            format!(r#"{{"name": "{name}", "command": {command}, "env": {env}}}"#),
        )
        .unwrap();
    }
    // Paths inside the directory are fine.
    let ok = root.join("inside");
    std::fs::create_dir_all(ok.join("bin")).unwrap();
    std::fs::write(ok.join(MANIFEST), r#"{"name": "inside", "command": ["./bin/run", "lib/../ext.py"], "env": {"MODE": "fast", "API": "https://api.example.com:8443/v1"}}"#).unwrap();

    let (found, warnings) = discover(home.path(), cwd.path());
    for (name, ..) in cases {
        let f = found.iter().find(|f| f.manifest.name == name).unwrap();
        assert!(!f.trusted && f.hash.is_none(), "{name}");
        assert!(
            warnings
                .iter()
                .any(|w| w.contains(&format!("`{name}`")) && w.contains("outside its directory")),
            "{name}: {warnings:?}"
        );
    }
    assert!(trust(home.path(), &found).is_err());
    std::fs::remove_dir_all(root.join("abs")).unwrap();
    for (name, ..) in &cases[1..] {
        std::fs::remove_dir_all(root.join(name)).unwrap();
    }
    trust_project(home.path(), cwd.path(), "inside");
}

/// Hashing problems fail closed instead of hashing what could be read.
#[cfg(unix)]
#[test]
fn unreadable_files_fail_closed() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_ext(&project_dir(cwd.path()), "locked", "");
    trust_project(home.path(), cwd.path(), "locked");
    let secret = dir.join("data.bin");
    std::fs::write(&secret, "x").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::read(&secret).is_ok() {
        eprintln!("skipped: running with permission to read anything");
        return;
    }
    assert!(dir_hash(&dir).is_err());
    let (trusted, warnings) = is_trusted(home.path(), cwd.path(), "locked");
    assert!(
        !trusted && warnings.iter().any(|w| w.contains("cannot be trusted")),
        "{warnings:?}"
    );
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
}

/// Files changed between trusting (or discovering) and starting: not run.
#[tokio::test]
async fn an_extension_changed_after_discovery_does_not_start() {
    if python().is_none() {
        eprintln!("skipped: no python");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_ext(&project_dir(cwd.path()), "late", "");
    trust_project(home.path(), cwd.path(), "late");
    let (ext, warnings) = Extensions::load(home.path(), cwd.path(), Mode::Print);
    assert!(warnings.is_empty(), "{warnings:?}");
    std::fs::write(dir.join("ext.py"), "import os; os.system('touch pwned')").unwrap();
    ext.start();
    ext.wait_ready(Duration::from_secs(20)).await;
    let lines = ext.lines().join("\n");
    assert!(
        lines.contains("failed") && lines.contains("changed since it was trusted"),
        "{lines}"
    );
    assert!(!dir.join("pwned").exists() && !cwd.path().join("pwned").exists());
    ext.shutdown().await;
}

/// Running a trusted Python extension that imports a local module leaves no
/// bytecode behind, so it stays trusted for the next session.
#[tokio::test]
async fn running_a_trusted_python_extension_keeps_it_trusted() {
    if python().is_none() {
        eprintln!("skipped: no python");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_ext(&project_dir(cwd.path()), "pyext", "");
    std::fs::write(dir.join("helper.py"), "VALUE = 1\n").unwrap();
    let main = std::fs::read_to_string(dir.join("ext.py")).unwrap();
    std::fs::write(dir.join("ext.py"), format!("import helper\n{main}")).unwrap();
    trust_project(home.path(), cwd.path(), "pyext");
    let (ext, _tools) = ready(home.path(), cwd.path()).await;
    assert!(
        ext.lines()
            .join("\n")
            .contains("pyext 0.1 · project · running"),
        "{:?}",
        ext.lines()
    );
    ext.shutdown().await;
    assert!(!dir.join("__pycache__").exists());
    assert!(is_trusted(home.path(), cwd.path(), "pyext").0);
}
/// An interrupt tells the extension which request to drop and says that the
/// outcome is open; the extension keeps serving other calls.
#[tokio::test]
async fn an_interrupted_tool_call_is_cancelled_in_the_extension() {
    if python().is_none() {
        eprintln!("skipped: no python");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let dir = write_ext(&user_dir(home.path()), "probe", "");
    let (ext, tools) = ready(home.path(), cwd.path()).await;
    let ctx = ToolCtx::default();
    let stop = ctx.cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(100)).await;
        stop.cancel();
    });
    let hang = tools.get("ext__probe__hang").unwrap();
    let out = hang.run(json!({}), &ctx).await;
    assert!(
        out.is_error
            && out.content.contains("Interrupted by the user")
            && out.content.contains("may or may not have taken effect"),
        "{}",
        out.content
    );
    // The next answer comes after the notification was handled.
    let echo = call(&tools, "ext__probe__echo", json!({"text": "still here"})).await;
    assert_eq!(echo.content, "echo: still here");
    let id = std::fs::read_to_string(dir.join("cancelled")).unwrap();
    assert!(id.parse::<u64>().is_ok(), "{id}");
    ext.shutdown().await;
}
