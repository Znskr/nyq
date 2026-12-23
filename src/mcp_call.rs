//! `nyq mcp call`: a command the shell tool runs can call MCP tools itself,
//! so a large result goes to a file or a filter instead of to the model.
//!
//! The command inherits one end of an anonymous socket pair ([`Line`]), whose
//! number is in `NYQ_MCP_FD`. There is no path or address to reach, so only
//! the command and what it starts can use it, also inside the sandbox, which
//! denies new sockets but not inherited ones. The agent answers while the
//! command runs (`agent::command_calls`), through the same permission checks
//! as a direct call.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal, Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::sync::OwnedSemaphorePermit;
use tokio_util::sync::CancellationToken;

use crate::tools::mcp_search::one_line_of as flat;
use crate::types::ToolSpec;

pub const ENV: &str = "NYQ_MCP_FD";

pub const FAILED: i32 = 1;
pub const USAGE: i32 = 2;
pub const NO_COMMAND: i32 = 3;
pub const NO_ROOM: i32 = 4;
pub const DENIED: i32 = 5;
pub const TOOL_ERROR: i32 = 6;
pub const TOO_LARGE: i32 = 7;

/// Calls that run at once in one nyq process, how long another waits for
/// room, and the largest result.
const MAX_CALLS: usize = 16;
const ROOM_WAIT: Duration = Duration::from_secs(120);
pub const MAX_RESULT: usize = 16 * 1024 * 1024;
#[cfg(unix)]
const MAX_REQUEST: usize = 4 * 1024 * 1024;

/// What a command asks for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    Call {
        tool: String,
        args: Map<String, Value>,
    },
    List(String),
    Search(String),
    Help(String),
}

#[derive(Serialize, Deserialize)]
struct Message {
    /// Both ends must be the same nyq version.
    version: String,
    ask: Ask,
}

/// The answer: `data` for standard output, `note` for standard error.
#[derive(Debug, Default)]
pub struct Reply {
    pub exit: i32,
    pub note: Option<String>,
    pub data: Vec<u8>,
}

impl Reply {
    pub fn error(exit: i32, note: impl Into<String>) -> Self {
        Self {
            exit,
            note: Some(note.into()),
            data: Vec::new(),
        }
    }

    pub fn text(text: impl Into<String>) -> Self {
        Self {
            data: text.into().into_bytes(),
            ..Self::default()
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    exit: i32,
    note: Option<String>,
    bytes: usize,
}

/// One request of a running command. `cancel` fires when the command ends or
/// the caller goes away.
pub struct Request {
    pub ask: Ask,
    pub cancel: CancellationToken,
    out: Box<dyn tokio::io::AsyncWrite + Send + Unpin>,
    /// Room among the calls that run at once; held until the answer is out.
    _room: Option<OwnedSemaphorePermit>,
}

impl Request {
    /// Send the answer without holding up the agent for a slow reader.
    pub fn reply(mut self, reply: Reply) {
        tokio::spawn(async move {
            let _ = send_reply(&mut self.out, reply).await;
        });
    }
}

async fn send_reply(
    out: &mut (dyn tokio::io::AsyncWrite + Send + Unpin),
    reply: Reply,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let header = serde_json::to_vec(&Header {
        exit: reply.exit,
        note: reply.note,
        bytes: reply.data.len(),
    })?;
    out.write_all(&(header.len() as u32).to_be_bytes()).await?;
    out.write_all(&header).await?;
    out.write_all(&reply.data).await?;
    out.flush().await
}

/// The command's end of the connection.
#[derive(Debug)]
pub struct Line {
    #[cfg(unix)]
    end: std::os::fd::OwnedFd,
}

#[cfg(unix)]
pub use wire::open;

#[cfg(not(unix))]
pub fn open(
    _: &CancellationToken,
) -> std::io::Result<(Line, tokio::sync::mpsc::Receiver<Request>)> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(unix)]
mod wire {
    use super::*;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::{UnixDatagram, UnixStream};
    use std::sync::{Arc, OnceLock};
    use tokio::io::unix::AsyncFd;
    use tokio::io::AsyncReadExt;
    use tokio::sync::{mpsc, Semaphore};

