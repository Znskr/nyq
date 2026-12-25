//! What libnyq adds to the protocol for a program on the other end: prompts
//! that queue in order, messages into a running turn, continuing and handing
//! off turns, checkpoints, a stored stream of updates, model choice and keys.
//!
//! Requests and notifications are named `_nyq/…`; fields added to ACP
//! messages are under `_meta.nyq`. `libnyq/README.md` lists them. All of it
//! needs [`Options::embedded`]: editors see none of it.

use std::collections::VecDeque;
use std::io::{BufRead, Seek, Write};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::*;
use crate::embed::{Coded, Texts};
use crate::events;

const STEER_BYTES: usize = 64 * 1024;
const STEERS_WAITING: usize = 64;
const STEERS_BYTES: usize = 1024 * 1024;
const PROMPT_BYTES: usize = 8 * 1024 * 1024;
const PROMPT_IMAGES: usize = 8;
const PROMPT_IMAGE_BYTES: usize = 6 * 1024 * 1024;
const CHECKPOINT_BYTES: usize = 4 * 1024 * 1024;
/// Tool input and output in `_meta.nyq` are cut to this.
const CARD_BYTES: usize = 64 * 1024;
/// A session's stored updates stop growing here.
const STREAM_BYTES: u64 = 64 * 1024 * 1024;
/// Turns in a row that ended with their process before `_nyq/resume` stops.
const CRASHES: usize = 3;
/// Text kept to answer a repeated `messageId`.
const KEPT_TEXT: usize = 256 * 1024;

type Reply = Result<acp::PromptResponse, sdk::Error>;

// ------------------------------------------------------------------ errors

/// `error` with its code in `data.code` and the whole text in `message`.
pub(super) fn coded(error: anyhow::Error) -> sdk::Error {
    let message = format!("{error:#}");
    crate::trace::log("acp", || format!("error: {message}"));
    let code = match crate::embed::code_of(&error) {
        "error" if message.contains("already open in another nyq process") => "session_busy",
        "error" if message.starts_with("no session") => "unknown_session",
        code => code,
    };
    let own = error.chain().any(|e| e.is::<Coded>());
    let rpc = if own { -32602 } else { -32603 };
    sdk::Error::new(rpc, message).data(json!({"code": code}))
}

fn refuse(code: &'static str, message: impl Into<String>) -> sdk::Error {
    coded(Coded::new(code, message).into())
}

/// Give an error of the shared code the same shape.
pub(super) fn shaped(error: sdk::Error) -> sdk::Error {
    let detail = match &error.data {
        Some(Value::String(detail)) => detail.clone(),
        Some(Value::Object(data)) if data.contains_key("code") => return error,
        _ => error.message.clone(),
    };
    let code = match detail.starts_with("unknown session") {
        true => "unknown_session",
        false => "invalid_params",
    };
    refuse(code, detail)
}

fn params<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, sdk::Error> {
    serde_json::from_value(params).map_err(|e| refuse("invalid_params", e.to_string()))
}

// --------------------------------------------------------- session options

/// `_meta.nyq` of `session/new`, `session/load` and `session/resume`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub(super) struct SessionOptions {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast: Option<bool>,
    pub instructions: Option<Texts>,
    /// `session/new`: the id to use, a UUID the program made.
    pub session_id: Option<String>,
    /// `session/new`: start with the conversation of `_nyq/checkpoint`.
    pub checkpoint: Option<String>,
    /// MCP servers to start without asking first.
    pub trusted_servers: Vec<String>,
}

impl SessionOptions {
    pub fn read(state: &State, meta: Option<&acp::Meta>) -> Result<Self, sdk::Error> {
        match meta.and_then(|m| m.get("nyq")) {
            Some(given) if state.opts.embedded => params(given.clone()),
            _ => Ok(Self::default()),
        }
    }

    pub fn trusts(&self, server: &str) -> bool {
        self.trusted_servers.iter().any(|name| name == server)
    }

    /// The provider these options name; None: the engine's.
    pub fn provider(&self, state: &State) -> Option<anyhow::Result<Box<dyn Provider>>> {
        if self.provider.is_none() && self.model.is_none() {
            return None;
        }
        let provider = self.provider.as_deref().or(state.opts.provider.as_deref());
        // The engine's model belongs to the engine's provider.
        let model = match &self.provider {
            Some(_) => self.model.as_deref(),
            None => self.model.as_deref().or(state.opts.model.as_deref()),
        };
        let (_, built) = config::provider_with_notice(&state.home, provider, model);
        Some(built)
    }

    /// The effort and fast mode to use, checked against `provider`.
    pub async fn tune(&self, state: &State, provider: &mut dyn Provider) -> Result<(), sdk::Error> {
        let own = &state.opts.library;
        let effort = self.effort.clone().or_else(|| own.effort.clone());
        tune(state, provider, effort, self.fast.or(own.fast)).await
    }

    pub fn instructions(&self, state: &State) -> Result<String, sdk::Error> {
        let own = match &self.instructions {
            Some(texts) => texts
                .joined()
                .map_err(|e| refuse("invalid_params", e.to_string()))?,
            None => String::new(),
        };
        let both = [state.opts.library.instructions.as_str(), &own];
        let both: Vec<&str> = both.into_iter().filter(|t| !t.is_empty()).collect();
        Ok(both.join("\n\n"))
    }

    pub fn session(&self, state: &State, cwd: &Path, model: &str) -> Result<Session, sdk::Error> {
        let dir = state.sessions_dir();
        let Some(id) = &self.session_id else {
            return Session::create(&dir, cwd, model).map_err(coded);
        };
        let plain = uuid::Uuid::parse_str(id).is_ok_and(|u| u.to_string() == *id);
        if !plain {
            return Err(refuse(
                "invalid_params",
                "sessionId must be a lowercase UUID",
            ));
        }
        if lock(&state.sessions).contains_key(id) || dir.join(format!("{id}.jsonl")).exists() {
            return Err(refuse("session_exists", format!("session {id} exists")));
        }
        Session::create_as(&dir, cwd, model, id.clone()).map_err(coded)
    }
}

