import CNyq
import Foundation

public typealias JSON = [String: Any]

public struct NyqError: Error, CustomStringConvertible {
    public let description: String
}

/// A Swift function the model can call.
public struct Tool {
    public let name: String
    public let description: String
    /// JSON Schema object for the arguments.
    public let inputSchema: JSON
    /// Ask for permission before each call.
    public let needsApproval: Bool
    public let run: (JSON) async throws -> String

    public init(
        name: String, description: String,
        inputSchema: JSON = ["type": "object", "properties": JSON()],
        needsApproval: Bool = false, run: @escaping (JSON) async throws -> String
    ) {
        self.name = name
        self.description = description
        self.inputSchema = inputSchema
        self.needsApproval = needsApproval
        self.run = run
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
    public var systemPrompt: String?
    public var tools: [Tool] = []
    /// Without it every request is refused.
    public var onPermission: ((PermissionRequest) async -> PermissionAnswer)?

    public init() {}

    func config(cwd: String) -> JSON {
        var c: JSON = [
            "cwd": cwd, "allowNetwork": allowNetwork, "addDirs": addDirs, "settings": settings,
            "tools": tools.map {
                [
                    "name": $0.name, "description": $0.description,
                    "inputSchema": $0.inputSchema, "needsApproval": $0.needsApproval,
                ] as JSON
            },
        ]
        c["provider"] = provider
        c["model"] = model
        c["home"] = home
        c["permissionMode"] = permissionMode
        c["sandbox"] = sandbox
        c["helperPath"] = helperPath
        c["profile"] = profile
        c["systemPrompt"] = systemPrompt
        return c
    }
}

public enum Event {
    case textDelta(String)
    case thinkingDelta(String)
    /// A status message from nyq, not from the model.
    case notice(String)
    case toolCall(JSON)
    case toolUpdate(JSON)
    /// Any other ACP session update; its "sessionUpdate" names it.
    case update(JSON)
    case done(TurnResult)
}

public struct TurnResult {
    public let text: String
    /// "end_turn", "cancelled", "max_tokens" (the reply kept reaching the output
    /// limit), "max_turn_requests" (a step, time or cost limit) or "refusal".
    public let stopReason: String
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
    NyqError(description: take(nyq_last_error()) ?? fallback)
}

/// One nyq engine. A process runs one at a time; open sessions on it, and
/// `close()` it when done.
public final class Agent: @unchecked Sendable {
    public let cwd: String
    private let engine: nyq_engine
    private let tools: [String: Tool]
    private let onPermission: ((PermissionRequest) async -> PermissionAnswer)?
    private let lock = NSLock()
    // Guarded by `lock`.
    private var nextId = 0
    private var pending: [Int: (Result<JSON, Error>) -> Void] = [:]
    private var turns: [String: (JSON) -> Void] = [:]
    private var stopped = false

    public init(_ options: Options = Options()) async throws {
        cwd = options.cwd ?? FileManager.default.currentDirectoryPath
        tools = Dictionary(options.tools.map { ($0.name, $0) }, uniquingKeysWith: { first, _ in first })
        onPermission = options.onPermission
        engine = nyq_start(try encode(options.config(cwd: cwd)))
        guard engine != 0 else { throw lastError("nyq did not start") }
        let reader = Thread { [self] in read() }
        reader.name = "nyq-events"
        reader.start()
        do {
            _ = try await request("initialize", ["protocolVersion": 1, "clientCapabilities": JSON()])
        } catch {
            close()
            throw error
        }
    }

    /// Start a conversation, or resume a saved one by id.
    public func session(cwd: String? = nil, resume: String? = nil) async throws -> Session {
        var params: JSON = ["cwd": cwd ?? self.cwd, "mcpServers": [JSON]()]
        if let resume {
            params["sessionId"] = resume
            _ = try await request("session/resume", params)
            return Session(agent: self, id: resume)
        }
        let result = try await request("session/new", params)
        guard let id = result["sessionId"] as? String else {
            throw NyqError(description: "nyq returned no session id")
        }
        return Session(agent: self, id: id)
    }

    /// Cancel running turns and stop the engine. Safe to call twice.
    public func close() {
        nyq_close(engine)
    }

    // MARK: protocol

    func send(_ message: JSON) throws {
        var message = message
        message["jsonrpc"] = "2.0"
        if nyq_send(engine, try encode(message)) != 0 { throw lastError("nyq is closed") }
    }

    func request(_ method: String, _ params: JSON) async throws -> JSON {
        try await withCheckedThrowingContinuation { continuation in
            begin(method, params) { continuation.resume(with: $0) }
        }
    }

