//! One running extension process: newline-delimited JSON-RPC 2.0 over its
//! stdin/stdout, stderr appended to its log file.

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

use super::protocol::Manifest;

/// How long a closing extension may take to exit after its stdin closes.
const GRACE: Duration = Duration::from_secs(2);

/// Why a request has no result.
#[derive(Debug)]
pub enum Failure {
    /// The extension answered with an error, or the request was never sent.
    Refused(String),
    /// It exited before answering.
    Gone(String),
    /// It did not answer in time.
    Timeout(String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (Failure::Refused(e) | Failure::Gone(e) | Failure::Timeout(e)) = self;
        f.write_str(e)
    }
}

/// Answers a request or notification the extension sent: `(method, params)`.
pub type Handler =
    Arc<dyn Fn(String, Value) -> BoxFuture<'static, Result<Value, String>> + Send + Sync>;

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

pub struct Conn {
    tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pending: Pending,
    next: AtomicU64,
    /// Set by `close`: the exit that follows is expected.
    pub closing: Arc<AtomicBool>,
    /// Set once the extension's stdout closed (it exited or is exiting).
    gone: Arc<AtomicBool>,
    /// Dropping (or sending on) this kills the process.
    kill: Mutex<Option<oneshot::Sender<()>>>,
    exited: Mutex<Option<oneshot::Receiver<()>>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `command[0]` relative to the extension's directory when it is a path
/// (`./bin/ext`), else looked up on PATH.
fn program(dir: &Path, cmd: &str) -> std::path::PathBuf {
    if cmd.starts_with("./")
        || cmd.starts_with("../")
        || (cmd.contains('/') && !Path::new(cmd).is_absolute())
    {
        dir.join(cmd)
    } else {
        cmd.into()
    }
}

impl Conn {
    /// Start the extension in `dir`. `on_exit` runs once the process has
    /// exited, with a description of how.
    pub fn spawn(
        dir: &Path,
        manifest: &Manifest,
        log: &Path,
        handler: Handler,
        on_exit: Box<dyn FnOnce(String) + Send>,
    ) -> anyhow::Result<Arc<Conn>> {
        let stderr = crate::tools::safeio::open_append_private(log, false)?;
        let mut cmd = tokio::process::Command::new(program(dir, &manifest.command[0]));
        cmd.env_clear()
            .envs(super::process_env(std::env::vars_os(), &manifest.env))
            .args(&manifest.command[1..])
            .current_dir(dir)
            .env("NYQ_EXTENSION_DIR", dir)
            // Python would otherwise write bytecode into the extension's
            // directory, changing the files its trust hash covers.
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr))
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            anyhow::anyhow!("could not start `{}`: {e}", manifest.command.join(" "))
        })?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err()
                    || stdin.write_all(b"\n").await.is_err()
                {
                    break;
                }
                let _ = stdin.flush().await;
            }
        });
        let pending: Pending = Default::default();
        let replies = tx.downgrade();
        let reader_pending = pending.clone();
        let gone = Arc::new(AtomicBool::new(false));
        let reader_gone = gone.clone();
        let reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    let fut = handler(
                        method.to_string(),
                        msg.get("params").cloned().unwrap_or(Value::Null),
                    );
                    let (id, replies) = (msg.get("id").cloned(), replies.clone());
                    tokio::spawn(async move {
                        let result = fut.await;
                        let (Some(id), Some(tx)) = (id, replies.upgrade()) else {
                            return;
                        };
                        let reply = match result {
                            Ok(v) => json!({"jsonrpc": "2.0", "id": id, "result": v}),
                            Err(e) => {
                                let code = if e.starts_with("unknown method") {
                                    -32601
                                } else {
                                    -32000
                                };
                                json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": e}})
                            }
                        };
                        let _ = tx.send(reply.to_string());
                    });
                } else if let Some(id) = msg.get("id").and_then(Value::as_u64) {
                    if let Some(waiter) = lock(&reader_pending).remove(&id) {
                        let result = match msg.get("error") {
                            Some(e) => Err(e
                                .get("message")
                                .and_then(Value::as_str)
                                .unwrap_or("error")
                                .to_string()),
                            None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
                        };
                        let _ = waiter.send(result);
                    }
                }
            }
            // Fail whatever still waits for an answer.
            reader_gone.store(true, Ordering::SeqCst);
            lock(&reader_pending).clear();
        });
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let (exited_tx, exited_rx) = oneshot::channel();
        let waiter_pending = pending.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                _ = kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let _ = tokio::time::timeout(GRACE, reader).await;
            lock(&waiter_pending).clear();
            let _ = exited_tx.send(());
            on_exit(match status {
                Ok(s) => s.to_string(),
                Err(e) => e.to_string(),
            });
        });
        Ok(Arc::new(Conn {
            tx: Mutex::new(Some(tx)),
            pending,
            next: AtomicU64::new(1),
            closing: Arc::new(AtomicBool::new(false)),
            gone,
            kill: Mutex::new(Some(kill_tx)),
            exited: Mutex::new(Some(exited_rx)),
        }))
    }

    /// Whether the process is still there to answer.
    pub fn alive(&self) -> bool {
        !self.gone.load(Ordering::SeqCst)
    }

    fn send(&self, msg: Value) -> Result<(), String> {
        let tx = lock(&self.tx).clone().ok_or("the extension is closing")?;
        tx.send(msg.to_string())
            .map_err(|_| "the extension is not running".to_string())
    }

    /// Send a request and wait up to `timeout` for its answer.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, String> {
        self.request_as(self.next_id(), method, params, timeout)
            .await
            .map_err(|e| e.to_string())
    }

    /// A fresh request id, for [`Conn::request_as`] when the caller may need
    /// to cancel the request.
    pub fn next_id(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed)
    }

    /// Tell the extension that request `id` is no longer wanted
    /// (`$/cancelRequest`, as in LSP). Best effort: there is no answer.
    pub fn cancel(&self, id: u64) {
        lock(&self.pending).remove(&id);
        let _ =
            self.send(json!({"jsonrpc": "2.0", "method": "$/cancelRequest", "params": {"id": id}}));
    }

    /// [`Conn::request`] with a caller-chosen id from [`Conn::next_id`].
    pub async fn request_as(
        &self,
        id: u64,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, Failure> {
        let (tx, rx) = oneshot::channel();
        lock(&self.pending).insert(id, tx);
        if let Err(e) =
            self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
        {
            lock(&self.pending).remove(&id);
            return Err(Failure::Refused(e));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result.map_err(Failure::Refused),
            Ok(Err(_)) => Err(Failure::Gone("it exited before answering".into())),
            Err(_) => {
                lock(&self.pending).remove(&id);
                Err(Failure::Timeout(format!(
                    "no answer within {}ms",
                    timeout.as_millis()
                )))
            }
        }
    }

    /// Close stdin and give the process a moment to exit, then kill it.
    pub async fn close(&self) {
        self.closing.store(true, Ordering::SeqCst);
        lock(&self.tx).take();
        let exited = lock(&self.exited).take();
        if let Some(exited) = exited {
            if tokio::time::timeout(GRACE, exited).await.is_err() {
                if let Some(kill) = lock(&self.kill).take() {
                    let _ = kill.send(());
                }
            }
        }
    }
}