/// Set effort and fast mode, or say what the model does not have.
async fn tune(
    state: &State,
    provider: &mut dyn Provider,
    effort: Option<String>,
    fast: Option<bool>,
) -> Result<(), sdk::Error> {
    if effort.is_none() && fast.is_none() {
        return Ok(());
    }
    let choice = |p: &dyn Provider| ModelChoice {
        provider: p.name().into(),
        model: p.model().into(),
        efforts: p.efforts(),
        ..Default::default()
    };
    // An endpoint that does not describe its models gets the effort as given.
    let unlisted = matches!(provider.name(), "openai" | "ollama") && provider.efforts().is_empty();
    let effort_ok = |p: &dyn Provider| {
        unlisted || models::check_options(&choice(p), effort.as_deref(), None).is_ok()
    };
    let fast_ok = |p: &dyn Provider| models::check_options(&choice(p), None, fast).is_ok();
    let listing = state.list_models || state.opts.library.skip_listing;
    if listing && !(effort_ok(provider) && fast_ok(provider)) {
        // The provider may not have said yet what the model can do.
        models::list(&state.home).await;
    }
    if !effort_ok(provider) {
        let why = models::check_options(&choice(provider), effort.as_deref(), None);
        let why = why.map_or_else(|e| e.to_string(), |()| String::new());
        return Err(refuse("unsupported_effort", why));
    }
    if !fast_ok(provider) {
        let why = format!("{} does not offer fast mode", provider.model());
        return Err(refuse("unsupported_fast", why));
    }
    if let Some(effort) = effort {
        provider.set_effort(Some(effort).filter(|e| e != "auto"));
    }
    if let Some(fast) = fast {
        provider.set_fast(fast);
    }
    Ok(())
}

/// Add the program's instructions to the system prompt.
pub(super) fn instruct(agent: &mut Agent, instructions: &str) {
    if !instructions.is_empty() {
        agent.system.push_str("\n\n");
        agent.system.push_str(instructions);
    }
}

// ------------------------------------------------------------- one session

/// What a session keeps for its program.
pub(super) struct Shared {
    /// Prompts run one at a time, in the order they arrived.
    order: Arc<Semaphore>,
    steers: Arc<Steers>,
    /// By `messageId`: the prompts of this process.
    messages: Mutex<HashMap<String, Arc<Message>>>,
    pub log: Option<Arc<StreamLog>>,
}

impl Shared {
    pub fn new(state: &State, session: Option<&Session>) -> Self {
        let log = session
            .filter(|_| state.opts.library.stream_log)
            .map(|s| Arc::new(StreamLog::open(&s.path)));
        Self {
            order: Arc::new(Semaphore::new(1)),
            steers: Arc::default(),
            messages: Mutex::default(),
            log,
        }
    }
}

/// The names a program gives a prompt.
#[derive(Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Names {
    /// Sending the same one again does not run the prompt again.
    message_id: Option<String>,
    /// Only repeated in `_nyq/turn` notifications.
    turn_id: Option<String>,
}

impl Names {
    fn read(meta: Option<&acp::Meta>) -> Result<Self, sdk::Error> {
        match meta.and_then(|m| m.get("nyq")) {
            Some(given) => params(given.clone()),
            None => Ok(Self::default()),
        }
    }

    /// Tell the program how far the prompt is.
    fn notify(&self, cx: &ConnectionTo<Client>, session: &acp::SessionId, state: &str) {
        if self.message_id.is_none() && self.turn_id.is_none() {
            return;
        }
        let params = json!({
            "sessionId": session,
            "messageId": self.message_id,
            "turnId": self.turn_id,
            "state": state,
        });
        notify(cx, "_nyq/turn", params);
    }
}

/// A prompt with a `messageId`: its answer and text, once there are any.
#[derive(Default)]
struct Message {
    answer: Mutex<Option<(Reply, String)>>,
    done: tokio::sync::Notify,
}

impl Message {
    fn finish(&self, answer: &Reply, text: String) {
        *lock(&self.answer) = Some((answer.clone(), text));
        self.done.notify_waiters();
    }

    /// The answer for another prompt with the same id.
    async fn answer(&self) -> Reply {
        loop {
            let done = self.done.notified();
            tokio::pin!(done);
            done.as_mut().enable();
            if let Some((answer, text)) = lock(&self.answer).clone() {
                let text = serde_json::Map::from_iter([("text".to_string(), text.into())]);
                return answer.map(|a| as_repeated(with_fields(a, text)));
            }
            done.await;
        }
    }
}

// ---------------------------------------------------------------- steering

struct Steer {
    id: String,
    item: Item,
    bytes: usize,
}

/// Messages for the running turn.
#[derive(Default)]
struct Steers {
    queue: Mutex<Waiting>,
    arrived: tokio::sync::Notify,
    /// Stop at the next safe point (`_nyq/yield`).
    yields: AtomicBool,
}

#[derive(Default)]
struct Waiting {
    /// Prompts running or queued: a steer belongs to the first of them.
    prompts: usize,
    steers: VecDeque<Steer>,
    /// Ids the model has got, for `_nyq/withdraw`.
    placed: VecDeque<String>,
}

impl Steers {
    /// False: no turn to steer; the message should be a prompt.
    fn push(&self, steer: Steer) -> Result<bool, sdk::Error> {
        let mut q = lock(&self.queue);
        if q.prompts == 0 {
            return Ok(false);
        }
        if q.steers.iter().any(|s| s.id == steer.id) || q.placed.contains(&steer.id) {
            return Ok(true);
        }
        let waiting: usize = q.steers.iter().map(|s| s.bytes).sum();
        if steer.bytes > STEER_BYTES
            || q.steers.len() >= STEERS_WAITING
            || waiting + steer.bytes > STEERS_BYTES
        {
            return Err(refuse(
                "input_too_large",
                "a steering message can be 64 KiB, with at most 64 messages and 1 MiB waiting",
            ));
        }
        q.steers.push_back(steer);
        drop(q);
        self.arrived.notify_waiters();
        Ok(true)
    }

