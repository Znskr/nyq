package com.zalthar.nyq

import com.sun.jna.Library
import com.sun.jna.Native
import com.sun.jna.Pointer
import java.io.Closeable
import java.io.File
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.last
import kotlinx.coroutines.launch
import org.json.JSONArray
import org.json.JSONObject

class NyqException(message: String) : Exception(message)

/** The C ABI (include/nyq.h). Owned strings stay pointers, so they can be freed. */
private interface CNyq : Library {
    fun nyq_version(): String
    fun nyq_start(config: String): Int
    fun nyq_send(engine: Int, message: String): Int
    fun nyq_recv(engine: Int, timeoutMs: Int): Pointer?
    fun nyq_is_open(engine: Int): Int
    fun nyq_close(engine: Int)
    fun nyq_last_error(): Pointer?
    fun nyq_string_free(text: Pointer)
}

private val native: CNyq by lazy {
    Native.load(
        System.getenv("NYQ_LIBRARY") ?: "nyq_ffi",
        CNyq::class.java,
        mapOf(Library.OPTION_STRING_ENCODING to "UTF-8"),
    )
}

private fun take(pointer: Pointer?): String? =
    pointer?.let { p -> try { p.getString(0, "UTF-8") } finally { native.nyq_string_free(p) } }

private fun lastError(fallback: String) = NyqException(take(native.nyq_last_error()) ?: fallback)

fun nyqVersion(): String = native.nyq_version()

/** A Kotlin function the model can call. */
class Tool(
    val name: String,
    val description: String,
    /** JSON Schema object for the arguments. */
    val inputSchema: JSONObject = JSONObject().put("type", "object").put("properties", JSONObject()),
    /** Ask for permission before each call. */
    val needsApproval: Boolean = false,
    val run: suspend (JSONObject) -> String,
)

/**
 * nyq asks before a call. Decide on [tool] and [detail], which is the whole
 * action: for `bash`, the exact command. [title] is shortened, for showing only.
 */
data class PermissionRequest(
    val sessionId: String,
    val title: String,
    val tool: String,
    val detail: String,
    val toolCall: JSONObject,
    val options: List<JSONObject>,
)

sealed interface PermissionAnswer {
    data object Allow : PermissionAnswer
    data object Reject : PermissionAnswer
    /** The `optionId` of one of the request's options. */
    data class Option(val id: String) : PermissionAnswer
}

data class Options(
    val provider: String? = null,
    val model: String? = null,
    /** Working directory of new sessions. Default: the process's. */
    val cwd: String? = null,
    /** nyq's home directory. Default: NYQ_HOME, else ~/.nyq. */
    val home: String? = null,
    /** "ask" (default), "auto" or "full-access". */
    val permissionMode: String? = null,
    /** "workspace-write", "read-only" or "off". */
    val sandbox: String? = null,
    val allowNetwork: Boolean = false,
    /** The nyq executable that confines commands on Linux. Default: nyq on PATH. */
    val helperPath: String? = null,
    val addDirs: List<String> = emptyList(),
    val profile: String? = null,
    val settings: Map<String, Any> = emptyMap(),
    val systemPrompt: String? = null,
    val tools: List<Tool> = emptyList(),
    /** Without it every request is refused. */
    val onPermission: (suspend (PermissionRequest) -> PermissionAnswer)? = null,
)

/**
 * [stopReason] is `end_turn`, `cancelled`, `max_tokens` (the reply kept reaching the
 * output limit), `max_turn_requests` (a step, time or cost limit) or `refusal`.
 */
data class TurnResult(val text: String, val stopReason: String)

sealed interface Event {
    data class TextDelta(val text: String) : Event
    data class ThinkingDelta(val text: String) : Event
    /** A status message from nyq, not from the model. */
    data class Notice(val text: String) : Event
    data class ToolCall(val data: JSONObject) : Event
    data class ToolUpdate(val data: JSONObject) : Event
    /** Any other ACP session update; its "sessionUpdate" names it. */
    data class Update(val data: JSONObject) : Event
    data class Done(val result: TurnResult) : Event
}

/** One nyq engine. A process runs one at a time; open sessions on it, and close it when done. */
class Agent private constructor(private val options: Options) : Closeable {
    val cwd: String = File(options.cwd ?: ".").canonicalPath
    private val tools = options.tools.associateBy { it.name }
    private val nextId = AtomicLong()
    private val pending = ConcurrentHashMap<Long, (Result<JSONObject>) -> Unit>()
    private val turns = ConcurrentHashMap<String, (JSONObject) -> Unit>()
    private val callbacks = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val engine: Int = native.nyq_start(config().toString())

