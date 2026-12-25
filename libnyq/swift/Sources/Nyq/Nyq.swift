import CNyq
import Foundation

public typealias JSON = [String: Any]

/// `code` is stable, such as "auth", "rate_limited" or "closed"; `data` has
/// details, if there are any.
public struct NyqError: Error, CustomStringConvertible, @unchecked Sendable {
    public let description: String
    public var code = "error"
    public var data: Any?
}

/// What a prompt is made of.
public enum Part {
    case text(String)
    case image(Image)
    /// Text to attach, with a URI that names it.
    case resource(uri: String, text: String)

    var json: JSON {
        switch self {
        case .text(let text): return ["type": "text", "text": text]
        case .image(let image): return image.json.merging(["type": "image"]) { $1 }
        case .resource(let uri, let text):
            return ["type": "resource", "resource": ["uri": uri, "text": text]]
        }
    }
}

/// A PNG, JPEG, GIF or WebP image. `source` names the original for the model,
/// such as a URL in your app.
public struct Image {
    public let data: Data
    public let mimeType: String
    public let source: String?

    public init(_ data: Data, mimeType: String = "image/png", source: String? = nil) {
        self.data = data
        self.mimeType = mimeType
        self.source = source
    }

    var json: JSON {
        var image: JSON = ["mimeType": mimeType, "data": data.base64EncodedString()]
        image["uri"] = source
        return image
    }
}

/// About one call of a tool. `context` is what `Session.prompt` was given.
public struct ToolContext {
    public let sessionId: String
    public let callId: String
    public let context: Any?
}

/// A tool result with images (at most 8), or an error for the model.
public struct ToolResult {
    public let text: String
    public let images: [Image]
    public let isError: Bool

    public init(_ text: String, images: [Image] = [], isError: Bool = false) {
        self.text = text
        self.images = images
        self.isError = isError
    }
}

/// A Swift function the model can call. `run` returns text, anything
/// JSONSerialization takes, or a `ToolResult`. Its task is cancelled when nobody
/// waits for the result any more.
public struct Tool {
    public let name: String
    public let description: String
    /// JSON Schema object for the arguments.
    public let inputSchema: JSON
    /// Ask for permission before each call.
    public let needsApproval: Bool
    /// Calls change nothing, so several may run at the same time.
    public let readOnly: Bool
    public let run: (JSON, ToolContext) async throws -> Any

    public init(
        name: String, description: String,
        inputSchema: JSON = ["type": "object", "properties": JSON()],
        needsApproval: Bool = false, readOnly: Bool = false,
        run: @escaping (JSON, ToolContext) async throws -> Any
    ) {
        self.name = name
        self.description = description
        self.inputSchema = inputSchema
        self.needsApproval = needsApproval
        self.readOnly = readOnly
        self.run = run
    }

    public init(
        name: String, description: String,
        inputSchema: JSON = ["type": "object", "properties": JSON()],
        needsApproval: Bool = false, readOnly: Bool = false,
        run: @escaping (JSON) async throws -> Any
    ) {
        self.init(
            name: name, description: description, inputSchema: inputSchema,
            needsApproval: needsApproval, readOnly: readOnly, run: { args, _ in try await run(args) })
    }
}

/// nyq asks before a call.
/// Decide on `tool` and `detail`, which is the whole action: for `bash`, the
/// exact command. `title` is shortened, for showing only.
public struct PermissionRequest {
    public let sessionId: String
    public let title: String
    public let tool: String
    public let detail: String
    public let toolCall: JSON
    public let options: [JSON]
}

public enum PermissionAnswer {
    case allow, reject
    /// The `optionId` of one of the request's options.
    case option(String)
}

/// nyq needs the key for a request to `provider`. `sessionId` is nil outside a
/// turn, such as when listing models.
public struct CredentialRequest {
    public let provider: String
    public let model: String
    public let sessionId: String?
}

/// An MCP server asks the user: for a form (`schema`), or to open `url`.
public struct Question {
    public let sessionId: String?
    public let message: String
    public let schema: JSON?
    public let url: String?
}

/// A program or a URL. Starting one is a permission request with tool `mcp`,
/// unless you set `trusted`.
public struct McpServer {
    let json: JSON
    let trusted: Bool

    public init(command: String, args: [String] = [], env: [String: String] = [:], trusted: Bool = false) {
        json = ["command": command, "args": args, "env": pairs(env)]
        self.trusted = trusted
    }

    /// `type` is "http" or "sse".
    public init(url: String, type: String = "http", headers: [String: String] = [:], trusted: Bool = false) {
        json = ["type": type, "url": url, "headers": pairs(headers)]
        self.trusted = trusted
    }
}