    fn withdraw(&self, id: &str) -> &'static str {
        let mut q = lock(&self.queue);
        let before = q.steers.len();
        q.steers.retain(|s| s.id != id);
        if q.steers.len() < before {
            "withdrawn"
        } else if q.placed.iter().any(|p| p == id) {
            "already_placed"
        } else {
            "unknown"
        }
    }

    fn take(&self) -> Vec<Steer> {
        let mut q = lock(&self.queue);
        let all: Vec<Steer> = q.steers.drain(..).collect();
        q.placed.extend(all.iter().map(|s| s.id.clone()));
        let old = q.placed.len().saturating_sub(1024);
        q.placed.drain(..old);
        all
    }

    /// A queued prompt was cancelled. Messages stay for the prompts left.
    fn skip(&self) -> Vec<String> {
        let mut q = lock(&self.queue);
        q.prompts = q.prompts.saturating_sub(1);
        if q.prompts > 0 {
            return Vec::new();
        }
        q.steers.drain(..).map(|s| s.id).collect()
    }

    /// The prompt is over. True: messages came too late for its last step and
    /// need another one. `ended` prompts leave them to the program instead.
    fn leave(&self, ended: bool) -> (bool, Vec<String>) {
        let mut q = lock(&self.queue);
        if !ended && !q.steers.is_empty() {
            return (true, Vec::new());
        }
        q.prompts = q.prompts.saturating_sub(1);
        (false, q.steers.drain(..).map(|s| s.id).collect())
    }
}

#[async_trait::async_trait]
impl crate::agent::Steering for Steers {
    async fn waiting(&self) {
        loop {
            let arrived = self.arrived.notified();
            tokio::pin!(arrived);
            arrived.as_mut().enable();
            if !lock(&self.queue).steers.is_empty() {
                return;
            }
            arrived.await;
        }
    }
}

// --------------------------------------------------------------- the turn's ui

/// The part of [`AcpUi`] for programs.
pub(super) struct Hooks {
    steers: Arc<Steers>,
    names: Names,
    /// The call about to start: id, tool and arguments.
    call: Option<(String, String, Value)>,
    /// The answer so far.
    said: String,
}

impl Hooks {
    pub fn said(&mut self, text: &str) {
        if self.said.len() + text.len() <= KEPT_TEXT {
            self.said.push_str(text);
        }
    }

    pub fn call(&mut self, id: &str, tool: &str, args: &Value) {
        self.call = Some((id.into(), tool.into(), args.clone()));
    }

    /// `rawInput` and `_meta` for the card of the call that starts.
    pub fn started(&self) -> Option<(Value, acp::Meta)> {
        let (id, tool, args) = self.call.as_ref()?;
        let text = args.to_string();
        let input = match text.len() > CARD_BYTES {
            true => json!({"preview": cut(&text, CARD_BYTES), "bytes": text.len()}),
            false => args.clone(),
        };
        Some((input, nyq_meta(json!({"tool": tool, "callId": id}))))
    }

    /// `_meta` for the card of the call that ended.
    pub fn ended(&mut self, tool: &str, output: &ToolOutput) -> acp::Meta {
        let call = self.call.take().filter(|(_, name, _)| name == tool);
        nyq_meta(json!({
            "tool": tool,
            "callId": call.map(|(id, ..)| id),
            "isError": output.is_error,
            "output": cut(&output.content, CARD_BYTES),
            "bytes": output.content.len(),
        }))
    }

    pub fn take_steering(&mut self, asker: &Asker) -> Vec<Item> {
        let mut items = Vec::new();
        for steer in self.steers.take() {
            if let Item::User { text, .. } = &steer.item {
                let chunk = acp::ContentChunk::new(text.clone().into())
                    .meta(nyq_meta(json!({"steer": true, "messageId": steer.id})));
                asker.notify(acp::SessionUpdate::UserMessageChunk(chunk));
            }
            items.push(steer.item);
        }
        items
    }

    pub fn steering(&self) -> Arc<dyn crate::agent::Steering> {
        self.steers.clone()
    }

    pub fn yields(&self) -> bool {
        self.steers.yields.load(Ordering::SeqCst)
    }

    /// The prompt is saved; the model has not been asked yet.
    pub fn accepted(&self, asker: &Asker) {
        self.names.notify(&asker.cx, &asker.session, "accepted");
    }
}