    init {
        if (engine == 0) throw lastError("nyq did not start")
        thread(name = "nyq-events", isDaemon = true, block = ::read)
    }

    companion object {
        suspend fun start(options: Options = Options()): Agent {
            val agent = Agent(options)
            try {
                agent.request(
                    "initialize",
                    JSONObject().put("protocolVersion", 1).put("clientCapabilities", JSONObject()),
                )
            } catch (e: Throwable) {
                agent.close()
                throw e
            }
            return agent
        }
    }

    // JSONObject.put drops keys whose value is null.
    private fun config() = JSONObject()
        .put("provider", options.provider)
        .put("model", options.model)
        .put("cwd", cwd)
        .put("home", options.home)
        .put("permissionMode", options.permissionMode)
        .put("sandbox", options.sandbox)
        .put("allowNetwork", options.allowNetwork)
        .put("helperPath", options.helperPath)
        .put("addDirs", JSONArray(options.addDirs))
        .put("profile", options.profile)
        .put("settings", JSONObject(options.settings))
        .put("systemPrompt", options.systemPrompt)
        .put("tools", JSONArray(options.tools.map {
            JSONObject()
                .put("name", it.name)
                .put("description", it.description)
                .put("inputSchema", it.inputSchema)
                .put("needsApproval", it.needsApproval)
        }))

    /** Start a conversation, or resume a saved one by id. */
    suspend fun session(cwd: String? = null, resume: String? = null): Session {
        val params = JSONObject()
            .put("cwd", cwd?.let { File(it).canonicalPath } ?: this.cwd)
            .put("mcpServers", JSONArray())
        if (resume != null) {
            request("session/resume", params.put("sessionId", resume))
            return Session(this, resume)
        }
        return Session(this, request("session/new", params).getString("sessionId"))
    }

    /** Cancel running turns and stop the engine. Safe to call twice. */
    override fun close() {
        native.nyq_close(engine)
        callbacks.cancel()
    }

    internal fun send(message: JSONObject) {
        if (native.nyq_send(engine, message.put("jsonrpc", "2.0").toString()) != 0) throw lastError("nyq is closed")
    }

    private suspend fun request(method: String, params: JSONObject): JSONObject {
        val answer = CompletableDeferred<Result<JSONObject>>()
        begin(method, params) { answer.complete(it) }
        return answer.await().getOrThrow()
    }

    /** `done` runs exactly once: whoever removes it from `pending` calls it. */
    internal fun begin(method: String, params: JSONObject, done: (Result<JSONObject>) -> Unit) {
        val id = nextId.incrementAndGet()
        pending[id] = done
        try {
            send(JSONObject().put("id", id).put("method", method).put("params", params))
        } catch (e: NyqException) {
            pending.remove(id)?.invoke(Result.failure(e))
        }
    }

    internal fun startTurn(id: String, update: (JSONObject) -> Unit) {
        if (turns.putIfAbsent(id, update) != null) throw NyqException("this session is already answering a prompt")
    }

    internal fun endTurn(id: String) {
        turns.remove(id)
    }

    private fun read() {
        while (true) {
            val text = take(native.nyq_recv(engine, 1000))
            if (text != null) dispatch(JSONObject(text)) else if (native.nyq_is_open(engine) == 0) break
        }
        for (id in pending.keys) pending.remove(id)?.invoke(Result.failure(NyqException("nyq is closed")))
    }

    private fun dispatch(message: JSONObject) {
        val params = message.optJSONObject("params") ?: JSONObject()
        when {
            !message.has("method") -> {
                val error = message.optJSONObject("error")
                val result = if (error == null) {
                    Result.success(message.optJSONObject("result") ?: JSONObject())
                } else {
                    val detail = error.opt("data")?.let { ": $it" } ?: ""
                    Result.failure(NyqException(error.optString("message", "request failed") + detail))
                }
                pending.remove(message.optLong("id"))?.invoke(result)
            }
            // A tool or a person may take long, so never on this thread.
            message.has("id") -> callbacks.launch {
                val reply = answer(message.getString("method"), params).put("id", message.get("id"))
                try {
                    send(reply)
                } catch (_: NyqException) {
                    // Closed while the callback ran: nobody is waiting.
                }
            }
            message.getString("method") == "session/update" ->
                turns[params.getString("sessionId")]?.invoke(params.getJSONObject("update"))
        }
    }