private func pairs(_ values: [String: String]) -> [JSON] {
    values.map { ["name": $0.key, "value": $0.value] }
}

public enum Skill {
    case text(name: String, description: String, instructions: String, resources: [String: String] = [:])
    case folder(String)

    var json: JSON {
        switch self {
        case .text(let name, let description, let instructions, let resources):
            return [
                "name": name, "description": description, "instructions": instructions, "resources": resources,
            ]
        case .folder(let path): return ["path": path]
        }
    }
}

public struct Options {
    public var provider: String?
    public var model: String?
    /// Working directory of new sessions. Default: the process's.
    public var cwd: String?
    /// nyq's home directory. Default: NYQ_HOME, else ~/.nyq.
    public var home: String?
    /// "ask" (default), "auto" or "full-access".
    public var permissionMode: String?
    /// "workspace-write", "read-only" or "off".
    public var sandbox: String?
    public var allowNetwork = false
    /// The nyq executable that confines commands on Linux. Default: nyq on PATH.
    public var helperPath: String?
    public var addDirs: [String] = []
    public var profile: String?
    public var settings: JSON = [:]
    /// Replaces nyq's own base prompt.
    public var systemPrompt: String?
    /// Added to the system prompt (64 KiB).
    public var instructions: String?
    /// Reasoning effort; an error if the model lacks it.
    public var effort: String?
    public var fast: Bool?
    /// The key for `provider`. Default: from the environment or nyq's files.
    public var apiKey: String?
    /// The endpoint of the `openai` provider.
    public var baseUrl: String?
    /// Asked for the key of each request, so users can have their own.
    public var credentials: ((CredentialRequest) async throws -> String?)?
    /// Endpoints in code, as in providers.json. The first is used unless
    /// `provider` names another.
    public var providers: [JSON] = []
    /// The built-in tools to keep. With a list, even an empty one, only what you
    /// pass is there: no other skills, MCP servers or extensions.
    public var builtinTools: [String]?
    public var skills: [Skill] = []
    public var mcpServers: [String: McpServer] = [:]
    /// Keep each session's events for `stream`.
    public var streamLog = false
    public var tools: [Tool] = []
    /// Without it every request is refused.
    public var onPermission: ((PermissionRequest) async -> PermissionAnswer)?
    /// Answer with the form's values (empty for a URL), or nil to decline.
    public var onQuestion: ((Question) async -> JSON?)?
    /// Diagnostic events: turns, model requests, retries, tool calls, warnings.
    /// Must return quickly.
    public var onEvent: ((JSON) -> Void)?
    /// Every raw session update, in and outside of turns. Must return quickly.
    public var onUpdate: ((_ sessionId: String, _ update: JSON) -> Void)?

    public init() {}

    func config(cwd: String) -> JSON {
        var c: JSON = [
            "cwd": cwd, "allowNetwork": allowNetwork, "addDirs": addDirs, "settings": settings,
            "tools": tools.map {
                [
                    "name": $0.name, "description": $0.description,
                    "inputSchema": $0.inputSchema, "needsApproval": $0.needsApproval,
                    "readOnly": $0.readOnly,
                ] as JSON
            },
            "skills": skills.map(\.json), "credentials": credentials != nil, "events": onEvent != nil,
            "streamLog": streamLog, "listModels": false,
        ]
        c["provider"] = provider
        c["model"] = model
        c["home"] = home
        c["permissionMode"] = permissionMode
        c["sandbox"] = sandbox
        c["helperPath"] = helperPath
        c["profile"] = profile
        c["systemPrompt"] = systemPrompt
        c["instructions"] = instructions
        c["effort"] = effort
        c["fast"] = fast
        c["apiKey"] = apiKey
        c["baseUrl"] = baseUrl
        c["providers"] = providers.isEmpty ? nil : providers
        c["builtinTools"] = builtinTools
        return c
    }
}

public enum Event {
    case textDelta(String)
    case thinkingDelta(String)
    /// A status message from nyq, not from the model.
    case notice(String)
    case toolStart(id: String, name: String, input: Any?)
    case toolEnd(id: String, name: String, text: String, isError: Bool)
    /// What to show of a call: title, kind, content.
    case toolCall(JSON)
    case toolUpdate(JSON)
    /// The model now has this steering message.
    case userMessage(id: String, text: String)
    /// Any other ACP session update; its "sessionUpdate" names it.
    case update(JSON)
    case done(TurnResult)
    /// Only from `stream`. The JSON has the `messageId` and the
    /// prompt's `text`.
    case turnStarted(JSON)
    /// Only from `stream`, in place of `done`. The JSON has the `reason`.
    case turnEnded(JSON)
}

