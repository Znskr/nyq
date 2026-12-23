"""The nyq coding agent as a library.

    import nyq

    with nyq.Agent(model="claude-haiku-5-5", provider="anthropic") as agent:
        for event in agent.session().prompt("What does this repo do?"):
            if event.type == "text_delta":
                print(event.text, end="", flush=True)
"""

from __future__ import annotations

import base64
import ctypes
import json
import os
import sys
import threading
import time
import uuid
from dataclasses import dataclass, field
from inspect import Parameter, signature
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List, Mapping, Optional, Sequence, Tuple, Union

__all__ = [
    "Agent", "CredentialRequest", "Event", "Image", "Model", "NyqError", "PermissionRequest", "Question", "Resource",
    "Result", "Session", "Steer", "StreamEvent", "Tool", "ToolContext", "ToolResult", "Turn", "Usage", "check",
    "version",
]


class NyqError(Exception):
    """The engine refused a request, or stopped. `code` is stable, such as
    `auth`, `rate_limited` or `closed`; `data` has details, if there are any."""

    def __init__(self, message: str, code: str = "error", data: Any = None) -> None:
        super().__init__(message)
        self.code = code
        self.data = data


def _load() -> ctypes.CDLL:
    name = {"darwin": "libnyq_ffi.dylib", "win32": "nyq_ffi.dll"}.get(sys.platform, "libnyq_ffi.so")
    explicit = os.environ.get("NYQ_LIBRARY")
    bundled = Path(__file__).with_name(name)
    lib = ctypes.CDLL(explicit or (str(bundled) if bundled.exists() else name))
    # Owned strings stay void pointers: c_char_p would copy and leak them.
    signatures = {
        "nyq_version": (ctypes.c_char_p, []),
        "nyq_start": (ctypes.c_uint32, [ctypes.c_char_p]),
        "nyq_send": (ctypes.c_int, [ctypes.c_uint32, ctypes.c_char_p]),
        "nyq_recv": (ctypes.c_void_p, [ctypes.c_uint32, ctypes.c_uint32]),
        "nyq_is_open": (ctypes.c_int, [ctypes.c_uint32]),
        "nyq_close": (None, [ctypes.c_uint32]),
        "nyq_last_error": (ctypes.c_void_p, []),
        "nyq_last_error_code": (ctypes.c_char_p, []),
        "nyq_check": (ctypes.c_void_p, [ctypes.c_char_p]),
        "nyq_string_free": (None, [ctypes.c_void_p]),
    }
    for fn, (result, args) in signatures.items():
        getattr(lib, fn).restype = result
        getattr(lib, fn).argtypes = args
    return lib


_lib: Optional[ctypes.CDLL] = None
_lib_lock = threading.Lock()


def _library() -> ctypes.CDLL:
    global _lib
    with _lib_lock:
        if _lib is None:
            _lib = _load()
        return _lib


def _take(lib: ctypes.CDLL, pointer: Optional[int]) -> Optional[str]:
    if not pointer:
        return None
    try:
        return ctypes.string_at(pointer).decode("utf-8")
    finally:
        lib.nyq_string_free(pointer)


def _failure(lib: ctypes.CDLL, fallback: str) -> NyqError:
    message = _take(lib, lib.nyq_last_error()) or fallback
    return NyqError(message, (lib.nyq_last_error_code() or b"").decode() or "error")


def version() -> str:
    return _library().nyq_version().decode()


def check(**options: Any) -> Dict[str, Any]:
    """Whether an `Agent` with these options could start here, without starting
    it: `ok`, `version`, `apiRevision`, `platform`, `running` and, when not ok,
    `error` with its `code` and `message`."""
    lib = _library()
    options.setdefault("cwd", os.getcwd())
    config = json.dumps(_config(**options)).encode()
    return json.loads(_take(lib, lib.nyq_check(config)) or "{}")


@dataclass
class Image:
    """A PNG, JPEG, GIF or WebP image: its bytes and media type. `source` names
    the original for the model, such as a URL in your app."""

    data: bytes
    mime_type: str = "image/png"
    source: Optional[str] = None

    def _block(self) -> Dict[str, Any]:
        block = {"type": "image", "mimeType": self.mime_type, "data": base64.b64encode(self.data).decode()}
        return {**block, "uri": self.source} if self.source else block


@dataclass
class Resource:
    """Text to attach to a prompt, with a URI that names it."""

    uri: str
    text: str

    def _block(self) -> Dict[str, Any]:
        return {"type": "resource", "resource": {"uri": self.uri, "text": self.text}}