    private suspend fun answer(method: String, params: JSONObject): JSONObject = when (method) {
        "session/request_permission" ->
            JSONObject().put("result", JSONObject().put("outcome", decide(params)))
        "_nyq/tool_call" -> JSONObject().put("result", callTool(params))
        else -> JSONObject().put("error", JSONObject().put("code", -32601).put("message", "unsupported method $method"))
    }

    private suspend fun decide(params: JSONObject): JSONObject {
        val options = params.optJSONArray("options")?.map { it as JSONObject } ?: emptyList()
        val call = params.optJSONObject("toolCall") ?: JSONObject()
        val action = call.optJSONObject("rawInput") ?: JSONObject()
        val request = PermissionRequest(
            params.optString("sessionId"), call.optString("title"),
            action.optString("tool"), action.optString("detail"), call, options,
        )
        val answer = try {
            this.options.onPermission?.invoke(request) ?: PermissionAnswer.Reject
        } catch (e: Throwable) {
            // A broken callback must not approve anything.
            System.err.println("nyq: onPermission failed: $e")
            PermissionAnswer.Reject
        }
        fun option(kind: String) = options.find { it.optString("kind") == kind }?.optString("optionId")
        val chosen = when (answer) {
            PermissionAnswer.Allow -> option("allow_once")
            PermissionAnswer.Reject -> option("reject_once")
            is PermissionAnswer.Option -> answer.id
        } ?: return JSONObject().put("outcome", "cancelled")
        return JSONObject().put("outcome", "selected").put("optionId", chosen)
    }

    private suspend fun callTool(params: JSONObject): JSONObject {
        val name = params.optString("name")
        val tool = tools[name] ?: return JSONObject().put("content", "unknown tool $name").put("isError", true)
        return try {
            JSONObject()
                .put("content", tool.run(params.optJSONObject("arguments") ?: JSONObject()))
                .put("isError", false)
        } catch (e: Throwable) {
            // Even an Error such as TODO(): the turn waits for an answer.
            JSONObject().put("content", e.toString()).put("isError", true)
        }
    }
}

/** A conversation. nyq saves it; `agent.session(resume = id)` reopens it. */
class Session internal constructor(val agent: Agent, val id: String) {
    /** Send a message and stream the turn. Cancelling the collector interrupts it. */
    fun prompt(text: String): Flow<Event> = flow {
        val events = Channel<Event>(Channel.UNLIMITED)
        val answer = StringBuilder() // Only the reader thread touches it.
        agent.startTurn(id) { update ->
            val chunk = update.optJSONObject("content")?.optString("text") ?: ""
            events.trySend(
                when (update.optString("sessionUpdate")) {
                    "agent_message_chunk" -> Event.TextDelta(chunk).also { answer.append(chunk) }
                    "agent_thought_chunk" -> {
                        val nyq = update.optJSONObject("_meta")?.optJSONObject("nyq")
                        if (nyq?.optBoolean("notice") == true) Event.Notice(chunk) else Event.ThinkingDelta(chunk)
                    }
                    "tool_call" -> Event.ToolCall(update)
                    "tool_call_update" -> Event.ToolUpdate(update)
                    else -> Event.Update(update)
                },
            )
        }
        var over = false
        val content = JSONArray().put(JSONObject().put("type", "text").put("text", text))
        agent.begin("session/prompt", JSONObject().put("sessionId", id).put("prompt", content)) { result ->
            agent.endTurn(id)
            result
                .onSuccess { events.trySend(Event.Done(TurnResult(answer.toString(), it.optString("stopReason")))) }
            events.close(result.exceptionOrNull())
        }
        try {
            for (event in events) emit(event)
            over = true
        } finally {
            if (!over) cancel()
        }
    }

    /** Send a message and wait for the whole answer. */
    suspend fun ask(text: String): TurnResult = (prompt(text).last() as Event.Done).result

    /** Interrupt the running turn; it ends with stop reason `cancelled`. */
    fun cancel() {
        try {
            agent.send(
                JSONObject().put("method", "session/cancel").put("params", JSONObject().put("sessionId", id)),
            )
        } catch (_: NyqException) {
            // Already closed.
        }
    }
}