    /// Connections of one command that are open at once.
    const MAX_OPEN: usize = 256;
    const HELLO: Duration = Duration::from_secs(10);

    impl Line {
        /// Let `cmd` inherit this end, and tell it the number.
        pub fn attach(&self, cmd: &mut tokio::process::Command) {
            let fd = self.end.as_raw_fd();
            cmd.env(ENV, fd.to_string());
            // SAFETY: fcntl is async-signal-safe, and `fd` stays open until
            // after the spawn because `self` outlives it.
            unsafe {
                cmd.pre_exec(move || {
                    if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
    }

    /// Room for the control message that carries one descriptor.
    #[repr(C, align(8))]
    struct Control([u8; 64]);

    /// Send `fd` over `socket` with one byte of data.
    fn send_fd(socket: RawFd, fd: RawFd, flags: libc::c_int) -> io::Result<()> {
        let mut byte = [0u8];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut control = Control([0; 64]);
        // SAFETY: every pointer in `msg` refers to a live local, and the
        // control buffer is larger than CMSG_SPACE of one descriptor.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_SPACE(size_of::<RawFd>() as u32) as _;
            let head = libc::CMSG_FIRSTHDR(&msg);
            (*head).cmsg_level = libc::SOL_SOCKET;
            (*head).cmsg_type = libc::SCM_RIGHTS;
            (*head).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(head).cast::<RawFd>(), fd);
            if libc::sendmsg(socket, &msg, flags) < 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Receive a descriptor; None for a message without one, or at the end.
    fn recv_fd(socket: RawFd) -> io::Result<Option<OwnedFd>> {
        let mut byte = [0u8];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let mut control = Control([0; 64]);
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_CMSG_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = 0;
        // SAFETY: as in `send_fd`. The length leaves room for exactly one
        // descriptor, so the sender can't make others appear here unseen.
        unsafe {
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr().cast();
            msg.msg_controllen = libc::CMSG_LEN(size_of::<RawFd>() as u32) as _;
            if libc::recvmsg(socket, &mut msg, flags) < 0 {
                return Err(io::Error::last_os_error());
            }
            let head = libc::CMSG_FIRSTHDR(&msg);
            if head.is_null()
                || (*head).cmsg_level != libc::SOL_SOCKET
                || (*head).cmsg_type != libc::SCM_RIGHTS
                || ((*head).cmsg_len as usize) < libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize
            {
                return Ok(None);
            }
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(head).cast::<RawFd>());
            let fd = OwnedFd::from_raw_fd(fd);
            libc::fcntl(fd.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC);
            Ok(Some(fd))
        }
    }

    /// A connection for one command: the end it inherits, and its requests
    /// until `stop` fires.
    pub fn open(stop: &CancellationToken) -> io::Result<(Line, mpsc::Receiver<Request>)> {
        let (host, end) = UnixDatagram::pair()?;
        // A high number keeps clear of the ones scripts pick (`exec 3>file`).
        // SAFETY: plain syscall on a descriptor that is open here.
        let end = unsafe {
            let fd = libc::fcntl(end.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 64);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            OwnedFd::from_raw_fd(fd)
        };
        host.set_nonblocking(true)?;
        let host = AsyncFd::new(host)?;
        let (tx, rx) = mpsc::channel(MAX_CALLS);
        let stop = stop.clone();
        tokio::spawn(async move {
            let open = Arc::new(Semaphore::new(MAX_OPEN));
            loop {
                let got = tokio::select! {
                    _ = stop.cancelled() => return,
                    got = host.async_io(tokio::io::Interest::READABLE, |s| recv_fd(s.as_raw_fd())) => got,
                };
                let Ok(caller) = got else { return };
                let (Some(caller), Ok(slot)) = (caller, open.clone().try_acquire_owned()) else {
                    continue;
                };
                let (tx, stop) = (tx.clone(), stop.child_token());
                tokio::spawn(async move {
                    let _slot = slot;
                    let _ = serve(caller, tx, stop).await;
                });
            }
        });
        Ok((Line { end }, rx))
    }

    /// Read one caller's request, pass it on, and watch for the caller to go.
    async fn serve(
        caller: OwnedFd,
        tx: mpsc::Sender<Request>,
        cancel: CancellationToken,
    ) -> io::Result<()> {
        // The caller shares its descriptor's flags with this process and
        // could make a read here block. Answer with an end of our own pair,
        // whose flags only nyq can change, and use nothing else.
        let (ours, theirs) = UnixStream::pair()?;
        #[cfg(target_os = "linux")]
        let flags = libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::MSG_DONTWAIT;
        send_fd(caller.as_raw_fd(), theirs.as_raw_fd(), flags)?;
        drop((caller, theirs));
        ours.set_nonblocking(true)?;
        let (mut input, mut out) = tokio::net::UnixStream::from_std(ours)?.into_split();
        let read = async {
            let mut len = [0u8; 4];
            input.read_exact(&mut len).await?;
            let len = u32::from_be_bytes(len) as usize;
            if len > MAX_REQUEST {
                return Ok(None);
            }
            let mut body = vec![0u8; len];
            input.read_exact(&mut body).await?;
            io::Result::Ok(Some(body))
        };
        let body = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            body = tokio::time::timeout(HELLO, read) => body??,
        };
        let Some(body) = body else {
            return send_reply(
                &mut out,
                Reply::error(USAGE, "the arguments are over 4 MiB"),
            )
            .await;
        };
        let version = env!("CARGO_PKG_VERSION");
        let ask = match serde_json::from_slice::<Message>(&body) {
            Ok(m) if m.version == version => m.ask,
            _ => {
                let why = format!("the session runs nyq {version}, which is not this version");
                return send_reply(&mut out, Reply::error(NO_COMMAND, why)).await;
            }
        };
        let gone = async {
            let mut byte = [0u8];
            while input.read(&mut byte).await.is_ok_and(|n| n > 0) {}
        };
        tokio::pin!(gone);
        let mut room = None;
        if matches!(ask, Ask::Call { .. }) {
            static CALLS: OnceLock<Arc<Semaphore>> = OnceLock::new();
            let calls = CALLS.get_or_init(|| Arc::new(Semaphore::new(MAX_CALLS)));
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = &mut gone => return Ok(()),
                got = tokio::time::timeout(ROOM_WAIT, calls.clone().acquire_owned()) => match got {
                    Ok(permit) => room = permit.ok(),
                    Err(_) => {
                        let why = format!("no room within 2 minutes: {MAX_CALLS} calls already run in this nyq process. Nothing ran");
                        return send_reply(&mut out, Reply::error(NO_ROOM, why)).await;
                    }
                },
            }
        }
        let request = Request {
            ask,
            cancel: cancel.clone(),
            out: Box::new(out),
            _room: room,
        };
        if tx.send(request).await.is_ok() {
            tokio::select! {
                _ = gone => cancel.cancel(),
                _ = cancel.cancelled() => {}
            }
        }
        Ok(())
    }