Part = Union[str, Image, Resource, Dict[str, Any]]
Input = Union[Part, Sequence[Part]]


def _blocks(content: Input) -> List[Dict[str, Any]]:
    parts = [content] if isinstance(content, (str, Image, Resource, dict)) else content
    blocks = []
    for part in parts:
        if isinstance(part, str):
            blocks.append({"type": "text", "text": part})
        else:
            blocks.append(part if isinstance(part, dict) else part._block())
    return blocks


@dataclass
class ToolContext:
    """About one call of a tool. `cancelled` is set when nobody waits for the
    result any more; `context` is what `Session.prompt` was given."""

    session_id: str
    call_id: str
    context: Any
    cancelled: threading.Event


@dataclass
class ToolResult:
    """A tool result with images (at most 8), or an error for the model."""

    text: str = ""
    images: Sequence[Image] = ()
    is_error: bool = False


@dataclass
class Tool:
    """A Python function the model can call. `run` gets the arguments as a dict
    and, if it takes a second argument, a `ToolContext`. It returns text,
    anything `json.dumps` takes, or a `ToolResult`. Calls of `read_only` tools
    may run at the same time."""

    name: str
    description: str
    run: Callable[..., Any]
    input_schema: Dict[str, Any] = field(default_factory=lambda: {"type": "object", "properties": {}})
    needs_approval: bool = False
    read_only: bool = False


@dataclass
class PermissionRequest:
    """nyq asks before a call. Answer with an option's `optionId`, or a bool.

    Decide on `tool` and `detail`, which is the whole action: for `bash`, the
    exact command. `title` is shortened, for showing only."""

    session_id: str
    title: str
    tool: str
    detail: str
    tool_call: Dict[str, Any]
    options: List[Dict[str, Any]]


@dataclass
class CredentialRequest:
    """nyq needs the key for a request to `provider`. `session_id` is None for
    work outside a turn, such as listing models."""

    provider: str
    model: str
    session_id: Optional[str]


@dataclass
class Question:
    """An MCP server asks the user: for a form (`schema`), or to open `url`.
    Answer with the form's values (`{}` for a URL), or None to decline."""

    session_id: Optional[str]
    message: str
    schema: Optional[Dict[str, Any]]
    url: Optional[str]


@dataclass
class Event:
    """`text_delta` and `thinking_delta` carry `text`, and so does `notice`, a
    status message from nyq rather than the model. `tool_start` has the call's
    `id`, `name` and `input`; `tool_end` has `id`, `name`, `text` and
    `is_error`. `user_message` is a steering message (`id`, `text`) the model
    now has. `tool_call` and `tool_update` carry what to show of a call in
    `data`. `done` ends the turn. Any other ACP update keeps its own name.
    `data` is always the raw message."""

    type: str
    text: str = ""
    data: Dict[str, Any] = field(default_factory=dict)
    id: str = ""
    name: str = ""
    input: Any = None
    is_error: bool = False


@dataclass
class StreamEvent(Event):
    """An event read back with `Session.stream`. `seq` is the cursor to go on
    from. `turn_started` and `done` mark turns; `data` has the
    `messageId`, the prompt's `text` at the start and a `reason` at the end."""

    seq: int = 0


@dataclass
class Usage:
    """Tokens of one turn. Cached and reasoning tokens are part of the input
    and output counts."""

    input_tokens: int = 0
    output_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    reasoning_tokens: int = 0


@dataclass
class Result:
    """`stop_reason` is `end_turn`, `cancelled`, `max_tokens` (the reply kept
    reaching the output limit), `max_turn_requests` (`limit` says which) or
    `refusal`. `usage` is None when the provider reports none. `repeated`: the
    `message_id` was known, so nothing ran again. `yielded`: the turn stopped to
    go on later (`Session.resume`). `idle`: there was nothing to resume.
    `unused`: ids of steering messages the turn never took."""

    text: str
    stop_reason: str
    usage: Optional[Usage] = None
    limit: Optional[str] = None
    repeated: bool = False
    yielded: bool = False
    idle: bool = False
    unused: List[str] = field(default_factory=list)


@dataclass
class Model:
    provider: str
    id: str
    context_window: Optional[int]
    efforts: List[str]
    fast: bool
    price: Optional[str]


_NAMES = {
    "agent_message_chunk": "text_delta",
    "agent_thought_chunk": "thinking_delta",
    "tool_call_update": "tool_update",
}


