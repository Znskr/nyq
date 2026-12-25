import Foundation
import XCTest

@testable import Nyq

private let hello = "Hello from the stub."
private let png = Data(
    base64Encoded: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")!

private final class Seen: @unchecked Sendable {
    private let lock = NSLock()
    private var found: [String] = []
    var values: [String] {
        lock.lock()
        defer { lock.unlock() }
        return found
    }
    func add(_ value: String) {
        lock.lock()
        found.append(value)
        lock.unlock()
    }
}

/// Needs the stub server (../python/tests/stub.py) at NYQ_BASE_URL.
final class NyqTests: XCTestCase {
    private var dir = ""
    private var agent: Agent?

    override func setUpWithError() throws {
        dir = NSTemporaryDirectory() + "nyq-" + UUID().uuidString
        try FileManager.default.createDirectory(atPath: dir, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        agent?.close()
        try FileManager.default.removeItem(atPath: dir)
    }

    private func start(_ configure: (inout Options) -> Void = { _ in }) async throws -> Agent {
        var options = Options()
        options.provider = "openai"
        options.model = "stub"
        options.sandbox = "off"
        options.cwd = dir
        options.home = dir + "/home"
        configure(&options)
        let started = try await Agent(options)
        agent = started
        return started
    }

    func testStreamsAnAnswer() async throws {
        let session = try await start().session()
        var text = ""
        var result: TurnResult?
        for try await event in try session.prompt("hi") {
            switch event {
            case .textDelta(let chunk): text += chunk
            case .done(let r): result = r
            default: break
            }
        }
        XCTAssertEqual(text, "Hello from the stub.")
        XCTAssertEqual(result?.text, text)
        XCTAssertEqual(result?.stopReason, "end_turn")
        let again = try await session.ask("again")
        XCTAssertEqual(again.text, text)
    }

    func testCallsASwiftTool() async throws {
        let add = Tool(name: "add", description: "Add two numbers") { args in
            String((args["a"] as? Int ?? 0) + (args["b"] as? Int ?? 0))
        }
        let session = try await start { $0.tools = [add] }.session()
        let result = try await session.ask("use the tool")
        XCTAssertTrue(result.text.contains("The tool said: 5"), result.text)
    }

    func testAsksForPermission() async throws {
        let path = dir + "/made.txt"
        let refused = try await start().session()
        _ = try await refused.ask("write")
        XCTAssertFalse(FileManager.default.fileExists(atPath: path))
        agent?.close()
        let allowed = try await start { $0.onPermission = { _ in .allow } }.session()
        _ = try await allowed.ask("write")
        XCTAssertEqual(try String(contentsOfFile: path, encoding: .utf8), "made\n")
    }

    /// The code of the error that `body` throws.
    private func code(_ body: () async throws -> Void) async -> String {
        do {
            try await body()
            return "no error"
        } catch {
            return (error as? NyqError)?.code ?? "\(error)"
        }
    }

    private func untilText(_ turn: Turn) async throws {
        for try await event in turn { if case .textDelta = event { return } }
    }

    func testPromptsQueueAndAreCancelledAlone() async throws {
        let session = try await start().session()
        let turn = try session.prompt("slow")
        let dropped = try session.prompt("slow")
        let last = try session.prompt("hi")
        dropped.cancel()
        let first = try await dropped.result()
        XCTAssertEqual(first.stopReason, "cancelled")
        try await untilText(turn)
        session.cancel()
        let second = try await turn.result()
        XCTAssertEqual(second.stopReason, "cancelled")
        let third = try await last.result()
        XCTAssertEqual(third.text, hello)
    }

    func testEveryReaderGetsAllEvents() async throws {
        let turn = try await start().session().prompt("hi")
        let saved = try await turn.accepted()
        XCTAssertTrue(saved)
        let result = try await turn.result()
        XCTAssertEqual(result.usage?.inputTokens, 12)
        XCTAssertEqual(result.usage?.outputTokens, 3)
        for _ in 0..<2 {
            var text = ""
            for try await event in turn { if case .textDelta(let delta) = event { text += delta } }
            XCTAssertEqual(text, hello)
        }
    }

    func testCancellingAskCancelsItsTurn() async throws {
        let session = try await start().session()
        let asking = Task { try await session.ask("slow") }
        asking.cancel()
        _ = try? await asking.value
        let next = try await session.ask("hi")
        XCTAssertEqual(next.text, hello)
    }

    func testSteersATurn() async throws {
        let session = try await start().session()
        let turn = try session.prompt("slow")
        try await untilText(turn)
        let steer = try await session.steer("system has nyq")
        XCTAssertNil(steer.turn)
        let result = try await turn.result()
        XCTAssertTrue(result.text.hasSuffix("yes"), result.text)
        var placed: [String] = []
        for try await event in turn { if case .userMessage(let id, let text) = event { placed += [id, text] } }
        XCTAssertEqual(placed, [steer.id, "system has nyq"])
        let taken = try await session.withdraw(steer.id)
        XCTAssertEqual(taken, "already_placed")
        let next = try await session.steer("hi").turn?.result()
        XCTAssertEqual(next?.text, hello)
    }

    func testAMessageIdRunsOnce() async throws {
        let session = try await start().session()
        let first = try await session.prompt("hi", messageId: "m1").result()
        XCTAssertFalse(first.repeated)
        let again = try await session.prompt("hi", messageId: "m1").result()
        XCTAssertTrue(again.repeated)
        XCTAssertEqual(again.text, hello)
    }

    func testToolsGetAContextReturnImagesAndHearOfACancel() async throws {
        let (entered, enter) = AsyncStream<Void>.makeStream()
        let (stopped, stop) = AsyncStream<Void>.makeStream()
        let add = Tool(name: "add", description: "Add", readOnly: true) { _, call in
            if call.context as? String == "wait" {
                enter.finish()
                while !Task.isCancelled { try? await Task.sleep(nanoseconds: 10_000_000) }
                stop.finish()
            }
            return ToolResult("5", images: [Image(png)])
        }
        let session = try await start { $0.tools = [add] }.session()
        let turn = try session.prompt("use the tool", context: "mine")
        let result = try await turn.result()
        XCTAssertEqual(result.text, "I see 1 image(s).")
        var seen: [String] = []
        for try await event in turn {
            if case .toolStart(_, let name, let input) = event {
                seen += [name, "\((input as? JSON)?["a"] as? Int ?? 0)"]
            }
            if case .toolEnd(_, let name, let text, let isError) = event { seen += [name, text, "\(isError)"] }
        }
        XCTAssertEqual(seen, ["add", "2", "add", "5", "false"])
        let waiting = try session.prompt("use the tool", context: "wait")
        for await _ in entered {}
        waiting.cancel()
        let cancelled = try await waiting.result()
        XCTAssertEqual(cancelled.stopReason, "cancelled")
        for await _ in stopped {}
    }

    func testPromptsCarryImagesAndResources() async throws {
        let session = try await start().session()
        let parts: [Part] = [
            .text("look"), .image(Image(png, source: "app://1")), .resource(uri: "app://notes", text: "some notes"),
        ]
        let result = try await session.prompt(parts).result()
        XCTAssertEqual(result.text, "I see 1 image(s).")
        let wrong = await code { _ = try await session.prompt([.image(Image(png, mimeType: "image/gif"))]).result() }
        XCTAssertEqual(wrong, "invalid_image")
    }

    func testKeysAndEndpointsInCode() async throws {
        let url = ProcessInfo.processInfo.environment["NYQ_BASE_URL"] ?? ""
        let own: JSON = [
            "id": "mine", "baseUrl": url, "apiKey": "k-own", "models": ["stub": ["contextWindow": 50000]],
        ]
        var a = try await start {
            $0.provider = "mine"
            $0.providers = [own]
        }
        var answer = try await a.session().ask("what key")
        XCTAssertEqual(answer.text, "Key: k-own")
        let models = try await a.models()
        XCTAssertEqual(models.first { $0.provider == "mine" && $0.id == "stub" }?.contextWindow, 50000)
        a.close()
        a = try await start {
            $0.baseUrl = url
            $0.apiKey = "k-one"
        }
        answer = try await a.session().ask("what key")
        XCTAssertEqual(answer.text, "Key: k-one")
        a.close()
        a = try await start {
            $0.baseUrl = url
            $0.credentials = { "k-\($0.provider)-\($0.model)-\($0.sessionId ?? "")" }
        }
        let session = try await a.session()
        answer = try await session.ask("what key")
        XCTAssertEqual(answer.text, "Key: k-openai-stub-\(session.id)")
        a.close()
        let refusing = try await start {
            $0.baseUrl = url
            $0.credentials = { _ in throw CancellationError() }
        }
        let failed = await code { _ = try await refusing.session().ask("hi") }
        XCTAssertEqual(failed, "auth")
    }

    func testOnlyWhatTheProgramGives() async throws {
        let session = try await start {
            $0.tools = [Tool(name: "add", description: "Add") { _ in 5 }]
            $0.builtinTools = ["grep"]
            $0.skills = [.text(name: "tone", description: "How we write", instructions: "Be kind.")]
            $0.instructions = "WORD-ONE"
            $0.effort = "high"
        }.session(instructions: "WORD-TWO")
        let tools = try await session.ask("what tools")
        XCTAssertEqual(Set(tools.text.split(separator: " ").dropFirst()), ["add", "grep", "skill"])
        var effort = try await session.ask("what effort")
        XCTAssertEqual(effort.text, "Effort: high")
        let now = try await session.setModel(effort: "low")
        XCTAssertEqual(now.effort, "low")
        effort = try await session.ask("what effort")
        XCTAssertEqual(effort.text, "Effort: low")
        for word in ["WORD-ONE", "WORD-TWO", "tone"] {
            let found = try await session.ask("system has \(word) ?")
            XCTAssertEqual(found.text, "yes", word)
        }
    }

    func testHandsATurnOffAndGoesOnWithIt() async throws {
        let (entered, enter) = AsyncStream<Void>.makeStream()
        let (held, leave) = AsyncStream<Void>.makeStream()
        let add = Tool(name: "add", description: "Add") { _ in
            enter.finish()
            for await _ in held {}
            return "5"
        }
        let a = try await start { $0.tools = [add] }
        let session = try await a.session(id: UUID().uuidString.lowercased())
        let turn = try session.prompt("use the tool")
        for await _ in entered {}
        let running = try await session.yieldTurn()
        XCTAssertTrue(running)
        leave.finish()
        try await a.handOff()
        let result = try await turn.result()
        XCTAssertTrue(result.yielded)
        let refused = await code { _ = try session.prompt("hi") }
        XCTAssertEqual(refused, "closed")
        let resumed = try await start { $0.tools = [add] }.session(resume: session.id)
        let rest = try await resumed.resume().result()
        XCTAssertEqual(rest.text, "The tool said: 5")
        let nothing = try await resumed.resume().result()
        XCTAssertTrue(nothing.idle)
    }

    func testCloseCanWaitForTurns() async throws {
        let add = Tool(name: "add", description: "Add") { _ in
            try await Task.sleep(nanoseconds: 50_000_000)
            return "5"
        }
        let a = try await start { $0.tools = [add] }
        let turn = try await a.session().prompt("use the tool")
        await a.close(drain: 30)
        let result = try await turn.result()
        XCTAssertEqual(result.text, "The tool said: 5")
    }

    func testForksAConversation() async throws {
        let session = try await start().session()
        _ = try await session.ask("hi")
        let fork = try await session.fork()
        XCTAssertNotEqual(fork.id, session.id)
        XCTAssertEqual(fork.checkpointMismatch, [])
        let answer = try await fork.ask("hi")
        XCTAssertEqual(answer.text, hello)
        let wrong = await code { _ = try await session.agent.session(checkpoint: "{}") }
        XCTAssertEqual(wrong, "invalid_checkpoint")
    }

    func testStoresEventsAndReportsDiagnostics() async throws {
        let kinds = Seen()
        let updates = Seen()
        let a = try await start {
            $0.streamLog = true
            $0.onEvent = { kinds.add($0["kind"] as? String ?? "") }
            $0.onUpdate = { id, _ in updates.add(id) }
        }
        let session = try await a.session()
        _ = try await session.prompt("hi", messageId: "m1").result()
        var stored: [StreamEvent] = []
        for try await event in session.stream(follow: false) { stored.append(event) }
        var text = ""
        for item in stored { if case .textDelta(let delta) = item.event { text += delta } }
        XCTAssertEqual(text, hello)
        guard case .turnStarted(let start)? = stored.first?.event, case .turnEnded? = stored.last?.event else {
            return XCTFail("turns must be marked")
        }
        XCTAssertEqual(start["messageId"] as? String, "m1")
        let turn = try session.prompt("again")
        for try await next in session.stream(after: stored.last?.seq ?? 0) {
            guard case .turnStarted = next.event else { return XCTFail("must go on after the cursor") }
            break
        }
        _ = try await turn.result()
        for kind in ["turn_start", "model_request", "model_response", "turn_end"] {
            XCTAssertTrue(kinds.values.contains(kind), kind)
        }
        XCTAssertTrue(updates.values.contains(session.id))
        let saved = try await a.sessions()
        XCTAssertTrue(saved.contains { $0.sessionId == session.id })
    }

    func testMcpServersAndTheirQuestions() async throws {
        let script = URL(fileURLWithPath: #filePath)
            .appendingPathComponent("../../../../python/tests/mcp_server.py").standardized.path
        let asked = Seen()
        let session = try await start {
            $0.mcpServers = ["demo": McpServer(command: "python3", args: [script], trusted: true)]
            $0.onQuestion = { question in
                asked.add(((question.schema?["properties"] as? JSON)?.keys).map { $0.joined() } ?? "")
                return ["name": "Ada"]
            }
            $0.onPermission = { _ in .allow }
        }.session()
        let result = try await session.ask("call mcp__demo__greet")
        XCTAssertTrue(result.text.contains("Hello Ada"), result.text)
        XCTAssertEqual(asked.values, ["name"])
    }

    func testChecksAConfig() throws {
        var options = Options()
        options.sandbox = "off"
        let good = try check(options)
        XCTAssertTrue(good.ok)
        XCTAssertEqual(good.version, Nyq.version)
        options.providers = [["id": "x"]]
        XCTAssertEqual(try check(options).error?.code, "bad_config")
    }

    func testReportsErrors() async throws {
        do {
            _ = try await start { $0.permissionMode = "never" }
            XCTFail("an unknown mode must fail")
        } catch let error as NyqError {
            XCTAssertTrue(error.description.contains("permission mode"), error.description)
        }
        let a = try await start()
        a.close()
        a.close()
        do {
            _ = try await a.session()
            XCTFail("a closed agent must fail")
        } catch is NyqError {}
    }
}