    /// The command's side: one request, one answer.
    pub fn ask(ask: Ask) -> Result<Reply, Reply> {
        let none = || {
            Reply::error(
                NO_COMMAND,
                "this works only in a command that nyq's shell tool runs, until that command ends (not in a background command)",
            )
        };
        let line: RawFd = std::env::var(ENV)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|fd| *fd > 2)
            .ok_or_else(none)?;
        let (here, there) = UnixStream::pair().map_err(|e| lost(&e))?;
        // SAFETY: a number that isn't an open socket only makes this fail.
        send_fd(line, there.as_raw_fd(), 0).map_err(|_| none())?;
        drop(there);
        let host = recv_fd(here.as_raw_fd()).ok().flatten().ok_or_else(none)?;
        let mut host = UnixStream::from(host);
        let body = serde_json::to_vec(&Message {
            version: env!("CARGO_PKG_VERSION").into(),
            ask,
        })
        .map_err(|e| lost(&e))?;
        let mut run = || -> io::Result<Reply> {
            host.write_all(&(body.len() as u32).to_be_bytes())?;
            // Too long a request is refused before it is read.
            let _ = host.write_all(&body);
            let mut len = [0u8; 4];
            host.read_exact(&mut len)?;
            let mut header = vec![0u8; u32::from_be_bytes(len) as usize];
            host.read_exact(&mut header)?;
            let header: Header = serde_json::from_slice(&header)?;
            let mut data = vec![0u8; header.bytes];
            host.read_exact(&mut data)?;
            Ok(Reply {
                exit: header.exit,
                note: header.note,
                data,
            })
        };
        run().map_err(|e| lost(&e))
    }