def _events(update: Dict[str, Any]) -> List[Event]:
    """The events of one `session/update`."""
    kind = update.get("sessionUpdate", "")
    content = update.get("content")
    text = content.get("text", "") if isinstance(content, dict) else ""
    nyq = (update.get("_meta") or {}).get("nyq") or {}
    if nyq.get("steer"):
        return [Event("user_message", text, update, id=nyq.get("messageId", ""))]
    events = [Event("notice" if nyq.get("notice") else _NAMES.get(kind, kind), text, update)]
    if kind in ("tool_call", "tool_call_update") and "tool" in nyq:
        call = {"id": nyq.get("callId") or update.get("toolCallId", ""), "name": nyq["tool"]}
        if "output" in nyq:
            events.append(Event("tool_end", nyq["output"], update, is_error=nyq.get("isError", False), **call))
        else:
            events.append(Event("tool_start", "", update, input=update.get("rawInput"), **call))
    return events


def _drop_none(values: Dict[str, Any]) -> Dict[str, Any]:
    return {k: v for k, v in values.items() if v is not None}


def _config(
    *,
    cwd: Union[str, Path, None] = None,
    home: Union[str, Path, None] = None,
    helper_path: Union[str, Path, None] = None,
    add_dirs: Sequence[Union[str, Path]] = (),
    tools: Sequence[Tool] = (),
    credentials: Any = None,
    on_event: Any = None,
    stream_log: bool = False,
    skills: Sequence[Dict[str, Any]] = (),
    **rest: Any,
) -> Dict[str, Any]:
    names = {
        "provider": "provider", "model": "model", "permission_mode": "permissionMode", "sandbox": "sandbox",
        "allow_network": "allowNetwork", "profile": "profile", "settings": "settings", "effort": "effort",
        "system_prompt": "systemPrompt", "fast": "fast", "api_key": "apiKey", "base_url": "baseUrl",
        "providers": "providers", "instructions": "instructions", "builtin_tools": "builtinTools",
    }
    unknown = [k for k in rest if k not in names]
    if unknown:
        raise TypeError(f"unknown option {unknown[0]}")
    return _drop_none({
        **{names[k]: v for k, v in rest.items()},
        "cwd": str(Path(cwd).resolve()) if cwd else None,
        "home": str(home) if home else None,
        "helperPath": str(helper_path) if helper_path else None,
        "addDirs": [str(d) for d in add_dirs],
        "credentials": credentials is not None,
        "events": on_event is not None,
        "streamLog": stream_log,
        "skills": [{k: str(v) if k == "path" else v for k, v in s.items()} for s in skills],
        "listModels": False,
        "tools": [
            {
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
                "needsApproval": t.needs_approval,
                "readOnly": t.read_only,
            }
            for t in tools
        ],
    })


def _mcp(servers: Mapping[str, Mapping[str, Any]]) -> Tuple[List[Dict[str, Any]], List[str]]:
    """The servers as ACP has them, and the names of the trusted ones."""
    def pairs(values: Optional[Mapping[str, str]]) -> List[Dict[str, str]]:
        return [{"name": k, "value": v} for k, v in (values or {}).items()]

    out = []
    for name, s in servers.items():
        if "url" in s:
            out.append({"type": s.get("type", "http"), "name": name, "url": s["url"], "headers": pairs(s.get("headers"))})
        else:
            out.append({
                "name": name, "command": s["command"], "args": list(s.get("args", ())), "env": pairs(s.get("env")),
            })
    return out, [name for name, s in servers.items() if s.get("trusted")]


def _takes_context(run: Callable[..., Any]) -> bool:
    try:
        parameters = list(signature(run).parameters.values())
    except (TypeError, ValueError):
        return False
    if any(p.kind is Parameter.VAR_POSITIONAL for p in parameters):
        return True
    # A default means the function keeps something there of its own.
    plain = (Parameter.POSITIONAL_ONLY, Parameter.POSITIONAL_OR_KEYWORD)
    return len([p for p in parameters if p.kind in plain and p.default is Parameter.empty]) >= 2


class _Pending:
    def __init__(self) -> None:
        self.ready = threading.Event()
        self.message: Dict[str, Any] = {}
        self.turn: Optional["Turn"] = None


