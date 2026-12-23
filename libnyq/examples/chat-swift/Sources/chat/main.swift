// A chat in the terminal. NYQ_LIB_DIR is where libnyq_ffi was built.
//
//   cd libnyq/examples/chat-swift && swift run chat [FOLDER]
//
// An empty line leaves.
import Foundation
import Nyq

func ask(_ question: String) -> String {
    print(question, terminator: "")
    fflush(stdout)
    return readLine()?.trimmingCharacters(in: .whitespaces) ?? ""
}

var options = Options()
if CommandLine.arguments.count > 1 { options.cwd = CommandLine.arguments[1] }
options.onPermission = { request in
    print("\n[\(request.tool)] \(request.detail)")
    return ask("Allow? [y/N] ").lowercased() == "y" ? .allow : .reject
}

let agent = try await Agent(options)
let session = try await agent.session()
while true {
    let text = ask("> ")
    if text.isEmpty { break }
    do {
        for try await event in try session.prompt(text) {
            switch event {
            case .textDelta(let delta):
                print(delta, terminator: "")
                fflush(stdout)
            case .toolStart(_, let name, _): print("\n- \(name)")
            case .notice(let notice): print("\n(\(notice))")
            case .done(let result):
                print(result.usage.map { "\n[\($0.inputTokens) in, \($0.outputTokens) out]" } ?? "")
            default: break
            }
        }
    } catch let error as NyqError {
        print("\n\(error) (\(error.code))")
    }
}
agent.close()
