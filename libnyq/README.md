# libnyq

nyq as a library: the same agent, tools, sessions, permissions and sandbox as the
`nyq` command, inside your program. There are packages for Python, TypeScript,
Swift and Kotlin, and a small C interface for everything else.

## Build

The packages are not published yet; build the library and point them at it.

```sh
cargo build --profile libnyq -p libnyq    # target/libnyq/libnyq_ffi.{so,dylib}
cargo build --release                     # target/release/nyq, the Linux sandbox helper
export NYQ_LIBRARY=$PWD/target/libnyq/libnyq_ffi.so
```

| | Finds the library through |
|---|---|
| Python, TypeScript | `NYQ_LIBRARY`, a copy inside the package (`python/nyq/`, `typescript/native/<platform>-<arch>/`), then the system's search path |
| Kotlin | `NYQ_LIBRARY`, then `jna.library.path` and the system's search path |
| Swift | `NYQ_LIB_DIR` (the directory) while building, then the linker's search path |

The model provider and its key come from the same places as for the command: the
`provider` and `model` options, `nyq login`, `~/.nyq/settings.toml`, and
environment variables such as `ANTHROPIC_API_KEY`.

## Python

Python 3.9 or newer, no dependencies: `pip install ./libnyq/python`.

```python
import nyq

def weather(args):
    return {"city": args["city"], "celsius": 21}

tool = nyq.Tool("weather", "Current weather in a city", weather,
                {"type": "object", "properties": {"city": {"type": "string"}}, "required": ["city"]})

with nyq.Agent(tools=[tool], on_permission=lambda request: input(f"{request.tool}: {request.detail}\nAllow? ") == "y") as agent:
    session = agent.session()
    for event in session.prompt("Is it warm in Pune?"):
        if event.type == "text_delta":
            print(event.text, end="", flush=True)
    print(session.prompt("And in Oslo?").result().text)
```

## TypeScript

Node 20 or newer: `cd libnyq/typescript && npm install && npm run build`.

```ts
import { createAgent } from 'libnyq'

const agent = await createAgent({
  tools: [{ name: 'add', description: 'Add two numbers', run: ({ a, b }) => a + b }],
  onPermission: (request) => request.tool === 'bash' && request.detail === 'cargo test',
})
const session = await agent.session()
for await (const event of session.prompt('What does this repo do?')) {
  if (event.type === 'text_delta') process.stdout.write(event.delta)
}
await agent.close()
```

## Swift

Swift 5.9 or newer, macOS and Linux. Add `libnyq/swift` as a package dependency.

```swift
import Nyq

var options = Options()
options.onPermission = { request in
    request.tool == "bash" && request.detail == "cargo test" ? .allow : .reject
}
let agent = try await Agent(options)
defer { agent.close() }
let session = try await agent.session()
for try await event in session.prompt("What does this repo do?") {
    if case .textDelta(let text) = event { print(text, terminator: "") }
}
```

## Kotlin

JVM 11 or newer, on macOS and Linux. Uses JNA, coroutines and org.json.

```kotlin
import com.zalthar.nyq.*

Agent.start(Options(onPermission = { PermissionAnswer.Reject })).use { agent ->
    agent.session().prompt("What does this repo do?").collect { event ->
        if (event is Event.TextDelta) print(event.text)
    }
}
```

## Good to know

- **One engine per process.** Settings are per process, so a second agent fails
  until the first is closed. Open as many sessions on it as you like; each
  answers one prompt at a time.
- **Permissions.** The default mode is `ask`: without a permission callback every
  request is refused, and a callback that throws refuses too. A `yolo` saved for
  the terminal does not apply; pass `full-access` to skip the questions.
  Compare `detail` as a whole: it is the exact command for `bash`, and a command
  that only starts with something harmless can still do anything. `title` is
  shortened.
- **How a turn ended.** The result's stop reason is `end_turn`, `cancelled`,
  `max_tokens` (the reply kept reaching the output limit), `max_turn_requests` (a
  step, time or cost limit; the raw answer's `_meta.nyq.limit` says which) or
  `refusal`. Only `end_turn` is a finished answer. A `notice` event is a status
  message from nyq, such as why a turn stopped; it is not the model's reasoning.
- **Your tools** run without asking unless they set `needsApproval`. The model
  sees their output marked as untrusted, like any outside content.
- **Sandbox.** On Linux, commands are confined by the `nyq` executable, which must
  be the same version as the library: put it on `PATH` or set `helperPath`.
  It must not be in a folder the agent can write, such as the project or `/tmp`.
  Otherwise the agent does not start, unless `sandbox` is `off`. macOS needs no
  helper.
- **Ubuntu 23.10 and newer** block unprivileged user namespaces, which the sandbox
  needs to hide credential files such as `~/.netrc`. When there are any, commands
  are refused with "sandbox protection failed". Allow namespaces for nyq with an
  AppArmor profile, or on a disposable machine run
  `sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0`.
- **Close the agent.** That cancels running turns and stops its commands. In
  Node, an open agent keeps the process alive.
- **Mobile.** nyq runs shell commands and edits files, so the packages target
  desktops and servers. iOS and Android are not supported.
- **License.** AGPL-3.0-only, like nyq. A program that links libnyq and is
  distributed, or offered over a network, falls under its terms.

## C

[`include/nyq.h`](include/nyq.h) is the whole interface: start an engine from a
JSON config, send it messages, receive its messages, close it. The messages are
the [Agent Client Protocol](https://agentclientprotocol.com) (JSON-RPC 2.0):
`initialize`, `session/new`, `session/prompt`, `session/update` and
`session/request_permission`.

Config keys, all optional: `provider`, `model`, `cwd`, `home`, `profile`,
`permissionMode`, `sandbox`, `allowNetwork`, `helperPath`, `addDirs`, `settings`
(as in `nyq --set`), `systemPrompt` and `tools`. An unknown key is an error.

libnyq adds one request. For a tool from the config (`name`, `description`,
`inputSchema`, `needsApproval`) the engine sends:

```json
{"jsonrpc": "2.0", "id": 7, "method": "_nyq/tool_call",
 "params": {"sessionId": "…", "name": "add", "arguments": {"a": 2, "b": 3}}}
```

and the host answers with `{"content": "5", "isError": false}`.

## Test

```sh
cargo build --workspace
libnyq/test.sh                  # or: libnyq/test.sh python swift
```
