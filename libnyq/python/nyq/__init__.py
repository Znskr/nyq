"""The nyq coding agent as a library.

    import nyq

    with nyq.Agent(model="claude-haiku-5-5", provider="anthropic") as agent:
        for event in agent.session().prompt("What does this repo do?"):
            if event.type == "text_delta":
                print(event.text, end="", flush=True)
"""

from __future__ import annotations

import ctypes
import json
import os
import queue
import sys
import threading
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List, Optional, Sequence, Union

__all__ = ["Agent", "Event", "NyqError", "PermissionRequest", "Result", "Session", "Tool", "Turn", "version"]


class NyqError(Exception):
    """The engine refused a request, or stopped."""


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


def version() -> str:
    return _library().nyq_version().decode()


@dataclass
class Tool:
    """A Python function the model can call. `run` gets the arguments as a dict."""

    name: str
    description: str
    run: Callable[[Dict[str, Any]], Any]
    input_schema: Dict[str, Any] = field(default_factory=lambda: {"type": "object", "properties": {}})
    needs_approval: bool = False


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
class Event:
    """`text_delta` and `thinking_delta` carry `text`, and so does `notice`, a
    status message from nyq rather than the model; `tool_call` and
    `tool_update` carry the call in `data`; `done` ends the turn. Any other
    ACP update keeps its own name. `data` is always the raw message."""

    type: str
    text: str = ""
    data: Dict[str, Any] = field(default_factory=dict)


@dataclass
class Result:
    """`stop_reason` is `end_turn`, `cancelled`, `max_tokens` (the reply kept
    reaching the output limit), `max_turn_requests` (a step, time or cost limit)
    or `refusal`."""

    text: str
    stop_reason: str


_NAMES = {
    "agent_message_chunk": "text_delta",
    "agent_thought_chunk": "thinking_delta",
    "tool_call_update": "tool_update",
}
_CLOSED = object()


class _Pending:
    def __init__(self) -> None:
        self.ready = threading.Event()
        self.message: Dict[str, Any] = {}


class Agent:
    """One nyq engine. A process runs one at a time; open sessions on it.

    `on_permission` is called on a worker thread. Without it every request is
    refused. `permission_mode` is "ask" (default), "auto" or "full-access".
    """

    def __init__(
        self,
        *,
        provider: Optional[str] = None,
        model: Optional[str] = None,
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
        tools: Sequence[Tool] = (),
        on_permission: Optional[Callable[[PermissionRequest], Union[bool, str]]] = None,
    ) -> None:
        self.cwd = str(Path(cwd or os.getcwd()).resolve())
        self._tools = {t.name: t for t in tools}
        self._on_permission = on_permission
        config = {
            "provider": provider,
            "model": model,
            "cwd": self.cwd,
            "home": str(home) if home else None,
            "permissionMode": permission_mode,
            "sandbox": sandbox,
            "allowNetwork": allow_network,
            "helperPath": str(helper_path) if helper_path else None,
            "addDirs": [str(d) for d in add_dirs],
            "profile": profile,
            "settings": settings or {},
            "systemPrompt": system_prompt,
            "tools": [
                {
                    "name": t.name,
                    "description": t.description,
                    "inputSchema": t.input_schema,
                    "needsApproval": t.needs_approval,
                }
                for t in tools
            ],
        }
        self._lib = _library()
        self._lock = threading.Lock()
        self._next_id = 0
        self._pending: Dict[int, _Pending] = {}
        self._turns: Dict[str, "queue.SimpleQueue[Any]"] = {}
        self._closed = False
        payload = json.dumps({k: v for k, v in config.items() if v is not None})
        self._handle = self._lib.nyq_start(payload.encode())
        if not self._handle:
            raise NyqError(_take(self._lib, self._lib.nyq_last_error()) or "nyq did not start")
        threading.Thread(target=self._read, name="nyq-events", daemon=True).start()
        try:
            self._request("initialize", {"protocolVersion": 1, "clientCapabilities": {}})
        except BaseException:
            self.close()
            raise

    def session(self, *, cwd: Union[str, Path, None] = None, resume: Optional[str] = None) -> "Session":
        """Start a conversation, or resume a saved one by id."""
        params: Dict[str, Any] = {"cwd": str(Path(cwd).resolve()) if cwd else self.cwd, "mcpServers": []}
        if resume:
            self._request("session/resume", {**params, "sessionId": resume})
            return Session(self, resume)
        return Session(self, self._request("session/new", params)["sessionId"])

    def close(self) -> None:
        """Cancel running turns and stop the engine. Safe to call twice."""
        self._closed = True
        self._lib.nyq_close(self._handle)

    def __enter__(self) -> "Agent":
        return self

    def __exit__(self, *_: Any) -> None:
        self.close()

    # -- protocol ---------------------------------------------------------

    def _send(self, message: Dict[str, Any]) -> None:
        text = json.dumps({"jsonrpc": "2.0", **message}).encode()
        if self._lib.nyq_send(self._handle, text) != 0:
            raise NyqError(_take(self._lib, self._lib.nyq_last_error()) or "nyq is closed")

    def _begin(self, method: str, params: Dict[str, Any]) -> _Pending:
        pending = _Pending()
        with self._lock:
            self._next_id += 1
            request_id = self._next_id
            self._pending[request_id] = pending
        try:
            self._send({"id": request_id, "method": method, "params": params})
        except NyqError:
            with self._lock:
                self._pending.pop(request_id, None)
            raise
        return pending

    @staticmethod
    def _finish(pending: _Pending) -> Dict[str, Any]:
        pending.ready.wait()
        error = pending.message.get("error")
        if error:
            detail = error.get("data")
            text = error.get("message", "request failed")
            raise NyqError(f"{text}: {detail}" if detail else text)
        return pending.message.get("result") or {}

    def _request(self, method: str, params: Dict[str, Any]) -> Dict[str, Any]:
        return self._finish(self._begin(method, params))

    def _read(self) -> None:
        while True:
            text = _take(self._lib, self._lib.nyq_recv(self._handle, 1000))
            if text is not None:
                self._dispatch(json.loads(text))
            elif not self._lib.nyq_is_open(self._handle):
                break
        stopped = {"error": {"message": "nyq is closed"}}
        with self._lock:
            pending, self._pending = self._pending, {}
            turns, self._turns = list(self._turns.values()), {}
        for p in pending.values():
            p.message = stopped
            p.ready.set()
        for turn in turns:
            turn.put(_CLOSED)

    def _dispatch(self, message: Dict[str, Any]) -> None:
        method = message.get("method")
        if method is None:
            with self._lock:
                pending = self._pending.pop(message.get("id"), None)
                turn = getattr(pending, "turn", None)
                # Over, whether or not anyone reads it to the end.
                for session_id in [s for s, t in self._turns.items() if t is turn]:
                    del self._turns[session_id]
            if pending:
                pending.message = message
                # Wake a turn's iterator: its last update came before this.
                pending.ready.set()
                if turn is not None:
                    turn.put(_CLOSED)
        elif "id" in message:
            # A tool or a person may take long, so never on this thread.
            threading.Thread(target=self._answer, args=(message,), name="nyq-callback", daemon=True).start()
        elif method == "session/update":
            params = message["params"]
            with self._lock:
                turn = self._turns.get(params["sessionId"])
            if turn:
                turn.put(params["update"])

    def _answer(self, message: Dict[str, Any]) -> None:
        method, params = message["method"], message.get("params") or {}
        reply: Dict[str, Any] = {"id": message["id"]}
        if method == "session/request_permission":
            reply["result"] = {"outcome": self._decide(params)}
        elif method == "_nyq/tool_call":
            reply["result"] = self._call_tool(params)
        else:
            reply["error"] = {"code": -32601, "message": f"unsupported method {method}"}
        try:
            self._send(reply)
        except NyqError:
            pass  # Closed while the callback ran: nobody is waiting.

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

    def _call_tool(self, params: Dict[str, Any]) -> Dict[str, Any]:
        tool = self._tools.get(params.get("name", ""))
        if tool is None:
            return {"content": f"unknown tool {params.get('name')}", "isError": True}
        try:
            value = tool.run(params.get("arguments") or {})
            return {"content": value if isinstance(value, str) else json.dumps(value), "isError": False}
        except BaseException as e:  # Even SystemExit: the turn waits for an answer.
            return {"content": f"{type(e).__name__}: {e}", "isError": True}