/// An event read back with `stream`. `seq` is the cursor to go on from.
public struct StreamEvent {
    public let seq: Int
    public let event: Event
}

/// Tokens of one turn. Cached and reasoning tokens are part of the input and
/// output counts.
public struct Usage: Equatable, Sendable {
    public let inputTokens, outputTokens, cacheReadTokens, cacheWriteTokens, reasoningTokens: Int
}

public struct TurnResult: Sendable {
    public let text: String
    /// "end_turn", "cancelled", "max_tokens" (the reply kept reaching the output
    /// limit), "max_turn_requests" (`limit` says which) or "refusal".
    public let stopReason: String
    /// Nil when the provider reports none.
    public let usage: Usage?
    public let limit: String?
    /// The `messageId` was known, so nothing ran again.
    public let repeated: Bool
    /// The turn stopped to go on later, with `Session.resume`.
    public let yielded: Bool
    /// There was nothing to resume.
    public let idle: Bool
    /// Steering messages the turn never took.
    public let unused: [String]
}

public struct Model: Sendable {
    public let provider: String
    public let id: String
    public let contextWindow: Int?
    public let efforts: [String]
    public let fast: Bool
    public let price: String?
}

/// A saved session.
public struct SessionInfo: Sendable {
    public let sessionId: String
    public let cwd: String
    public let title: String?
    public let updatedAt: String?
}

/// The model of a session as it is now.
public struct ModelState: Sendable {
    public let provider: String
    public let model: String
    public let effort: String?
    public let fast: Bool
}

/// A steering message. `turn` is set when no turn was running, so the message
/// became the next prompt.
public struct Steer {
    public let id: String
    public let turn: Turn?
}

public struct CheckResult {
    public let ok: Bool
    public let version: String
    public let apiRevision: Int
    public let platform: String
    public let running: Bool
    public let error: NyqError?
}

private func nyq(_ message: JSON) -> JSON {
    (message["_meta"] as? JSON)?["nyq"] as? JSON ?? [:]
}

/// The events of one `session/update`.
private func events(_ update: JSON) -> [Event] {
    let text = (update["content"] as? JSON)?["text"] as? String ?? ""
    let extra = nyq(update)
    let kind = update["sessionUpdate"] as? String
    switch kind {
    case "agent_message_chunk": return [.textDelta(text)]
    case "agent_thought_chunk":
        return [extra["notice"] as? Bool ?? false ? .notice(text) : .thinkingDelta(text)]
    case "user_message_chunk" where extra["steer"] as? Bool ?? false:
        return [.userMessage(id: extra["messageId"] as? String ?? "", text: text)]
    case "tool_call", "tool_call_update":
        let shown: Event = kind == "tool_call" ? .toolCall(update) : .toolUpdate(update)
        guard let name = extra["tool"] as? String else { return [shown] }
        let id = extra["callId"] as? String ?? update["toolCallId"] as? String ?? ""
        if let output = extra["output"] as? String {
            return [shown, .toolEnd(id: id, name: name, text: output, isError: extra["isError"] as? Bool ?? false)]
        }
        return [shown, .toolStart(id: id, name: name, input: update["rawInput"])]
    default: return [.update(update)]
    }
}

public let version = String(cString: nyq_version())

private func encode(_ object: JSON) throws -> String {
    String(decoding: try JSONSerialization.data(withJSONObject: object), as: UTF8.self)
}

private func take(_ pointer: UnsafeMutablePointer<CChar>?) -> String? {
    guard let pointer else { return nil }
    defer { nyq_string_free(pointer) }
    return String(cString: pointer)
}

private func lastError(_ fallback: String) -> NyqError {
    let code = String(cString: nyq_last_error_code())
    return NyqError(description: take(nyq_last_error()) ?? fallback, code: code.isEmpty ? "error" : code)
}

private let closed = NyqError(description: "nyq is closed", code: "closed")
private let closing = NyqError(description: "the agent is closing", code: "closed")

/// Whether `Agent(options)` could work here, without starting anything.
public func check(_ options: Options = Options()) throws -> CheckResult {
    let config = options.config(cwd: options.cwd ?? FileManager.default.currentDirectoryPath)
    let text = take(nyq_check(try encode(config))) ?? "{}"
    let found = try JSONSerialization.jsonObject(with: Data(text.utf8)) as? JSON ?? [:]
    return CheckResult(
        ok: found["ok"] as? Bool ?? false, version: found["version"] as? String ?? "",
        apiRevision: found["apiRevision"] as? Int ?? 0, platform: found["platform"] as? String ?? "",
        running: found["running"] as? Bool ?? false,
        error: (found["error"] as? JSON).map {
            NyqError(description: $0["message"] as? String ?? "", code: $0["code"] as? String ?? "error")
        })
}