    fn lost(e: &dyn std::fmt::Display) -> Reply {
        Reply::error(
            FAILED,
            format!("lost the connection to nyq ({e}); the tool may have run"),
        )
    }
}

/// Parse the words after `nyq mcp call`.
fn parse(words: &[String], stdin: &mut dyn Read) -> Result<Ask, String> {
    const HOW: &str = "use `nyq mcp call TOOL '{\"argument\": ...}'` (`-` reads the arguments from standard input), `list SERVER`, `search WORDS` or `help TOOL`";
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words[..] {
        ["list", server] => Ok(Ask::List(server.into())),
        ["search", _, ..] => Ok(Ask::Search(words[1..].join(" "))),
        ["help", tool] => Ok(Ask::Help(tool.into())),
        [] | ["list" | "search" | "help", ..] => Err(HOW.into()),
        [tool] | [tool, _] if !tool.starts_with('-') => {
            let mut text = words.get(1).copied().unwrap_or("{}").to_string();
            if text == "-" {
                text.clear();
                stdin
                    .read_to_string(&mut text)
                    .map_err(|e| format!("reading the arguments: {e}"))?;
            }
            match serde_json::from_str(&text) {
                Ok(Value::Object(args)) => Ok(Ask::Call {
                    tool: tool.into(),
                    args,
                }),
                Ok(_) => Err("the arguments must be one JSON object".into()),
                Err(e) => Err(format!("the arguments are not a JSON object: {e}")),
            }
        }
        _ => Err(HOW.into()),
    }
}

/// `nyq mcp call ...`: the exit status.
pub fn main(words: &[String]) -> i32 {
    let ask = match parse(words, &mut std::io::stdin().lock()) {
        Ok(ask) => ask,
        Err(why) => {
            eprintln!("nyq mcp call: {why}");
            return USAGE;
        }
    };
    let call = matches!(ask, Ask::Call { .. });
    #[cfg(unix)]
    let reply = wire::ask(ask).unwrap_or_else(|failed| failed);
    #[cfg(not(unix))]
    let reply = Reply::error(NO_COMMAND, "this needs macOS or Linux");
    if let Some(note) = &reply.note {
        eprintln!("nyq mcp call: {note}");
    }
    if reply.exit != 0 {
        return reply.exit;
    }
    let mut out = std::io::stdout().lock();
    let mut write = || {
        out.write_all(&reply.data)?;
        if !reply.data.ends_with(b"\n") {
            out.write_all(b"\n")?;
        }
        out.flush()
    };
    match write() {
        // `| head` has what it wanted.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(e) => {
            eprintln!("nyq mcp call: writing the result: {e}");
            return FAILED;
        }
        Ok(()) if call && !std::io::stdout().is_terminal() => {
            eprintln!("nyq mcp call: wrote {}", describe(&reply.data));
        }
        Ok(()) => {}
    }
    0
}

/// Size and shape of a result, without its values.
fn describe(data: &[u8]) -> String {
    let n = data.len();
    match serde_json::from_slice::<Value>(data) {
        Ok(v @ (Value::Object(_) | Value::Array(_))) => {
            let mut s = shape(&[&v], 0);
            if let Some((at, _)) = s.char_indices().nth(1500) {
                s.truncate(at);
                s.push('…');
            }
            format!("{n} bytes of JSON: {s}")
        }
        _ => format!(
            "{n} bytes of text, {} lines",
            String::from_utf8_lossy(data).lines().count()
        ),
    }
}