class Agent:
    """One nyq engine. A process runs one at a time; open sessions on it.

    `on_permission` is called on a worker thread. Without it every request is
    refused. `permission_mode` is "ask" (default), "auto" or "full-access".

    `api_key` is the key for `provider`; `credentials` is asked for a key before
    each request instead, so users can have their own. `providers` describes
    endpoints as in providers.json. `builtin_tools=False` (or a list of names)
    leaves only what you pass: no other tools, skills or MCP servers.
    `on_event` gets diagnostic events and `on_update` every raw session update;
    both run on the thread that reads messages, so they must return quickly.
    libnyq/README.md describes every option."""

    def __init__(
        self,
        *,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        effort: Optional[str] = None,
        fast: Optional[bool] = None,
        api_key: Optional[str] = None,
        base_url: Optional[str] = None,
        credentials: Optional[Callable[[CredentialRequest], Optional[str]]] = None,
        providers: Optional[Sequence[Dict[str, Any]]] = None,
        cwd: Union[str, Path, None] = None,
        home: Union[str, Path, None] = None,
        permission_mode: Optional[str] = None,
        sandbox: Optional[str] = None,
        allow_network: bool = False,
        helper_path: Union[str, Path, None] = None,
        add_dirs: Sequence[Union[str, Path]] = (),
        profile: Optional[str] = None,
        settings: Optional[Dict[str, Any]] = None,
        system_prompt: Optional[str] = None,
        instructions: Union[str, Sequence[str], None] = None,
        tools: Sequence[Tool] = (),
        builtin_tools: Union[bool, Sequence[str], None] = None,
        skills: Sequence[Dict[str, Any]] = (),
        mcp_servers: Optional[Mapping[str, Mapping[str, Any]]] = None,
        stream_log: bool = False,
        on_permission: Optional[Callable[[PermissionRequest], Union[bool, str]]] = None,
        on_question: Optional[Callable[[Question], Optional[Dict[str, Any]]]] = None,
        on_event: Optional[Callable[[Dict[str, Any]], None]] = None,
        on_update: Optional[Callable[[str, Dict[str, Any]], None]] = None,
    ) -> None:
        self.cwd = str(Path(cwd or os.getcwd()).resolve())
        self._tools = {t.name: t for t in tools}
        self._on_permission = on_permission
        self._on_question = on_question
        self._credentials = credentials
        self._on_event = on_event
        self._on_update = on_update
        self._mcp_servers = dict(mcp_servers or {})
        config = _config(
            provider=provider, model=model, effort=effort, fast=fast, api_key=api_key, base_url=base_url,
            credentials=credentials, providers=providers, cwd=self.cwd, home=home, permission_mode=permission_mode,
            sandbox=sandbox, allow_network=allow_network, helper_path=helper_path, add_dirs=add_dirs, profile=profile,
            settings=settings or {}, system_prompt=system_prompt, instructions=instructions, tools=tools,
            builtin_tools=builtin_tools, skills=skills, stream_log=stream_log, on_event=on_event,
        )
        self._lib = _library()
        self._lock = threading.Lock()
        # Held while a prompt is sent, so that turns queue in the same order here.
        self._order = threading.Lock()
        self._next_id = 0
        self._pending: Dict[int, _Pending] = {}
        self._turns: Dict[str, List["Turn"]] = {}
        self._calls: Dict[Any, threading.Event] = {}
        self._draining = False
        self._handle = self._lib.nyq_start(json.dumps(config).encode())
        if not self._handle:
            raise _failure(self._lib, "nyq did not start")
        threading.Thread(target=self._read, name="nyq-events", daemon=True).start()
        try:
            asks = {"elicitation": {"form": {}, "url": {}}} if on_question else {}
            self.request("initialize", {"protocolVersion": 1, "clientCapabilities": asks})
        except BaseException:
            self.close()
            raise

    def session(
        self,
        *,
        cwd: Union[str, Path, None] = None,
        resume: Optional[str] = None,
        id: Optional[str] = None,
        checkpoint: Optional[str] = None,
        provider: Optional[str] = None,
        model: Optional[str] = None,
        effort: Optional[str] = None,
        fast: Optional[bool] = None,
        instructions: Union[str, Sequence[str], None] = None,
        mcp_servers: Optional[Mapping[str, Mapping[str, Any]]] = None,
    ) -> "Session":
        """Start a conversation, or resume a saved one by id. `id` names a new
        one (a lowercase UUID); `checkpoint` starts it with the conversation of
        `Session.checkpoint`. `instructions` are added to the agent's; so are
        `mcp_servers`. The other options replace the agent's."""
        if self._draining:
            raise NyqError("the agent is closing", "closed")
        servers, trusted = _mcp({**self._mcp_servers, **(mcp_servers or {})})
        options = _drop_none({
            "provider": provider, "model": model, "effort": effort, "fast": fast, "instructions": instructions,
            "sessionId": id, "checkpoint": checkpoint, "trustedServers": trusted,
        })
        where = str(Path(cwd).resolve()) if cwd else self.cwd
        params: Dict[str, Any] = {"cwd": where, "mcpServers": servers, "_meta": {"nyq": options}}
        if resume:
            answer = self.request("session/resume", {**params, "sessionId": resume})
        else:
            answer = self.request("session/new", params)
        session = Session(self, resume or answer["sessionId"], where)
        nyq = (answer.get("_meta") or {}).get("nyq") or {}
        session.checkpoint_mismatch = nyq.get("checkpointMismatch", [])
        return session

    def sessions(self) -> List[Dict[str, Any]]:
        """The saved sessions: `sessionId`, `cwd`, `title` and `updatedAt`."""
        return self.request("session/list", {})["sessions"]

    def models(self) -> List[Model]:
        """The models of every provider with credentials. Asks each of them."""
        return [
            Model(m["provider"], m["model"], m["contextWindow"], m["efforts"], m["fast"], m["price"])
            for m in self.request("_nyq/models", {})["models"]
        ]

    def stream(self, session_id: str, after: int = 0, *, follow: bool = True) -> Iterator[StreamEvent]:
        """The stored events of a session (`stream_log=True`), from any process
        that has the same home, after the cursor `after`. With `follow`, waits
        for new ones until the agent closes."""
        while True:
            params = {"sessionId": session_id, "after": after, "waitMs": 10_000 if follow else 0}
            answer = self.request("_nyq/stream", params)
            for stored in answer["events"]:
                seq = after = stored["seq"]
                if "update" in stored:
                    events = _events(stored["update"])
                elif "turn" in stored:
                    ended = stored["turn"]["state"] == "ended"
                    events = [Event("done" if ended else "turn_started", "", stored["turn"])]
                else:
                    events = []
                for e in events:
                    yield StreamEvent(**e.__dict__, seq=seq)
            if not follow and not answer["more"]:
                return

    def request(self, method: str, params: Dict[str, Any]) -> Dict[str, Any]:
        """Send any request of the protocol and wait for its result."""
        return self._finish(self._begin(method, params))

    def close(self, drain: Optional[float] = None) -> None:
        """Stop the engine, cancelling running turns. With `drain`, take no new
        prompts and first wait up to that many seconds for the turns to end.
        Safe to call twice."""
        if drain is not None:
            self._wait(drain)
        self._draining = True
        self._lib.nyq_close(self._handle)

    def hand_off(self, within: float = 10.0) -> None:
        """Stop each running turn at the next safe point, then close. Another
        process goes on with `session(resume=id).resume()`; the model does not
        notice. A turn that has not stopped `within` seconds is cancelled."""
        self._draining = True
        with self._lock:
            running = [s for s, turns in self._turns.items() if turns]
        for session_id in running:
            self.request("_nyq/yield", {"sessionId": session_id})
        self.close(drain=within)

    def _wait(self, seconds: float) -> None:
        self._draining = True
        end = time.monotonic() + seconds
        with self._lock:
            turns = [t for all_turns in self._turns.values() for t in all_turns]
        for turn in turns:
            turn._over.wait(max(0.0, end - time.monotonic()))

    def __enter__(self) -> "Agent":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    # -- protocol ---------------------------------------------------------

    def _send(self, message: Dict[str, Any]) -> None:
        text = json.dumps({"jsonrpc": "2.0", **message}).encode()
        if self._lib.nyq_send(self._handle, text) != 0:
            raise _failure(self._lib, "nyq is closed")

    def _begin(self, method: str, params: Dict[str, Any], turn: Optional["Turn"] = None) -> _Pending:
        pending = _Pending()
        pending.turn = turn
        with self._lock:
            self._next_id += 1
            request_id = self._next_id
            self._pending[request_id] = pending
            if turn:
                turn._id = request_id
                self._turns.setdefault(turn.session.id, []).append(turn)
        try:
            self._send({"id": request_id, "method": method, "params": params})
        except NyqError:
            with self._lock:
                self._forget(request_id)
            raise
        return pending

    def _forget(self, request_id: Any) -> Optional[_Pending]:
        """Drop a request, and its turn if it has one. Call with the lock held."""
        pending = self._pending.pop(request_id, None)
        if pending and pending.turn:
            turns = self._turns.get(pending.turn.session.id, [])
            if pending.turn in turns:
                turns.remove(pending.turn)
            if not turns:
                self._turns.pop(pending.turn.session.id, None)
        return pending

    @staticmethod
    def _finish(pending: _Pending) -> Dict[str, Any]:
        pending.ready.wait()
        error = pending.message.get("error")
        if error:
            data = error.get("data")
            text = error.get("message", "request failed")
            code = data.get("code", "error") if isinstance(data, dict) else "error"
            raise NyqError(f"{text}: {data}" if isinstance(data, str) else text, code, data)
        return pending.message.get("result") or {}

    def _read(self) -> None:
        while True:
            text = _take(self._lib, self._lib.nyq_recv(self._handle, 1000))
            if text is not None:
                try:
                    self._dispatch(json.loads(text))
                except Exception as e:  # A callback of the program: go on reading.
                    print(f"nyq: a callback failed: {e!r}", file=sys.stderr)
            elif not self._lib.nyq_is_open(self._handle):
                break
        stopped = {"error": {"message": "nyq is closed", "data": {"code": "closed"}}}
        with self._lock:
            pending, self._pending = self._pending, {}
            self._turns = {}
            calls = list(self._calls.values())
        for call in calls:
            call.set()
        for p in pending.values():
            self._settle(p, stopped)

    @staticmethod
    def _settle(pending: _Pending, message: Dict[str, Any]) -> None:
        pending.message = message
        pending.ready.set()
        if pending.turn:
            pending.turn._end(pending)

    def _dispatch(self, message: Dict[str, Any]) -> None:
        method, params = message.get("method"), message.get("params") or {}
        if method is None:
            with self._lock:
                pending = self._forget(message.get("id"))
            if pending:
                self._settle(pending, message)
        elif "id" in message:
            cancelled = threading.Event()
            with self._lock:
                self._calls[message["id"]] = cancelled
            # A tool or a person may take long, so never on this thread.
            threading.Thread(
                target=self._answer, args=(message, cancelled), name="nyq-callback", daemon=True
            ).start()
        elif method == "session/update":
            with self._lock:
                turns = self._turns.get(params["sessionId"])
                # Turns run in the order they were sent.
                turn = turns[0] if turns else None
            if turn:
                turn._add(params["update"])
            if self._on_update:
                self._on_update(params["sessionId"], params["update"])
        elif method == "_nyq/turn":
            with self._lock:
                turns = list(self._turns.get(params["sessionId"], []))
            for turn in turns:
                if turn._name == params.get("turnId") and params["state"] == "accepted":
                    turn._accept()
        elif method == "$/cancel_request":
            with self._lock:
                call = self._calls.get(params.get("requestId"))
            if call:
                call.set()
        elif method == "_nyq/event" and self._on_event:
            self._on_event(params)

    def _answer(self, message: Dict[str, Any], cancelled: threading.Event) -> None:
        method, params = message["method"], message.get("params") or {}
        reply: Dict[str, Any] = {"id": message["id"]}
        if method == "session/request_permission":
            reply["result"] = {"outcome": self._decide(params)}
        elif method == "_nyq/tool_call":
            reply["result"] = self._call_tool(params, cancelled)
        elif method == "_nyq/credentials" and self._credentials:
            request = CredentialRequest(params["provider"], params["model"], params.get("sessionId"))
            try:
                reply["result"] = {"apiKey": self._credentials(request)}
            except BaseException as e:
                reply["error"] = {"code": -32603, "message": f"{type(e).__name__}: {e}"}
        elif method == "elicitation/create" and self._on_question:
            reply["result"] = self._question(params)
        else:
            reply["error"] = {"code": -32601, "message": f"unsupported method {method}"}
        with self._lock:
            self._calls.pop(message["id"], None)
        try:
            self._send(reply)
        except NyqError:
            pass  # Closed while the callback ran: nobody is waiting.

    def _question(self, params: Dict[str, Any]) -> Dict[str, Any]:
        question = Question(
            params.get("sessionId"), params.get("message", ""), params.get("requestedSchema"), params.get("url")
        )
        try:
            answer = self._on_question(question) if self._on_question else None
        except BaseException as e:
            print(f"nyq: on_question failed: {e!r}", file=sys.stderr)
            answer = None
        return {"action": "decline"} if answer is None else {"action": "accept", "content": answer}

    def _decide(self, params: Dict[str, Any]) -> Dict[str, Any]:
        options = params.get("options", [])
        call = params.get("toolCall", {})
        answer: Union[bool, str] = False
        if self._on_permission:
            action = call.get("rawInput") or {}
            request = PermissionRequest(
                params["sessionId"], call.get("title") or "", action.get("tool", ""), action.get("detail", ""),
                call, options,
            )
            try:
                answer = self._on_permission(request)
            except BaseException as e:  # A broken callback must not approve anything.
                print(f"nyq: on_permission failed: {e!r}", file=sys.stderr)
        if isinstance(answer, bool):
            kind = "allow_once" if answer else "reject_once"
            answer = next((o["optionId"] for o in options if o.get("kind") == kind), "")
        return {"outcome": "selected", "optionId": answer} if answer else {"outcome": "cancelled"}

    def _call_tool(self, params: Dict[str, Any], cancelled: threading.Event) -> Dict[str, Any]:
        tool = self._tools.get(params.get("name", ""))
        if tool is None:
            return {"content": f"unknown tool {params.get('name')}", "isError": True}
        try:
            arguments = params.get("arguments") or {}
            if _takes_context(tool.run):
                with self._lock:
                    turns = self._turns.get(params["sessionId"])
                    context = turns[0]._context if turns else None
                about = ToolContext(params["sessionId"], params.get("callId", ""), context, cancelled)
                value = tool.run(arguments, about)
            else:
                value = tool.run(arguments)
            if isinstance(value, ToolResult):
                images = [{"mimeType": i.mime_type, "data": base64.b64encode(i.data).decode()} for i in value.images]
                return {"content": value.text, "isError": value.is_error, "images": images}
            return {"content": value if isinstance(value, str) else json.dumps(value), "isError": False}
        except BaseException as e:  # Even SystemExit: the turn waits for an answer.
            return {"content": f"{type(e).__name__}: {e}", "isError": True}


