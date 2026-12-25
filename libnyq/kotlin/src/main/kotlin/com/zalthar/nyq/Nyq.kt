package com.zalthar.nyq

import com.sun.jna.Library
import com.sun.jna.Native
import com.sun.jna.Pointer
import java.io.Closeable
import java.io.File
import java.util.Base64
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread
import kotlin.time.Duration
import kotlin.time.Duration.Companion.seconds
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.Flow
import kotlinx.coroutines.flow.FlowCollector
import kotlinx.coroutines.flow.MutableSharedFlow
import kotlinx.coroutines.flow.flow
import kotlinx.coroutines.flow.takeWhile
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import org.json.JSONArray
import org.json.JSONObject

/** [code] is stable, such as `auth`, `rate_limited` or `closed`; [data] has details, if any. */
class NyqException(message: String, val code: String = "error", val data: Any? = null) : Exception(message)

/** The C ABI (include/nyq.h). Owned strings stay pointers, so they can be freed. */
private interface CNyq : Library {
    fun nyq_version(): String
    fun nyq_start(config: String): Int
    fun nyq_send(engine: Int, message: String): Int
    fun nyq_recv(engine: Int, timeoutMs: Int): Pointer?
    fun nyq_is_open(engine: Int): Int
    fun nyq_close(engine: Int)
    fun nyq_last_error(): Pointer?
    fun nyq_last_error_code(): String
    fun nyq_check(config: String): Pointer?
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

private fun lastError(fallback: String): NyqException {
    val message = take(native.nyq_last_error()) ?: fallback
    return NyqException(message, native.nyq_last_error_code().ifEmpty { "error" })
}

/** `JSONObject.put` drops keys whose value is null. */
private fun json(vararg pairs: Pair<String, Any?>) = JSONObject().apply { pairs.forEach { (k, v) -> put(k, v) } }

private fun JSONObject.text(key: String): String? = if (isNull(key)) null else optString(key)
private fun JSONObject.strings(key: String): List<String> = optJSONArray(key)?.map { it.toString() } ?: emptyList()
private val JSONObject.nyq: JSONObject get() = optJSONObject("_meta")?.optJSONObject("nyq") ?: JSONObject()

fun nyqVersion(): String = native.nyq_version()

data class CheckResult(
    val ok: Boolean,
    val version: String,
    val apiRevision: Int,
    val platform: String,
    val running: Boolean,
    val error: NyqException?,
)

/** Whether `Agent.start(options)` could work here, without starting anything. */
fun nyqCheck(options: Options = Options()): CheckResult {
    val found = JSONObject(take(native.nyq_check(options.config().toString())) ?: "{}")
    return CheckResult(
        found.optBoolean("ok"), found.optString("version"), found.optInt("apiRevision"),
        found.optString("platform"), found.optBoolean("running"),
        found.optJSONObject("error")?.let { NyqException(it.optString("message"), it.optString("code")) },
    )
}

/** What a prompt is made of. */
sealed interface Part {
    data class Text(val text: String) : Part
    /** Text to attach, with a URI that names it. */
    data class Resource(val uri: String, val text: String) : Part
}

/** A PNG, JPEG, GIF or WebP image. [source] names the original for the model, such as a URL in your app. */
class Image(val data: ByteArray, val mimeType: String = "image/png", val source: String? = null) : Part {
    internal fun json() =
        json("mimeType" to mimeType, "data" to Base64.getEncoder().encodeToString(data), "uri" to source)
}

private fun blocks(parts: Array<out Part>) = JSONArray(parts.map {
    when (it) {
        is Part.Text -> json("type" to "text", "text" to it.text)
        is Part.Resource -> json("type" to "resource", "resource" to json("uri" to it.uri, "text" to it.text))
        is Image -> it.json().put("type", "image")
    }
})

/** About one call of a tool. [context] is what [Session.prompt] was given. */
class ToolContext internal constructor(val sessionId: String, val callId: String, val context: Any?)

/** A tool result with images (at most 8), or an error for the model. */
class ToolResult(val text: String, val images: List<Image> = emptyList(), val isError: Boolean = false)

/**
 * A Kotlin function the model can call. [run] returns text, anything
 * `JSONObject.valueToString` takes, or a [ToolResult]. Its coroutine is
 * cancelled when nobody waits for the result any more.
 */
class Tool(
    val name: String,
    val description: String,
    /** JSON Schema object for the arguments. */
    val inputSchema: JSONObject = JSONObject().put("type", "object").put("properties", JSONObject()),
    /** Ask for permission before each call. */
    val needsApproval: Boolean = false,
    /** Calls change nothing, so several may run at the same time. */
    val readOnly: Boolean = false,
    val run: suspend ToolContext.(JSONObject) -> Any?,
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

/** nyq needs the key for a request to [provider]. [sessionId] is null outside a turn, such as when listing models. */
data class CredentialRequest(val provider: String, val model: String, val sessionId: String?)

/** An MCP server asks the user: for a form ([schema]), or to open [url]. */
data class Question(val sessionId: String?, val message: String, val schema: JSONObject?, val url: String?)

/**
 * A program ([command]) or a [url]. Starting one is a permission request with
 * tool `mcp`, unless you set [trusted].
 */
class McpServer(
    val command: String? = null,
    val args: List<String> = emptyList(),
    val env: Map<String, String> = emptyMap(),
    /** "http" or "sse". */
    val type: String = "http",
    val url: String? = null,
    val headers: Map<String, String> = emptyMap(),
    val trusted: Boolean = false,
) {
    internal fun json(name: String): JSONObject {
        fun pairs(values: Map<String, String>) = JSONArray(values.map { (k, v) -> json("name" to k, "value" to v) })
        return if (url == null) {
            json("name" to name, "command" to command, "args" to JSONArray(args), "env" to pairs(env))
        } else {
            json("type" to type, "name" to name, "url" to url, "headers" to pairs(headers))
        }
    }
}

/** A skill from text, or from its folder. */
class Skill private constructor(internal val json: JSONObject) {
    constructor(
        name: String, description: String, instructions: String, resources: Map<String, String> = emptyMap(),
    ) : this(
        json(
            "name" to name, "description" to description, "instructions" to instructions,
            "resources" to JSONObject(resources),
        ),
    )
    constructor(folder: File) : this(json("path" to folder.path))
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
    /** Replaces nyq's own base prompt. */
    val systemPrompt: String? = null,
    val tools: List<Tool> = emptyList(),
    /** Without it every request is refused. */
    val onPermission: (suspend (PermissionRequest) -> PermissionAnswer)? = null,
    /** Reasoning effort; an error if the model lacks it. */
    val effort: String? = null,
    val fast: Boolean? = null,
    /** The key for [provider]. Default: from the environment or nyq's files. */
    val apiKey: String? = null,
    /** The endpoint of the `openai` provider. */
    val baseUrl: String? = null,
    /** Asked for the key of each request, so users can have their own. */
    val credentials: (suspend (CredentialRequest) -> String?)? = null,
    /** Endpoints in code, as in providers.json. The first is used unless [provider] names another. */
    val providers: List<JSONObject> = emptyList(),
    /** Added to the system prompt (64 KiB). */
    val instructions: String? = null,
    /**
     * The built-in tools to keep. With a list, even an empty one, only what you
     * pass is there: no other skills, MCP servers or extensions.
     */
    val builtinTools: List<String>? = null,
    val skills: List<Skill> = emptyList(),
    val mcpServers: Map<String, McpServer> = emptyMap(),
    /** Keep each session's events for [Agent.stream]. */
    val streamLog: Boolean = false,
    /** Answer with the form's values (empty for a URL), or null to decline. */
    val onQuestion: (suspend (Question) -> JSONObject?)? = null,
    /** Diagnostic events: turns, model requests, retries, tool calls, warnings. Must return quickly. */
    val onEvent: ((JSONObject) -> Unit)? = null,
    /** Every raw session update, in and outside of turns. Must return quickly. */
    val onUpdate: ((sessionId: String, update: JSONObject) -> Unit)? = null,
) {
    /** Without the keys, so that a log does not get them. */
    override fun toString() = "Options(provider=$provider, model=$model, cwd=$cwd)"

    internal val directory: String get() = File(cwd ?: ".").canonicalPath

    internal fun config() = json(
        "provider" to provider, "model" to model, "effort" to effort, "fast" to fast,
        "apiKey" to apiKey, "baseUrl" to baseUrl, "credentials" to (credentials != null),
        "providers" to JSONArray(providers).takeIf { providers.isNotEmpty() },
        "cwd" to directory, "home" to home, "permissionMode" to permissionMode, "sandbox" to sandbox,
        "allowNetwork" to allowNetwork, "helperPath" to helperPath, "addDirs" to JSONArray(addDirs),
        "profile" to profile, "settings" to JSONObject(settings), "systemPrompt" to systemPrompt,
        "instructions" to instructions, "builtinTools" to builtinTools?.let { JSONArray(it) },
        "skills" to JSONArray(skills.map { it.json }), "events" to (onEvent != null),
        "streamLog" to streamLog, "listModels" to false,
        "tools" to JSONArray(tools.map {
            json(
                "name" to it.name, "description" to it.description, "inputSchema" to it.inputSchema,
                "needsApproval" to it.needsApproval, "readOnly" to it.readOnly,
            )
        }),
    )
}

/** Tokens of one turn. Cached and reasoning tokens are part of the input and output counts. */
data class Usage(
    val inputTokens: Long = 0,
    val outputTokens: Long = 0,
    val cacheReadTokens: Long = 0,
    val cacheWriteTokens: Long = 0,
    val reasoningTokens: Long = 0,
)

/**
 * [stopReason] is `end_turn`, `cancelled`, `max_tokens` (the reply kept reaching the
 * output limit), `max_turn_requests` ([limit] says which) or `refusal`.
 */
data class TurnResult(
    val text: String,
    val stopReason: String,
    /** Null when the provider reports none. */
    val usage: Usage? = null,
    val limit: String? = null,
    /** The `messageId` was known, so nothing ran again. */
    val repeated: Boolean = false,
    /** The turn stopped to go on later, with [Session.resume]. */
    val yielded: Boolean = false,
    /** There was nothing to resume. */
    val idle: Boolean = false,
    /** Steering messages the turn never took. */
    val unused: List<String> = emptyList(),
)

sealed interface Event {
    data class TextDelta(val text: String) : Event
    data class ThinkingDelta(val text: String) : Event
    /** A status message from nyq, not from the model. */
    data class Notice(val text: String) : Event
    data class ToolStart(val id: String, val name: String, val input: Any?) : Event
    data class ToolEnd(val id: String, val name: String, val text: String, val isError: Boolean) : Event
    /** What to show of a call: title, kind, content. */
    data class ToolCall(val data: JSONObject) : Event
    data class ToolUpdate(val data: JSONObject) : Event
    /** The model now has this steering message. */
    data class UserMessage(val id: String, val text: String) : Event
    /** Any other ACP session update; its "sessionUpdate" names it. */
    data class Update(val data: JSONObject) : Event
    data class Done(val result: TurnResult) : Event
    /** Only from [Agent.stream]. [data] has the `messageId` and the prompt's `text`. */
    data class TurnStarted(val data: JSONObject) : Event
    /** Only from [Agent.stream], in place of [Done]. [data] has the `reason`. */
    data class TurnEnded(val data: JSONObject) : Event
}

/** An event read back with [Agent.stream]. [seq] is the cursor to go on from. */
data class StreamEvent(val seq: Long, val event: Event)

/** The events of one `session/update`. */
private fun eventsOf(update: JSONObject): List<Event> {
    val text = update.optJSONObject("content")?.optString("text") ?: ""
    val nyq = update.nyq
    val kind = update.optString("sessionUpdate")
    return when (kind) {
        "agent_message_chunk" -> listOf(Event.TextDelta(text))
        "agent_thought_chunk" ->
            listOf(if (nyq.optBoolean("notice")) Event.Notice(text) else Event.ThinkingDelta(text))
        "user_message_chunk" ->
            listOf(if (nyq.optBoolean("steer")) Event.UserMessage(nyq.optString("messageId"), text) else Event.Update(update))
        "tool_call", "tool_call_update" -> {
            val id = nyq.text("callId") ?: update.optString("toolCallId")
            val name = nyq.text("tool")
            listOfNotNull(
                if (kind == "tool_call") Event.ToolCall(update) else Event.ToolUpdate(update),
                when {
                    name == null -> null
                    nyq.has("output") ->
                        Event.ToolEnd(id, name, nyq.optString("output"), nyq.optBoolean("isError"))
                    else -> Event.ToolStart(id, name, update.opt("rawInput"))
                },
            )
        }
        else -> listOf(Event.Update(update))
    }
}

data class Model(
    val provider: String,
    val id: String,
    val contextWindow: Long?,
    val efforts: List<String>,
    val fast: Boolean,
    val price: String?,
)

/** A saved session. */
data class SessionInfo(val sessionId: String, val cwd: String, val title: String?, val updatedAt: String?)

/** The model of a session as it is now. */
data class ModelState(val provider: String, val model: String, val effort: String?, val fast: Boolean)

/** A steering message. [turn] is set when no turn was running, so the message became the next prompt. */
class Steer internal constructor(val id: String, val turn: Turn?)

/** One nyq engine. A process runs one at a time; open sessions on it, and close it when done. */
class Agent private constructor(private val options: Options) : Closeable {
    val cwd: String = options.directory
    private val tools = options.tools.associateBy { it.name }
    private val nextId = AtomicLong()
    private val pending = ConcurrentHashMap<Long, (Result<JSONObject>) -> Unit>()
    /** Turns not over yet, in the order they were sent, which is how they run. Guarded by itself. */
    private val turns = HashMap<String, MutableList<Turn>>()
    private val calls = ConcurrentHashMap<String, Job>()
    @Volatile private var draining = false
    private val callbacks = CoroutineScope(SupervisorJob() + Dispatchers.IO)
    private val engine: Int = native.nyq_start(options.config().toString())

    init {
        if (engine == 0) throw lastError("nyq did not start")
        thread(name = "nyq-events", isDaemon = true, block = ::read)
    }

    companion object {
        suspend fun start(options: Options = Options()): Agent {
            val agent = Agent(options)
            try {
                val asks = json("elicitation" to json("form" to JSONObject(), "url" to JSONObject()))
                val capabilities = if (options.onQuestion != null) asks else JSONObject()
                agent.request("initialize", json("protocolVersion" to 1, "clientCapabilities" to capabilities))
            } catch (e: Throwable) {
                agent.close()
                throw e
            }
            return agent
        }
    }

    /**
     * Start a conversation, or [resume] a saved one by id. [id] names a new one (a
     * lowercase UUID); [checkpoint] starts it with the conversation of
     * [Session.checkpoint]. [instructions] and [mcpServers] are added to the
     * agent's; the other options replace the agent's.
     */
    suspend fun session(
        cwd: String? = null,
        resume: String? = null,
        id: String? = null,
        checkpoint: String? = null,
        provider: String? = null,
        model: String? = null,
        effort: String? = null,
        fast: Boolean? = null,
        instructions: String? = null,
        mcpServers: Map<String, McpServer> = emptyMap(),
    ): Session {
        if (draining) throw NyqException("the agent is closing", "closed")
        val servers = options.mcpServers + mcpServers
        val nyq = json(
            "sessionId" to id, "checkpoint" to checkpoint, "provider" to provider, "model" to model,
            "effort" to effort, "fast" to fast, "instructions" to instructions,
            "trustedServers" to JSONArray(servers.filterValues { it.trusted }.keys),
        )
        val directory = cwd?.let { File(it).canonicalPath } ?: this.cwd
        val params = json(
            "cwd" to directory,
            "mcpServers" to JSONArray(servers.map { (name, server) -> server.json(name) }),
            "_meta" to json("nyq" to nyq),
        )
        val answer = if (resume != null) {
            request("session/resume", params.put("sessionId", resume))
        } else {
            request("session/new", params)
        }
        return Session(
            this, resume ?: answer.getString("sessionId"), directory, answer.nyq.strings("checkpointMismatch"),
        )
    }

    /** The saved sessions. */
    suspend fun sessions(): List<SessionInfo> = request("session/list", JSONObject()).getJSONArray("sessions").map {
        it as JSONObject
        SessionInfo(it.getString("sessionId"), it.optString("cwd"), it.text("title"), it.text("updatedAt"))
    }

    /** The models of every provider with credentials. Asks each of them. */
    suspend fun models(): List<Model> = request("_nyq/models", JSONObject()).getJSONArray("models").map {
        it as JSONObject
        Model(
            it.getString("provider"), it.getString("model"),
            if (it.isNull("contextWindow")) null else it.getLong("contextWindow"),
            it.strings("efforts"), it.optBoolean("fast"), it.text("price"),
        )
    }

    /**
     * The stored events of a session (`streamLog = true`), from any process that has
     * the same home, after the cursor [after]. With [follow], waits for new ones
     * until the agent closes.
     */
    fun stream(sessionId: String, after: Long = 0, follow: Boolean = true): Flow<StreamEvent> = flow {
        var at = after
        do {
            val params = json("sessionId" to sessionId, "after" to at, "waitMs" to if (follow) 10_000 else 0)
            val page = request("_nyq/stream", params)
            for (stored in page.getJSONArray("events")) {
                stored as JSONObject
                at = stored.getLong("seq")
                stored.optJSONObject("update")?.let { u -> eventsOf(u).forEach { emit(StreamEvent(at, it)) } }
                stored.optJSONObject("turn")?.let {
                    val ended = it.optString("state") == "ended"
                    emit(StreamEvent(at, if (ended) Event.TurnEnded(it) else Event.TurnStarted(it)))
                }
            }
        } while (follow || page.optBoolean("more"))
    }

    /** Cancel running turns and stop the engine. Safe to call twice. */
    override fun close() {
        draining = true
        native.nyq_close(engine)
        callbacks.cancel()
    }

    /** Take no new prompts, wait up to [drain] for the turns to end, then close. */
    suspend fun close(drain: Duration) {
        draining = true
        val running = synchronized(turns) { turns.values.flatten() }
        withTimeoutOrNull(drain) { running.forEach { it.join() } }
        withContext(Dispatchers.IO) { close() }
    }

    /**
     * Stop each running turn at the next safe point, then close. Another process
     * goes on with `session(resume = id).resume()`; the model does not notice. A
     * turn that has not stopped [within] this time is cancelled.
     */
    suspend fun handOff(within: Duration = 10.seconds) {
        draining = true
        for (id in synchronized(turns) { turns.keys.toList() }) request("_nyq/yield", json("sessionId" to id))
        close(drain = within)
    }

    internal fun send(message: JSONObject) {
        if (native.nyq_send(engine, message.put("jsonrpc", "2.0").toString()) != 0) throw lastError("nyq is closed")
    }

    internal fun notify(method: String, params: JSONObject) {
        try {
            send(json("method" to method, "params" to params))
        } catch (_: NyqException) {
            // Already closed.
        }
    }

    /** Send any request of the protocol and wait for its result. */
    suspend fun request(method: String, params: JSONObject): JSONObject {
        val answer = CompletableDeferred<Result<JSONObject>>()
        begin(method, params) { answer.complete(it) }
        return answer.await().getOrThrow()
    }

    /** `done` runs exactly once: whoever removes it from `pending` calls it. */
    private fun begin(method: String, params: JSONObject, done: (Result<JSONObject>) -> Unit): Long {
        val id = nextId.incrementAndGet()
        pending[id] = done
        try {
            send(json("id" to id, "method" to method, "params" to params))
        } catch (e: NyqException) {
            pending.remove(id)?.invoke(Result.failure(e))
        }
        return id
    }

    /** Send the request of a turn. Turns are sent in the order they are kept in. */
    internal fun beginTurn(turn: Turn, method: String, params: JSONObject): Long = synchronized(turns) {
        if (draining) throw NyqException("the agent is closing", "closed")
        val session = params.getString("sessionId")
        turns.getOrPut(session) { mutableListOf() }.add(turn)
        begin(method, params) { result ->
            synchronized(turns) {
                turns[session]?.remove(turn)
                if (turns[session]?.isEmpty() == true) turns.remove(session)
            }
            turn.end(result)
        }
    }

    private fun running(session: String): Turn? = synchronized(turns) { turns[session]?.firstOrNull() }

    private fun read() {
        while (true) {
            val text = take(native.nyq_recv(engine, 1000))
            if (text != null) {
                try {
                    dispatch(JSONObject(text))
                } catch (e: Throwable) {
                    // A callback of the program: go on reading.
                    System.err.println("nyq: a callback failed: $e")
                }
            } else if (native.nyq_is_open(engine) == 0) {
                break
            }
        }
        val closed = NyqException("nyq is closed", "closed")
        for (id in pending.keys) pending.remove(id)?.invoke(Result.failure(closed))
    }

    private fun dispatch(message: JSONObject) {
        val params = message.optJSONObject("params") ?: JSONObject()
        val method = message.text("method")
        when {
            method == null -> {
                val error = message.optJSONObject("error")
                val result = if (error == null) {
                    Result.success(message.optJSONObject("result") ?: JSONObject())
                } else {
                    val data = error.opt("data")
                    val detail = if (data is String) ": $data" else ""
                    val code = (data as? JSONObject)?.text("code") ?: "error"
                    Result.failure(NyqException(error.optString("message", "request failed") + detail, code, data))
                }
                pending.remove(message.optLong("id"))?.invoke(result)
            }
            // A tool or a person may take long, so never on this thread.
            message.has("id") -> {
                val id = message.get("id")
                val job = callbacks.launch(start = CoroutineStart.LAZY) {
                    val reply = answer(method, params).put("id", id)
                    try {
                        send(reply)
                    } catch (_: NyqException) {
                        // Closed while the callback ran: nobody is waiting.
                    }
                }
                calls[id.toString()] = job
                job.invokeOnCompletion { calls.remove(id.toString()) }
                job.start()
            }
            method == "session/update" -> {
                val session = params.getString("sessionId")
                val update = params.getJSONObject("update")
                running(session)?.add(update)
                options.onUpdate?.invoke(session, update)
            }
            method == "_nyq/turn" -> if (params.optString("state") == "accepted") {
                val waiting = synchronized(turns) { turns[params.getString("sessionId")]?.toList() }
                waiting?.find { it.name == params.optString("turnId") }?.accept()
            }
            method == "$/cancel_request" -> calls[params.opt("requestId")?.toString() ?: ""]?.cancel()
            method == "_nyq/event" -> options.onEvent?.invoke(params)
        }
    }

    private suspend fun answer(method: String, params: JSONObject): JSONObject = when (method) {
        "session/request_permission" ->
            JSONObject().put("result", JSONObject().put("outcome", decide(params)))
        "_nyq/tool_call" -> JSONObject().put("result", callTool(params))
        "_nyq/credentials" -> try {
            val request =
                CredentialRequest(params.getString("provider"), params.optString("model"), params.text("sessionId"))
            json("result" to json("apiKey" to options.credentials?.invoke(request)))
        } catch (e: Throwable) {
            json("error" to json("code" to -32603, "message" to e.toString()))
        }
        "elicitation/create" -> {
            val question = Question(
                params.text("sessionId"), params.optString("message"),
                params.optJSONObject("requestedSchema"), params.text("url"),
            )
            val content = try {
                options.onQuestion?.invoke(question)
            } catch (e: Throwable) {
                System.err.println("nyq: onQuestion failed: $e")
                null
            }
            json("result" to json("action" to if (content == null) "decline" else "accept", "content" to content))
        }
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
            val session = params.getString("sessionId")
            val context = ToolContext(session, params.optString("callId"), running(session)?.context)
            when (val value = tool.run.invoke(context, params.optJSONObject("arguments") ?: JSONObject())) {
                is ToolResult -> json(
                    "content" to value.text, "isError" to value.isError,
                    "images" to JSONArray(value.images.map { it.json() }),
                )
                is String -> json("content" to value, "isError" to false)
                else -> json("content" to JSONObject.valueToString(value), "isError" to false)
            }
        } catch (e: Throwable) {
            // Even an Error such as TODO(): the turn waits for an answer.
            JSONObject().put("content", e.toString()).put("isError", true)
        }
    }
}

/** A conversation. nyq saves it; `agent.session(resume = id)` reopens it. */
class Session internal constructor(
    val agent: Agent,
    val id: String,
    val cwd: String,
    /** What differs from when the checkpoint was made: `model`, `tools`. */
    val checkpointMismatch: List<String>,
) {
    /**
     * Send a message. Collect the turn for events, or await [Turn.result]. During
     * another turn it waits. A turn nobody collects keeps running until it ends or
     * [Turn.cancel]. A [messageId] sent before does not run again: the turn has the
     * first answer. [context] goes to your tools.
     */
    fun prompt(vararg parts: Part, messageId: String? = null, context: Any? = null): Turn =
        Turn(this, "session/prompt", json("prompt" to blocks(parts)), messageId, context)

    fun prompt(text: String, messageId: String? = null, context: Any? = null): Turn =
        prompt(Part.Text(text), messageId = messageId, context = context)

    /** Send a message and wait for the whole answer. Cancelling the caller cancels the turn. */
    suspend fun ask(text: String): TurnResult {
        val turn = prompt(text)
        try {
            return turn.result()
        } catch (e: CancellationException) {
            turn.cancel()
            throw e
        }
    }

    /**
     * Put a message into the running turn. It cuts streamed text short and waits for
     * a running tool. Without a turn it is the next prompt.
     */
    suspend fun steer(vararg parts: Part, messageId: String? = null): Steer {
        val name = messageId ?: UUID.randomUUID().toString()
        val steered = request("_nyq/steer", "messageId" to name, "prompt" to blocks(parts)).optBoolean("steered")
        return Steer(name, if (steered) null else prompt(*parts, messageId = messageId))
    }

    suspend fun steer(text: String, messageId: String? = null): Steer = steer(Part.Text(text), messageId = messageId)

    /** Take a steering message back: `withdrawn`, or `already_placed` when the model has it, or `unknown`. */
    suspend fun withdraw(messageId: String): String =
        request("_nyq/withdraw", "messageId" to messageId).getString("result")

    /**
     * Interrupt the running turn; it ends with stop reason `cancelled`. Prompts that
     * wait stay; [Turn.cancel] cancels one of them.
     */
    fun cancel() = agent.notify("session/cancel", json("sessionId" to id))

    /**
     * Go on with the turn an ended process or [yieldTurn] left open. The result is
     * `idle` when there is none. Error code `crash_loop`: three attempts in a row
     * ended with their process.
     */
    fun resume(context: Any? = null): Turn = Turn(this, "_nyq/resume", JSONObject(), null, context)

    /** Stop the running turn at its next safe point, to [resume] it later. False when no turn runs. */
    suspend fun yieldTurn(): Boolean = request("_nyq/yield").getBoolean("running")

    /** Change the model, effort or fast mode from the next turn on. Returns all of them as they are now. */
    suspend fun setModel(
        model: String? = null, provider: String? = null, effort: String? = null, fast: Boolean? = null,
    ): ModelState {
        val now =
            request("_nyq/session", "model" to model, "provider" to provider, "effort" to effort, "fast" to fast)
        return ModelState(now.getString("provider"), now.getString("model"), now.text("effort"), now.optBoolean("fast"))
    }

    /**
     * The conversation as text to keep anywhere (up to 4 MiB) and give to
     * `agent.session(checkpoint = …)`. Waits for a running turn.
     */
    suspend fun checkpoint(): String = request("_nyq/checkpoint").getString("checkpoint")

    /** A new session that starts with this conversation. */
    suspend fun fork(id: String? = null): Session = agent.session(cwd = cwd, id = id, checkpoint = checkpoint())

    /** See [Agent.stream]. */
    fun stream(after: Long = 0, follow: Boolean = true): Flow<StreamEvent> = agent.stream(id, after, follow)

    /** Cancel its turns and free it. The saved conversation stays. */
    suspend fun close() {
        request("session/close")
    }

    private suspend fun request(method: String, vararg params: Pair<String, Any?>): JSONObject =
        agent.request(method, json("sessionId" to id, *params))
}

/** An answer in progress. Every collector gets all events from the start. */
class Turn internal constructor(
    val session: Session, method: String, params: JSONObject, messageId: String?, internal val context: Any?,
) : Flow<Event> {
    internal val name = UUID.randomUUID().toString()
    /** Null ends it. */
    private val events = MutableSharedFlow<Event?>(replay = Int.MAX_VALUE)
    private val answer = CompletableDeferred<TurnResult>()
    private val saved = CompletableDeferred<Boolean>()
    private val text = StringBuilder() // Only the reader thread touches it.
    private val request: Long

    init {
        params.put("sessionId", session.id)
        if (method == "session/prompt") {
            params.put("_meta", json("nyq" to json("messageId" to messageId, "turnId" to name)))
        } else {
            params.put("turnId", name)
        }
        request = session.agent.beginTurn(this, method, params)
    }

    /** Ends with [Event.Done], or throws when the turn failed. */
    override suspend fun collect(collector: FlowCollector<Event>) {
        events.takeWhile { it != null }.collect { collector.emit(it!!) }
        answer.await()
    }

    /** The whole answer, once the turn is over. */
    suspend fun result(): TurnResult = answer.await()

    /** True once the prompt is saved, before the model answers; false when the turn ended without that. */
    suspend fun accepted(): Boolean = saved.await()

    /** Cancel this turn alone, running or waiting. */
    fun cancel() = session.agent.notify("$/cancel_request", json("requestId" to request))

    internal suspend fun join() = answer.join()

    internal fun accept() {
        saved.complete(true)
    }

    internal fun add(update: JSONObject) = eventsOf(update).forEach {
        if (it is Event.TextDelta) text.append(it.text)
        events.tryEmit(it)
    }

    internal fun end(result: Result<JSONObject>) {
        result.onSuccess {
            val nyq = it.nyq
            val usage = nyq.optJSONObject("usage")?.let { u ->
                Usage(
                    u.optLong("inputTokens"), u.optLong("outputTokens"), u.optLong("cacheReadTokens"),
                    u.optLong("cacheWriteTokens"), u.optLong("reasoningTokens"),
                )
            }
            val whole = TurnResult(
                text.toString().ifEmpty { nyq.optString("text") }, it.optString("stopReason"), usage,
                nyq.text("limit"), nyq.optBoolean("repeated"), nyq.optBoolean("yielded"), nyq.optBoolean("idle"),
                nyq.strings("unused"),
            )
            events.tryEmit(Event.Done(whole))
            answer.complete(whole)
        }.onFailure { answer.completeExceptionally(it) }
        events.tryEmit(null)
        saved.complete(false)
    }
}