fn cut(text: &str, max: usize) -> &str {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn notify(cx: &ConnectionTo<Client>, method: &str, params: Value) {
    if let Ok(message) = sdk::UntypedMessage::new(method, params) {
        let _ = cx.send_notification(message);
    }
}

// ----------------------------------------------------------------- prompts

/// What a queued turn does.
enum Work {
    Prompt(Item, String),
    Resume,
}

/// `session/prompt`. Called where requests are read, so that prompts queue
/// in the order they arrive; the turn itself runs in its own task.
pub(super) async fn prompt(
    state: &Arc<State>,
    cx: ConnectionTo<Client>,
    req: acp::PromptRequest,
    responder: Responder<acp::PromptResponse>,
) {
    log_request("session/prompt", || req.session_id.to_string());
    let checked = state.get(&req.session_id).map_err(shaped).and_then(|live| {
        let names = Names::read(req.meta.as_ref())?;
        Ok((user_message(&req.prompt, &live.cwd)?, live, names))
    });
    let (item, live, names) = match checked {
        Ok(checked) => checked,
        Err(e) => return drop(responder.respond_with_result(Err(e))),
    };
    let mut work = Work::Prompt(item, prompt_text(&req.prompt));
    let mut entry = None;
    let mut repeated = false;
    if let Some(id) = &names.message_id {
        let known = lock(&live.lib.messages).get(id).cloned();
        if let Some(known) = known {
            tokio::spawn(async move {
                let answer = known.answer().await;
                let _ = responder.respond_with_result(answer);
            });
            return;
        }
        match saved_message(state, &live, id) {
            Saved::New => {}
            Saved::Done(answer) => {
                let _ = responder.respond(as_repeated(*answer));
                return;
            }
            // Its process died: the conversation has it, so go on from there.
            Saved::Open => {
                work = Work::Resume;
                repeated = true;
            }
        }
        let new = Arc::new(Message::default());
        lock(&live.lib.messages).insert(id.clone(), new.clone());
        entry = Some(new);
    }
    queue(cx, live, work, names, entry, repeated, responder).await;
}

/// `_nyq/resume`.
async fn resume(
    cx: ConnectionTo<Client>,
    live: Arc<Live>,
    names: Names,
    responder: Responder<Value>,
) {
    queue(cx, live, Work::Resume, names, None, false, responder.cast()).await;
}

#[allow(clippy::too_many_arguments)]
async fn queue(
    cx: ConnectionTo<Client>,
    live: Arc<Live>,
    work: Work,
    names: Names,
    entry: Option<Arc<Message>>,
    repeated: bool,
    responder: Responder<acp::PromptResponse>,
) {
    static NEXT: AtomicU64 = AtomicU64::new(1 << 32);
    let token = CancellationToken::new();
    let key = NEXT.fetch_add(1, Ordering::Relaxed);
    lock(&live.cancels).push((key, token.clone()));
    lock(&live.lib.steers.queue).prompts += 1;
    // Polled once here: a semaphore serves waiters in the order they came.
    let mut place = Box::pin(tokio::task::unconstrained(
        live.lib.order.clone().acquire_owned(),
    ));
    let at_once = futures::poll!(&mut place);
    let request_cancel = responder.cancellation();
    tokio::spawn(async move {
        let watcher = {
            let token = token.clone();
            tokio::spawn(async move {
                request_cancel.cancelled().await;
                token.cancel();
            })
        };
        let permit: Option<OwnedSemaphorePermit> = match at_once {
            std::task::Poll::Ready(permit) => permit.ok(),
            std::task::Poll::Pending => tokio::select! {
                biased;
                _ = token.cancelled() => None,
                permit = place => permit.ok(),
            },
        };
        let mut text = String::new();
        let answer = if permit.is_none() || token.is_cancelled() {
            let unused = live.lib.steers.skip();
            let mut fields = serde_json::Map::new();
            if !unused.is_empty() {
                fields.insert("unused".into(), json!(unused));
            }
            Ok(with_fields(prompt_response("cancelled"), fields))
        } else {
            names.notify(&cx, &live.id, "started");
            let session = live.id.0.to_string();
            let turn = turn(&cx, &live, work, names, &token, &mut text);
            crate::embed::keys::in_session(&session, turn).await
        };
        watcher.abort();
        lock(&live.cancels).retain(|(k, _)| *k != key);
        if let Some(entry) = entry {
            entry.finish(&answer, text);
        }
        drop(permit);
        let answer = match repeated {
            true => answer.map(as_repeated),
            false => answer,
        };
        let _ = responder.respond_with_result(answer);
    });
}

/// Run one turn and what was steered into it too late.
async fn turn(
    cx: &ConnectionTo<Client>,
    live: &Arc<Live>,
    work: Work,
    names: Names,
    token: &CancellationToken,
    said: &mut String,
) -> Reply {
    let message = names.message_id.clone();
    let steers = &live.lib.steers;
    let mut inner = live.inner.lock().await;
    let inner = &mut *inner;
    let pending = std::mem::take(&mut *lock(&live.pending));
    for change in pending {
        change.apply(inner);
    }
    inner.agent.permission_mode =
        crate::permissions::Mode::from_code(live.mode.load(Ordering::Relaxed));
    let asker = Arc::new(Asker {
        // Programs read them as messages.
        notices: false,
        cx: cx.clone(),
        session: live.id.clone(),
        cwd: live.cwd.clone(),
        mode: live.mode.clone(),
        log: live.lib.log.clone(),
    });
    let mark = |fields: Value| {
        if let Some(log) = &live.lib.log {
            log.write("turn", fields);
        }
    };
    let mut started = json!({"state": "started", "messageId": message});
    if let Work::Prompt(_, text) = &work {
        started["text"] = text.chars().take(STREAM_PROMPT).collect::<String>().into();
    }
    mark(started);
    // A command answered without a turn must not report the last one's.
    inner.agent.events.limit = None;
    let mut ui = AcpUi::new(asker, inner.agent.context_window);
    ui.embedded = true;
    ui.lib = Some(Hooks {
        steers: steers.clone(),
        names,
        call: None,
        said: String::new(),
    });
    let before = inner.agent.usage;
    let mut extra = serde_json::Map::new();
    let mut result = match work {
        Work::Prompt(item, text) => {
            if let Some(id) = &message {
                let at = inner.agent.session.as_ref().map(|s| length(&s.path));
                save_message(&inner.agent, json!({"type": "message", "id": id, "at": at}));
            }
            match crate::hooks::prompt_submit(&mut inner.agent, &text, token).await {
                _ if token.is_cancelled() => Ok(TurnEnd::Cancelled),
                Some(blocked) => {
                    ui.say(&blocked);
                    extra.insert("blocked".into(), true.into());
                    Ok(TurnEnd::Done)
                }
                None => inner.agent.turn(item, &mut ui, token.clone()).await,
            }
        }
        Work::Resume => match open_turn(&inner.agent) {
            OpenTurn::None => {
                extra.insert("idle".into(), true.into());
                Ok(TurnEnd::Done)
            }
            OpenTurn::Crashed(n) if n >= CRASHES => Err(Coded::new(
                "crash_loop",
                format!("the last {n} turns ended with their process; send a new prompt to go on"),
            )
            .into()),
            OpenTurn::Crashed(_) => inner.agent.continue_turn(&mut ui, token.clone()).await,
            OpenTurn::Yielded => inner.agent.pick_up_turn(&mut ui, token.clone()).await,
        },
    };
    let mut yielded = false;
    let unused = loop {
        if steers.yields.swap(false, Ordering::SeqCst) {
            yielded = matches!(open_turn(&inner.agent), OpenTurn::Yielded);
        }
        let ended = yielded || !matches!(result, Ok(TurnEnd::Done));
        let (more, unused) = steers.leave(ended);
        if !more {
            break unused;
        }
        let mut late = ui.take_steering().into_iter();
        if let Some(last) = late.next_back() {
            late.for_each(|item| inner.agent.push_counted(item));
            result = inner.agent.turn(last, &mut ui, token.clone()).await;
        }
    };
    ui.stop_live();
    ui.end_retry();
    ui.send_usage(inner.agent.context_tokens, inner.agent.context_window);
    let reason = inner.agent.stop_reason(&result);
    // These end the turn with their own stop reason; say why as well.
    if let (Err(e), "output_limit" | "refused") = (&result, reason) {
        ui.notice(&format!("{e:#}"));
    }
    if yielded {
        extra.insert("yielded".into(), true.into());
    }
    if !unused.is_empty() {
        extra.insert("unused".into(), json!(unused));
    }
    if let Some(usage) = spent(&before, &inner.agent.usage) {
        extra.insert("usage".into(), usage);
    }
    mark(json!({"state": "ended", "messageId": message, "reason": reason}));
    if let Some(lib) = &mut ui.lib {
        *said = std::mem::take(&mut lib.said);
    }
    let answer = match result {
        Err(_) if token.is_cancelled() => prompt_response("cancelled"),
        Err(e) if reason == "error" => {
            let mut error = coded(e);
            if let Some(Value::Object(data)) = &mut error.data {
                data.append(&mut extra);
            }
            return Err(error);
        }
        _ => prompt_response(reason),
    };
    let answer = with_fields(answer, extra);
    if let (Some(id), false) = (&message, yielded) {
        let done = json!({"type": "message_done", "id": id, "text": said, "answer": answer});
        save_message(&inner.agent, done);
    }
    Ok(answer)
}

/// Add `fields` to `_meta.nyq`.
fn with_fields(
    mut answer: acp::PromptResponse,
    fields: serde_json::Map<String, Value>,
) -> acp::PromptResponse {
    if fields.is_empty() {
        return answer;
    }
    let meta = answer.meta.get_or_insert_with(Default::default);
    let own = meta.entry("nyq").or_insert_with(|| json!({}));
    if let Value::Object(own) = own {
        own.extend(fields);
    }
    answer
}

fn as_repeated(answer: acp::PromptResponse) -> acp::PromptResponse {
    let fields = [("repeated".to_string(), Value::Bool(true))];
    with_fields(answer, serde_json::Map::from_iter(fields))
}

/// What the turn used, or None when the provider reports nothing.
fn spent(before: &Usage, after: &Usage) -> Option<Value> {
    let used = |f: fn(&Usage) -> u64| f(after).saturating_sub(f(before));
    let (input, output) = (used(|u| u.input_tokens), used(|u| u.output_tokens));
    (input + output > 0).then(|| {
        json!({
            "inputTokens": input,
            "outputTokens": output,
            "cacheReadTokens": used(|u| u.cached_tokens),
            "cacheWriteTokens": used(|u| u.cache_write_tokens),
            "reasoningTokens": used(|u| u.reasoning_tokens),
        })
    })
}

/// The user message of a prompt or steer; images are checked before
/// anything is stored or sent.
fn user_message(blocks: &[acp::ContentBlock], cwd: &Path) -> Result<Item, sdk::Error> {
    let too_large = |bytes: usize, limit: usize, what: &str| {
        let why = format!("{what} is {bytes} bytes; the limit is {limit}");
        let mut error = refuse("input_too_large", why);
        error.data = Some(json!({"code": "input_too_large", "bytes": bytes, "limit": limit}));
        error
    };
    let bytes = serde_json::to_vec(blocks).map_or(0, |b| b.len());
    if bytes > PROMPT_BYTES {
        return Err(too_large(bytes, PROMPT_BYTES, "the prompt"));
    }
    let (mut count, mut total) = (0, 0);
    let mut notes = Vec::new();
    let mut kept = Vec::new();
    for block in blocks {
        let acp::ContentBlock::Image(image) = block else {
            kept.push(block.clone());
            continue;
        };
        if image.data.is_empty() {
            kept.push(block.clone());
            continue;
        }
        let bad = |why: String| refuse("invalid_image", format!("image {}: {why}", count + 1));
        use base64::Engine as _;
        let data = base64::engine::general_purpose::STANDARD
            .decode(&image.data)
            .map_err(|_| bad("the data is not base64".into()))?;
        let checked = crate::tools::image::image_from_bytes(&data, &image.mime_type)
            .map_err(|e| bad(e.to_string()))?;
        count += 1;
        let named = image.uri.as_deref().filter(|uri| uri.len() <= 512);
        if let Some(uri) = named {
            notes.push(format!("[Image {count} is {uri}]"));
        }
        // The turn goes on without an image no provider takes.
        if let Some(why) = crate::tools::image::too_large(&checked) {
            notes.push(format!("[Image {count} was left out: {why}]"));
            continue;
        }
        total += data.len();
        kept.push(block.clone());
    }
    if count > PROMPT_IMAGES {
        let why = format!("a prompt can have {PROMPT_IMAGES} images, not {count}");
        return Err(refuse("invalid_image", why));
    }
    if total > PROMPT_IMAGE_BYTES {
        return Err(too_large(
            total,
            PROMPT_IMAGE_BYTES,
            "the prompt's image data",
        ));
    }
    let mut item = user_item(&kept, cwd).map_err(shaped)?;
    if let Item::User { text, .. } = &mut item {
        for note in notes {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&note);
        }
    }
    let empty = matches!(&item, Item::User { text, images, .. } if text.trim().is_empty() && images.is_empty());
    if empty {
        return Err(refuse("invalid_params", "the prompt is empty"));
    }
    Ok(item)
}

