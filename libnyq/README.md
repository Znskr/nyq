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

The model provider and its key come from the options below, or else from the same
places as for the command: `nyq login`, `~/.nyq/settings.toml`, and environment
variables such as `ANTHROPIC_API_KEY`.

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
for try await event in try session.prompt("What does this repo do?") {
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

## What you can do

The four packages have the same features under the same names, written the way of the
language: `message_id` in Python is `messageId` elsewhere. A chat for the terminal in
each language is in [`examples/`](examples), next to a web page that talks to an agent on
a server.

### Prompts and turns

`session.prompt(…)` takes text, images and resources (a text with a URI) and returns a
turn at once. Iterate it for events or wait for `result()`; several readers each get
every event from the start. Images are PNG, JPEG, GIF or WebP, at most 8 per prompt and
6 MiB together; a prompt is at most 8 MiB.

| | |
|---|---|
| Events | `text_delta`, `thinking_delta`, `notice` (a status message from nyq), `tool_start`, `tool_end`, `tool_call` and `tool_update` (what to show of a call), `user_message` (a steering message arrived), `done` |
| Result | `text`, `stopReason`, `usage` (tokens in, out, cache read, cache write, reasoning), `limit`, `repeated`, `yielded`, `idle`, `unused` |
| `turn.accepted` | True once the prompt is saved, before the model answers |
| `turn.cancel()` | Cancels that turn alone, running or waiting; `session.cancel()` stops the running one |
| `prompt(…, messageId)` | A message sent twice runs once: the second turn has the first answer and `repeated` |
| `session.steer(…)` | Puts a message into the running turn. `withdraw(id)` takes it back if the model has not seen it |

Prompts sent during a turn wait for it. Stopping to read a turn does not cancel it. In
Swift and Kotlin, cancelling a call of `ask()` cancels its turn; TypeScript takes an
`AbortSignal`, and `turn.readable()` gives the events as lines of JSON for a web response.

### Models and keys

| Option | |
|---|---|
| `provider`, `model`, `effort`, `fast` | For the agent, or for one session. `session.setModel(…)` changes them later. An effort the model lacks is an error |
| `apiKey`, `baseUrl` | The key for `provider`, and the endpoint of `openai` |
| `credentials` | A callback asked for the key of each request, with the provider, model and session, so each of your users can have their own |
| `providers` | Endpoints in code, with the keys of `providers.json`: `id`, `baseUrl`, `protocol` (`openai`, `openai-responses`, `anthropic`), `apiKey`, `model`, `headers`, `models`, `modelDefaults`, `titleModel`, `visionModel`, `reviewerModel`. `models` maps an id to `contextWindow`, `maxOutputTokens`, `outputLimitField`, `supportsToolUse`, `supportsVision`, `reasoningEfforts` and `request` (extra request fields) |

Nothing of these is saved. `agent.models()` lists the models with context window, efforts
and price; it asks every provider that has credentials.

### Tools, skills and MCP servers

A tool gets its arguments and a context: the session, the call's id, what you passed as
`context` to `prompt`, and whether the call was cancelled (an event in Python, an
`AbortSignal` in TypeScript, the task or coroutine itself in Swift and Kotlin). It
returns text, any JSON value, or a `ToolResult` with up to 8 images or an error. Arguments
are converted to the types in its schema. Mark a tool `readOnly` when several calls may
run at the same time.

| Option | |
|---|---|
| `builtinTools` | The built-in tools to keep, or none. The agent then has only what you pass: no shell, no files, no other skills, MCP servers or extensions. Use this on a server |
| `skills` | Each with `name`, `description`, `instructions` and `resources`, or a `path` to a folder |
| `mcpServers` | By name: `command`, `args`, `env`, or `url`, `type` and `headers`. Starting one is a permission request unless it is `trusted`. For an agent or one session |
| `onQuestion` | Answers the forms of MCP servers. Without it they are declined |
| `instructions` | Text added to the system prompt, up to 64 KiB, for an agent or one session. `systemPrompt` replaces nyq's own |

### Restarts, and other processes

| | |
|---|---|
| `agent.session(resume)` | Reopens a saved session; `agent.sessions()` lists them, and `id` lets you choose the id of a new one |
| `session.resume()` | Goes on with a turn that a dead process left open. `idle` when there is none; error `crash_loop` when three attempts in a row died. A tool call that may have run is not repeated: the model is told |
| `agent.handOff()` | Stops the turns at the next safe point and closes, so that another process can `resume()` them. `session.yieldTurn()` does it for one session. The packages install no signal handler; call it from yours |
| `agent.close(drain)` | Waits for the turns first |
| `session.checkpoint()` | The conversation as text, up to 4 MiB, to keep anywhere. `agent.session(checkpoint)` starts from it, and `session.fork()` does both. `checkpointMismatch` names what is different now |
| `session.stream(after)` | With `streamLog`, the stored events of all turns with a number each, from any process with the same `home`, and then new ones as they come. The last number is the cursor to go on from. A turn starts with its prompt's text |

A session belongs to one process at a time; another gets the error `session_busy`.

### Watching

`onEvent` gets a record for each turn, model request, response, retry, tool call and
warning, and `onUpdate` every raw message about a session. `check(options)` says whether
an agent could start here, without starting one.

Errors have a `code`:

| Code | |
|---|---|
| `auth`, `no_model` | No key, a refused key, or no model |
| `rate_limited`, `network`, `provider` | From the model's side |
| `context_too_long` | The conversation does not fit, even shortened |
| `unsupported_effort`, `unsupported_fast` | The model lacks it |
| `input_too_large`, `invalid_image`, `invalid_params` | The prompt was not accepted |
| `invalid_checkpoint`, `checkpoint_too_large` | |
| `unknown_session`, `session_exists`, `session_busy`, `crash_loop` | |
| `already_running`, `bad_config`, `sandbox_unavailable` | The agent did not start |
| `closed` | The agent is closed or closing |
| `error` | Anything else |

## Good to know

- **One engine per process.** Settings are per process, so a second agent fails
  until the first is closed. Open as many sessions on it as you like, each with its
  own model, key, instructions and MCP servers.
- **Permissions.** The default mode is `ask`: without a permission callback every
  request is refused, and a callback that throws refuses too. A `yolo` saved for
  the terminal does not apply; pass `full-access` to skip the questions.
  Compare `detail` as a whole: it is the exact command for `bash`, and a command
  that only starts with something harmless can still do anything. `title` is
  shortened.
- **How a turn ended.** The result's stop reason is `end_turn`, `cancelled`,
  `max_tokens` (the reply kept reaching the output limit), `max_turn_requests` (a
  step, time or cost limit; `limit` says which) or `refusal`. Only `end_turn` is a finished answer. A `notice` event is a status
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

Config keys, all optional: `provider`, `model`, `effort`, `fast`, `apiKey`, `baseUrl`,
`providers`, `cwd`, `home`, `profile`, `permissionMode`, `sandbox`, `allowNetwork`,
`helperPath`, `addDirs`, `settings` (as in `nyq --set`), `systemPrompt`, `instructions`,
`builtinTools`, `skills`, `tools`, `streamLog`, and the switches `credentials` and
`events` (ask for keys and send records, both off) and `listModels` (list every
provider's models for the model menu, on). An unknown key is an error.

`nyq_check` tests a config, and `nyq_last_error_code` gives the code of the last
failure. A failed request has its code in `error.data.code`.

libnyq adds these messages. For a tool from the config (`name`, `description`,
`inputSchema`, `needsApproval`, `readOnly`) the engine sends:

```json
{"jsonrpc": "2.0", "id": 7, "method": "_nyq/tool_call",
 "params": {"sessionId": "…", "callId": "…", "name": "add", "arguments": {"a": 2, "b": 3}}}
```

and the host answers with `{"content": "5", "isError": false}`, and `images`
(`[{"mimeType", "data"}]`) if there are any. `$/cancel_request` with the `requestId`
means nobody waits for the answer any more.

| From the engine | |
|---|---|
| `_nyq/credentials` (request) | `{provider, model, sessionId}`; answer `{"apiKey": "…"}`, or null for none |
| `_nyq/turn` | `{sessionId, messageId, turnId, state}`, with the state `started`, then `accepted` once the prompt is saved |
| `_nyq/event` | `{sessionId, kind, …}`: a diagnostic record |

| To the engine | Parameters, besides `sessionId` | Answer |
|---|---|---|
| `_nyq/steer` | `messageId`, `prompt` | `{steered}`; false when no turn runs, and nothing was kept |
| `_nyq/withdraw` | `messageId` | `{result}`: `withdrawn`, `already_placed`, `unknown` |
| `_nyq/resume` | `turnId` | As for `session/prompt` |
| `_nyq/yield` | | `{running}` |
| `_nyq/session` | `provider`, `model`, `effort`, `fast` | All of them as they are now |
| `_nyq/checkpoint` | | `{checkpoint}` |
| `_nyq/stream` | `after`, `waitMs` (up to 30 000) | `{events, next, more, running}` |
| `_nyq/models` (no session) | | `{models}` |

`session/new`, `session/load` and `session/resume` take `_meta.nyq` with `provider`,
`model`, `effort`, `fast`, `instructions` and `trustedServers`; `session/new` also
`sessionId` and `checkpoint`. `session/prompt` takes `messageId` and `turnId` there, and
its answer has `usage`, `limit` and the other fields of a result. Tool calls in
`session/update` carry `tool`, `callId`, `output` and `isError` there. In a library
`session/cancel` stops the running prompt only; `$/cancel_request` cancels one prompt.

## Test

```sh
cargo build --workspace
libnyq/test.sh                  # or: libnyq/test.sh python swift
```