/// One nyq engine. A process runs one at a time; open sessions on it, and
/// `close()` it when done.
public final class Agent: @unchecked Sendable {
    public let cwd: String
    private let engine: nyq_engine
    private let tools: [String: Tool]
    private let options: Options
    /// Held while a prompt is sent, so that turns queue in the same order here.
    private let order = NSLock()
    private let lock = NSLock()
    // Guarded by `lock`.
    private var nextId = 0
    private var pending: [Int: (Result<JSON, Error>) -> Void] = [:]
    /// Turns not over yet, in the order they were sent, which is how they run.
    private var turns: [String: [Turn]] = [:]
    private var calls: [String: Task<Void, Never>] = [:]
    private var draining = false
    private var stopped = false

    public init(_ options: Options = Options()) async throws {
        cwd = options.cwd ?? FileManager.default.currentDirectoryPath
        tools = Dictionary(options.tools.map { ($0.name, $0) }, uniquingKeysWith: { first, _ in first })
        self.options = options
        engine = nyq_start(try encode(options.config(cwd: cwd)))
        guard engine != 0 else { throw lastError("nyq did not start") }
        let reader = Thread { [self] in read() }
        reader.name = "nyq-events"
        reader.start()
        do {
            let asks: JSON = options.onQuestion == nil ? [:] : ["elicitation": ["form": JSON(), "url": JSON()]]
            _ = try await request("initialize", ["protocolVersion": 1, "clientCapabilities": asks])
        } catch {
            close()
            throw error
        }
    }

    /// Start a conversation, or `resume` a saved one by id. `id` names a new one (a
    /// lowercase UUID); `checkpoint` starts it with the conversation of
    /// `Session.checkpoint`. `instructions` and `mcpServers` are added to the
    /// agent's; the other options replace the agent's.
    public func session(
        cwd: String? = nil, resume: String? = nil, id: String? = nil, checkpoint: String? = nil,
        provider: String? = nil, model: String? = nil, effort: String? = nil, fast: Bool? = nil,
        instructions: String? = nil, mcpServers: [String: McpServer] = [:]
    ) async throws -> Session {
        if isDraining { throw closing }
        let servers = options.mcpServers.merging(mcpServers) { $1 }
        var extra: JSON = ["trustedServers": servers.filter { $0.value.trusted }.map(\.key)]
        extra["sessionId"] = id
        extra["checkpoint"] = checkpoint
        extra["provider"] = provider
        extra["model"] = model
        extra["effort"] = effort
        extra["fast"] = fast
        extra["instructions"] = instructions
        let directory = cwd ?? self.cwd
        var params: JSON = [
            "cwd": directory, "_meta": ["nyq": extra],
            "mcpServers": servers.map { name, server in server.json.merging(["name": name]) { $1 } },
        ]
        params["sessionId"] = resume
        let answer = try await request(resume == nil ? "session/new" : "session/resume", params)
        guard let id = resume ?? answer["sessionId"] as? String else {
            throw NyqError(description: "nyq returned no session id")
        }
        let mismatch = nyq(answer)["checkpointMismatch"] as? [String] ?? []
        return Session(agent: self, id: id, cwd: directory, checkpointMismatch: mismatch)
    }

    /// The saved sessions.
    public func sessions() async throws -> [SessionInfo] {
        let found = try await request("session/list", [:])["sessions"] as? [JSON] ?? []
        return found.map {
            SessionInfo(
                sessionId: $0["sessionId"] as? String ?? "", cwd: $0["cwd"] as? String ?? "",
                title: $0["title"] as? String, updatedAt: $0["updatedAt"] as? String)
        }
    }

    /// The models of every provider with credentials. Asks each of them.
    public func models() async throws -> [Model] {
        let found = try await request("_nyq/models", [:])["models"] as? [JSON] ?? []
        return found.map {
            Model(
                provider: $0["provider"] as? String ?? "", id: $0["model"] as? String ?? "",
                contextWindow: $0["contextWindow"] as? Int, efforts: $0["efforts"] as? [String] ?? [],
                fast: $0["fast"] as? Bool ?? false, price: $0["price"] as? String)
        }
    }