// --------------------------------------------------- turns across processes

fn save_message(agent: &Agent, record: Value) {
    if let Some(session) = &agent.session {
        if let Err(e) = session::append_meta(&session.path, &record, false) {
            warn(format!("saving the message id: {e:#}"));
        }
    }
}

enum Saved {
    New,
    Open,
    Done(Box<acp::PromptResponse>),
}

fn length(transcript: &Path) -> u64 {
    std::fs::metadata(transcript).map_or(0, |m| m.len())
}

/// Whether the transcript has a user message from byte `at` on.
fn prompted_after(transcript: &Path, at: u64) -> bool {
    let read = || -> std::io::Result<bool> {
        let mut file = std::fs::File::open(transcript)?;
        file.seek(std::io::SeekFrom::Start(at))?;
        for line in std::io::BufReader::new(file).split(b'\n') {
            let item = serde_json::from_slice::<Item>(&line?);
            if matches!(item, Ok(Item::User { .. })) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    read().unwrap_or(false)
}

/// What an earlier process did with message `id`.
fn saved_message(state: &State, live: &Live, id: &str) -> Saved {
    let path = state.sessions_dir().join(format!("{}.jsonl", live.id));
    let mut saved = Saved::New;
    for record in session::meta_records(&path) {
        if record["id"] != id {
            continue;
        }
        match record["type"].as_str() {
            // Without its prompt in the conversation, for example when nyq
            // stopped during a hook, it never got anywhere: run it now.
            Some("message") => {
                saved = match record["at"].as_u64() {
                    Some(at) if !prompted_after(&path, at) => Saved::New,
                    _ => Saved::Open,
                }
            }
            Some("message_done") => {
                if let Ok(answer) = serde_json::from_value(record["answer"].clone()) {
                    let text = [("text".to_string(), record["text"].clone())];
                    let answer = with_fields(answer, serde_json::Map::from_iter(text));
                    saved = Saved::Done(Box::new(answer));
                }
            }
            _ => {}
        }
    }
    saved
}

enum OpenTurn {
    None,
    /// Its process ended while it ran; how many turns in a row did.
    Crashed(usize),
    /// It stopped at a safe point to go on later.
    Yielded,
}

/// The turn the conversation stopped in, if it did not finish.
fn open_turn(agent: &Agent) -> OpenTurn {
    let answered = matches!(agent.items.last(), None | Some(Item::Assistant { .. }));
    let Some(session) = agent.session.as_ref().filter(|_| !answered) else {
        return OpenTurn::None;
    };
    let records = events::tail(&session.path, usize::MAX);
    let mut crashed = 0;
    let turns = records.iter().rev().filter(|r| r["agent"] == "root");
    for record in turns {
        match record["kind"].as_str() {
            Some("turn_start") => crashed += 1,
            Some("turn_end") if crashed == 0 => {
                return match record["outcome"].as_str() {
                    Some("done") => OpenTurn::Yielded,
                    _ => OpenTurn::None,
                }
            }
            Some("turn_end") => break,
            _ => {}
        }
    }
    match crashed {
        0 => OpenTurn::None,
        n => OpenTurn::Crashed(n),
    }
}

// ------------------------------------------------------------- checkpoints

/// A conversation outside nyq's files. Opaque to the program.
#[derive(Deserialize, serde::Serialize)]
struct Checkpoint {
    nyq_checkpoint: u32,
    provider: String,
    model: String,
    tools: Vec<String>,
    items: Vec<Item>,
}

fn tool_names(agent: &Agent) -> Vec<String> {
    let mut names: Vec<String> = agent
        .tools
        .advertised()
        .into_iter()
        .map(|s| s.name)
        .collect();
    names.sort();
    names
}

fn checkpoint(agent: &Agent) -> Result<Value, sdk::Error> {
    let saved = Checkpoint {
        nyq_checkpoint: 1,
        provider: agent.provider.name().into(),
        model: agent.provider.model().into(),
        tools: tool_names(agent),
        items: agent.items.clone(),
    };
    let text = serde_json::to_string(&saved).map_err(internal)?;
    if text.len() > CHECKPOINT_BYTES {
        let why = format!(
            "the checkpoint is {} bytes; the limit is {CHECKPOINT_BYTES}",
            text.len()
        );
        return Err(refuse("checkpoint_too_large", why));
    }
    Ok(json!({"checkpoint": text}))
}

/// The conversation in `text`, saved into `session`.
pub(super) fn restore(text: &str, session: &mut Session) -> Result<Restored, sdk::Error> {
    let bad = || refuse("invalid_checkpoint", "this is not a checkpoint of this nyq");
    if text.len() > CHECKPOINT_BYTES {
        return Err(bad());
    }
    let saved: Checkpoint = serde_json::from_str(text).map_err(|_| bad())?;
    if saved.nyq_checkpoint != 1 {
        return Err(bad());
    }
    let mut save = || -> anyhow::Result<()> {
        for item in &saved.items {
            session.append(item)?;
        }
        session.flush()
    };
    save().map_err(coded)?;
    Ok(Restored(saved))
}

pub(super) struct Restored(Checkpoint);

impl Restored {
    pub fn take_items(&mut self) -> Vec<Item> {
        std::mem::take(&mut self.0.items)
    }

    /// `_meta` naming what differs from when the checkpoint was made.
    pub fn mismatch(&self, agent: &Agent) -> Option<acp::Meta> {
        let model = (agent.provider.name(), agent.provider.model());
        let changed: Vec<&str> = [
            (model != (&self.0.provider, &self.0.model), "model"),
            (tool_names(agent) != self.0.tools, "tools"),
        ]
        .into_iter()
        .filter_map(|(changed, what)| changed.then_some(what))
        .collect();
        (!changed.is_empty()).then(|| nyq_meta(json!({"checkpointMismatch": changed})))
    }
}

// ----------------------------------------------------------- stored updates

/// The characters of a prompt that are kept with the start of its turn.
const STREAM_PROMPT: usize = 16 * 1024;

/// A session's updates on disk, numbered from 1: `<id>.stream`, JSON lines.
pub(super) struct StreamLog {
    path: PathBuf,
    file: Mutex<Option<(std::fs::File, u64, u64)>>,
}

fn stream_path(session: &Path) -> PathBuf {
    session.with_extension("stream")
}

impl StreamLog {
    fn open(session: &Path) -> Self {
        Self {
            path: stream_path(session),
            file: Mutex::new(None),
        }
    }

    /// Append an update (`update`) or the start or end of a turn (`turn`).
    pub fn write(&self, kind: &str, value: Value) {
        let mut open = lock(&self.file);
        if open.is_none() {
            // Opened with the first update: an unused session leaves no file.
            let (events, _) = read_stream(&self.path, 0, usize::MAX);
            let last = events.last().and_then(|e| e["seq"].as_u64()).unwrap_or(0);
            let bytes = std::fs::metadata(&self.path).map_or(0, |m| m.len());
            match crate::tools::safeio::open_append_private(&self.path, true) {
                Ok(mut file) => {
                    // A line cut off by a crash ends here.
                    if bytes > 0 && !ends_with_newline(&self.path) {
                        let _ = file.write_all(b"\n");
                    }
                    *open = Some((file, last, bytes));
                }
                Err(e) => return warn(format!("{}: {e}", self.path.display())),
            }
        }
        let Some((file, seq, bytes)) = open.as_mut() else {
            return;
        };
        if *bytes > STREAM_BYTES {
            return;
        }
        *seq += 1;
        let mut line = json!({"seq": seq, kind: value}).to_string();
        *bytes += line.len() as u64 + 1;
        if *bytes > STREAM_BYTES {
            line = json!({"seq": seq, "full": true}).to_string();
        }
        line.push('\n');
        let _ = file.write_all(line.as_bytes());
    }
}

fn ends_with_newline(path: &Path) -> bool {
    let last = || -> std::io::Result<u8> {
        let mut file = std::fs::File::open(path)?;
        file.seek(std::io::SeekFrom::End(-1))?;
        let mut byte = [0];
        std::io::Read::read_exact(&mut file, &mut byte)?;
        Ok(byte[0])
    };
    last().is_ok_and(|b| b == b'\n')
}

/// The stored events after `after`, at most `limit`, and whether more follow.
fn read_stream(path: &Path, after: u64, limit: usize) -> (Vec<Value>, bool) {
    let Ok(file) = crate::tools::safeio::open_read_private(path, false) else {
        return (Vec::new(), false);
    };
    let mut events = Vec::new();
    let mut bytes = 0;
    for line in std::io::BufReader::new(file).split(b'\n') {
        let Ok(line) = line else { break };
        let Ok(event) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if event["seq"].as_u64().is_none_or(|seq| seq <= after) {
            continue;
        }
        if events.len() >= limit || bytes > 1024 * 1024 && limit != usize::MAX {
            return (events, true);
        }
        bytes += line.len();
        events.push(event);
    }
    (events, false)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct StreamParams {
    session_id: String,
    #[serde(default)]
    after: u64,
    /// Wait this long for something new.
    #[serde(default)]
    wait_ms: u64,
}

/// `_nyq/stream`: works for any saved session, whichever process runs it.
async fn stream(state: &State, p: StreamParams) -> Result<Value, sdk::Error> {
    if uuid::Uuid::parse_str(&p.session_id).is_err() {
        let why = format!("unknown session {}", p.session_id);
        return Err(refuse("unknown_session", why));
    }
    let session = state.sessions_dir().join(format!("{}.jsonl", p.session_id));
    let path = stream_path(&session);
    let until = std::time::Instant::now() + Duration::from_millis(p.wait_ms.min(30_000));
    let mut seen = None;
    loop {
        let size = std::fs::metadata(&path).map_or(0, |m| m.len());
        if seen != Some(size) {
            seen = Some(size);
            let (path, after) = (path.clone(), p.after);
            let read = tokio::task::spawn_blocking(move || read_stream(&path, after, 500));
            let (events, more) = read.await.map_err(internal)?;
            if !events.is_empty() || p.wait_ms == 0 {
                return Ok(stream_reply(&session, p.after, events, more));
            }
        }
        if std::time::Instant::now() >= until {
            return Ok(stream_reply(&session, p.after, Vec::new(), false));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn stream_reply(session: &Path, after: u64, events: Vec<Value>, more: bool) -> Value {
    let next = events.last().and_then(|e| e["seq"].as_u64());
    let running = events::turn_running(session) == Some(true) && session::is_open(session);
    json!({
        "events": events,
        "next": next.unwrap_or(after),
        "more": more,
        "running": running,
    })
}

// ---------------------------------------------------------------- requests

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SteerParams {
    session_id: acp::SessionId,
    message_id: String,
    prompt: Vec<acp::ContentBlock>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SessionParams {
    session_id: acp::SessionId,
    #[serde(default)]
    message_id: Option<String>,
    #[serde(default)]
    turn_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ModelParams {
    session_id: acp::SessionId,
    provider: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    fast: Option<bool>,
}

/// Any request `serve` has no handler for. Quick ones are answered here, in
/// order; the others get their own task.
pub(super) async fn request(
    state: &Arc<State>,
    cx: ConnectionTo<Client>,
    message: sdk::UntypedMessage,
    responder: Responder<Value>,
) -> Result<sdk::Handled<(sdk::UntypedMessage, Responder<Value>)>, sdk::Error> {
    if !state.opts.embedded || !message.method.starts_with("_nyq/") {
        return Ok(sdk::Handled::No {
            message: (message, responder),
            retry: false,
        });
    }
    let sdk::UntypedMessage {
        method,
        params: raw,
    } = message;
    let answer = match method.as_str() {
        "_nyq/steer" => steer(state, raw),
        "_nyq/withdraw" => params::<SessionParams>(raw).and_then(|p| {
            let live = state.get(&p.session_id).map_err(shaped)?;
            let id = p.message_id.unwrap_or_default();
            Ok(json!({"result": live.lib.steers.withdraw(&id)}))
        }),
        "_nyq/yield" => params::<SessionParams>(raw).and_then(|p| {
            let live = state.get(&p.session_id).map_err(shaped)?;
            let running = lock(&live.lib.steers.queue).prompts > 0;
            live.lib.steers.yields.store(running, Ordering::SeqCst);
            Ok(json!({"running": running}))
        }),
        "_nyq/resume" => {
            let found = params::<SessionParams>(raw).and_then(|p| {
                let names = Names {
                    message_id: p.message_id,
                    turn_id: p.turn_id,
                };
                Ok((state.get(&p.session_id).map_err(shaped)?, names))
            });
            match found {
                Ok((live, names)) => {
                    resume(cx, live, names, responder).await;
                    return Ok(sdk::Handled::Yes);
                }
                Err(e) => Err(e),
            }
        }
        "_nyq/session" | "_nyq/checkpoint" | "_nyq/models" | "_nyq/stream" => {
            let state = state.clone();
            tokio::spawn(async move {
                let answer = match method.as_str() {
                    "_nyq/session" => set_model(&state, raw).await,
                    "_nyq/models" => Ok(list_models(&state).await),
                    "_nyq/stream" => match params(raw) {
                        Ok(p) => stream(&state, p).await,
                        Err(e) => Err(e),
                    },
                    _ => match params::<SessionParams>(raw)
                        .and_then(|p| state.get(&p.session_id).map_err(shaped))
                    {
                        Ok(live) => checkpoint(&live.inner.lock().await.agent),
                        Err(e) => Err(e),
                    },
                };
                let _ = responder.respond_with_result(answer);
            });
            return Ok(sdk::Handled::Yes);
        }
        _ => Err(sdk::Error::method_not_found()),
    };
    responder.respond_with_result(answer)?;
    Ok(sdk::Handled::Yes)
}

fn steer(state: &Arc<State>, raw: Value) -> Result<Value, sdk::Error> {
    let p: SteerParams = params(raw)?;
    let live = state.get(&p.session_id).map_err(shaped)?;
    let steer = Steer {
        bytes: serde_json::to_vec(&p.prompt).map_or(0, |b| b.len()),
        item: user_message(&p.prompt, &live.cwd)?,
        id: p.message_id,
    };
    Ok(json!({"steered": live.lib.steers.push(steer)?}))
}

async fn set_model(state: &Arc<State>, raw: Value) -> Result<Value, sdk::Error> {
    let p: ModelParams = params(raw)?;
    let live = state.get(&p.session_id).map_err(shaped)?;
    let now = lock(&live.picker).clone();
    let provider = p.provider.clone().unwrap_or_else(|| now.provider.clone());
    let moved = provider != now.provider;
    let choice = ModelChoice {
        model: match (&p.model, moved) {
            (Some(model), _) => model.clone(),
            (None, false) => now.model.clone(),
            (None, true) => {
                let named = config::provider_with_notice(&state.home, Some(&provider), None).1;
                named.map_err(coded)?.model().to_string()
            }
        },
        provider,
        ..Default::default()
    };
    let mut built = if state.opts.library.skip_listing || state.list_models {
        models::build(&state.home, &choice, None).map_err(coded)?
    } else {
        // Tests have one provider.
        (state.make_provider)().map_err(coded)?
    };
    // The effort and fast mode stay where the new model has them.
    let keep = now.effort.clone().filter(|e| built.efforts().contains(e));
    tune(state, built.as_mut(), p.effort.clone().or(keep), p.fast).await?;
    if p.fast.is_none() && now.fast {
        built.set_fast(crate::provider::listed_fast(built.name(), built.model()));
    }
    let window = config::context_window_for(built.name(), built.context_window());
    let next = Picker {
        provider: built.name().into(),
        model: built.model().into(),
        effort: built.effort().map(str::to_string),
        own_efforts: built.efforts(),
        fast: built.fast(),
        ..now
    };
    let answer = json!({
        "provider": next.provider,
        "model": next.model,
        "effort": next.effort,
        "fast": next.fast,
    });
    *lock(&live.picker) = next;
    let change = Change::Provider(built, window);
    match live.inner.try_lock() {
        Ok(mut inner) => change.apply(&mut inner),
        // A turn is running: apply it before the next one.
        Err(_) => lock(&live.pending).push(change),
    }
    Ok(answer)
}

async fn list_models(state: &State) -> Value {
    let (choices, warnings) = models::list(&state.home).await;
    let models: Vec<Value> = choices
        .into_iter()
        .map(|c| {
            json!({
                "fast": crate::provider::listed_fast(&c.provider, &c.model),
                "provider": c.provider,
                "model": c.model,
                "contextWindow": c.context_window,
                "efforts": c.efforts,
                "price": c.price,
            })
        })
        .collect();
    json!({"models": models, "warnings": warnings})
}

// ------------------------------------------------------ what nyq asks for

/// Connect diagnostics and keys to the program on `cx`.
pub(super) fn connect(state: &State, cx: &ConnectionTo<Client>) {
    if !state.opts.embedded {
        return;
    }
    if state.opts.library.events {
        let cx = cx.clone();
        events::set_sink(Some(Arc::new(move |session: &str, record: &Value| {
            let mut event = record.clone();
            event["sessionId"] = match session {
                "" => Value::Null,
                id => id.into(),
            };
            notify(&cx, crate::embed::EVENT_METHOD, event);
        })));
    }
    if state.opts.library.credentials {
        crate::embed::keys::set_asker(Some(Arc::new(AskKey(cx.clone()))));
    }
}

struct AskKey(ConnectionTo<Client>);

#[async_trait::async_trait]
impl crate::embed::keys::Asker for AskKey {
    async fn key(
        &self,
        provider: &str,
        session: Option<&str>,
        model: &str,
    ) -> anyhow::Result<Option<String>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Key {
            api_key: Option<String>,
        }
        let params = json!({"provider": provider, "sessionId": session, "model": model});
        let request = sdk::UntypedMessage::new(crate::embed::CREDENTIALS_METHOD, params)?;
        let failed = |why: String| Coded::new("auth", why);
        let answer = self.0.send_request(request).block_task().await;
        let answer = answer.map_err(|e| failed(e.message.clone()))?;
        // The answer holds a key: never quote it.
        let key: Key = serde_json::from_value(answer)
            .map_err(|_| failed("the answer must be {\"apiKey\": \"…\"}".into()))?;
        Ok(key.api_key)
    }
}

// -------------------------------------------------------------- host tools

/// The images of a tool's reply, checked, or what is wrong with them.
pub(super) fn tool_images(given: &[(String, String)]) -> Result<Vec<Image>, String> {
    use base64::Engine as _;
    if given.len() > PROMPT_IMAGES {
        return Err(format!("a result can have {PROMPT_IMAGES} images"));
    }
    let check = |(i, (mime, data)): (usize, &(String, String))| {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| format!("image {}: the data is not base64", i + 1))?;
        crate::tools::image::image_from_bytes(&bytes, mime)
            .map_err(|e| format!("image {}: {e}", i + 1))
    };
    given.iter().enumerate().map(check).collect()
}

/// Models sometimes send a number, boolean, list or object as its JSON text.
/// Turn it into the type `schema` asks for, where that is clear.
pub(super) fn fit_schema(value: &mut Value, schema: &Value) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                fit_schema(value, &schema["properties"][key.as_str()]);
            }
        }
        Value::Array(items) => {
            for item in items {
                fit_schema(item, &schema["items"]);
            }
        }
        Value::String(text) => {
            let parsed = serde_json::from_str::<Value>(text).ok();
            let fits = parsed.filter(|v| match schema["type"].as_str() {
                Some("integer") => v.is_i64() || v.is_u64(),
                Some("number") => v.is_number(),
                Some("boolean") => v.is_boolean(),
                Some("array") => v.is_array(),
                Some("object") => v.is_object(),
                _ => false,
            });
            if let Some(fits) = fits {
                *value = fits;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "library_tests.rs"]
mod tests;