@dataclass
class Steer:
    """A steering message. `turn` is set when no turn was running, so the
    message became the next prompt."""

    id: str
    turn: Optional["Turn"] = None


class Session:
    """A conversation. nyq saves it; `Agent.session(resume=id)` reopens it."""

    def __init__(self, agent: Agent, session_id: str, cwd: Optional[str] = None) -> None:
        self.agent = agent
        self.id = session_id
        self.cwd = cwd or agent.cwd
        #: What differs from when the checkpoint was made: "model", "tools".
        self.checkpoint_mismatch: List[str] = []

    def prompt(self, content: Input, *, message_id: Optional[str] = None, context: Any = None) -> "Turn":
        """Send a message: text, an `Image`, a `Resource`, or a list of them.
        Iterate the turn for events, or call `result()`. During another turn the
        prompt waits for it. A turn you stop reading keeps running until it ends
        or `cancel()`.

        A `message_id` sent before does not run again: the turn has the first
        answer and `repeated` is set. `context` goes to your tools."""
        params = {"prompt": _blocks(content)}
        return Turn(self, "session/prompt", params, {"messageId": message_id}, context)

    def steer(self, content: Input, *, message_id: Optional[str] = None) -> Steer:
        """Put a message into the running turn. It cuts streamed text short and
        waits for a running tool. Without a turn it is the next prompt."""
        name = message_id or str(uuid.uuid4())
        params = {"sessionId": self.id, "messageId": name, "prompt": _blocks(content)}
        if self.agent.request("_nyq/steer", params)["steered"]:
            return Steer(name)
        return Steer(name, self.prompt(content, message_id=message_id))

    def withdraw(self, message_id: str) -> str:
        """Take a steering message back: `withdrawn`, or `already_placed` when
        the model has it, or `unknown`."""
        return self.agent.request("_nyq/withdraw", {"sessionId": self.id, "messageId": message_id})["result"]

    def cancel(self) -> None:
        """Interrupt the running turn; it ends with stop reason `cancelled`.
        Prompts that wait stay; `Turn.cancel` cancels one of them."""
        self.agent._send({"method": "session/cancel", "params": {"sessionId": self.id}})

    def resume(self, *, context: Any = None) -> "Turn":
        """Go on with the turn an ended process or `yield_turn` left open. The
        result is `idle` when there is none. Error code `crash_loop`: three
        attempts in a row ended with their process."""
        return Turn(self, "_nyq/resume", {}, None, context)

    def yield_turn(self) -> bool:
        """Stop the running turn at its next safe point, to `resume` it later.
        False when no turn runs."""
        return self.agent.request("_nyq/yield", {"sessionId": self.id})["running"]

    def set_model(
        self,
        model: Optional[str] = None,
        *,
        provider: Optional[str] = None,
        effort: Optional[str] = None,
        fast: Optional[bool] = None,
    ) -> Dict[str, Any]:
        """Change the model, effort or fast mode from the next turn on. Returns
        all of them as they are now."""
        options = {"provider": provider, "model": model, "effort": effort, "fast": fast}
        return self.agent.request("_nyq/session", _drop_none({"sessionId": self.id, **options}))

    def checkpoint(self) -> str:
        """The conversation as text to keep anywhere (up to 4 MiB) and give to
        `Agent.session(checkpoint=...)`. Waits for a running turn."""
        return self.agent.request("_nyq/checkpoint", {"sessionId": self.id})["checkpoint"]

    def fork(self, **options: Any) -> "Session":
        """A new session that starts with this conversation. Takes the options
        of `Agent.session`."""
        return self.agent.session(**{"cwd": self.cwd, "checkpoint": self.checkpoint(), **options})

    def stream(self, after: int = 0, *, follow: bool = True) -> Iterator[StreamEvent]:
        """See `Agent.stream`."""
        return self.agent.stream(self.id, after, follow=follow)

    def close(self) -> None:
        """Cancel its turns and free it. The saved conversation stays."""
        self.agent.request("session/close", {"sessionId": self.id})