    /// The stored events of a session (`streamLog = true`), from any process that
    /// has the same home, after the cursor `after`. With `follow`, waits for new
    /// ones until the agent closes.
    public func stream(
        _ sessionId: String, after: Int = 0, follow: Bool = true
    ) -> AsyncThrowingStream<StreamEvent, Error> {
        var at = after
        var ready: [StreamEvent] = []
        var over = false
        return AsyncThrowingStream(unfolding: {
            while ready.isEmpty {
                if over { return nil }
                try Task.checkCancellation()
                let params: JSON = ["sessionId": sessionId, "after": at, "waitMs": follow ? 10_000 : 0]
                let page = try await self.request("_nyq/stream", params)
                for stored in page["events"] as? [JSON] ?? [] {
                    at = stored["seq"] as? Int ?? at
                    if let update = stored["update"] as? JSON {
                        ready += events(update).map { StreamEvent(seq: at, event: $0) }
                    } else if let turn = stored["turn"] as? JSON {
                        let ended = turn["state"] as? String == "ended"
                        ready.append(StreamEvent(seq: at, event: ended ? .turnEnded(turn) : .turnStarted(turn)))
                    }
                }
                over = !follow && !(page["more"] as? Bool ?? false)
            }
            return ready.removeFirst()
        })
    }

    /// Cancel running turns and stop the engine. Safe to call twice.
    public func close() {
        _ = drain()
        nyq_close(engine)
    }

    /// Take no new prompts, wait up to `drain` seconds for the turns to end, then
    /// close.
    public func close(drain seconds: TimeInterval) async {
        let running = drain().values.flatMap { $0 }
        await withTaskGroup(of: Void.self) { group in
            group.addTask { for turn in running { _ = try? await turn.result() } }
            group.addTask { try? await Task.sleep(nanoseconds: UInt64(seconds * 1e9)) }
            await group.next()
            group.cancelAll()
        }
        close()
    }

    /// Stop each running turn at the next safe point, then close. Another process
    /// goes on with `session(resume: id).resume()`; the model does not notice. A
    /// turn that has not stopped `within` seconds is cancelled.
    public func handOff(within: TimeInterval = 10) async throws {
        for id in drain().keys { _ = try await request("_nyq/yield", ["sessionId": id]) }
        await close(drain: within)
    }

    /// Take no new prompts. Returns the turns that are not over.
    private func drain() -> [String: [Turn]] {
        lock.lock()
        defer { lock.unlock() }
        draining = true
        return turns
    }

    private var isDraining: Bool {
        lock.lock()
        defer { lock.unlock() }
        return draining
    }

    // MARK: protocol

    func send(_ message: JSON) throws {
        var message = message
        message["jsonrpc"] = "2.0"
        if nyq_send(engine, try encode(message)) != 0 { throw lastError("nyq is closed") }
    }

    /// Send any request of the protocol and wait for its result.
    public func request(_ method: String, _ params: JSON) async throws -> JSON {
        try await withCheckedThrowingContinuation { continuation in
            begin(method, params) { continuation.resume(with: $0) }
        }
    }

    /// `done` runs exactly once.
    @discardableResult
    private func begin(
        _ method: String, _ params: JSON, done: @escaping (Result<JSON, Error>) -> Void
    ) -> Int {
        lock.lock()
        if stopped {
            lock.unlock()
            done(.failure(closed))
            return 0
        }
        nextId += 1
        let id = nextId
        pending[id] = done
        lock.unlock()
        do {
            try send(["id": id, "method": method, "params": params])
        } catch {
            finish(id, .failure(error))
        }
        return id
    }

    /// Send the request of a turn.
    func begin(_ turn: Turn, _ method: String, _ params: JSON) throws -> Int {
        order.lock()
        defer { order.unlock() }
        let session = turn.session.id
        lock.lock()
        if draining {
            lock.unlock()
            throw closing
        }
        turns[session, default: []].append(turn)
        lock.unlock()
        return begin(method, params) { [self] result in
            lock.lock()
            turns[session]?.removeAll { $0 === turn }
            if turns[session]?.isEmpty ?? false { turns[session] = nil }
            lock.unlock()
            turn.end(result)
        }
    }

    private func waiting(_ session: String?) -> [Turn] {
        lock.lock()
        defer { lock.unlock() }
        return session.flatMap { turns[$0] } ?? []
    }

    private func finish(_ id: Int, _ result: Result<JSON, Error>) {
        lock.lock()
        let done = pending.removeValue(forKey: id)
        lock.unlock()
        done?(result)
    }

    private func read() {
        while true {
            if let text = take(nyq_recv(engine, 1000)) {
                if let message = try? JSONSerialization.jsonObject(with: Data(text.utf8)) as? JSON {
                    dispatch(message)
                }
            } else if nyq_is_open(engine) == 0 {
                break
            }
        }
        lock.lock()
        stopped = true
        let waiting = pending
        pending = [:]
        let running = calls.values
        lock.unlock()
        for call in running { call.cancel() }
        for done in waiting.values { done(.failure(closed)) }
    }