    /// `done` runs exactly once.
    func begin(_ method: String, _ params: JSON, done: @escaping (Result<JSON, Error>) -> Void) {
        lock.lock()
        if stopped {
            lock.unlock()
            return done(.failure(NyqError(description: "nyq is closed")))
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
    }

    private func finish(_ id: Int, _ result: Result<JSON, Error>) {
        lock.lock()
        let done = pending.removeValue(forKey: id)
        lock.unlock()
        done?(result)
    }

    /// False when the session is already answering a prompt.
    func startTurn(_ id: String, _ update: @escaping (JSON) -> Void) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        if turns[id] != nil { return false }
        turns[id] = update
        return true
    }

    func endTurn(_ id: String) {
        lock.lock()
        turns[id] = nil
        lock.unlock()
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
        lock.unlock()
        for done in waiting.values { done(.failure(NyqError(description: "nyq is closed"))) }
    }

    private func dispatch(_ message: JSON) {
        guard let method = message["method"] as? String else {
            guard let id = message["id"] as? Int else { return }
            if let error = message["error"] as? JSON {
                let text = error["message"] as? String ?? "request failed"
                let detail = error["data"].map { ": \($0)" } ?? ""
                finish(id, .failure(NyqError(description: text + detail)))
            } else {
                finish(id, .success(message["result"] as? JSON ?? [:]))
            }
            return
        }
        let params = message["params"] as? JSON ?? [:]
        if let id = message["id"] {
            // A tool or a person may take long, so never on this thread.
            Task { try? send(await answer(id, method, params)) }
        } else if method == "session/update", let session = params["sessionId"] as? String,
            let update = params["update"] as? JSON
        {
            lock.lock()
            let turn = turns[session]
            lock.unlock()
            turn?(update)
        }
    }

    private func answer(_ id: Any, _ method: String, _ params: JSON) async -> JSON {
        switch method {
        case "session/request_permission":
            return ["id": id, "result": ["outcome": await decide(params)]]
        case "_nyq/tool_call":
            return ["id": id, "result": await callTool(params)]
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
        switch await onPermission?(request) ?? .reject {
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
            return ["content": try await tool.run(params["arguments"] as? JSON ?? [:]), "isError": false]
        } catch {
            return ["content": "\(error)", "isError": true]
        }
    }
}

/// A conversation. nyq saves it; `agent.session(resume: id)` reopens it.
public struct Session: Sendable {
    public let agent: Agent
    public let id: String

    /// Send a message and stream the turn. Dropping the stream cancels it.
    public func prompt(_ text: String) -> AsyncThrowingStream<Event, Error> {
        AsyncThrowingStream { continuation in
            let answer = Answer()
            let started = agent.startTurn(id) { update in
                let chunk = (update["content"] as? JSON)?["text"] as? String ?? ""
                switch update["sessionUpdate"] as? String {
                case "agent_message_chunk":
                    answer.text += chunk
                    continuation.yield(.textDelta(chunk))
                case "agent_thought_chunk":
                    let nyq = (update["_meta"] as? JSON)?["nyq"] as? JSON
                    let notice = nyq?["notice"] as? Bool ?? false
                    continuation.yield(notice ? .notice(chunk) : .thinkingDelta(chunk))
                case "tool_call": continuation.yield(.toolCall(update))
                case "tool_call_update": continuation.yield(.toolUpdate(update))
                default: continuation.yield(.update(update))
                }
            }
            guard started else {
                return continuation.finish(
                    throwing: NyqError(description: "this session is already answering a prompt"))
            }
            continuation.onTermination = { reason in
                if case .cancelled = reason { cancel() }
            }
            let params: JSON = ["sessionId": id, "prompt": [["type": "text", "text": text]]]
            agent.begin("session/prompt", params) { result in
                agent.endTurn(id)
                switch result {
                case .success(let r):
                    let reason = r["stopReason"] as? String ?? ""
                    continuation.yield(.done(TurnResult(text: answer.text, stopReason: reason)))
                    continuation.finish()
                case .failure(let error): continuation.finish(throwing: error)
                }
            }
        }
    }

    /// Send a message and wait for the whole answer.
    public func ask(_ text: String) async throws -> TurnResult {
        for try await event in prompt(text) {
            if case .done(let result) = event { return result }
        }
        throw NyqError(description: "the turn was cancelled")
    }

    /// Interrupt the running turn; it ends with stop reason `cancelled`.
    public func cancel() {
        try? agent.send(["method": "session/cancel", "params": ["sessionId": id]])
    }
}

/// The answer so far. Only the reader thread touches it.
private final class Answer: @unchecked Sendable {
    var text = ""
}