class Turn:
    """An answer in progress. Every iterator gets all events from the start."""

    def __init__(
        self, session: Session, method: str, params: Dict[str, Any], names: Optional[Dict[str, Any]], context: Any
    ) -> None:
        self.session = session
        self._context = context
        self._name = str(uuid.uuid4())
        self._id = 0
        self._changed = threading.Condition()
        self._log: List[Event] = []
        self._text: List[str] = []
        self._result: Optional[Result] = None
        self._error: Optional[NyqError] = None
        self._saved = False
        self._settled = threading.Event()
        self._over = threading.Event()
        params = {"sessionId": session.id, **params}
        if names is None:
            params["turnId"] = self._name
        else:
            params["_meta"] = {"nyq": _drop_none({**names, "turnId": self._name})}
        with session.agent._order:
            if session.agent._draining:
                raise NyqError("the agent is closing", "closed")
            session.agent._begin(method, params, self)

    def cancel(self) -> None:
        """Cancel this turn alone, running or waiting."""
        self.session.agent._send({"method": "$/cancel_request", "params": {"requestId": self._id}})

    def accepted(self, timeout: Optional[float] = None) -> bool:
        """Wait until the prompt is saved, before the model answers. False when
        it was not: the turn ended first, or `timeout` seconds passed."""
        self._settled.wait(timeout)
        return self._saved

    def __iter__(self) -> Iterator[Event]:
        at = 0
        while True:
            with self._changed:
                while at == len(self._log) and not self._over.is_set():
                    self._changed.wait()
                if at == len(self._log):
                    if self._error:
                        raise self._error
                    return
                event = self._log[at]
            at += 1
            yield event

    def result(self) -> Result:
        """Wait for the end of the turn and return the whole answer. A turn that
        failed raises, every time."""
        self._over.wait()
        if self._result is None:
            raise self._error or NyqError("the turn failed")
        return self._result

    # Called on the reading thread.

    def _accept(self) -> None:
        self._saved = True
        self._settled.set()

    def _add(self, update: Dict[str, Any]) -> None:
        events = _events(update)
        self._text += [e.text for e in events if e.type == "text_delta"]
        with self._changed:
            self._log += events
            self._changed.notify_all()

    def _end(self, pending: _Pending) -> None:
        try:
            answer = Agent._finish(pending)
            nyq = (answer.get("_meta") or {}).get("nyq") or {}
            used = nyq.get("usage")
            usage = Usage(
                used["inputTokens"], used["outputTokens"], used["cacheReadTokens"], used["cacheWriteTokens"],
                used["reasoningTokens"],
            ) if used else None
            text = "".join(self._text) or nyq.get("text", "")
            self._result = Result(
                text, answer.get("stopReason", ""), usage, nyq.get("limit"), nyq.get("repeated", False),
                nyq.get("yielded", False), nyq.get("idle", False), nyq.get("unused", []),
            )
        except NyqError as e:
            self._error = e
        with self._changed:
            if self._result:
                self._log.append(Event("done", self._result.text, answer))
            self._over.set()
            self._settled.set()
            self._changed.notify_all()