    private func dispatch(_ message: JSON) {
        guard let method = message["method"] as? String else {
            guard let id = message["id"] as? Int else { return }
            if let error = message["error"] as? JSON {
                let text = error["message"] as? String ?? "request failed"
                let detail = (error["data"] as? String).map { ": " + $0 } ?? ""
                let code = (error["data"] as? JSON)?["code"] as? String ?? "error"
                finish(id, .failure(NyqError(description: text + detail, code: code, data: error["data"])))
            } else {
                finish(id, .success(message["result"] as? JSON ?? [:]))
            }
            return
        }
        let params = message["params"] as? JSON ?? [:]
        if let id = message["id"] {
            // A tool or a person may take long, so never on this thread.
            let key = "\(id)"
            lock.lock()
            calls[key] = Task {
                let reply = await answer(id, method, params)
                forget(key)
                try? send(reply)
            }
            lock.unlock()
            return
        }
        let session = params["sessionId"] as? String
        switch method {
        case "session/update":
            guard let session, let update = params["update"] as? JSON else { return }
            waiting(session).first?.add(events(update))
            options.onUpdate?(session, update)
        case "_nyq/turn" where params["state"] as? String == "accepted":
            waiting(session).first { $0.name == params["turnId"] as? String }?.accept()
        case "$/cancel_request":
            guard let id = params["requestId"] else { return }
            lock.lock()
            let call = calls["\(id)"]
            lock.unlock()
            call?.cancel()
        case "_nyq/event": options.onEvent?(params)
        default: break
        }
    }

    private func forget(_ call: String) {
        lock.lock()
        calls[call] = nil
        lock.unlock()
    }

    private func answer(_ id: Any, _ method: String, _ params: JSON) async -> JSON {
        switch method {
        case "session/request_permission":
            return ["id": id, "result": ["outcome": await decide(params)]]
        case "_nyq/tool_call":
            return ["id": id, "result": await callTool(params)]
        case "_nyq/credentials":
            let request = CredentialRequest(
                provider: params["provider"] as? String ?? "", model: params["model"] as? String ?? "",
                sessionId: params["sessionId"] as? String)
            do {
                let key = try await options.credentials?(request)
                return ["id": id, "result": ["apiKey": key as Any? ?? NSNull()]]
            } catch {
                return ["id": id, "error": ["code": -32603, "message": "\(error)"] as JSON]
            }
        case "elicitation/create":
            let question = Question(
                sessionId: params["sessionId"] as? String, message: params["message"] as? String ?? "",
                schema: params["requestedSchema"] as? JSON, url: params["url"] as? String)
            guard let content = await options.onQuestion?(question) else {
                return ["id": id, "result": ["action": "decline"]]
            }
            return ["id": id, "result": ["action": "accept", "content": content] as JSON]
        default:
            return ["id": id, "error": ["code": -32601, "message": "unsupported method \(method)"] as JSON]
        }
    }

    private func decide(_ params: JSON) async -> JSON {
        let options = params["options"] as? [JSON] ?? []
        let call = params["toolCall"] as? JSON ?? [:]
        let action = call["rawInput"] as? JSON ?? [:]
        let request = PermissionRequest(
            sessionId: params["sessionId"] as? String ?? "", title: call["title"] as? String ?? "",
            tool: action["tool"] as? String ?? "", detail: action["detail"] as? String ?? "",
            toolCall: call, options: options)
        func option(_ kind: String) -> String? {
            options.first { $0["kind"] as? String == kind }?["optionId"] as? String
        }
        let chosen: String?
        switch await self.options.onPermission?(request) ?? .reject {
        case .allow: chosen = option("allow_once")
        case .reject: chosen = option("reject_once")
        case .option(let id): chosen = id
        }
        guard let chosen else { return ["outcome": "cancelled"] }
        return ["outcome": "selected", "optionId": chosen]
    }

    private func callTool(_ params: JSON) async -> JSON {
        let name = params["name"] as? String ?? ""
        guard let tool = tools[name] else {
            return ["content": "unknown tool \(name)", "isError": true]
        }
        do {
            let session = params["sessionId"] as? String ?? ""
            let context = ToolContext(
                sessionId: session, callId: params["callId"] as? String ?? "",
                context: waiting(session).first?.context)
            let value = try await tool.run(params["arguments"] as? JSON ?? [:], context)
            if let result = value as? ToolResult {
                return ["content": result.text, "isError": result.isError, "images": result.images.map(\.json)]
            }
            if let text = value as? String { return ["content": text, "isError": false] }
            guard JSONSerialization.isValidJSONObject([value]) else {
                throw NyqError(description: "the tool returned a value that is not JSON")
            }
            let data = try JSONSerialization.data(withJSONObject: value, options: .fragmentsAllowed)
            return ["content": String(decoding: data, as: UTF8.self), "isError": false]
        } catch {
            return ["content": "\(error)", "isError": true]
        }
    }
}