/// The common shape of `values`, which sit at the same place in the result.
fn shape(values: &[&Value], depth: usize) -> String {
    const FIELDS: usize = 40;
    let mut kinds: BTreeSet<String> = BTreeSet::new();
    let objects: Vec<_> = values.iter().filter_map(|v| v.as_object()).collect();
    if !objects.is_empty() {
        let mut fields: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
        for o in &objects {
            for (k, v) in *o {
                fields.entry(k).or_default().push(v);
            }
        }
        let all = fields.len();
        let mut list: Vec<String> = fields
            .into_iter()
            .take(FIELDS)
            .map(|(k, vs)| {
                let name = flat(k, 60);
                let some = if vs.len() < objects.len() { "?" } else { "" };
                match shape(&vs, depth + 1) {
                    s if s == "string" => format!("{name}{some}"),
                    s => format!("{name}{some}: {s}"),
                }
            })
            .collect();
        if all > FIELDS {
            list.push(format!("{} more", all - FIELDS));
        }
        kinds.insert(if depth > 4 {
            "{…}".into()
        } else {
            format!("{{{}}}", list.join(", "))
        });
    }
    let lists: Vec<_> = values.iter().filter_map(|v| v.as_array()).collect();
    if !lists.is_empty() {
        let items: Vec<&Value> = lists.iter().flat_map(|l| l.iter()).collect();
        let (min, max) = lists.iter().fold((usize::MAX, 0), |(a, b), l| {
            (a.min(l.len()), b.max(l.len()))
        });
        let count = if min == max {
            max.to_string()
        } else {
            format!("{min}-{max}")
        };
        kinds.insert(if items.is_empty() || depth > 4 {
            format!("[{count}]")
        } else {
            format!("[{count} × {}]", shape(&items, depth + 1))
        });
    }
    let strings: Vec<&str> = values.iter().filter_map(|v| v.as_str()).collect();
    if !strings.is_empty() {
        let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
        for s in &strings {
            *seen.entry(s).or_default() += 1;
        }
        // Only values that repeat, such as a status: never a title or an id.
        let repeats = seen.len() <= 6
            && seen
                .iter()
                .all(|(s, n)| *n > 1 && s.len() <= 24 && !s.chars().any(char::is_control));
        if repeats {
            kinds.extend(seen.keys().map(|s| Value::from(*s).to_string()));
        } else {
            kinds.insert("string".into());
        }
    }
    for v in values {
        match v {
            Value::Bool(_) => kinds.insert("boolean".into()),
            Value::Number(_) => kinds.insert("number".into()),
            Value::Null => kinds.insert("null".into()),
            _ => false,
        };
    }
    kinds.into_iter().collect::<Vec<_>>().join("|")
}

/// One tool per line: the name, a tab, the description.
pub fn lines<'a>(tools: impl IntoIterator<Item = &'a ToolSpec>) -> String {
    tools
        .into_iter()
        .map(|t| format!("{}\t{}\n", t.name, flat(&t.description, 200)))
        .collect()
}