class Session:
    """A conversation. nyq saves it; `Agent.session(resume=id)` reopens it."""

    def __init__(self, agent: Agent, session_id: str) -> None:
        self.agent = agent
        self.id = session_id

    def prompt(self, text: str) -> "Turn":
        """Send a message. Iterate the turn for events, or call `result()`. A turn
        you stop reading keeps running until it ends or `cancel()`."""
        return Turn(self, text)

    def cancel(self) -> None:
        """Interrupt the running turn; it ends with stop reason `cancelled`."""
        self.agent._send({"method": "session/cancel", "params": {"sessionId": self.id}})


class Turn:
    def __init__(self, session: Session, text: str) -> None:
        self._session = session
        self._events: "queue.SimpleQueue[Any]" = queue.SimpleQueue()
        self._text: List[str] = []
        self._result: Optional[Result] = None
        self._error: Optional[NyqError] = None
        agent = session.agent
        with agent._lock:
            if session.id in agent._turns:
                raise NyqError("this session is already answering a prompt")
            agent._turns[session.id] = self._events
        pending = _Pending()
        pending.turn = self._events  # type: ignore[attr-defined]
        self._pending = pending
        with agent._lock:
            agent._next_id += 1
            request_id = agent._next_id
            agent._pending[request_id] = pending
        params = {"sessionId": session.id, "prompt": [{"type": "text", "text": text}]}
        try:
            agent._send({"id": request_id, "method": "session/prompt", "params": params})
        except NyqError:
            with agent._lock:
                agent._pending.pop(request_id, None)
                agent._turns.pop(session.id, None)
            raise

    def __iter__(self) -> Iterator[Event]:
        while self._result is None:
            if self._error:
                raise self._error
            update = self._events.get()
            if update is _CLOSED:
                try:
                    answer = self._session.agent._finish(self._pending)
                except NyqError as e:
                    self._error = e
                    raise
                self._result = Result("".join(self._text), answer.get("stopReason", ""))
                yield Event("done", self._result.text, answer)
                return
            kind = update.get("sessionUpdate", "")
            content = update.get("content")
            chunk = content.get("text", "") if isinstance(content, dict) else ""
            if kind == "agent_message_chunk":
                self._text.append(chunk)
            nyq = (update.get("_meta") or {}).get("nyq") or {}
            yield Event("notice" if nyq.get("notice") else _NAMES.get(kind, kind), chunk, update)

    def result(self) -> Result:
        """Wait for the end of the turn and return the whole answer. A turn that
        failed raises, every time."""
        for _ in self:
            pass
        if self._result is None:
            raise NyqError("the turn failed")
        return self._result