/// A conversation. nyq saves it; `agent.session(resume: id)` reopens it.
public struct Session: Sendable {
    public let agent: Agent
    public let id: String
    public let cwd: String
    /// What differs from when the checkpoint was made: "model", "tools".
    public let checkpointMismatch: [String]

    /// Send a message. Iterate the turn for events, or await `result()`. During
    /// another turn it waits. A turn nobody reads keeps running until it ends or
    /// `Turn.cancel`. A `messageId` sent before does not run again: the turn has the
    /// first answer. `context` goes to your tools. Throws when the agent is closing.
    public func prompt(_ parts: [Part], messageId: String? = nil, context: Any? = nil) throws -> Turn {
        try Turn(self, "session/prompt", ["prompt": parts.map(\.json)], messageId, context)
    }

    public func prompt(_ text: String, messageId: String? = nil, context: Any? = nil) throws -> Turn {
        try prompt([.text(text)], messageId: messageId, context: context)
    }

    /// Send a message and wait for the whole answer. Cancelling the task cancels
    /// the turn.
    public func ask(_ text: String) async throws -> TurnResult {
        let turn = try prompt(text)
        return try await withTaskCancellationHandler {
            try await turn.result()
        } onCancel: {
            turn.cancel()
        }
    }

    /// Put a message into the running turn. It cuts streamed text short and waits
    /// for a running tool. Without a turn it is the next prompt.
    public func steer(_ parts: [Part], messageId: String? = nil) async throws -> Steer {
        let name = messageId ?? UUID().uuidString.lowercased()
        let answer = try await request("_nyq/steer", ["messageId": name, "prompt": parts.map(\.json)])
        if answer["steered"] as? Bool ?? false { return Steer(id: name, turn: nil) }
        return Steer(id: name, turn: try prompt(parts, messageId: messageId))
    }

    public func steer(_ text: String, messageId: String? = nil) async throws -> Steer {
        try await steer([.text(text)], messageId: messageId)
    }

    /// Take a steering message back: "withdrawn", or "already_placed" when the
    /// model has it, or "unknown".
    public func withdraw(_ messageId: String) async throws -> String {
        try await request("_nyq/withdraw", ["messageId": messageId])["result"] as? String ?? "unknown"
    }

    /// Interrupt the running turn; it ends with stop reason `cancelled`. Prompts
    /// that wait stay; `Turn.cancel` cancels one of them.
    public func cancel() {
        try? agent.send(["method": "session/cancel", "params": ["sessionId": id]])
    }

    /// Go on with the turn an ended process or `yieldTurn` left open. The result is
    /// `idle` when there is none. Error code "crash_loop": three attempts in a row
    /// ended with their process.
    public func resume(context: Any? = nil) throws -> Turn {
        try Turn(self, "_nyq/resume", [:], nil, context)
    }

    /// Stop the running turn at its next safe point, to `resume` it later. False
    /// when no turn runs.
    public func yieldTurn() async throws -> Bool {
        try await request("_nyq/yield")["running"] as? Bool ?? false
    }

    /// Change the model, effort or fast mode from the next turn on. Returns all of
    /// them as they are now.
    public func setModel(
        _ model: String? = nil, provider: String? = nil, effort: String? = nil, fast: Bool? = nil
    ) async throws -> ModelState {
        var params: JSON = [:]
        params["model"] = model
        params["provider"] = provider
        params["effort"] = effort
        params["fast"] = fast
        let now = try await request("_nyq/session", params)
        return ModelState(
            provider: now["provider"] as? String ?? "", model: now["model"] as? String ?? "",
            effort: now["effort"] as? String, fast: now["fast"] as? Bool ?? false)
    }

    /// The conversation as text to keep anywhere (up to 4 MiB) and give to
    /// `agent.session(checkpoint:)`. Waits for a running turn.
    public func checkpoint() async throws -> String {
        try await request("_nyq/checkpoint")["checkpoint"] as? String ?? ""
    }

    /// A new session that starts with this conversation.
    public func fork(id: String? = nil) async throws -> Session {
        try await agent.session(cwd: cwd, id: id, checkpoint: try await checkpoint())
    }

    /// See `Agent.stream`.
    public func stream(after: Int = 0, follow: Bool = true) -> AsyncThrowingStream<StreamEvent, Error> {
        agent.stream(id, after: after, follow: follow)
    }