/// A tool's description and arguments; `?` marks an optional one.
pub fn help(tool: &ToolSpec) -> String {
    let mut out = format!("{}\n{}\n", tool.name, tool.description.trim());
    let required: Vec<&str> = tool.parameters["required"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let fields = tool.parameters["properties"].as_object();
    if fields.is_none_or(Map::is_empty) {
        out.push_str("\nNo arguments.\n");
        return out;
    }
    out.push_str("\nArguments:\n");
    for (name, schema) in fields.into_iter().flatten() {
        let optional = if required.contains(&name.as_str()) {
            ""
        } else {
            "?"
        };
        out.push_str(&format!(
            "  {}{optional}: {}",
            flat(name, 100),
            kind(schema, 0)
        ));
        if let Some(text) = schema["description"].as_str() {
            out.push_str(&format!("  {}", flat(text, 400)));
        }
        out.push('\n');
    }
    out
}

fn kind(schema: &Value, depth: usize) -> String {
    if depth > 3 {
        return "any".into();
    }
    let join = |all: Vec<String>| all.join("|");
    if let Some(values) = schema["enum"].as_array() {
        return join(
            values
                .iter()
                .take(30)
                .map(|v| flat(&v.to_string(), 60))
                .collect(),
        );
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(any) = schema[key].as_array() {
            return join(any.iter().take(8).map(|s| kind(s, depth + 1)).collect());
        }
    }
    match &schema["type"] {
        Value::String(t) if t == "array" => format!("{}[]", kind(&schema["items"], depth + 1)),
        Value::String(t) if t == "object" => match schema["properties"].as_object() {
            Some(p) if !p.is_empty() => {
                let required = schema["required"].as_array();
                let fields: Vec<String> = p
                    .iter()
                    .take(30)
                    .map(|(k, s)| {
                        let must = required.is_some_and(|r| r.iter().any(|x| x == k.as_str()));
                        let mark = if must { "" } else { "?" };
                        format!("{}{mark}: {}", flat(k, 60), kind(s, depth + 1))
                    })
                    .collect();
                format!("{{{}}}", fields.join(", "))
            }
            _ => "object".into(),
        },
        Value::String(t) => flat(t, 20),
        Value::Array(all) => join(
            all.iter()
                .filter_map(Value::as_str)
                .map(|t| flat(t, 20))
                .collect(),
        ),
        _ => "any".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn words(all: &[&str]) -> Vec<String> {
        all.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn words_become_requests_and_mistakes_are_named() {
        let mut none = std::io::empty();
        let call = |args: Value| Ask::Call {
            tool: "mcp__a__b".into(),
            args: args.as_object().unwrap().clone(),
        };
        assert_eq!(
            parse(&words(&["mcp__a__b", r#"{"x":1}"#]), &mut none),
            Ok(call(json!({"x": 1})))
        );
        assert_eq!(
            parse(&words(&["mcp__a__b", "-"]), &mut r#"{"y":2}"#.as_bytes()),
            Ok(call(json!({"y": 2})))
        );
        assert_eq!(
            parse(&words(&["search", "open", "issues"]), &mut none),
            Ok(Ask::Search("open issues".into()))
        );
        for bad in [
            &["mcp__a__b", "[1]"][..],
            &["mcp__a__b", "x"],
            &["mcp__a__b", "{}", "{}"],
            &["list"],
            &["--help-me"],
            &[],
        ] {
            assert!(parse(&words(bad), &mut none).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_shape_line_shows_fields_and_repeated_values_only() {
        let issues: Vec<Value> = (0..4)
            .map(|n| {
                let mut v = json!({"id": format!("ENG-{n}"), "title": format!("secret {n}"),
                    "state": if n % 2 == 0 { "open" } else { "done" }});
                if n == 0 {
                    v["points"] = json!(3);
                }
                v
            })
            .collect();
        let data = json!({"issues": issues, "more": false}).to_string();
        assert_eq!(
            describe(data.as_bytes()),
            format!(
                "{} bytes of JSON: {{issues: [4 × {{id, points?: number, state: \"done\"|\"open\", title}}], more: boolean}}",
                data.len()
            )
        );
        assert_eq!(describe(b"a\nb\n"), "4 bytes of text, 2 lines");
    }

    #[test]
    fn help_marks_optional_arguments() {
        let text = help(&ToolSpec {
            name: "mcp__a__b".into(),
            description: "Lists.".into(),
            parameters: json!({"type": "object", "required": ["team"], "properties": {
                "team": {"type": "string", "description": "Team\nkey"},
                "state": {"enum": ["open", "done"]},
                "tags": {"type": "array", "items": {"type": "string"}},
            }}),
        });
        assert!(text.contains("  team: string  Team key\n"), "{text}");
        assert!(text.contains("  state?: \"open\"|\"done\"\n"), "{text}");
        assert!(text.contains("  tags?: string[]\n"), "{text}");
    }
}
