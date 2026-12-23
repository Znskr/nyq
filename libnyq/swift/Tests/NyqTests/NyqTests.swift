import Foundation
import XCTest

@testable import Nyq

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
        for try await event in session.prompt("hi") {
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

    func testCancelsATurn() async throws {
        let session = try await start().session()
        var reason = ""
        for try await event in session.prompt("slow") {
            if case .textDelta = event { session.cancel() }
            if case .done(let r) = event { reason = r.stopReason }
        }
        XCTAssertEqual(reason, "cancelled")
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