    /// Cancel its turns and free it. The saved conversation stays.
    public func close() async throws {
        _ = try await request("session/close")
    }

    private func request(_ method: String, _ params: JSON = [:]) async throws -> JSON {
        try await agent.request(method, params.merging(["sessionId": id]) { $1 })
    }
}

/// An answer in progress. Every reader gets all events from the start.
public final class Turn: AsyncSequence, @unchecked Sendable {
    public typealias Element = Event

    public let session: Session
    let name = UUID().uuidString.lowercased()
    let context: Any?
    private var request = 0
    private let lock = NSLock()
    // Guarded by `lock`.
    private var log: [Event] = []
    private var text = ""
    private var saved = false
    private var outcome: Result<TurnResult, Error>?
    private var waiting: [UUID: CheckedContinuation<Void, Never>] = [:]

    init(_ session: Session, _ method: String, _ params: JSON, _ messageId: String?, _ context: Any?) throws {
        self.session = session
        self.context = context
        var params = params
        params["sessionId"] = session.id
        if method == "session/prompt" {
            var names: JSON = ["turnId": name]
            names["messageId"] = messageId
            params["_meta"] = ["nyq": names]
        } else {
            params["turnId"] = name
        }
        request = try session.agent.begin(self, method, params)
    }

    /// Ends after `.done`, or throws when the turn failed.
    public struct AsyncIterator: AsyncIteratorProtocol {
        let turn: Turn
        var at = 0

        public mutating func next() async throws -> Event? {
            let index = at
            try await turn.wait { $0.log.count > index }
            guard let event = turn.event(index) else {
                _ = try await turn.result()
                return nil
            }
            at += 1
            return event
        }
    }

    public func makeAsyncIterator() -> AsyncIterator { AsyncIterator(turn: self) }

    /// The whole answer, once the turn is over.
    public func result() async throws -> TurnResult {
        try await wait { _ in false }
        return try ended()
    }

    /// True once the prompt is saved, before the model answers; false when the turn
    /// ended without that.
    public func accepted() async throws -> Bool {
        try await wait { $0.saved }
        return isSaved
    }

    /// Cancel this turn alone, running or waiting.
    public func cancel() {
        try? session.agent.send(["method": "$/cancel_request", "params": ["requestId": request]])
    }

    /// Until `ready`, or the end of the turn.
    private func wait(_ ready: @escaping (Turn) -> Bool) async throws {
        while !locked({ ready(self) || outcome != nil }) {
            try Task.checkCancellation()
            let key = UUID()
            await withTaskCancellationHandler {
                await withCheckedContinuation { continuation in
                    let now = locked { () -> Bool in
                        if ready(self) || outcome != nil || Task.isCancelled { return true }
                        waiting[key] = continuation
                        return false
                    }
                    if now { continuation.resume() }
                }
            } onCancel: {
                locked { waiting.removeValue(forKey: key) }?.resume()
            }
        }
    }

    private func locked<T>(_ body: () throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try body()
    }

    private func event(_ index: Int) -> Event? { locked { index < log.count ? log[index] : nil } }
    private var isSaved: Bool { locked { saved } }
    private func ended() throws -> TurnResult { try locked { try outcome!.get() } }

    private func change(_ body: () -> Void) {
        let wake = locked { () -> [CheckedContinuation<Void, Never>] in
            body()
            defer { waiting = [:] }
            return Array(waiting.values)
        }
        for continuation in wake { continuation.resume() }
    }

    func accept() { change { saved = true } }

    func add(_ events: [Event]) {
        change {
            for case .textDelta(let delta) in events { text += delta }
            log += events
        }
    }

    func end(_ result: Result<JSON, Error>) {
        change {
            outcome = result.map { answer in
                let extra = nyq(answer)
                let usage = (extra["usage"] as? JSON).map { used in
                    let count = { (key: String) in used[key] as? Int ?? 0 }
                    return Usage(
                        inputTokens: count("inputTokens"), outputTokens: count("outputTokens"),
                        cacheReadTokens: count("cacheReadTokens"), cacheWriteTokens: count("cacheWriteTokens"),
                        reasoningTokens: count("reasoningTokens"))
                }
                let flag = { (key: String) in extra[key] as? Bool ?? false }
                return TurnResult(
                    text: text.isEmpty ? extra["text"] as? String ?? "" : text,
                    stopReason: answer["stopReason"] as? String ?? "", usage: usage,
                    limit: extra["limit"] as? String, repeated: flag("repeated"), yielded: flag("yielded"),
                    idle: flag("idle"), unused: extra["unused"] as? [String] ?? [])
            }
            if case .success(let whole)? = outcome { log.append(.done(whole)) }
        }
    }
}
