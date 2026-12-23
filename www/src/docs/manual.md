nyq is a small coding agent for your terminal. It reads your code, runs your
tests and edits files, using a nyq Pro subscription, an Anthropic, DeepSeek,
OpenCode, xAI or OpenAI-compatible API key, or a local model. Shell commands run in a
sandbox, and you choose how much it may do without asking.

## Install

```sh
curl -fsSL https://nyq.zalthar.com/install.sh | sh
```

The installer picks the build for your machine from the latest
[release](https://github.com/Znskr/nyq/releases), verifies it against the release's
`SHA256SUMS` and installs it to `~/.local/bin`. `| sh -s -- 0.0.1` (or
`NYQ_VERSION=0.0.1`) pins a version and `NYQ_INSTALL_DIR` picks another directory. If
that directory is not on your PATH, the installer adds one line to the startup file of
your shell (zsh, bash or fish) and names the file; for other shells it prints the line.
Then run `nyq`: without any model it asks how to connect. Or run `nyq login` to sign in
to nyq Pro (see [Pick a model](#pick-a-model)).

Prebuilt binaries cover Linux (static musl builds: no particular glibc needed) and
macOS on x86_64 and arm64, plus Windows on x86_64. On Windows, install from PowerShell:

```powershell
irm https://nyq.zalthar.com/install.ps1 | iex
```

It verifies the checksum the same way, installs to `%LOCALAPPDATA%\nyq\bin` (or
`NYQ_INSTALL_DIR`) and adds that directory to your user `PATH`. On Windows shell
commands use Git Bash when it is installed, otherwise `cmd /C`, and there is no sandbox.

### Build from source

```sh
cargo build --release
./target/release/nyq --help
cargo test
```

The default build uses rustls on ring, so Linux needs no OpenSSL. A lean
distribution build uses the platform TLS stack instead (Security.framework on
macOS, OpenSSL on Linux) and is about 9% smaller (5.62 vs 6.19 MiB):

```sh
cargo build --profile lean --no-default-features --features tls-native
```

## Pick a model

nyq Pro is the only sign-in nyq offers. Every other provider is configured with
its API key environment variable (or, for a named compatible endpoint, `/setup` →
**Connections**); `nyq login` refuses any other name. nyq does not read the
OpenCode CLI's login, nor keys that older versions stored in `~/.nyq/auth.json`
for other services, and the ChatGPT (Codex) and Grok subscription sign-ins are
gone: `--provider codex` or `grok` is an unknown provider. `nyq logout` deletes what
those older sign-ins left behind (`chatgpt-auth.json`, `grok-auth.json` and their
`auth.json` keys).

**nyq Pro (Zalthar subscription, $10/month).** Run `nyq login` (or `nyq login
zalthar`; aliases `nyq-pro`, `nyqpro`) to sign in through your browser: nyq listens on a loopback port for the callback,
checks the sign-in's `state` and finishes a PKCE exchange. The sign-in URL is
always printed; `--no-browser` (or `NYQ_NO_OPEN_BROWSER`) skips launching the
browser, and the flow gives up after five minutes. `nyq login --api-key`
pastes a key instead: it is checked against
`GET {api}/api/cli/whoami` and must be able to run inference (when whoami does not
list the key's scopes, nyq asks `GET {api}/v1/models`, which is not billed); refused
keys, such as a read-only one, are not saved. The sign-in stores a
Zalthar API key plus the org, endpoint and default-model details in
`~/.nyq/auth.json` (mode 0600); `nyq logout` removes them, and
`ZALTHAR_API_KEY` stands in when it is set. A successful sign-in also makes nyq
Pro the default provider (as `nyq provider zalthar` would); a `NYQ_PROVIDER` or
`NYQ_BASE_URL` still overrides it, and the sign-in says so. Chat goes to
`https://api.zalthar.com/v1`, an OpenAI-compatible gateway
(`NYQ_ZALTHAR_BASE_URL` overrides it; `NYQ_ZALTHAR_APP_URL` and
`NYQ_ZALTHAR_API_URL` retarget the sign-in itself). The default model is
`nyq-pro/deepseek-flash` — DeepSeek Flash V4.1 at roughly 1000 tok/s with a 1M
context window and a 65,536-token output cap — or the `default_model` the plan
returned (`NYQ_ZALTHAR_MODEL` overrides). Plan usage counts against the
subscription windows — 600 requests / 4M tokens per rolling five hours, 4,000
requests / 25M tokens per week — not a per-token price: `nyq usage` reports the
requests as subscription usage and `--json` runs carry no `cost_usd`. When a
window is spent the gateway answers `plan_quota_exceeded` with a reset time; nyq
reports that instead of retrying. `/credits` (or `nyq credits [--json]`) and
`nyq setup` show the plan and how much of each window is left.

**Anthropic API, or any Anthropic-compatible endpoint.** Set `ANTHROPIC_API_KEY`,
then `--provider anthropic` (alias `claude`) or `nyq provider anthropic`. Chat
uses the Messages API:
streaming, tool use, image input, prompt caching (breakpoints on the system prompt,
the newest message and the previous user turn; cache reads and writes are counted
and priced), and thinking. Models that think adaptively (Claude 4.6 and later) get
`thinking: adaptive` with the effort sent as `output_config.effort`; older models and
other vendors' models get a thinking budget sized by the effort. The model list,
context windows, output caps, efforts and thinking style come from the live Models
API, with models.dev as the fallback (and for prices). The default model is
`claude-opus-5-5` (or `ANTHROPIC_MODEL`).

Claude 5.1 and later accept their own earlier thinking only behind an unchanged system
prompt, tool list and conversation. nyq sends a thinking block back only when it can tell
that nothing before it changed. It leaves out thinking from before a compaction, a new
or removed tool (an MCP server that connects, a deferred tool that loads), a changed
system prompt, or a resume. If a provider refuses it all the same, nyq repeats the
request without thinking and sends that model none until you restart.

```sh
export ANTHROPIC_BASE_URL=https://api.deepseek.com/anthropic   # nyq appends /v1 when missing
export ANTHROPIC_AUTH_TOKEN=...   # sent as Authorization: Bearer instead of x-api-key
export ANTHROPIC_MODEL=deepseek-chat
nyq --provider anthropic
```

`ANTHROPIC_BASE_URL` (or `NYQ_ANTHROPIC_BASE_URL`, which wins) points the provider at
any Anthropic-compatible endpoint: DeepSeek, Kimi (Moonshot), MiniMax, z.ai, a
LiteLLM proxy, or a local gateway. Endpoints without a Models API fall back to the
models.dev catalog of the vendor (picked from the host) plus the configured model.
Key precedence: `ANTHROPIC_API_KEY`, then `ANTHROPIC_AUTH_TOKEN`. nyq uses API keys and compatible endpoints only: it does not
sign in with Claude Pro/Max subscriptions, because Anthropic's terms do not allow
third-party tools to use consumer subscriptions.

**DeepSeek API.** Set `DEEPSEEK_API_KEY`, then `--provider deepseek`. This native provider speaks DeepSeek's Messages API with its
extensions: reasoning effort `off`, `low`, `high` (default) or `max`; models that
support it get system-prompt and tool-list changes appended in the history, so the
cached prefix survives; and DeepSeek's own cache-hit counters show in usage. The
Anthropic-compatible setup above still works too. Model limits come from the endpoint's model
listing (`GET {origin}/models`, then `{base}/models` as OpenAI-style gateways serve
it): `context_window` and `max_output_tokens`. On `api.deepseek.com` an unlisted model
gets 1M context and a 256k output cap; on any other endpoint that lists nothing, nyq
assumes 128k context and a 32k output cap (a server rejects a request whose prompt plus
`max_tokens` exceeds its window). `max_output_tokens` in settings.toml or
`NYQ_MAX_OUTPUT_TOKENS` sets the output cap; `NYQ_CONTEXT_WINDOW` the window.

**Any OpenAI-compatible API** (OpenAI, OpenRouter, vLLM, Ollama, llama.cpp, …):

```sh
export NYQ_BASE_URL=https://api.openai.com/v1   # nyq appends /chat/completions
export NYQ_MODEL=gpt-5.5
export NYQ_API_KEY=sk-...                       # if the endpoint needs one
```

…or put `base_url`, `model`, `api_key` in `~/.nyq/model.json`.

**nyq Pro, OpenCode Go / OpenCode Zen, xAI, Anthropic** (keys):

| Provider | Key | Endpoint |
|---|---|---|
| `zalthar` (aliases `nyq-pro`, `nyqpro`) | `nyq login` (browser, or `--api-key`), or `ZALTHAR_API_KEY` | `https://api.zalthar.com/v1` (OpenAI-compatible); `NYQ_ZALTHAR_BASE_URL` |
| `anthropic` (alias `claude`) | `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN` (bearer) | `https://api.anthropic.com/v1` (Messages API); `ANTHROPIC_BASE_URL` / `NYQ_ANTHROPIC_BASE_URL` |
| `opencode-go` | `OPENCODE_API_KEY` | `https://opencode.ai/zen/go/v1` |
| `opencode` (Zen) | `OPENCODE_API_KEY` | `https://opencode.ai/zen/v1` |
| `xai` | `XAI_API_KEY` | `https://api.x.ai/v1` (Responses API) |

Keys come from the environment only; set them before starting nyq. OpenCode
serves each model over its own protocol: models.dev says which, so OpenAI models use
the Responses API, Claude-style models the Anthropic Messages API, and the rest chat
completions. Model names, context sizes, reasoning efforts and prices come from
models.dev, refreshed at most daily into `~/.nyq/models.json` (falling back to the
OpenCode CLI's cache). Every provider with a key gets its own tab in the model switcher.
If the nyq Pro catalog cannot be loaded, its configured model remains available as a
fallback and the picker or `nyq models` says the list is partial.

`--provider zalthar|anthropic|deepseek|openai|ollama|opencode-go|opencode|xai` and `--model NAME`
override the choice. `NYQ_HOME` relocates `~/.nyq`. Switching with `/model` keeps the
conversation; when the new model belongs to a different provider and context exists,
nyq prints a visible notice that the retained context will be sent to that provider on
the next request. Use `/new` first if it must not leave the original provider.

Model requests (chat completions, Responses and Messages streams) wait much
longer for their first response byte than small control calls because a busy
endpoint may queue a request before prefill: the base header deadline is
`request_timeout_secs` in settings.toml (default 300 seconds, or
`NYQ_REQUEST_TIMEOUT_SECS`; `NYQ_REQUEST_TIMEOUT` is also accepted). It grows
by one second per 8 KiB of serialized request body, capped at four times the
base, so very large prompts get proportionally more time without making a
turn unbounded. Model listings, sign-in/whoami calls and update checks keep
their own short timeouts.

A request that fails before anything was streamed is retried with exponential
backoff and jitter. While no server has accepted it — connect/DNS/TLS failures and
explicit refusals (HTTP 429, 503 and Anthropic's 529 overload) — nyq keeps trying:
in the terminal until it works or you press `Esc` twice, in print mode, editors and
libnyq for five minutes (but only briefly when nothing listens at an address on this
computer, since no one is there to start that server). Every other failure is retried at most three times in all.
That full budget covers the proxy errors 502 and 504 and an overload reported inside
the stream. After the request may have been submitted — a
response-header timeout, a post-upload reset, a stream that goes idle or ends
before output, an empty reply, or HTTP 500 — the smaller
`request_retries_after_send` budget applies (default 1; 0 disables it). The
provider may already be processing and billing that request, and these
streaming endpoints do not offer an idempotency key, so the notice says such a
retry may duplicate the request. The server's `Retry-After` is honored exactly
up to one minute; the status line counts down `Retrying in Ns`. A `Retry-After` over
a minute (a spent quota) is reported at once, and Zalthar's
`plan_quota_exceeded` 429 is never retried: the message says when the plan
window resets. For those, an account without credit (402) and a refused login (401)
the terminal asks whether to send the request again or end the turn, so you can top
up first and lose nothing; elsewhere the turn ends with the error. If the retries are exhausted the error says how many attempts
were made and the next step (check the network or endpoint, or try again later);
when the after-send budget stops a retry, it also says nyq stopped rather than
risking another duplicate request. Errors with a JSON body read like `API access
denied · HTTP 403 · Provider: X · code: message`.

### Add a compatible provider (no config editing)

Use `/setup` → **Connections** → **Add compatible provider** (or the same entry in
`nyq setup` on a terminal). A compatible provider is configuration, not a login:
`nyq login custom` is refused. The guided flow asks for:

1. **OpenAI-compatible** (Chat Completions) or **Anthropic-compatible** (Messages).
2. A unique provider id, such as `work-gateway`, and its base URL including the API
   prefix (for example `https://gateway.example/v1`). Do not put credentials in the URL.
3. An API key in a hidden prompt, or the explicit **No key** option for a local or
   unauthenticated endpoint. Never put keys in command arguments or chat messages.
4. An initial model from the discovered list. If discovery is unsupported or offline,
   enter the model id manually; HTTP 401/403 refuses the save and keeps any old key.

The endpoint, protocol, model and isolated key are saved in `~/.nyq/providers.json`
(mode 0600). Existing ids require an explicit **Replace provider** choice. Models
appear in `/model`, including the saved model when discovery is unavailable.
Use `nyq provider work-gateway` to make it the default, choose it in `/setup` →
**Model provider**, or pass `--provider work-gateway` for one run.

`/setup` → **Connections** → the provider safely replaces only its key, or signs
out (removes only the key, keeping the endpoint and model); `nyq logout` leaves
compatible providers alone. Remove the entire configuration through `/setup` → **Connections** → the provider
→ **Remove provider configuration**, or **Remove a compatible provider** in
`nyq setup`; removal requires confirmation. Custom endpoints never borrow a
built-in provider's environment key.

### Tell nyq more about a connection

`~/.nyq/providers.json` is a list with one object per compatible provider. The guided
flow writes `id`, `protocol`, `base_url`, `api_key` and `model`. Everything below is
optional and added by editing the file:

```json
[
  {
    "id": "router",
    "protocol": "openai",
    "base_url": "https://models.example.com/v1",
    "auth": { "type": "bearer", "env": "ROUTER_API_KEY" },
    "api_key": null,
    "model": "big-model",
    "headers": { "X-Org-Id": { "env": "ROUTER_ORG_ID" } },
    "timeouts": { "first_response_ms": 600000 },
    "title_model": "small-model",
    "model_defaults": { "context_window": 65536, "max_output_tokens": 4096 },
    "model_metadata": {
      "big-model": {
        "context_window": 200000,
        "max_output_tokens": 16000,
        "request": { "temperature": 0.2 },
        "reasoning_efforts": {
          "low": { "reasoning_effort": "low" },
          "high": { "reasoning_effort": "high" }
        }
      },
      "small-model": {}
    }
  }
]
```

| Field | |
|---|---|
| `protocol` | `openai` (Chat Completions; also `openai-chat-completions`), `openai-responses` (Responses, at `{base_url}/responses`; nothing is stored on the server) or `anthropic` (Messages; also `anthropic-messages`) |
| `auth` | instead of `api_key`: `{"type": "bearer", "env": "NAME"}` sends that variable as `Authorization: Bearer`, `{"type": "none"}` sends no key |
| `headers` | up to 16 extra headers, each `{"env": "NAME"}`. Headers nyq sets itself, such as `Authorization` and `Content-Type`, are refused; `anthropic-version` can be replaced. For an Anthropic key in a variable use `"x-api-key"` here |
| `timeouts` | `connect_ms`, `first_response_ms` (waiting for the response to start) and `stall_ms` (silence once it has started). Unset ones follow `request_timeout_secs` and `provider_stream_limits` |
| `title_model` | names a new session from its first prompt, while the first turn runs. The first 4000 characters of the prompt are sent to it |
| `vision_model` | reads images for models that cannot. With it, a model reads images itself only when it has `supports_vision: true`. Used before `NYQ_VISION_MODEL` |
| `reviewer_model` | reviews tool calls in `auto` mode. Used before `classifier_model` |
| `tool_choice_mode` | `send` adds `tool_choice: auto` to requests with tools; `omit` (default) leaves it out |
| `fetch_models` | whether to ask the server for its models. Unset, nyq asks only when `model_metadata` is empty. Fetched models are listed after the declared ones; when the request fails, `nyq models` shows the declared ones and says why |
| `model_metadata` | what is known about each model, by id (at most 256) |
| `model_defaults` | the same fields for every model that does not set them itself |

Fields of a model:

| Field | |
|---|---|
| `context_window` | tokens; decides when nyq compacts. `NYQ_CONTEXT_WINDOW` still wins |
| `max_output_tokens` | the output limit sent with each request; must be smaller than `context_window` |
| `output_limit_field` | Chat Completions only: `max_tokens` (default) or `max_completion_tokens` |
| `supports_tool_use` | `false` sends no tools |
| `supports_vision` | whether attached images go to the model itself |
| `reasoning_efforts` | up to 16 named levels, in order, each with the request fields that choose it. The names are what `/effort`, `--effort` and the `effort` setting take. A level the model does not declare is left out of requests, and nyq says so once. Unset, nyq uses the protocol's own effort field; on `openai-responses`, no effort is sent and reasoning is not kept between turns until levels are declared |
| `request` | extra fields for every request, such as `temperature`. The chosen level's fields win over these |

`request` and each level hold at most 32 fields and 16 KiB, and cannot name a field nyq
writes itself (`model`, `messages`, `tools`, `stream`, …): the error gives the path, like
`router.model_metadata.big-model.request.messages`. An unknown field is an error too.

Variables are read when nyq sends a request and must be set before nyq starts. If one is
missing nothing is sent, and the error names the connection, the header and the variable.
Keys and header values are masked in error messages, and `--profile ci` hides the
variables from commands the model runs.

A key is never sent over plain HTTP to a public host: change the `base_url` to `https://`.
Plain HTTP keeps working for this computer, private network addresses, and names that
resolve to them, and for connections without a key.

A session stays on the connection it started on. If its `protocol`, `base_url` or kind of
`auth` changes, or the connection is removed, nyq sends nothing more from that session and
says so, both when you resume it and in one that is open. Change it back, pick a model with
`/model` to go on with that one, or start a new session. Replacing a stored key, or
changing anything else, does not stop a session.

### Accounts

| Command | |
|---|---|
| `nyq login [zalthar]`, `/login` | nyq Pro browser sign-in, the only sign-in (`--no-browser` prints the URL, `--api-key` reads a key from a hidden prompt or stdin); any other name is refused |
| `nyq logout [zalthar]`, `/logout` | sign out of nyq Pro; without a name also delete what older versions stored for removed sign-ins. If `ZALTHAR_API_KEY` is still set, the result says it keeps applying. `/logout` of the provider in use switches the conversation to another connected one (never to a local Ollama) |
| `nyq credits [--json]`, `/credits` | live nyq Pro account, plan state and remaining rolling usage windows |
| `/setup` | connections (sign in to nyq Pro, add a compatible provider, replace its key, sign it out or remove it; how to configure the others), model provider, model, credential source |
| `nyq provider [NAME]` | set the default provider (`settings.toml` `provider` plus `last-model.json`, so the next start uses it); aliases `nyq-pro`, `claude`, `zen`, `go` work. `/provider NAME` also switches the running conversation if that provider is connected |
| `nyq setup` | connections and the default; on a terminal, sign in to nyq Pro, add/remove compatible providers, sign out or choose the default |
| `nyq permissions [--json]` | the permission mode and the allow/ask/deny rules |

### Local models (Ollama)

```sh
export NYQ_BASE_URL=http://127.0.0.1:11434/v1 NYQ_MODEL=qwen3:4b NYQ_CONTEXT_WINDOW=32768
nyq --provider openai
```

Start Ollama with `OLLAMA_CONTEXT_LENGTH=32768` (its 4k default is too small for an agent).

## Use it

```sh
nyq                         # interactive
nyq "fix the failing test"  # interactive, starting with a message
nyq -p "summarize src/"     # print the answer and exit (stdin works too)
nyq ask "summarize src/"    # same as -p; reads stdin when the prompt is omitted
nyq ask --json "fix it"     # one JSON object: answer, tool calls, exit code, session
nyq ask -r 3f2a "and now?"  # -r/-c work after `ask` too
nyq -c                      # continue the last conversation in this directory
nyq -r 3f2a                 # resume a conversation by id prefix
nyq resume 3f2a             # same as -r
nyq sessions                # list this directory's conversations (--all, --limit N, --json; `nyq sessions list` too)
nyq sessions --live         # only those open in a running nyq, with their subagents
nyq session 3f2a            # print a transcript summary (same as `session show`; --json)
nyq session 3f2a --tail 2   # the last two finished turns, in full
nyq session 3f2a/scout      # what the subagent `scout` did
nyq session resume 3f2a     # same as -r
nyq session delete 3f2a     # delete a saved conversation
nyq --instances 3           # three conversations in one window (see Several conversations)
nyq workspace               # list additional workspace directories
nyq workspace add ../other  # remember another directory for this folder
nyq --add-dir ../other      # add a directory for this run only
nyq --no-additional-dirs    # ignore directories saved for this folder
nyq login                   # sign in to nyq Pro (--no-browser prints the URL, --api-key pastes a key)
nyq logout                  # sign out of nyq Pro
```

Flags that work with every command:

| Flag | |
|---|---|
| `-m, --model ID` / `--provider NAME` | model and provider for this run |
| `--ask`, `--auto`, `--full-access` (or `--yolo`), `--permission-mode ask\|auto\|full-access` | how tool calls are approved (see [permissions](#permissions)); `yolo` is the older name of `full-access` and what settings store |
| `--effort LEVEL`, `--fast`, `--no-fast` | reasoning effort and fast mode for this run, without saving them (chat, `ask` and `-p` only) |
| `--sandbox MODE`, `--allow-network` | confine shell commands (see [sandbox](#sandbox)) |
| `--add-dir PATH`, `--no-additional-dirs` | extra workspace directories for this run |
| `-c, --continue`, `-r, --resume [ID]` | continue or resume a conversation |
| `--instances N` | open N conversations (1 to 9) in this window; interactive only (see [several conversations](#several-conversations)) |
| `--context-limit NAME=BYTES\|off` | override a prompt budget (see [limits](#environment-and-limits)) |
| `--debug` | developer-only features for this run (also `NYQ_DEBUG=1`); for now the [`/tools` menu](#tools-and-approvals) |

Two looks are built in. The default, `ui_style = "classic"`, is the plain one: a
one-line banner, `┃` bars before the input and your messages, `●` before tool calls
and a single gray status line. `ui_style = "fancy"` (also in `/settings`, applied
at once) draws the look described next.

With `ui_style = "fancy"` the interactive screen opens with a small banner (the logo, model · provider ·
folder, and a tip; one line under 60 columns) and keeps the conversation in normal
scrollback, above a rounded input box (`›`, with a placeholder while empty) that
stays pinned to the bottom, with a status line (`effort · model`, session title,
provider, a context gauge, tokens, sandbox and permission mode (green ask, blue
auto, red yolo), folder, branch; `/statusline` picks which, and segments drop out
when the terminal is narrow). Tool calls are grouped per step
(`✓ 3 tool calls · 2 read · 1 command` with `├`/`└` rows); each call shows a
spinner while it runs, then `✓` or `✗` and how long it took. Edits and writes
show their diff with line numbers under the row (folded after 12 lines), and a
running command shows its last few output lines live. Reasoning collapses to one
`• Thought for Ns` line. The working line counts the turn's time (paused while nyq
waits for you), tokens and tool calls, with the interrupt key on the right. Menus
show `↑↓ Navigate · Enter Use · Esc Close`. `NO_COLOR` turns colors off, and a
locale that isn't UTF-8 (`LC_ALL`, `LC_CTYPE` or `LANG`) switches to ASCII glyphs. Answers
are rendered as markdown: code blocks are syntax highlighted, links and URLs are
clickable (OSC 8 hyperlinks, as are file paths in tool rows), and quotes, lists and
long lines wrap with a hanging indent. After a resize the screen is repainted at
the new width. The window title shows the session title and whether nyq is working.
On exit nyq prints `Resume with: nyq -r <id>`.

Colors follow the terminal's background (asked with OSC 11, else `COLORFGBG`):
set `NYQ_THEME=light` or `dark`, or the **Theme** setting, to choose, or pick a named theme with `/theme`. Terminals
that don't announce truecolor (`COLORTERM`) get the 256-color palette.

The input always accepts text, even while nyq is working:

| Key | Action |
|---|---|
| `Enter` | send; while working, **steer**: nyq stops the reply it is writing, moves a running command to the background, and answers your message next ([steering](#steering-a-running-turn)) |
| `Alt+Enter` | while working, queue a **follow-up** (runs when the current task is done) |
| `↑` on an empty input, `Alt+↑` | pull the newest queued message back into the input to edit; press again for the next |
| `Esc` twice | interrupt (queued messages return to the input); when idle, clear the input |
| `Ctrl+P` or `/model` | **model switcher**: every model from nyq Pro (when signed in), local Ollama, the configured OpenAI-compatible endpoint, each hosted provider with a key and each saved compatible provider; `Tab` switches provider tab, type to filter (words, or letters in order: `gpt55`). `Enter` asks for the reasoning effort and then the speed, each only when the model offers a choice, starting at what is in use; `Esc` goes back a step. **Fast** marks a model that always runs fast, **Fast mode** one that can |
| `/model ID\|QUERY [effort] [fast\|normal]` | switch directly: an exact id (`gpt-5.5`, `opencode/claude-sonnet-5`) or the only model matching a search; several matches open the switcher filtered by it. The effort and fast mode are checked against what the model offers (`/model gpt-5.5 high fast`). An id no provider lists is set on the current provider |
| `/effort` or `/thinking` | open the reasoning-effort picker; without a terminal, show the current level, supported values and direct usage |
| `/effort LEVEL` or `/thinking LEVEL` | set and remember a supported reasoning effort (case-insensitive), or `auto` for the model default; unsupported values leave the current level unchanged |
| `Ctrl+T` | cycle and remember reasoning effort (auto → each level the current model supports → auto) |
| `/model`, `/effort`, `Ctrl+P`, `Ctrl+T` while working | open at once; the choice applies from the next turn |
| `Shift+Tab` | cycle the permission mode for this session only (ask → auto → full access → ask); `/permissions MODE` also saves it |
| `Ctrl+L` | redraw the input area |
| `Ctrl+O` or `/transcript` | **full transcript**: the whole conversation with expanded tool output, full screen; `↑↓`/`PgUp`/`PgDn`/`Home`/`End` or the mouse wheel scroll, `←`/`→` (or `Tab`) switch between the compact and full view, `/` or `Ctrl+F` searches, `n`/`N` jump between matches, `q`/`Esc` closes. The full view also lists each model request (model, time, tokens) and how long tools took, and scrolling up past the start of a resumed conversation loads what came before |
| `Ctrl+V` or `/paste` | attach an image from the clipboard (wl-paste, xclip, pngpaste or PowerShell) |
| `Shift+Enter` / `Ctrl+J` / trailing `\` | newline |
| `↑` / `↓`, `Ctrl+N` | move by screen row (keeping the column) in a long input; on the first/last row go to the start/end, then through the history, this workspace's prompts first |
| `Ctrl+X`, `↓` on an empty input, or `/instances` | list the open conversations and switch between them (see [several conversations](#several-conversations)) |
| `/launch`, `/close` | open another conversation in this folder; close this one |
| `Cmd+R` or `/resume all` | saved sessions of every workspace (the terminal has to pass on `Cmd`; the input has to be empty) |
| `Ctrl+J` / `Ctrl+K` in a menu | down / up, like the arrow keys |
| `Ctrl+R` | search history backwards (type to refine, `Ctrl+R` again for older, `Esc` or `Ctrl+G` restores the draft) |
| `/` | command menu: exact, then prefix, then substring matches (`/ode` finds `/model`), then letters in order (`/mdl`) and aliases, scrolling over every command; after a command and a space it offers its subcommands (`/permissions `, `/mcp `, `/allowlist workspace `, …). `↑↓` + `Enter` runs, `Tab` completes; skills follow the commands |
| `@` | **file picker**: search over workspace files and folders (ignore files apply), exact names first, then the start of a name, whole words and scattered letters; `Enter` inserts `@path`, `Tab` does too but opens a folder to search in it, `Esc` closes |
| `$` | skill picker (`$fixlint` finds `fix-lint`): inserts `$skill-name`, which sends that skill's `SKILL.md` with your message |
| `/help` | every command by category (General, Session, Account, Model, Appearance, Security, Workspace, Media, Agents, Extensions, Product): `Tab`/`Shift+Tab` picks a category, type to filter, `Enter` runs |
| `Ctrl+G` | when the status line says `update ready`, reload into the installed upgrade on the same conversation (see [upgrades](#upgrades)) |
| `Ctrl+C` | copy the selection; otherwise clear the input; on an empty input, twice to quit |
| `Ctrl+Z` | suspend to the shell (`fg` resumes; Unix) |
| `Ctrl+D` / `/exit` | quit, with every conversation; asks a second time while another one is busy |
| `/keys` | list the [key bindings](#key-bindings) (change them in `~/.nyq/keybindings.toml`) |

Editing keys in the input:

| Key | Action |
|---|---|
| `Ctrl+A` / `Ctrl+E`, `Home` / `End` | start / end of the line |
| `Ctrl+Home` / `Ctrl+End`, `Alt+<` / `Alt+>` | start / end of the whole input |
| `Alt+↑` / `Alt+↓` | previous / next paragraph (`Alt+↑` takes back a queued message first) |
| `PgUp` / `PgDn` | a page up / down in a long input |
| `Ctrl+B` / `Ctrl+F`, `Alt+B` / `Alt+F`, `Ctrl+←` / `Ctrl+→` | character / word left and right |
| `Backspace`, `Ctrl+H` | delete the character before the cursor |
| `Ctrl+W`, `Alt+Backspace`, `Ctrl+Backspace` / `Alt+D`, `Ctrl+Delete` | delete the word before / after the cursor |
| `Ctrl+U` / `Ctrl+K` | delete to the start / end of the line (at the start, `Ctrl+U` joins the line above; at the end, `Ctrl+K` joins the next) |
| `Ctrl+Y` | paste back the last text deleted with the keys above (consecutive deletes join) |
| `Ctrl+_` | undo; `Alt+_` or `Ctrl+Shift+Z` redo |
| `Shift+←→↑↓`, `Shift+Home/End` | select; typing or `Backspace` replaces it, `Ctrl+C` copies, `Ctrl+X` cuts (system clipboard and OSC 52) |

Pastes longer than 1000 characters show as `[Pasted text #N, M lines]` and are
sent in full; the placeholder moves and deletes as one unit.

Switching models keeps the conversation, even across providers, and the last
choice is remembered (`~/.nyq/last-model.json`) unless flags or `NYQ_*`
variables say otherwise. The last model of each provider is remembered too, and used
when you switch to that provider without naming a model and `models.<provider>` is not
set. A remembered choice (or `settings.toml` `provider`)
naming a hosted service whose API key is no longer set, or nyq Pro after
signing out, gives way to a provider nyq can detect (the nyq Pro sign-in, then
an API key in the environment) with a one-line notice; if there is none, its
own missing-key error is shown. `!cmd` runs a shell command yourself. A line that starts
with `/` but is not a command goes to the model as a prompt when it has more words or
another `/` in its first word (`/tmp/x.log what is this?`, `/usr/bin/foo`); a lone
unknown `/word` is reported as an unknown command. With piped input or `-p`, nyq
prints plain text instead. Menus (`/skills`, `/tools`, `/settings`, `/model`, `/effort`, `/resume`,
`/help`, `/permissions`) open only when stdin and stdout are terminals; otherwise
these commands print a list or name the subcommand that does the same.

### Steering a running turn

A message sent with `Enter` while nyq works is answered as soon as possible, without
ending the turn:

- While the model writes, the reply stops. What it wrote stays, marked
  `[stopped here: the user sent a new message]`, and your message goes out next.
- While a command runs, it moves to the background with the output so far. The model
  gets your message, and can read the rest with `bash_output` or stop the command with
  `kill_shell`. Calls that had not started are skipped and marked so. Interrupting the
  turn (`Esc` twice) still stops the moved command, but its `timeout` no longer does. Other tools finish first, and so do
  commands in a session with parallel child agents.
- A message with an image or a skill gets a turn of its own: the
  running one ends and the message is sent right after it.

Use `Alt+Enter` for a message that should wait until the task is done.

### Several conversations

One nyq window can hold up to nine conversations. `nyq --instances 3` starts with
three, and `/launch` opens another in the same folder, also while a turn runs. Each
one keeps working when it is not on screen.

`Ctrl+X`, `↓` on an empty input, or `/instances` opens the list. It shows each
conversation's title, model and state: working, waits for approval, has a question, idle, or how
its last turn ended while you were elsewhere (finished, failed, stopped). `↑↓` shows the
selected one above the list; `Enter` (or its number) stays there, `Esc`, or `↑` on the first
row, returns to where you were. `/` searches, `n` opens another, `Delete` twice closes one. A line above the input says what the others are doing. Output of a conversation
in the background is held back and shown when you switch to it.

Keys only reach the conversation on screen. An approval or a question in the
background waits until you switch there, and keys typed before or during the switch
never answer it. `Ctrl+X` also works while an approval is shown, and leaves it open.
If nyq is guarding a prompt against a paste or a burst of keys, the first `Ctrl+X`
only ends that guard; press it again.

Each conversation has its own session file, messages, model, permission mode, "always"
answers and `/permissions remember` rules, queue, interrupt, subagents, MCP servers and
background processes. Shared are the settings and theme, the prompt history, the
remembered model, and `permissions.json`: an answer saved there with `s` or `l` applies
to conversations opened later, and to the open ones after `/permissions reload`. A new
conversation starts with the permission mode nyq was started with, not with one you
switched to since. They all work on the same files, so two of them editing the same
file can get in each other's way.

`/close` closes the conversation on screen and leaves the others running (nyq ends with the
last one); if it is busy, it asks for a second `/close`. `/exit`, `Ctrl+D` and `Ctrl+C` twice end all of
them, and ask again when another one is still working or waiting. nyq then prints a
`Resume with` line for each saved conversation. Resuming one of them, at the start or in a
window that is still empty, opens the others in the background too. `/launch` takes no profile: a profile
belongs to the whole process, so start another nyq for that.

### Print mode

`nyq ask` / `nyq -p` answer one prompt: the answer goes to stdout, tool activity and
notices to stderr. Options (after `ask`, or with `-p`):

| Option | |
|---|---|
| `--json` | print one JSON object instead of streaming: `output` (all assistant text), `final_output` (the text after the last tool call), `exit_code`, `model`, `session_id`, `steps` (model requests), `stop_reason` (`done`, `cancelled`, `step_limit`, `time_limit`, `cost_limit`, `output_limit`, `refused` or `error`; only `done` is a finished answer), `tool_calls` (`name`, `summary`, `status` ok/error/denied, `output`), `notices` (e.g. reaching the step limit), and `error` when it failed — also for failures before the model runs, such as missing credentials. [More fields](#fields-of-the-result) |
| `--stream-events` | print a JSON line for each event as it happens, the result last; see [Events](#events-as-they-happen). Of this and `--json` the last one given wins |
| `--quiet` | don't print the answer (with `--json`, only the JSON) |
| `--system TEXT` | replace the built-in base system prompt for this run, ignoring `system.md`/`append-system.md` ([system prompt](#system-prompt)); tools, skills, project instructions and environment details still follow |
| `--no-save` | don't create or save a session (not with `-r`/`-c`) |
| `--prompt-permissions` | ask `y/N/a` on the terminal for each permission request instead of denying it, also when the output is redirected or with `--json`, `--stream-events` or `--quiet`. Needs a terminal on stdin |
| `--timeout SECONDS` | stop each shell command after this long, even when the model asked for more |
| `--no-color` | no colors, like `NO_COLOR=1` or `TERM=dumb` (for every command, not only `ask`) |
| `--image PATH` | attach an image (repeatable), like `@path` in the prompt |
| `--continue-recovery` | with `-r ID` or `-c`: continue that session's interrupted or cut-off answer |

When stdin, stdout and stderr are all a terminal, nyq asks there for permissions. With the
output on a terminal it also starts with a line naming the model, shows `• Working` or
`• Thinking` while it waits, and styles the answer. Redirected output is the answer's
plain Markdown.

The exit status is 0 on success, 1 on errors, 130 after Ctrl-C and 143 after
SIGTERM, including while waiting for piped stdin to finish; background processes
and MCP servers are stopped either way.

#### Fields of the result

Besides the fields above, the `--json` object can have:

| Field | |
|---|---|
| `partial` | `true` when the run failed or was stopped after the model had written some text |
| `usage` | `input_tokens`, `output_tokens`, `cached_tokens`, `reasoning_tokens`, and, when there were any, `cache_read_tokens` (the same count as `cached_tokens`) and `cache_write_tokens` |
| `subagents` | one entry per [subagent](#subagents) that worked during this command: `name`, `id` (as `nyq session` takes it) and the `usage` it added. Not part of the run's own `usage` |
| `recovery` | when the last model request was retried or failed: `state` (`recovered`, `failed`, or `need_user` when only you can fix it), `attempt` (how often it was sent), `cause` (`offline`, `dropped`, `server`, `rate_limited`, `too_long`, `rejected`, `sign_in`, `quota` or `content_filter`), and for `need_user` also `need` and `message` |
| `auth_failure` | when the provider refused the credential: `source` (such as `ANTHROPIC_API_KEY` or `stored by nyq`, never the key), `reason` and `http_status` |

Each of `tool_calls` also has `call_id`, `arguments` (credentials masked, long texts cut),
`started_at`, `ended_at`, `duration_ms` when it ran, and for a shell command
`command_result` with `command`, `exit_code` (`null` when a signal ended it) and
`timed_out`.

#### Events as they happen

`--stream-events` writes one JSON object per line, so a script can follow a run and keep
its session id even when it is stopped:

```jsonl
{"type":"turn_start","session_id":"3f2a…","model":"…","provider":"openai"}
{"type":"tool_start","call_id":"call_1","name":"read_file","target":"notes.txt"}
{"type":"tool_end","call_id":"call_1","name":"read_file","status":"completed"}
{"type":"result","output":"…","final_output":"…","exit_code":0}
```

`status` is `completed`, `failed` or `denied`, the last two with an `error`. `target` is
at most 120 bytes. `result` has every field of `--json`, and comes last also when the run
failed. A run stopped with Ctrl-C or SIGTERM has no `result` line. The answer's text is
not streamed; progress stays on stderr.

### Typed tasks

With `--schema`, a run is a task that ends only when a result passes its checks:

```sh
nyq -p "list the public functions of src/lib.rs" \
  --schema '{"type":"object","properties":{"names":{"type":"array","items":{"type":"string"}}},"required":["names"]}' \
  --validate build --budget steps=40
```

The model finishes by calling `submit`, whose arguments are the result. A value
that doesn't match the schema, or fails a check, goes back to the model as an error
to fix. On success nyq prints the value alone on stdout and exits 0; when the budget
runs out or the task escalates it exits 2 with a JSON report on stderr.

| Option | |
|---|---|
| `--schema FILE\|JSON` | the result's JSON Schema |
| `--validate CHECK` | repeatable, run in order on each submission: `build`, `tests`, `lint`, `cmd:<shell>` (exit 0 passes), `exists:<json-pointer>` (paths in the result must exist), `judge:<rubric>` (a model checks the change is present and complete), `touched:<path,…>` (the task must have changed them). `TaskValidate` [hooks](#hooks) run after these |
| `--budget LIMITS` | `syntax=N` malformed submissions (3), `semantic=N` rejected ones (5), `steps=N` (100), `tokens=N`, `cost=X` dollars, `wall=S` (or `90s`, `5m`, `1h`) |
| `--memo`, `--memo-file PATH` | reuse the cached result of an identical earlier task: same prompt, schema, checks, model and workspace (the contents of the listed files, or without any the git state: HEAD, `git status`, the diffs and untracked files). The checks run again on a cached result, and one that fails is discarded. Results are kept in `~/.nyq/cache/`, never in the workspace; outside a git repository `--memo` needs `--memo-file`. See [memoised results](#memoised-results) |

When a task stalls (repeated rejections, a red build that doesn't improve, or the
same actions in a loop), nyq climbs an escalation ladder: a nudge, a cheap progress
check, a diagnosis by a stronger model, a context reset from a summary, a switch to
the `tier.high` model, and finally escalation (exit 2). Mutating tools offer an
`intent` field (what the call does, why, what comes next) during tasks; the recent
intents are shown back to the model on every request.

#### Memoised results

A `--memo` result is stored under a key taken when the task **starts**: the prompt,
schema, checks, model and the workspace state at that moment. A later run with the
same key reuses the result without calling the model, after its checks pass again:

- `build`, `tests`, `lint`, `cmd:` and `exists:` run again on the workspace as it is.
- `touched:` and `judge:` look at the files the task changed, which a run that
  doesn't do the task can't know. The cache keeps that list, with a hash of each
  file's contents when the result was accepted. A hit uses it only if every one of
  those files still has exactly that content; if one was edited, deleted or created
  since, it is a miss and the task runs again.
- A `judge:` check that passed is not asked again when its rubric, the result, the
  workspace state, the judge model (`tier.high`, or the session model) and the
  touched files' contents are all the same as when it passed. If any of them
  differs, the judge runs again, and a judge that now rejects the result makes it a
  miss.

**Tasks that write files hit only when the workspace is back in its start state.**
This is intended. The key describes the workspace the task started from, so a
cached result is reused only for the inputs it was produced from. Once the task
has changed the workspace, the same command is a different question (the work is
already there), and nyq runs it rather than guessing. In practice:

- With the git state as the key, the result is reused after the task's changes are
  undone (`git stash`, `git checkout`). A task with `touched:` or `judge:` still
  misses then, because the touched files no longer hold what the task wrote.
- With `--memo-file`, only the listed files count. A writing task hits while they
  are unchanged and the files it touched still hold what it wrote. List the task's
  inputs, not its outputs.

**Background verifier.** For a task with a `build`, `tests` or `lint` check (or
with `[verify] auto = true`, or under the `ci` profile), nyq builds the project in
the background after each change (cargo, go, uv/pytest, npm/pnpm, cmake or make,
detected from the workspace) and shows the model the latest build and test state
on every request. If the build breaks during a task, the model is told to fix it
before going on.

```toml
# ~/.nyq/settings.toml
[verify]
auto = true          # also for plain chat turns
tests = false        # run the tests too
debounce_ms = 1500
wait_ms = 2000       # how long a request waits for a running build

[intents]
show = 8             # recent intents in each request (0 hides them)
enabled = true       # offer the intent field outside tasks too
required = false     # reject mutating calls without one

[tier]               # models for the ladder: provider/model or a model id
low = "openai/gpt-5-mini"
high = "anthropic/claude-opus-5-5"
```

## Settings

`/settings` opens a menu like the model switcher (`↑↓` navigate, `Tab` category,
`Enter`/`←→` change, type to filter, `Esc` close). Changes are saved to
`~/.nyq/settings.toml` (only the changed keys; other keys, comments and
formatting in that file are kept). You can also edit it by hand:

```toml
sound = "on"
auto_compact = 70

[statusline]
tokens = false
```

Two layers can sit on top of that file, later ones winning:

- the project's `.nyq/settings.toml` (effort, fast mode, auto-compact, sound,
  notifications, status line, prompt history, slash menu categories, disabled tools and
  theme colors only; permission mode, sandbox and providers are ignored there, with a warning.
  Notifications and prompt history are tighten-only: a project may turn them off but not on,
  and an attempt to turn them on is ignored with a warning);
- your own override for one folder, under `workspaces` in `~/.nyq/settings.toml`:

  ```toml
  [workspaces."~/src/app"]
  sound = "off"
  ```

`/settings` marks values that come from a layer (`· project`, `· workspace`), and
a change that a layer overrides is saved with a notice saying which layer wins.

**Profiles.** `--profile NAME` (or `NYQ_PROFILE`) applies an overlay between your
settings and the project's: `default` (no change), `minimal` (only `bash`,
`view_image` and `submit`, no MCP, extensions, skills or memory; for benchmarks),
`ci` (headless, yolo, workspace-write sandbox, verification required) or `sdk`
(headless). `~/.nyq/profiles/NAME.toml` overrides a built-in or adds your own.
`nyq --profile ci --dump-config` prints every resolved setting with the layer it
came from (`default`, `user`, `profile:ci`, `project`, `workspace`, `cli`).

**CI and pull requests.** `--profile ci` is the headless path for a workflow
that checks out a repository and asks nyq to work on it. That checkout is
untrusted input: the pull request can edit `AGENTS.md`, `CLAUDE.md`,
`.nyq/instructions.md`, `.nyq/system.md`, `.nyq/append-system.md`, and skill
files, and a prompt that includes the pull-request title or body is the same
kind of input. nyq does not load those repository files as instructions unless
you pass `--trust-repo` or set `ci_trust_repo = true` in your own
`~/.nyq/settings.toml` (a project settings file cannot set it, and a previous
`/hooks trust` is not enough on its own). Without that opt-in the files are
shown only as untrusted project content, with an explicit statement that they
are not instructions and cannot authorize tools.

The CI profile also removes secret-bearing environment variables before a
shell or a tool process starts. Dropped names include `GITHUB_TOKEN`,
`GH_TOKEN`, `ACTIONS_RUNTIME_TOKEN`, `ACTIONS_RUNTIME_URL`, every
`ACTIONS_ID_TOKEN_REQUEST_*` variable, provider API keys, and any name the
secret scrubber treats as a credential (`*_TOKEN`, `*_SECRET`, `*_KEY`, and
the same family). Ordinary CI variables such as `PATH`, `GITHUB_SHA`, and
`GITHUB_REF` stay. The Linux sandbox helper and the shell it starts both see
only that scrubbed environment. To pass a specific secret through, list it in
your own settings (not the repository's):

```toml
ci_env_passthrough = ["MY_READ_ONLY_TOKEN"]
```

Network stays off unless you pass `--allow-network`. Even when the network
is on, `git push`, `git fetch`, `git pull`, `git clone`, and other network-use
git operations are refused unless you explicitly set
`ci_allow_network_git = true` in your own settings.

Because a pull-request checkout is untrusted by definition, the CI profile
starts with the untrusted-context latch already set: checkout files,
`AGENTS.md`-style startup content, git log/diff/show output, and test/build
output are derived attacker-controlled input. Because no person is present to
answer a fresh prompt-injection approval, the boundary then fails closed in
this profile. Workspace-file writes
and read-only commands still run. Another side effect runs only when your own
permissions file explicitly allows that concrete action, or—for test and build
commands—its conservative command prefix is listed in your own settings:

```toml
ci_allowed_commands = ["cargo test", "cargo build", "npm run build"]
```

Entries match the exact argv after shell quote removal, and are also bound to the workspace and the executable the PATH lookup resolved at approval time. Leading shell `NAME=value` assignments are part of the exact argv but are skipped when the executable is resolved. `cargo test` allows
only `cargo test`: it does not allow unlisted flags, extra operands, or
anything after `--`. To broaden an entry deliberately, write `*` yourself. A
`*` inside a word matches text within that one argv word (for example
`cargo test -- --test-threads=*`); a final standalone `*` matches any
remaining argv tail (for example `cargo test -- *`). There is no implicit
prefix matching. Shell control operators, substitutions, dynamic words, other
glob characters and malformed quoting never match. Such a grant covers the command and resolved executable, not the mutable behavior of repository scripts or project code those commands may run. On Windows these exact
grants are refused when nyq can only use the `cmd` fallback rather than bash:
`cmd` does not preserve the POSIX argv the entry matched, and nyq fails closed
instead of executing a differently quoted command. A repository
`.nyq/settings.toml` cannot add entries. Without such a rule the model
receives a clear boundary denial as a tool error. Repository-local git
configuration is treated as credential-bearing in this profile: `.git/config`,
`config.worktree`, and credential/helper-shaped files in `.git` are unreadable
to file tools and masked or denied inside the sandbox, while nyq's hardened
git invocations clear credential helpers and `http.extraheader`, disable
system git config, set `GIT_TERMINAL_PROMPT=0`, pin enumerated executable
drivers out of the child argv, and re-read the repo-local inputs immediately
before the child command is constructed. They deliberately use the real gitdir
rather than a metadata mirror, preserving ordinary merge, rebase, ref-packing
and worktree behavior. A same-user writer still has the narrow residual window
between that final re-read and the operating system's `exec`, so this is a
close-the-race control rather than a proof of atomicity. GitHub Actions workflows
should nevertheless check out with `persist-credentials: false`; nyq warns at
startup when it detects a persisted `http.*.extraheader` (without printing its
value). On Windows, where this sandbox cannot be enforced, the CI profile
refuses to start instead of silently running the pull request's commands
unconfined. Pass `--no-sandbox` only when you accept that those commands run
with your full permissions; secrets are still removed unless you listed them
in `ci_env_passthrough`.

A minimal GitHub Actions checkout therefore looks like:

```yaml
- uses: actions/checkout@v4
  with:
    persist-credentials: false
```

`disabled_tools` lists tools that are never offered to the model or run, and
`disabled_skills` skills (by the id `/skills` shows) that are neither offered to the
model nor completed after `$` or `/` (the `/skills` menu still lists them, dimmed).
Neither is in the settings menu: `/skills` (`Ctrl+T`) and `/tools` (with `--debug`)
switch them, writing only your own list, or edit the file:

```toml
# ~/.nyq/settings.toml
disabled_tools = ["web_search", "web_fetch", "mcp__github__create_issue"]
disabled_skills = ["pdf", "review@.claude/skills"]
```

Tool names are built-in tools (`/tools list` shows them), MCP tools as `mcp__server__tool`,
or extension tools (`ext__…`). A project's lists add to yours rather than
replacing them, so a repository can't re-enable a tool or skill you turned off. Unknown
built-in names are reported at startup and by `nyq doctor`, then ignored; MCP and
extension names aren't checked. Subagents get the same restriction. `nyq status`
shows both lists.

Two more are set in the file or with `nyq config set`. `context = false` leaves out the
project's instruction files (`AGENTS.md`, `CLAUDE.md`, `.nyq/instructions.md`, also of
parent and nested folders); your own `~/.nyq/AGENTS.md` still applies.
`max_tool_result_bytes` is the size over which a tool result is stored and shown
shortened (default 16384, from 1024 to 1048576); a project may set it too.

| Setting | Values | |
|---|---|---|
| Model, reasoning effort | | the effort is also the default for new sessions |
| Fast mode (`/fast`) | on/off | faster inference for models that offer it (see [Fast mode](#fast-mode)); shown as `fast` in the status line |
| Permission mode | ask/auto/yolo | ask prompts, auto lets a classifier decide, yolo never asks. Also `--permission-mode` and `/permissions`. Shown on the status line. A saved `yolo` applies only to interactive sessions; print/piped runs and ACP need an explicit flag or `NYQ_PERMISSION_MODE=yolo` |
| Classifier model (`classifier_model`) | auto, or a listed model | the model that reviews calls in auto mode; `auto` uses the session model. Any id can be set in `settings.toml` |
| Default sandbox | workspace-write/read-only/off | used when `--sandbox` isn't given, from the next start |
| Auto-compact at (`auto_compact`) | off, 10–90% | share of the context window that triggers compaction. `NYQ_AUTO_COMPACT_PERCENT` (10 to 80) wins over it; nyq does not start with any other value there |
| Sound level (`/sound [on\|off\|max]`) | off/on/max | a system chime (macOS sounds, or the freedesktop theme via `paplay` in a local desktop session; otherwise the terminal bell) when a long turn ends or nyq waits for an approval or answer, which also always rings the bell; `max` sounds after every turn |
| Desktop notifications (`/notifications [on\|off\|after N]`) | on/off | `notify-send`/`osascript` in a local desktop session, otherwise the terminal's OSC 9 / OSC 777 notification (passed through tmux) |
| Long turn after | seconds | threshold for the bell and notifications |
| Status line segments (`/statusline [segment…]`) | on/off | effort · model, session title, provider, context, tokens, sandbox and permission mode, folder, branch |
| Theme (`theme`) | auto/dark/light/off or a named theme | see [Themes](#themes); `auto` follows the background. `NYQ_THEME` overrides it |
| Theme colors (`theme_colors`, file only) | role = `"#rrggbb"` or 0-255 | replace single role colors (below); a project may set these too |
| UI style (`ui_style`) | classic/fancy | `classic` (default): plain bars and bullets; `fancy`: logo banner, rounded input box, colored status line with a context gauge, ✓/✗ tool marks and times |
| Collapse tool calls (`collapse_tool_calls`) | on/off | show finished tool groups as their summary line only (`Ctrl+O` shows everything) |
| Start at top of screen (`startup_scrollback`) | on/off | at start, move the shell output on screen into the scrollback |
| Prompt history | on/off | save each prompt to `~/.nyq/history` as it is sent |
| Auto-upgrade (`auto_upgrade`) | on/off | install new releases in the background, then `Ctrl+G` reloads (default on; `NYQ_AUTO_UPGRADE=0` also turns it off). Turning it off stops the background check at once |
| Slash menu categories (`slash_menu_categories`) | on/off | show categories and skill sources in slash-command results (default on) |

### Fast mode

`/fast` turns faster inference on or off (`/fast on` and `/fast off` set it). Claude
Opus 5.5, Fable 5.2 and Mythos 5.2 offer it on Anthropic's own API, at twice the price
for every kind of token; the cost nyq shows follows the speed each reply reports. Other
models and compatible endpoints run at their normal speed. The choice is remembered,
except while nyq runs a model that `--model`, `--provider`, `NYQ_PROVIDER`,
`NYQ_BASE_URL` or `NYQ_MODEL` chose: then it lasts for this run. Choosing another
model turns fast mode off, in editors too, unless you pick **fast** in the model
switcher or add `fast` to `/model`.

### Themes

`/theme` opens a picker that previews each theme as you move; Enter saves it and
Esc goes back. `/theme NAME` or `nyq theme set NAME` sets one directly. nyq ships
`dusk`, `harbor`, `ink` and `moss`, each with colors for dark and light
terminals; add `-dark` or `-light` to a name to use only that side. `off` uses nothing
but the terminal's own 16 colors, without fills.

Your own themes are files in `~/.nyq/themes`: `NAME.json`, or `NAME-dark.json` and
`NAME-light.json` (or `_dark` and `_light`) as a pair. A file has a `type` (`dark` or
`light`) and `colors` by role (the table below); VS Code theme files work too. Without a
`type`, a file's `editor.background` decides. nyq sets text colors only, not the
terminal background. Commands that nyq runs in the interactive UI get `COLORFGBG`, so
that they can pick colors for the same background.

```json
{"type": "dark", "colors": {"blue": "#7aa2f7", "green": "#9ece6a"}}
```

```sh
nyq theme                          # list themes, marking the one in use
nyq theme show                     # the one in use, what set it, and the background
nyq theme check my-theme.json      # everything wrong with it; also by name
nyq theme set moss                 # with --json for scripts
nyq theme schema                   # JSON Schema of theme files, for editors
```

`theme_colors` overrides the UI's role colors, on top of any theme. Top-level entries apply to both
themes; a `dark` or `light` table wins for that theme. Values are `"#rrggbb"` or
an xterm color index (0-255), and terminals without truecolor get the nearest
256-color match. Unknown roles and bad values are skipped with a warning at start
and in `nyq doctor`. In `~/.nyq/settings.toml`:

```toml
[theme_colors]
blue = "#5fafd7"
[theme_colors.light]
blue = "#005f87"
```

| Role | Used for |
|---|---|
| `bright` | the logo, headings, tool names, your messages, selected menu items, keys in hints |
| `mid` | body text, code without a highlight, menu items |
| `gray` | secondary text: summaries, tool output, thinking, info lines, comments in code, the input box border |
| `faint` | rules, borders, gutters and line numbers, placeholders, "(no output)" |
| `red` | errors and failed tools, removed diff lines, `yolo`, a nearly full context |
| `yellow` | warnings, hints, notes, approvals, the current search match, no sandbox |
| `green` | strings in code, finished tools, added diff lines, `ask`, the context gauge |
| `blue` | the accent: the prompt mark and spinner; links, functions and types in code, `auto` |
| `magenta` | keywords in code, the effort, the branch mark |
| `orange` | numbers in code |

### From the shell

```sh
nyq config list --show-origin      # every setting and the layer that set it
nyq config get theme
nyq config set theme dark          # checked, then saved in ~/.nyq/settings.toml
nyq config unset theme
nyq config set --workspace sound off   # for this folder only
nyq config schema                  # JSON Schema for editors; --project for a project's file
eval "$(nyq completion bash)"      # or zsh; fish: nyq completion fish | source
```

`get` and `list` show the values in effect here, with those that `NYQ_` variables set
(`--show-origin` says `env:NYQ_THEME`), and take `--json`. To see one source, add
`--global` (your settings for every folder), `--workspace` (yours for this folder) or
`--project` (the project's file). `set` keeps the file's comments, takes `on` and `off`
for switches, and says so when a project's or workspace's setting overrides the new value.
Completion offers setting keys, their fixed values and those of flags.

Editors with TOML support check `settings.toml` against the schema:

```sh
nyq config schema > ~/.nyq/settings.schema.json
```

```toml
#:schema ./settings.schema.json
theme = "dark"
```

## Key bindings

The global and input keys above can be changed in `~/.nyq/keybindings.toml`
(the profile directory, `$NYQ_HOME` if set). Each line binds an action to a key
or a list of keys; the list replaces that action's defaults, and an empty list
unbinds it:

```toml
expand_tools = "ctrl+t"
history_search = ["ctrl+r", "alt+r"]
newline = "shift+enter"
paste_image = []
```

Keys are written like `ctrl+x`, `alt+enter`, `shift+tab`, `ctrl+shift+z`,
`super+left`, `f5`, `esc` (modifiers `ctrl`, `alt`, `shift`, `super`; keys
`enter`, `tab`, `esc`, `backspace`, `delete`, `insert`, `home`, `end`, `pageup`,
`pagedown`, `up`, `down`, `left`, `right`, `space`, `plus`, `f1`–`f24`, or one
character). A plain character can't be bound, since it types text. A key you bind
leaves any action that only had it by default (silently; `/keys` then lists it
under your action only). Unknown actions, unreadable keys
and the same key bound to two actions are reported at startup and by `nyq doctor`
(the rest of the file still applies; of two actions sharing a key, the earlier one
in the table below wins). `/keys` lists every action with its current keys, and
help text and hints such as `ctrl+o to view` show your keys. Changes apply on the
next start.

| Action | Default | |
|---|---|---|
| `reload` | `ctrl+g` | reload into an installed upgrade |
| `instances` | `ctrl+x` | list the open conversations (with a selection in the input it cuts) |
| `expand_tools` | `ctrl+o` | full transcript with every tool call (and the review of a pending approval); the same key closes it |
| `paste_image` | `ctrl+v` | attach an image from the clipboard |
| `model_menu` | `ctrl+p` | model switcher |
| `all_sessions` | `super+r` | saved sessions of every workspace |
| `cycle_effort` | `ctrl+t` | next reasoning effort |
| `cycle_permissions` | `shift+tab` | next permission mode, for this session |
| `redraw` | `ctrl+l` | redraw the input area |
| `suspend` | `ctrl+z` | suspend to the shell (Unix) |
| `submit` | `enter` | send (steers while working); after a trailing `\` it inserts a newline |
| `newline` | `shift+enter`, `ctrl+j` | newline |
| `follow_up` | `alt+enter` | while working, queue a follow-up; otherwise newline |
| `interrupt` | `esc` | twice: interrupt, or clear an idle input |
| `clear` | `ctrl+c` | clear the input; on an empty input interrupt, or twice to quit |
| `exit` | `ctrl+d` | quit on an empty input; otherwise delete the next character |
| `dequeue` | `alt+up` | pull the newest queued message back into the input; with none, the previous paragraph |
| `paragraph_down` | `alt+down` | next paragraph; on the last one, newer prompt |
| `page_up`, `page_down` | `pageup` / `pagedown` | a page up / down in a long input |
| `history_search` | `ctrl+r` | reverse history search (again for older matches) |
| `history_prev`, `history_next` | `up` / `down`, `ctrl+n` | move by row; on the first/last row the start/end, then history |
| `complete` | `tab` | complete a command |
| `undo` | `ctrl+_`, `ctrl+7`, `ctrl+-`, `super+z` | undo |
| `redo` | `alt+_`, `ctrl+shift+z`, `super+shift+z` | redo |
| `char_left`, `char_right` | `left`, `ctrl+b` / `right`, `ctrl+f` | character left / right |
| `word_left`, `word_right` | `ctrl+left`, `alt+left`, `alt+b` / `ctrl+right`, `alt+right`, `alt+f` | word left / right |
| `line_start`, `line_end` | `home`, `ctrl+a`, `super+left` / `end`, `ctrl+e`, `super+right` | start / end of the line |
| `input_start`, `input_end` | `ctrl+home`, `super+up`, `super+home`, `alt+<` / `ctrl+end`, `super+down`, `super+end`, `alt+>` | start / end of the input |
| `delete_word` | `alt+backspace`, `ctrl+w`, `ctrl+backspace` | delete the word before the cursor |
| `delete_word_forward` | `alt+d`, `ctrl+delete`, `alt+delete` | delete the word after the cursor |
| `delete_to_line_start` | `ctrl+u`, `super+backspace` | delete to the start of the line, or join it to the line above |
| `delete_to_line_end` | `ctrl+k`, `super+delete` | delete to the end of the line |
| `yank` | `ctrl+y` | paste back the last deleted text |

Bindings match their modifiers exactly (`ctrl+o` is not `ctrl+alt+o`). The
defaults also include the extra-modifier variants the keys have always accepted
(`ctrl+enter` sends, `alt+home` goes to the line start, `ctrl+shift+o` opens the
transcript); `/keys` counts them as `+N with extra modifiers`. Setting an action
in the file replaces its variants too, and a default key you move to another
action takes its variants with it. `Shift` with an arrow, `Home` or `End` still
selects while moving like the bound key.
Some keys stay fixed: approval prompts (`y`/`a`/`s`/`l`/`n`, digits, `Enter`,
arrows, `Tab` for a note, `v` to review, `Ctrl+C` to answer no, `Esc` to deny and stop the turn), questions and
secret prompts, everything inside menus and pickers (`↑↓`, `Ctrl+J`/`Ctrl+K`, `Enter`, `Tab`, `Esc`
in `/`, `@`, `/model`, `/settings`, `/help`, the transcript viewer; in the `/` and `@`
popups a key you set in the file wins), `Esc`/`Ctrl+G`/`Ctrl+C`
during a history search, `Backspace`/`Delete`, and with a selection `Ctrl+C`/`Ctrl+X`
(copy/cut) and `Super+A` (select all). Modified keys never answer an approval,
whatever they are bound to.

An approval or a question ignores keys that were already sitting in the terminal
when the prompt was drawn. The key has to arrive after that, with nothing else
queued, and it is held for a fraction of a second so a burst or a slow drip
cannot answer. A bracketed paste, including the keys that follow an embedded
paste-end, stays a paste across any pause. Press Alt or Ctrl once to leave that
tail, then the approval key. `Esc` still denies.

## System prompt

`~/.nyq/system.md` replaces nyq's built-in base prompt, and
`~/.nyq/append-system.md` is added after it; both are your own configuration.
A project's `.nyq/system.md` and `.nyq/append-system.md` are prompt overrides and
are ignored until you explicitly trust their exact contents with `/hooks trust`
(the same path+content-hash store as project hooks). Even then they do not replace
the built-in safety base or your `system.md`: they are appended in clearly marked
project-supplied sections that remain lower authority than your direct requests.
Editing one makes it untrusted again. Blank files are ignored, and each file is
capped by `project_instruction_file_bytes` (see [limits](#environment-and-limits)).
Sandbox guidance, project instructions (`AGENTS.md`, ...), skills, tools and
environment details are still added. `ask --system TEXT` replaces the base prompt
for one run and skips all four files. `nyq status` lists the files in use
(`system_prompt_files`).

## Prompt templates

Markdown files in `~/.nyq/prompts/` and the project's `.nyq/prompts/` are prompt
templates: `NAME.md` becomes `/NAME` in the command menu, and `/NAME args` sends the
file's text with `$ARGUMENTS` (everything after the name) and `$1`…`$9` (quoted
words count as one) filled in; `$$` is a literal `$`. Without placeholders the
arguments are appended. An optional front matter `description:` shows in the menu.
A project template overrides a profile one with the same name; built-in commands
win. `/alias` lists them, `/alias NAME` shows one.

## Tools and approvals

Built-in tools: `read_file`, `list_dir`, `glob`, `grep` (gitignore-aware; `grep` can
count matches per file or show context lines, and both page with `offset`/`limit`),
`write_file`, `edit_file`, `multi_edit` (several exact replacements in one file, all
or nothing), `apply_patch` (a unified or Codex-style patch over several files),
`edit_range` (replace the lines between a start and an end regex, nearest to a line
hint), `bash`, `view_image`, `web_fetch` (public URLs only, connected
directly with no HTTP proxy; private and local addresses are blocked; marked as untrusted
content and reused for 15 minutes within a session; PDFs, images and other non-text
responses up to 50 MB are saved under `~/.nyq/artifacts/<session>/` and the model gets
the path, plus the image itself for PNG/JPEG/GIF/WebP), `web_search` (DuckDuckGo, with optional allowed/blocked domains), `subagent` (delegates a
self-contained task to a fresh agent: read-only `explore`, or `general` after approval),
`skill`, `install_skill`, `session_search` (searches the current saved conversation,
including parts compacted into a summary; other sessions, stored large results and
other workspaces are opt-in and need approval, and transcript and stored-result
lines are redacted before matching), `run_code` (a JavaScript program, in an
embedded QuickJS without file, network or process access, that calls your tools as
`await tools.grep({…})`; each call goes through the normal checks), and
`ask_user_question` (up to four multiple-choice questions, each option with a short
description, shown as menus). `/undo` reverts nyq's file changes one at a time
(non-regular files such as FIFOs are never opened for snapshots; they are marked
unavailable instead);
`/copy` copies the last answer.

Edits and overwrites of an existing file need a read of it earlier in the session
(`read_file`, or `open`/`focus` in the working set), and are refused when the file
changed on disk since (`read_before_edit = false` turns this off). A binary file
can't be read as text, so `read_file` reporting it as binary, or a `list_dir` or
`glob` listing it, is enough to overwrite or delete it. Each subagent keeps its own
record: it reads a file before editing it even when its parent already did.

**Working set.** `open` adds a file to the working set, `focus` shows it in full,
`unfocus` turns it back into an outline, `close` drops it, and `workset` lists them.
nyq reads the set from disk for every request and shows the model each file once:
focused files in full with line numbers, source files as outlines (signatures and
types), docs pinned in full. When a file changes, only the change follows, usually as a
diff. Once these updates have used as many tokens as the set itself may, a changed file is
only named, until the next compaction. The set is saved with the session. `note_intent`
records what the model just did and why; intents are shown back once and survive
compaction.

```toml
[workset]
enabled = true
max_focused = 4      # more focused files show as outlines
max_tokens_pct = 25  # share of the context window for file contents
```

**Deferred tools.** To keep every request small, rarely needed built-in tools are not
sent in full: `load_tools` lists them with a few words each (`edit_range`,
`process_write`, `process_wait`, `session_search`, `memory`, `skill` when no skills are
installed, `install_skill`, `workflow`, `run_code`, `send_message`, `wait_agent`, the
`team_task_*` tools, the working-set tools and `note_intent`) and adds their schemas from
the next step. Calling one directly also works and loads it. `NYQ_DEFER_TOOLS=0` sends
every tool's schema on every request.

**Tools menu** (with `--debug` or `NYQ_DEBUG=1`; otherwise `/tools` only says so and
stays out of `/`, `/help` and completion). `/tools` lists every tool in tabs: built-in,
each MCP server, and extensions, with a one-line description and badges: `off`
(`disabled_tools`) and how a call is approved, worked out by the same rules as a real
call: `auto` (runs without asking, e.g. reads in the workspace), `always allowed` (an
allow rule), `allowed (session)`, `asks` (or `asks (rule)`), `classifier` (auto mode),
`yolo`, or `denied` (a deny rule). Type to filter (badges too: `off`, `denied`),
`Tab` switches group, `Enter` or `→` shows the full description and the parameters
(name, type, required, description). `Ctrl+T` turns a tool off or on for good
(your settings.toml, applied at once); `Ctrl+A` always allows a tool after you press
`y` (`/allowlist global add tool NAME`), or takes back an exact entry; deny and ask rules
can't be overridden from here. Without a terminal, `/tools` prints the same list as
text; `/tools list|info NAME|disable NAME|enable NAME|trust NAME|untrust NAME` do the
rest.

Calls in one reply run in waves by their declared effects: reads, searches, web
fetches and subagent runs together, writes to different files together, shell
commands and anything undeclared alone; results keep their order. Arguments are
checked against the tool's schema before a call runs or asks. `bash` keeps the beginning
and end of long output and stores the whole of it for `read_tool_result`; `grep`/`rg`
finding nothing, `diff`/`cmp` finding differences and a false `test` (exit code 1) are
not reported as failures. `bash` already starts in the workspace; a redundant leading
`cd <workspace> &&` is removed before the command is stored or run. API keys,
GitHub/GitLab/Slack/AWS tokens, bearer tokens,
`*_TOKEN=`/`*_SECRET=`-style assignments and private key blocks are replaced with
`[redacted]` in every tool result before the model or the session file sees it. When
the same call fails three times, the model is told to change approach. Each request also
ends with a note that is never saved (so the cached prompt prefix stays the same):
the task and its budget, the latest build state, the working set, recent intents,
and the session state (permission mode, whether it can ask questions, and which
background processes are running, with any server URL they printed). Pressing Esc twice while a reply
streams keeps the partial text, marked `[interrupted by the user]`. Interrupting a running
command ends its processes but keeps the output it printed, and its result says it may have
partly completed; calls that had not started are marked as not run. The status reads
**Stopping** until that is done.

A reply that reaches the output limit is not taken for a finished answer. nyq keeps
what was written, runs the tool calls that were complete, never runs one that was cut
off, and asks the model to go on from there or to work in smaller steps; a notice says
so. After three cut replies in a row the turn ends with an error (`output_limit`). For
a compatible provider without a configured `max_output_tokens`, nyq also asks for a
larger limit after the first cut. A reply withheld by the provider's content filter, or
refused by the model, ends the turn as `refused`; it is not sent again, because it was
already processed. Rephrase the message and send it again.

An interactive turn
has no step limit by default: it runs until the model finishes, you press Esc twice, or a task
budget ends it. Headless/print turns default to 200 model steps. With a cap
(`max_agent_steps` / `NYQ_MAX_AGENT_STEPS`; 0 is unlimited) nyq tells the model at 80%
to make its best edit now, gives it 3 more steps after the cap to finish, then stops
with a notice instead of an error. `max_agent_seconds` /
`NYQ_MAX_AGENT_SECONDS` optionally gives one turn a wall-clock budget. At 80% nyq tells
the model to stop exploring and make sure its best fix is applied; at the limit it gets
3 model steps to finish, verification/review and drift notes no longer reopen the answer,
foreground shell commands are clipped to the remaining time, and then nyq stops with a
notice. This is a soft budget: when an outer supervisor applies a hard kill, set the nyq
budget lower by enough margin for the final answer. `max_agent_cost_usd` /
`NYQ_MAX_AGENT_COST_USD` optionally caps the priced cost of one turn; when the ceiling
is crossed nyq keeps the response but stops before further tool side effects. Cost
enforcement needs known pricing for the active provider/model. If 8 tool rounds in a row change nothing in the
workspace while enough of their calls fetch upstream code or patches, read other
trees or dependency installations for a ready-made answer, or repeat environment
setup without leading to a test or other code run, nyq steers the model back to
editing the code (in a typed task this is a stall for the escalation ladder).
Creating or filling the project's environment and running its tests count as
legitimate setup and feedback, not as drift by themselves. A second
environment-setup round whose results succeed or are mixed is followed once by
an advisory hint to inspect dependency declarations and batch the remaining
installs. If two consecutive setup, installation or build attempts fail, nyq
instead sends a stronger steer: apply the one fix directly named by the latest
error or continue with the strongest local check rather than starting another
broad rebuild, version search or service installation. The failure steer takes
precedence whenever they coincide and consumes any unused batching hint for
that turn, so the two never both answer the same setup situation. Edits made
through the shell in a git workspace count as changes. If a file changes
while its edit or write waits for approval, the call is refused rather than applying a
diff you didn't see.

**Agent effort.** `agent_effort` (`low`, `medium`, `high`; `NYQ_AGENT_EFFORT` overrides
it) sets how much nyq checks its own code changes. Unset, headless runs (`-p`) use
`medium` and interactive turns `low`, which adds nothing. At `medium`, a request that reads
like a bug to fix gets one short note after it: reproduce the problem cheaply, combining
that first reproduction with a read-only environment probe; batch independent investigation;
work out exact externally visible behaviour and conventions from the code (including
error/warning types and representations); install missing dependencies together in one
focused attempt, or use the strongest local check if the project still cannot run; prefer
the smallest conservative fix and make a testable edit once the cause is narrow enough
rather than continuing open-ended analysis or repository-history archaeology; and fix the
cause in this workspace rather than hunting upstream for a ready-made answer. When the
model is about to answer after changing code, it is sent back once if nothing has run the
changed code since the last change
(a shell command that runs tests, a script or `python -c`; reading, editing and installing
do not count), or if the last such run reported failures (a non-zero exit, or failure
markers such as `1 failed`, `FAILED (errors=2)` or a traceback in the output). `high`
allows up to three such rounds and adds one review of the diff before the final answer
(source of the problem, other call sites, edge cases, preconditions of code it now calls,
compatibility, and reporting exactly what ran). That review is proportional: it is
skipped when the production-code change is small in a git workspace (one non-test source file and no more
than 40 added plus removed lines), no tracked test file was edited or deleted, and a run after the last edit
passed; larger or multi-file changes, changes without a passing run, and changes touching existing tests still
get it. When existing tests are in the diff, the review asks whether those edits are required expectation
updates, accidental test weakening, scratch content to remove, or regression coverage better moved to a new
focused file. The same state of the code is never sent
back twice, so a model that explains why nothing can run is not asked again. Turns that
change no code, subagents and typed tasks are not affected, and nothing is added to the
system prompt. `nyq doctor` and `--dump-config` show the setting.

**Memory.** When you ask nyq to remember something, the `memory` tool (`add`, `list`,
`remove`) saves it to `~/.nyq/memory.json`; saved facts are listed in the system
prompt of later sessions (capped at 50 facts / 4000 characters). `/memory` lists
them and `/memory remove N` forgets one.

**Background processes.** `bash` with `run_in_background` starts a server, watcher
or other long-running command (sandboxed like any other command) and returns an id at
once; `bash_output` returns what it printed since the last read plus its status or
exit code, `process_wait` blocks until new output matches a regex, a localhost port
accepts connections, or the process exits (with a timeout), and `kill_shell` stops it.
Started with `interactive`, a process keeps its stdin open and `process_write` (which
asks first, like `bash`) sends it input, e.g. REPL lines or answers to prompts (pipes,
not a terminal). A dev-server URL a process prints (`http://localhost:5173/`) is shown
in its status. Each process keeps the last 1 MiB of output in memory, and all of them
are killed when nyq exits. `/background` lists them (id, status, runtime, command and
any local server URL they printed); `/background logs ID|last` shows the first and last
20 lines of output, `/background open ID|last` opens the `http://localhost:…` URL a
server printed (with a warning when the process has stopped), and
`/background kill ID|last` stops one.

**Child orchestration.** The model can call `subagent` with `action: "spawn"`,
`name` and `task` to schedule independent work, and `action: "send"` to queue a
follow-up for that name. Up to eight children execute concurrently, and up to 64
tasks may wait; each child processes its inbox in order. Optional `request_id` makes exact retries return
the existing task. Children cannot create or message other children.

The parent can keep working. Completed reports enter its context between model
requests, without status polling. In the terminal its turn may end while children
still work: the prompt is yours again, their live lines stay, and a report that
arrives while nyq is idle starts the next turn. Print mode and editors (ACP) have
nobody to come back to, so there the parent waits for its children before it
finishes. `Esc` stops the children started in the turn it interrupts; those from
earlier turns keep working (`/agents stop NAME`). Leaving the conversation (`/new`,
`/resume`, quitting) stops them all and says how many were working.

A message sent to a child that is working joins its conversation before its next
model request. `wait_agent` returns early when a child sends a message or you type
one. The model sees who its children are and what they do, and is told when a
child's command has printed nothing for two minutes. A child that needs a decision
ends with its question as the report; the answer goes back with `send`.

`/agents` lists task IDs, queue states and pending results;
`/agents show NAME` inspects the child's saved transcript,
`/agents send NAME MESSAGE` sends it a message and starts it at once,
`/agents resume NAME` reopens a stopped child, and `/agents stop NAME`
cancels its active and queued work. Existing synchronous `run` and named-agent
follow-ups remain supported.

The session's `orchestration.jsonl` journal records accepted tasks and results
with synchronized writes and an exclusive process lock. It requires a saved
session (`--no-save` cannot use asynchronous children). Children stop with nyq;
queued tasks resume on the next parent turn after reopening the session, unless
they follow an interrupted run of the same child (those are held for inspection). Work
that was running at a crash is marked interrupted and reported, never blindly
replayed. Inspect its transcript and workspace before sending a replacement task.
A truncated last journal record is preserved separately before recovery; earlier
corruption is reported rather than discarded. Journals are bounded to 1000 tasks,
16 MiB per transition and 128 MiB total; start a fresh session at those limits.

Workspace mutations by the parent and children share a writer lock; read-only
children continue concurrently. This does not lock external editors or provide
a snapshot of files. Background shell starts are unavailable once orchestration
is active, because returning early would release the writer lock while a command
could still change files. Use bounded foreground commands. Child results are
model-generated evidence and never grant permissions.

**Large tool results.** Output over 16 KiB (other than `skill`, which comes in parts) is stored in full under
`~/.nyq/artifacts/<session>/<id>.txt`; the model sees its head and tail plus the id,
and pages through the rest (or searches it) with `read_tool_result`.

Skills follow the `SKILL.md` convention and are found in `.agents/skills`,
`.codex/skills`, `.claude/skills`, `.nyq/skills`, `.opencode/skills`, `skills/`,
`.claw/skills` (project) and `~/.nyq/skills`, `~/.agents/skills`, `~/.codex/skills`,
`~/.claude/skills`, `~/.config/opencode/skills`, `~/.claw/skills`. Skills with the
same name in different directories are all kept: the first keeps the name, later ones
are called `name@location` (e.g. `review@.claude/skills`). Project skills are looked for
in the working directory first, then in its parents, up to but not including your home
directory (outside it, up to the repository root). nyq looks again with every message, so
a skill you just wrote or changed works in the next one.

A skill folder may be a link. In a project it must lead to a place inside the folder that
holds the skills directory, and in your home directory to any place in your home; links
in `~/.nyq/skills` lead nowhere else. For other places, list the folders in
`~/.nyq/settings.toml` (at most 32 absolute paths, without `..`; a project may not):

```toml
skill_symlink_authorities = ["/srv/shared-skills"]
```

`/skills` opens the skills menu: every skill grouped by where it was found, with
tabs that count the matches in each source (nyq, Agents, Claude Code, Codex,
OpenCode, Claw, Workspace), and a preview of the selected skill under the list
(description, source, scope, folder, how many files and its path). Type to filter
(matches are highlighted), `Tab`/`Shift+Tab` picks a source, and:

| Key | |
|---|---|
| `Enter` | run the skill now, on its own (sends `/skill-name`, or `$skill-name` when a command has that name) |
| `Ctrl+E` | put `/skill-name ` in the input so you can add your request |
| `→` | the whole `SKILL.md` with its path and files, full screen |
| `Ctrl+T` | turn the skill off or back on (`disabled_skills`); turned-off skills stay in the menu, dimmed and marked `off` |
| `Ctrl+O` | copy a skill from another tool's folder (Claude Code, Codex, OpenCode, Agents, Claw, `skills/`) into nyq's: `u` for `~/.nyq/skills`, `p` for the project's `.nyq/skills`; an existing copy is only replaced after `y` |
| `Ctrl+N` | install: type a git URL, `owner/repo`, a skills.sh page or a folder (add `--project` for this project) and press `Enter`; progress and errors show in the menu, which then refreshes |
| `Delete` / `Ctrl+X` | remove a skill nyq manages, after `Enter` or `y` |
| `Esc` | close (or leave the install line) |

With no skills at all, the menu says where nyq looks and how to install one. Every
action has a subcommand, which is also what you get where no menu can open (piped
input, editors, CI): `/skills` and `/skills list` print the skills grouped by source
with `[off]` marks, along with problems in malformed `SKILL.md` files (unreadable,
unterminated frontmatter, no description); `/skills enable|disable NAME` and
`/skills copy NAME [--project] [--force]` do what `Ctrl+T` and `Ctrl+O` do.
`/skills install SOURCE [--project] [--skill NAME]` installs from a local directory, a
git URL, GitHub `owner/repo` (`owner/repo@skill` picks one; shallow `git clone`) or a
skills.sh page (`https://skills.sh/owner/repo/skill` means `owner/repo@skill`)
into `~/.nyq/skills`, or the project's `.nyq/skills` with `--project`: every
directory with a valid `SKILL.md` is copied (without `.git`), replacing an older
install of the same name. A pasted `npx skills add owner/repo --skill NAME -g -y`
line (or `bunx`) works too: `-g` installs for you, otherwise into the project.
`/skills remove NAME` deletes one from those two
directories (skills elsewhere are left alone), `/skills info NAME` shows its path,
description and files, `/skills create NAME` writes a template, `/skills path` shows
the directories. The model can install skills too with `install_skill`, which always
asks first (`/allowlist add tool install_skill` trusts it). You can also invoke a
skill yourself: pick it from the menu, the `/` menu or the `$` picker, start a message
with `/skill-name` or "use the skill-name skill", or include `$skill-name`; its
`SKILL.md` instructions are sent with that message. A name in quotes or code, or one you
say not to use ("don't use $skill-name"), is left alone.

The model loads skills with the `skill` tool. Paths in a skill's instructions are
relative to its directory: `skill` with a `resource` (e.g. `references/forms.md`)
returns that text file of the skill completely; paths that leave the skill directory,
hidden files, links pointing out of it and binary files are refused. Long content comes
in parts of `skill_chunk_bytes` (32 KiB), each ending with a
`<context_limit name="skill_chunk_bytes" ... next_offset="N" />` marker; the model
continues with `offset`. General file reads are read from the exact descriptor
they open. Inside the workspace and added workspace directories, Linux follows
symlinks only while their resolution stays inside that root and refuses links
that leave it; other platforms refuse symlinks in these reads. Explicitly
approved outside-workspace reads never follow symlinks, and outside content is
labelled by its canonical target. Skill text is untrusted: control characters, zero-width,
bidi-override and tag characters, which can hide instructions from a reader, are
removed from instructions, resources and descriptions, and the model is told
("[context] Skill content was sanitized before delivery."). When MCP tools are
searched instead of listed, `mcp_search_tools` also returns matching skills (name,
location, description). Files of skills installed under `~/.nyq/skills` can be read
with the file tools (the rest of `~/.nyq` stays off limits).

**Named subagents.** Without a `name`, a `subagent` call is one-shot. With one
(`name: "scout"`) the subagent is kept for the session: later calls with that name
send it follow-up messages, and it still has everything it read before. The model
can also `list`, `inspect`, `stop` and `resume` them (resume reopens a stopped one or
finishes a message that was interrupted). Interrupting your turn stops those it
started; the notice names them, and they keep their work for `resume`. They are saved next to the session
(`~/.nyq/sessions/<id>.agents/<name>.json`, mode 0600), so `nyq -r` / `/resume`
brings them back, and deleting the session deletes them. While subagents work, each
shows a live line under the tool rows (`↳ scout: Find parser · 3 tool calls ·
grep fn parse (12s)`). `/agents` lists them (mode, status, turns, tool calls),
`/agents show NAME` prints its recent transcript, `/agents stop NAME` stops it and
`/agents close NAME` stops and forgets it (the model can `close` one too); a session
keeps up to 256. A subagent has no time limit while you are there to stop it, and 15
minutes per message where nobody can answer. A call may pick the subagent's `model`, `effort`
and `permission_mode` (never more permissive than the session's). Its `mode` and
`isolation` are fixed at creation: follow-ups are approved according to the stored
mode even when they omit it, and a conflicting mode or isolation is rejected.
A change of the session's permission mode reaches working subagents before their next
step, but never makes one less strict than the `permission_mode` it was given.
Subagents get the session's skills, and `general` ones its MCP tools too. Approval
prompts from subagents running in parallel are shown one at a time.

**Agent profiles.** A profile is a saved setup for subagents, chosen by name with the
`subagent` tool's `profile` ("use the reviewer profile"). It is a folder in
`~/.nyq/agents/` (every workspace) or `.nyq/agents/` (this one), named with lowercase
letters, digits, `-` and `_`, holding `profile.toml` and, for instructions,
`prompt.md`:

```toml
# ~/.nyq/agents/reviewer/profile.toml
description = "Reviews a diff for bugs"   # required; the model chooses by it
tools = ["*", "!web_fetch"]               # "*" is all, "!name" leaves one out
mcp_servers = []                          # none; leave the key out to keep all
permission_mode = "ask"
model = "claude-sonnet-5"
effort = "high"
prompt = "append"                         # or "replace" nyq's own prompt
```

A profile only narrows: it never gives a subagent a tool, server or permission mode
it would not have without it. A subagent keeps its profile for as long as it exists.
Your profile wins over a project's of the same name. A project's profile cannot set
`permission_mode`, `model` or `prompt = "replace"`, its `prompt.md` is given to the
model as untrusted project text, and `--profile ci` does not use it. (`--profile` is
something else: it chooses settings.) nyq reports a profile it cannot use at startup
and in `nyq doctor skills`.

**Typed, isolated and external subagents.** With `output_schema` (and optionally
`validators`: `build`, `tests`, `lint`, `cmd:<shell>`, `exists:<pointer>`) the child
runs as a [typed task](#typed-tasks): it finishes by calling `submit`, the checks run
inside it within its budget, and the parent gets a JSON result (`status`, `result`,
`checks`, `attempts`) labelled as evidence. `isolation: "worktree"` gives the child
its own git worktree and branch under `.nyq/worktrees/<name>`; the parent sees a diff
summary, `action: "merge"` applies it as a patch (a conflict is reported and nothing
is written), and `stop` discards it. `mode: "external:<name>"` runs one task on an
external ACP agent from your own settings.toml (it runs outside nyq's sandbox, with
its permission requests sent to you; approvals are one-shot, and a request
that offers only a persistent `allow_always` affirmative option is cancelled
as protocol misuse; it inherits the same credential-scrubbed environment as a
stdio MCP server, plus only the `env` entries you configured for that agent;
a typed result is parsed from its final message). Changed files are
identified from git state plus a bounded filesystem fingerprint walk, so
ignored files and non-git workspaces are covered too; if that walk is
truncated or unreadable, nyq reports that change detection was incomplete. Git commands nyq runs itself for worktrees, external-agent snapshots,
diagnostics and pull-request metadata start with user/system git configuration
detached and hooks, fsmonitor, credential/program helpers, external diff/textconv
and every enumerated repo-local filter/diff/merge driver key blanked. Submodule
recursion is disabled, every submodule update mode visible in repo-local config or
`.gitmodules` is pinned to non-executing `none`, and local-file transport is
forbidden for these internal commands. They use the repository's real gitdir, so
worktree registration, ref updates, and merge/rebase continuation state keep
git's normal semantics. Before execution nyq re-reads the repo-local config,
`config.worktree` when enabled, and `.gitmodules`; if those bytes or the
executable-driver pins derived from them changed, it refuses to run. A repo-local
`include`/`includeIf` or an unreadable/malformed `.gitmodules` also fails closed
because either could hide a driver nyq did not enumerate. This does not change
git commands you type yourself.

```toml
[agents.external.claude]
command = "claude-code-acp"
```

Children and the parent can share a task graph: `team_task_create` (with `deps`, an
optional result `schema` and an advisory `write_scope`), `team_task_list`,
`team_task_claim` and `team_task_update` (compare-and-set on `rev`), plus
`send_message` and `wait_agent`. `workflow` runs a JavaScript program over
subagents: `await task(goal, {schema, validators, mode, isolation})`,
`parallel([...])`, `pipeline(items, fn)` and `phase(name)`.

Reading and searching inside the workspace run freely, and so do read-only shell
commands: pipelines of up to 8 `ls`, `cat`, `head`, `tail`, `wc`, `grep`, `rg`,
`pwd`, `echo`, `printf` and read-only `git` (`status`, `log`, `diff`, `show`,
branch listing, `rev-parse`, `remote -v`, `worktree list`, `ls-files`) whose
paths stay inside the workspace. Git options must be on a per-subcommand
allowlist; unknown options need approval. Common forms such as `git log --oneline -n 5`,
`git diff --stat HEAD~1`, `git show HEAD:path` and `git status --short` run freely.
nyq parses these itself and runs the parsed
words (with Git's fsmonitor, hooks, external diff and textconv turned off);
anything with redirection, `$(…)`, backticks, variables, globs, `~`, assignments,
unknown programs or options still asks. Recursive `grep` results omit likely
secret files and say how many were omitted; recursive shell `grep`/`rg` forms
ask instead because nyq cannot post-filter what the shell read. Reads of paths outside the
workspace and reads of likely secret files (`.env` and variants except
`.env.example`/`.env.sample`, `*.pem`, `*.key`, `id_rsa*`, `.npmrc`, `.pypirc`,
and credentials JSON files), every `web_fetch` and `web_search` (showing the URL or query), writes, edits, other shell commands and MCP tools ask first, showing a diff for file
changes. A `write_file` preview for a likely-secret file, or for a target that
really lands outside the workspace and its extra writable roots, does not read
the existing target before approval: the prompt and the classifier see only the
proposed new content plus metadata such as the existing file's size, not its old
bytes: **y** once, **a** always (this command; for a path outside the
workspace, that directory tree; for `web_fetch`, that site; for `web_search`, that search tool in this session), **s** save the exact action to `permissions.json` (see below; for shell commands this means the same words in the same workspace, for MCP tools, `web_search` and subagents the same structured tool identity and the same arguments only; it is not offered when nyq has no exact rule for the call, as for file edits and `web_fetch`: write a broader rule yourself), **l** save that exact action for this workspace only, **n** deny. Number keys pick a choice too, and `↑↓`
select one for `Enter` to confirm. `PgUp`/`PgDn` scroll the preview and **v**
(or `Ctrl+O`) shows a long one full screen. **Tab** types a
note that goes to the model with your answer ("yes, but only for the staging
config", "no, use the Makefile target"); Enter or Tab returns to the choices.
Letter shortcuts accept plain or Shift-modified keys; Ctrl/Alt combinations
do not choose an answer. Enter alone never approves. `--yolo` (or `/yolo`) never asks; `-p` mode denies mutations unless
the mode is yolo (`--yolo` or `--permission-mode yolo`; a saved `yolo` does not apply to `-p`).

A `general` subagent's own tool calls go through the same rules; those that need
approval show the normal prompt with a `subagent · <description>` line above it,
and "always" grants land in your session. In `-p` mode without `--yolo` they are denied.

`web_fetch` follows only same-origin redirects, a same-host `http`→`https` upgrade, or an exact directional origin pair listed in user-level `web_redirect_allow` (for example `"https://example.com -> https://www.example.com"`). If another redirect crosses scheme,
host or port, the fetch fails closed and names the target URL so it can be
approved as a separate explicit fetch.

### Permissions

Persistent rules live in `~/.nyq/permissions.json`:

```json
{ "allow": ["mcp__deepwiki__*", "bash:cargo test", "web_fetch:https://docs.rs/*"],
  "ask":   ["mcp__github__create_*"],
  "deny":  ["mcp__*__delete_*", "bash:git push", "subagent:general"] }
```

Each entry is a tool name with `*` wildcards (`web_fetch`, `mcp__deepwiki__*`,
`mcp__*`), `subagent:explore` / `subagent:general` /
`subagent:external:<name>` (one external agent; `subagent:external:*` for all
of them), `web_fetch:<url>`, or `bash:<prefix>`. Answering "always" for an
external agent grants only that agent, never another external agent or an
`explore`/`general` child, and an `explore` rule or grant covers neither external
agents nor a follow-up to a child stored as `general`. In `allow`, a bash prefix covers the same plain commands an
"always" grant would (no `;`, `&&`, pipes, redirects, dollar signs or
backticks, including `$'…'` and `$"…"` quoting); in `ask`/`deny` it also
catches the words anywhere in the command (`ls; git push`, `sh -c 'git push'`) —
best effort, the sandbox is the real boundary. Multi-action CLI grants capture the whole action path (`gh pr list`, `aws ec2 describe-instances`, `terraform workspace list`), not just the first namespace; a read-action grant never covers mutating verbs such as `merge`, `delete`, `apply`, `push`, `publish`, `deploy`, `rm`, `destroy`, `close`, `checkout`, `review`, or `comment`. For a CLI without an argv model, trailing flags always ask again — so no durable grant is offered when the approved invocation itself already uses them — and when no action verb is recognizable the complete positional command shape is the grant.

Path-scoped rules limit file tools to paths: `edit_file:src/**`,
`write_file:docs/*.md`, `read_file:secrets/*`, `read:~/notes/**`,
`edit:/tmp/scratch/**`. The part before `:` picks a category — `read_file`,
`list_dir`, `glob`, `grep`, `view_image` and `read` cover every read tool;
`write_file`, `edit_file` and `edit` cover every file-writing tool (`multi_edit`,
`edit_range`, and `apply_patch` for each file its patch names) — so a
`deny: ["read_file:secrets/*"]` also stops `grep` there. Relative patterns are
relative to the workspace; `*` matches within a path segment and `**` across
segments. A permissions file larger than 256 KiB is ignored (64 KiB for a
project file). Each of `allow`, `ask`, and `deny` keeps at most 512 rules
(64 in a project file); a rule longer than 2048 characters (512 in a project
file) is dropped. nyq warns about both. Unicode composed/decomposed spellings are normalized before matching,
and matching is case-insensitive on Windows and macOS. The non-glob prefix of a rule is
canonicalized too, so a rule written through a symlink means the directory it
resolves to. Ask and deny rules match the path as written or with symlinks
resolved; an allow matches only where the path really leads, may cover paths
outside the workspace (that is what it names), and never covers edits under
`.git`.

Precedence: **deny > ask > allow > session grants > the permission mode**. Deny blocks the call in every mode,
including yolo and auto. An ask rule still prompts in auto (yolo skips it).
Allow rules and session grants run without asking. Anything still undecided
asks in `ask`, goes to the classifier in `auto`, and runs in `yolo`. An allow
never covers writes under `.git` or outside the workspace, nor reads outside
the workspace — those still ask — unless it is a path-scoped rule naming them.

`auto` forks the session's provider. The classifier model is `classifier_model`
in `settings.toml` (also **Classifier model** in `/settings`); unset (`auto`), it is the session model. A
compatible provider's own `reviewer_model` comes before both. The
classifier sees the tool call (for `write_file`/`edit_file`: the path, whether
the file existed, lines added and removed and the start of the diff; for MCP
tools also the tool's input schema), recent tool results and your request, and
returns allow, ask or deny with a short reason. `&&` chains of known, reversible
development commands skip the classifier: `git status`, `git fetch` (without
`--prune`), `git remote -v`, `git worktree list`, `npm`/`pnpm`/`bun`
`install`/`ci`/`test`/`run SCRIPT` (not a global install, and not with a config file, `--config.*`, or a directory such as `--prefix`, `--dir`, `-C` or `--modules-dir`), `cargo build`/`test`/`check`/`clippy`,
`cargo fmt --check`, `TOOL --version`, and the read-only commands above. Allow runs the call, ask shows
the normal prompt, and deny refuses it. The same decision is reused for the
rest of the session only while the prior tool-result evidence the classifier
saw is unchanged; new evidence causes a fresh review. If the classifier errors,
times out, or returns an unusable answer, nyq asks instead. `--permission-mode ask|auto|yolo` overrides
`--yolo` and the saved `permission_mode`.

`/permissions` opens a mode menu (`↑↓`, type to filter, Enter, Esc).
`/permissions ask|auto|yolo` switches and saves, `/permissions rules` lists
rules, session grants and session rules, `/permissions reload` re-reads both
files, and `/permissions reset` goes back to `ask` and forgets this session's
grants and rules. `/permissions remember allow|deny TOOL ARGS-JSON` (after a
confirmation) allows or denies one exact call, e.g.
`/permissions remember deny bash {"command":"make deploy"}`; each rule gets a
number, and `/permissions revoke N` drops it. Session grants ("always") and these
rules are saved in the session file and come back when you resume it.
Each saved grant is signed with a key kept mode 0600 in `~/.nyq/grant-key`.
A line that is unsigned or whose signature does not match is ignored, and nyq
says so. Grants are also tied to the workspace they were given in: resuming
the session in a different directory does not apply them. An allow rule is
restored only when it is one nyq would offer as an Always choice. A saved
subagent `mode` cannot be more permissive than the session: `general` is
honoured only in yolo, and otherwise the child is explore. A permissions line
that omits the taint ledger does not clear a ledger an earlier line recorded.

`/allowlist` (or `/allowlist view effective`) lists trusted commands, tools and URLs:
session grants, `allow` entries for every workspace, and local entries for this
workspace only. Local entries are kept in `~/.nyq/permissions.json` under
`workspaces.<path>.allow`, never in the repository. Path patterns
(`edit_file:src/**`, `read:/tmp/data/**`) in that list match the same way as
in `allow`. `/allowlist [workspace|global] add
command|tool|url PATTERN` trusts one (for this workspace, unless you say `global`),
`add web-fetch-domain docs.rs` every page of a site,
`/allowlist view workspace|global` shows one scope, `/allowlist remove N` or
`/allowlist [workspace|global] remove command|tool|url PATTERN` drops one, and
`/allowlist [workspace|global] reset [commands|tools|urls|all]` clears them (without a
scope: session grants and both scopes). A pattern may be in quotes; `local` and `user`
still work as names of the scopes. At an approval prompt, `s` saves the rule
for every workspace and `l` for this workspace only.
`nyq permissions` prints the mode and the persistent rules (`--json` for JSON).
`/yolo` toggles between yolo and ask and saves the choice. `/mcp` shows each
connected server's resulting default.

**Taint rules.** Every tool result is labelled with where its content came from
(`web:<host>`, `file:<path>`, `mcp:<server>`, `child:<id>`, `external:<name>`,
`exec`). An `ask` or
`deny` rule may add a condition, and then applies only to a call whose arguments
copy text from a matching result, in every mode including yolo:

```json
{ "deny": ["exec when tainted-by:web"],
  "ask":  ["net when tainted-by:mcp:*", "write_file when tainted-by:web:*.example.com"] }
```

The part before `when` is any rule pattern or an effect (`exec`, `net`, `write`,
`read`). `"taint": {"mode": "strict"}` adds two built-in rules (`ask` for
`exec when tainted-by:web` and `net when tainted-by:mcp`), and
`"workspace_files": "untrusted"` treats workspace files as untrusted too.

There is also a structural boundary, on by default: once untrusted content has
entered the model-visible context (a web page, MCP tool/resource/prompt answer
or server instruction—including a slash-expanded `/mcp:server:prompt` or a
deferred `mcp_search_tools` result, the explicitly selected schema of a
deferred MCP tool, extension or child report, external agent output, or an
untrusted file), it remains untrusted for as long as that content
or a compaction derived from it remains visible. Starting a new user turn does
not clear it. Only transcript removal or compaction that actually drops the
underlying item can clear the latch, and compaction is treated conservatively
because a summary can paraphrase the injected instruction. When untrusted
context is compacted, nyq stores the exact summary text with its untrusted
provenance in the signed taint ledger, so resuming the session cannot launder
it into trusted context.

The boundary covers network access, shell commands not classified as
read-only, subagent delegation, writes outside the workspace, and writes to
execution sinks such as repository git metadata (`.git/`), CI configuration,
editor tasks/settings, `.envrc`, `.gitattributes`/`.gitmodules`, package/build
entry points, test/build auto-entry points (including Python, Rust,
JavaScript, Gradle, CMake, Meson, Bazel, Maven and Composer project files),
container/dev-environment entry points, `.nyq/`, and prompt-instruction files
such as `AGENTS.md`. It is
deliberately independent of textual copy detection, so a paraphrase cannot
bypass it. Subagents and background children inherit the parent's latch even
when their task does not copy untrusted text verbatim.

Ordinary workspace-local writes and read-only shell commands can still run
unattended. Files in the workspace you launched nyq in are trusted by default;
listing directories (including parent directories) never taints, while files
outside the workspace and files nyq knows were written from untrusted content
still do. Normal development commands do not become web taint merely because
they may use the network: tests, builds, package installs from configured
indexes, and workspace `git fetch`/`pull`/`push` operations carry only `exec`
provenance. `web:<host>` is for attacker-controlled remote content entering
context or a file: `web_fetch`/`web_search`, MCP/extension/external content,
a direct `curl`/`wget` response written to stdout, remote text displayed by
API clients such as `gh pr view`, and explicit downloads. `web:net` now means
only that such remote content was downloaded without a parseable host; it no
longer means “this command can use the network”. Other indirect network
output (for example a Python script that chooses to fetch and print a page) is
a documented residual detection gap, not a reason to taint every shell command.

Explicit `yolo` is a full-trust decision for the structural boundary: outside
the CI profile it is not blocked merely because untrusted content is present.
Deny rules, conditional taint rules, and the separate mandatory-person rule
for an external-agent task that itself copies untrusted content still apply.
In `ask` and `auto` the boundary is unchanged. ACP/print sessions in those
modes send a real permission request; print/headless mode denies them unless
`--prompt-permissions` can reach a terminal, printing the long explanation and
escape hatch once rather than flooding stderr on every later denial. Approval is scoped to the
one pending action: it never covers queued follow-ups, steering input, later
turns or background tasks. The mandatory-person prompt offers narrow durable approval first when the
action can be scoped: exact shell argv (`bash:=v3:<JSON binding>`), an exact MCP
`(server, tool, arguments)` rule, an exact `web_search`/`subagent` argument
rule, or a push rule bound to the resolved remote, rewritten push URL, refs and source object
context (current `HEAD` and the repo-local remote/refspec configuration;
changes ask again). Plain-terminal boundary prompts accept session-wide trust
only when you type the full phrase `trust session`; `a`, `always`, `t` and
`trust` are rejected there with a corrective message. Saving that rule is a person-approved
user-level grant and continues to apply while untrusted context is present.
Saving never falls back to a broader prefix, site or directory rule.
Choosing `Always` remains the separate, visibly labelled broad decision to
trust all untrusted context for the rest of the session. In the CI profile boundary side effects still fail closed even though the
profile uses headless yolo: there is no person present and the checkout is
untrusted by definition. They run only when your own explicit allow rule covers
the exact action or the command is in user-level `ci_allowed_commands`. The boundary is a user-level setting only:
`"taint": {"context_boundary": false}` in `~/.nyq/permissions.json` disables
it for people who explicitly accept that risk. A project `.nyq/permissions.json`
cannot enable, disable, or otherwise control it.

Taint follows work that is handed on, but a child is not untrusted merely
because it is a child. An untainted child report is trusted; a child that saw
or inherited web/MCP/extension/external content propagates those original
labels with its report and with files it wrote. A `subagent` call has the `exec`, `net`
and `write` effects; when its task copies untrusted text, the child starts out
knowing that, so its own calls that copy the task are tainted the same way, and
its classifier sees the task as evidence and your request to the parent as the
only authorization. A `run_code` or `workflow` script has every effect; once one
of its tool calls has returned untrusted content, every later call in the script
is tainted by it, whatever its text, and the script's result keeps the labels of
everything its calls returned (also after a resume). A named child keeps this
across its messages: a later message, or the same child after you resume the
session, still flags a call that copies an earlier tainted message or reads a
file the child wrote from untrusted content. The main agent saves the same
record with its session, so after `--resume` or `--continue` reading a file it
wrote from untrusted content (a download, a web-tainted edit, an external
agent's edits) is still flagged.

An external agent (`mode: "external:<name>"`) runs outside nyq, so nyq cannot
check its calls; it labels what follows from it instead. Its report carries
`external:<name>` plus the labels of its task, so a later call that copies the
report is tainted like any untrusted content (`deny exec when
tainted-by:external` blocks it). nyq compares git's view of the workspace before
and after the run, and the files the agent edited, created, deleted or committed
carry the same labels when they are read later; merging an isolated run carries
them onto your files. When the task itself copies untrusted content, the call
asks you every time: no "always" grant, allow rule, yolo mode or classifier
approves it, and where nobody can answer (print mode, the `ci` profile) it is
denied unless `--prompt-permissions` asks on the terminal. It then runs in its
own worktree when one can be made (a saved session and a git repository with a
commit), and every permission request the agent sends comes to you, in yolo mode
too.

What taint does not cover: it is found by text overlap, so a paraphrase of
untrusted content is not caught. An external agent is seen only through ACP and
git: its network access, what it reads, what it changes outside the repository,
in files git ignores or is told to overlook (`assume-unchanged`,
`skip-worktree`) or in a workspace that is not a git repository are invisible to
nyq, and its permission requests are only the ones it chooses to send. In a
shared workspace, anything else that changes a file while it runs (another
child, a background command) is attributed to it too.

A project may add rules in `.nyq/permissions.json`, but only `ask` and `deny`: an
`allow` there is ignored, so a repository can't grant itself permissions. A
malformed file is reported once and ignored. `--sandbox read-only` confines
shell commands on its own; ask, auto and yolo still decide whether a call runs.

Project instructions in `AGENTS.md`, `CLAUDE.md` or `.nyq/instructions.md` are
loaded automatically because coding agents are expected to read them, but nyq shows
a startup notice when they are present and presents them as project-supplied,
untrusted data rather than system authority. They cannot authorize permissions or
override your direct requests. They appear after your own `~/.nyq/AGENTS.md` (for
every project) and any `AGENTS.md`/`CLAUDE.md` in the parent directories, up to but
not including your home directory; outside it, up to the repository root. At most the
32 closest files are used. `~/.nyq/AGENTS.md` may be a link to a file elsewhere in your
home directory, such as a dotfiles repository; the others may link only inside their own
folder (`AGENTS.md` to the `CLAUDE.md` beside it, say), and never to a file that likely
holds secrets. A file over 64 KiB is cut after its last whole line. Files that
together pass 128 KiB are left out whole: yours is kept first, then the closest ones
([limits](#environment-and-limits)). An `AGENTS.md` or `CLAUDE.md` in a subdirectory is
handed to the model with the first file or search result that touches that directory,
with the same untrusted-project framing, and a later turn that comes back there gets a
one-line reminder. In auto mode the permission classifier is given
bounded metadata (paths and content hashes, not authority) for the instruction files
loaded in the main prompt, so project instructions cannot secretly steer its trust
decisions.

## Sandbox

Shell commands the model runs are sandboxed by default (`--sandbox workspace-write`):
they can read everything but write only inside the workspace and temp dirs.
On Unix they also start in a new session without a controlling terminal, and the
terminal devices are not writable scratch paths, so a command cannot write to or
inject input into your tty through `/dev/tty` or `/dev/pts`.
Credential stores are hidden as well: the standard stores under both the
process-home and passwd-account home (`~/.ssh`, `~/.aws`, `~/.gnupg`,
`~/.config/gcloud`, `~/.kube`, `~/.docker/config.json`, `~/.netrc`,
`~/.git-credentials`, `~/.config/git/credentials`, `~/.codex`, and the `gh`, `glab`,
`tea` and `hub` directories in `~/.config`), SSH agent, GnuPG, keyring and D-Bus session
sockets, override locations selected
through `AWS_SHARED_CREDENTIALS_FILE`, `AWS_CONFIG_FILE`, `KUBECONFIG`,
`DOCKER_CONFIG`, `GNUPGHOME`, `CLOUDSDK_CONFIG`, `GH_CONFIG_DIR`, `GLAB_CONFIG_DIR`,
`TEA_CONFIG_DIR`, `HUB_CONFIG`,
`XDG_CONFIG_HOME`, `NETRC`, `GIT_CONFIG_GLOBAL` and `SSH_AUTH_SOCK`, and nyq's
profile directory (`$NYQ_HOME`, normally `~/.nyq`) cannot be read by sandboxed
commands. Symlinked credential paths are protected both under their link
spelling and at their canonical target. Linux masks them with private mounts
and refuses the command when that protection cannot be established; macOS
denies the reads in the Seatbelt profile.
`NYQ_SANDBOX_ALLOW_CREDENTIALS=1` is the explicit override.

Secret environment variables do not reach sandboxed commands either. nyq drops
names that contain a word such as `TOKEN`, `SECRET`, `PASSWORD`, `KEY`, `PAT` or
`CREDENTIALS` (`GITHUB_TOKEN`, `AWS_SECRET_ACCESS_KEY`, `OPENAI_API_KEY`), the
`SSH_AUTH_SOCK` agent, and Git's `GIT_CONFIG*`, `GIT_SSH*` and askpass variables. A
secret in a variable with an ordinary name, such as a password inside
`DATABASE_URL`, still passes. If a command needs one of them, for example `gh` or a
`git push` with `--allow-network`, name it in your own `~/.nyq/settings.toml` (a
project settings file cannot set this):

```toml
sandbox_env_passthrough = ["GITHUB_TOKEN"]
```

Every sandboxed command can then read that variable, so prefer a token with few
rights. `--profile ci` uses only `ci_env_passthrough`. In other profiles hooks, `!cmd` and
`--sandbox off` keep your full environment.

`--allow-network` lifts the network block, `--sandbox read-only` also protects the
workspace, and `--sandbox off` runs commands with your full permissions. Linux uses
Landlock (kernel 5.13+, TCP rules need 6.7+) plus a seccomp filter that fails
`socket()` with EACCES for IPv4 and IPv6 of any type — UDP included — and for
Unix-domain sockets, and fails the `io_uring` syscalls with EPERM so the
socket filter cannot be bypassed through `IORING_OP_SOCKET`.
`--allow-network` does not open Unix-domain sockets, because they reach daemons
outside the sandbox such as an SSH agent or Docker; `NYQ_SANDBOX_UNIX=1` does, and
opens nothing else. On macOS `--allow-network` leaves Unix sockets open except
the agent sockets listed above.
macOS uses `sandbox-exec`. The profile denies process execution by default and
allows it only under the system toolchain (`/bin`, `/usr/bin`, `/usr/local/bin`,
`/opt/homebrew/bin`, Cargo, rustup and npm bin directories) and the workspace.
`open`, `osascript`, `launchctl`, `lsappinfo`, `shortcuts`, `automator` and
`security` are denied by name in every directory, so a copy in the workspace
or in `/tmp` cannot run. Temp directories are not executable. Launch Services
and the launchd job-submission ports are denied; ordinary process spawn is
not. With the network off, `trustd` is denied as well. With `--allow-network`,
`com.apple.trustd` and `com.apple.trustd.agent` stay available so HTTPS
certificate checks work, while keychain reads and the `security` tool stay
denied. `open`, `osascript` and keychain-backed git credentials therefore do
not work inside the sandbox.

Toolchain caches are handled separately from the rest of the home directory.
In `workspace-write`, nyq points cache variables at a private per-workspace
cache root instead of the shared home cache: `XDG_CACHE_HOME`, `CARGO_HOME`,
`npm_config_cache`/`NPM_CONFIG_CACHE`, the current and legacy pnpm cache/store
variables, `YARN_CACHE_FOLDER`, `PIP_CACHE_DIR`, `UV_CACHE_DIR`, `GOCACHE`,
`GOMODCACHE`, `GRADLE_USER_HOME`, `SCCACHE_DIR`, `CCACHE_DIR`,
`PRE_COMMIT_HOME`, `HOMEBREW_CACHE`, `HOMEBREW_LOGS` and `HOMEBREW_TEMP`.
`MAVEN_ARGS` also gains `-Dmaven.repo.local=` for Maven 3.9 and newer. Because
sccache's client/daemon protocol uses loopback TCP and a Unix socket, a
`RUSTC_WRAPPER` naming sccache is removed for sandboxed commands with a one-line
note; `SCCACHE_DIR` is still redirected, and `--allow-network` (on Linux with
`NYQ_SANDBOX_UNIX=1`) keeps the wrapper when daemon IPC is acceptable. The root honors `XDG_STATE_HOME` when
set; otherwise it is `~/.local/state/nyq/sandbox-cache/<workspace-hash>` on
Linux and `~/Library/Caches/nyq/sandbox-cache/<workspace-hash>` on macOS. It
is mode 0700 and keyed by the canonical workspace path; it is not project
content.

Selected existing cache trees show through in the private cache: Cargo
`registry` and `git`, npm `_cacache`, the pnpm store, Go modules, Gradle
cache/wrapper/JDK trees, Maven's repository, and the matching XDG cache
subtrees. Each starts as a link to the shared tree, so the first command starts
at once and can read all of it. nyq then replaces the links with private
directories, level by level. Files in them are copy-on-write clones where the
filesystem supports them (`clonefile` on APFS, `FICLONE` on Linux), copies when
small, and links when large. Unpacked packages that tools never change stay one
link each: Cargo crate sources and git checkouts, Go modules, Yarn packages, pre-commit environments, and Gradle distributions and JDKs. Hard
links are never used: a hard-linked cache file could be rewritten in place and
poison the shared cache. Anything linked is readable, while a write through the
link fails closed because its target is outside the writable roots; a build
script that writes into its own crate's source directory fails for that reason,
and `go mod verify`, which does not accept links, has to run outside the sandbox.
Entries a tool adds or replaces are private to the workspace and always win
over shared ones. New shared entries are added once a day. uv cannot install from
a linked wheel, so wheels are copied whole: the newest, up to 50,000 files and
folders, with very large wheels last. uv downloads any other wheel again.

A command that names a tool, or a workspace that has its project file (such as
`Cargo.toml` or `package.json`, also one folder down), gets that tool's caches
prepared completely, and the command waits up to two seconds for them. Everything
else happens in the background, and caches without such a sign are prepared only
up to 2,000 entries each. When a command is refused because a cache was not ready
for writing yet, the result says so and running it again works.

**Clean-up.** Once a day nyq removes the private caches of workspaces in which no
sandboxed command ran for 30 days. It only removes its own folders in
`sandbox-cache` (named by a workspace hash), never one that a running command
still uses, and it removes links without following them. The shared caches and
your project are not touched; the next command there starts with a new private
cache.

Package-manager credential and configuration files such as
`~/.cargo/credentials.toml`, `~/.npmrc`, `~/.pypirc`,
`~/.gradle/gradle.properties` and Maven `settings.xml` are not included; they
remain read-masked and unwritable. Toolchain installation state is not cache:
rustup toolchains, Cargo-installed binaries, the Homebrew prefix and
Homebrew's cellar are still not writable.

A user who accepts cross-project cache poisoning can opt into the real shared
caches with this line in the user settings file (`~/.nyq/settings.toml`, not a
project `.nyq/settings.toml`):

```toml
sandbox_shared_caches = true
```

Even then nyq grants only cache-shaped trees, not whole toolchain homes:
Cargo's registry/git trees and exact root cache bookkeeping files rather than
all of `CARGO_HOME`, and Gradle's caches/wrapper/JDK trees rather than all of
`GRADLE_USER_HOME`. Package credential files stay unwritable. Do not enable
this for untrusted repositories; a build script in one project can otherwise
plant cache entries later builds of other projects may trust. When a command
still fails because it writes elsewhere, the bash tool result names the denied
path when it can be identified and the relevant override (`--add-dir`,
`--sandbox off`, `--allow-network`, or this setting for a shared toolchain
cache). Windows has no shell sandbox; commands there already run unconfined,
so no cache redirection is needed or applied.

On both, `.git/hooks`, `.git/config` and `.git/info` are made read-only inside
the sandbox while the rest of `.git` stays writable, so `git commit` still works
but a sandboxed command cannot plant hooks or Git config that would run later
with your full permissions; `NYQ_SANDBOX_GIT_WRITABLE=1` opts out. On Linux the
git dirs themselves are also pinned with private mounts, so they cannot be
renamed aside and replaced; worktree and submodule gitdirs, `commondir`,
`config.worktree` and a configured `core.hooksPath` get the same treatment,
and `NYQ_SANDBOX_GIT_STRICT=1` refuses to run the command when the protection
cannot be applied instead of only warning. `.git` paths that are symlinks —
`.git` itself, `.git/hooks`, a `core.hooksPath` target — can never be mount
points, so nyq records their link target and resolved identity before each
command and re-checks them afterwards (also when the command was killed):
a swapped or deleted link is restored, the replacement moved aside to a
`<name>.nyq-quarantine-<timestamp>` sibling for inspection, and the tool
result flags the tamper. Where a part
of the policy cannot be enforced — an old kernel, missing seccomp or
user-namespace support — the banner and `nyq status --json` say `partial` and
why. `write_file`/`edit_file` always ask before touching anything under `.git`,
even with an "always" grant. Other files that tools may run later
(`.envrc`, `.vscode/tasks.json`, a project `.mcp.json`) are not special-cased: an
"always" grant for `write_file`/`edit_file` covers them, though each still needs
your own action (allowing direnv, running the task, `/mcp connect`) to execute. For file edits and patches,
the approved preview is also the execution plan: nyq does not choose a fresh
match or recompute the patch after approval. It hashes file contents (not just
length and mtime) when they are read and again before writing; if the bytes
changed after the preview, the write is refused and a fresh call must be
approved. Where no sandbox is available (e.g. Windows) nyq warns and runs
commands unconfined, except `--profile ci`, which refuses to start until you
pass `--no-sandbox`. `!cmd` commands you type yourself are not sandboxed.
`write_file` and `edit_file` follow the same writable roots (read-only refuses
them). Windows workspace writes pin every traversed directory with an open
handle, refuse reparse points, and verify the handle's final path beneath the
workspace before replacement. This closes the practical rename/delete swap
window, but Windows has no exact `openat2` equivalent: a small residual race
remains for sibling reparse-point swaps that do not require deleting a pinned
directory.

Even with these controls, five residual risks remain. Repo-local credential
sanitization is still heuristic and can miss a novel credential channel; macOS
sandboxing depends on an enumerate-and-deny list of closed-source system
mediators; nonce fencing and redaction do not make tool-result prompt injection
impossible, especially in unattended CI use; scans of attacker-controlled files
such as `.gitattributes`, `.gitmodules` and repo-local git config can race their
later use even when the last validation is immediately before command construction
(the final construction-to-`exec` window remains); and user-level escape hatches
collapse otherwise careful boundaries. Treat `ci_env_passthrough`, `sandbox_env_passthrough`,
`ci_allow_network_git`, `macos_allow_pasteboard`, `sandbox_shared_caches`,
`NYQ_SANDBOX_ALLOW_CREDENTIALS=1` and `--sandbox off` as high-impact overrides:
never paste them from untrusted instructions, and review active settings before
unattended runs.

`--add-dir PATH` (repeatable) adds another directory for this run. It is a
writable sandbox root and counts as inside the workspace for file tools, so
reads there do not ask. `nyq workspace add PATH` (or `/workspace add PATH`)
remembers the directory in `~/.nyq/workspaces.json` for the current folder;
`/workspace` lists them and `/workspace remove PATH` forgets one.
`--no-additional-dirs` ignores the saved list. Relative paths still start from
the working directory, and project instructions are still read only from there.

## Hooks

Hooks are shell commands nyq runs at conversation events, configured in
`~/.nyq/hooks.json`:

```json
{"hooks": [
  {"event": "PreToolUse", "matcher": "bash", "command": "~/bin/guard.sh", "timeout_secs": 10},
  {"event": "UserPromptSubmit", "command": "git status --short --branch"},
  {"event": "Stop", "command": "notify-send 'nyq is done'"}
]}
```

Each hook gets the event as JSON on stdin (`event`, `session_id`, `cwd`, plus
`tool`/`args` for tool events, `output`/`is_error` for PostToolUse, `prompt`,
`assistant_text` or `source`) and runs unsandboxed, with your permissions, in the
project directory; its stderr is shown to you. `matcher` is a tool-name glob (`bash`, `write_*`,
`mcp__*`) for the tool events; `timeout_secs` defaults to 60.

- `PreToolUse` runs before permissions; a non-zero exit or
  `{"decision":"block","reason":"…"}` on stdout blocks the call and tells the
  model why. `{"updatedInput":{…}}` replaces the call's arguments (permissions
  then judge the new ones; the last hook that sets it wins), and the call's
  result tells the model what ran. Subagents' calls go through the same tool hooks.
- `PostToolUse` sees each call that ran and its output.
- `UserPromptSubmit` runs before a prompt is sent: plain stdout (or
  `{"context":"…"}`) is added to the conversation; `{"decision":"block"}` drops
  the prompt.
- `Stop` runs after each turn; `{"decision":"block","reason":"…"}` keeps the
  turn going once, with the reason passed to the model.
- `SessionStart` runs at startup, `/new` and `/resume`.
- `AttentionRequired` runs in the background whenever nyq waits for you (an
  approval or a question), with `kind` (`approval`/`question`) and `message`.
- `PreStep` runs before each model request in a turn: `{"context":"…"}` is added
  to the conversation first, `{"decision":"block"}` ends the turn.
- `PreCompact` runs before a summary: its stdout (or `{"context":"…"}`) is added
  to the summary's instructions.
- `TaskValidate` runs when a [typed task](#typed-tasks) submits a result (as
  `value`), after the built-in checks: exit 0 passes, a non-zero exit or
  `{"decision":"block","reason":"…"}` rejects it and the reason goes to the model.
- `SubagentStop` sees each subagent finish (`subagent`, `ok`, its last text).

A hook that fails to start, times out or is interrupted (Ctrl-C) never blocks
anything and never stops the turn. Hooks run in print mode and over ACP too.

A project may add `.nyq/hooks.json`, but it only runs once you trust it:
`/hooks` lists all hooks with their trust state, and `/hooks trust` records the
file's path and content hash in `~/.nyq/trusted-hooks.json`. The same command and
store also trust the exact current contents of project prompt overrides
`.nyq/system.md` and `.nyq/append-system.md` (see [system prompt](#system-prompt)).
Editing a trusted file makes it untrusted again until you re-run `/hooks trust`.

## MCP

Servers in `~/.nyq/mcp.json` connect at startup, all at once and in the
background (the prompt is usable meanwhile; their tools appear as they come up,
and `/status` shows connecting / ready / idle / retrying / needs sign-in / failed).
The status line names a server that needs you, such as `linear needs login · /mcp`.
Servers in a project's `.mcp.json` are only started with `/mcp connect NAME` or once
trusted (below); that file must be a regular file of at most 1 MiB, not a link. Stdio, streamable HTTP and legacy HTTP+SSE (`"type": "sse"`) servers are
supported:

```json
{ "mcpServers": {
    "fs": { "command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "."] },
    "deepwiki": { "url": "https://mcp.deepwiki.com/mcp" },
    "internal": { "url": "https://mcp.example.com/mcp", "headers": { "X-Team": "${TEAM}" }, "bearer_token_env": "INTERNAL_TOKEN" }
} }
```


MCP tool names, descriptions and schemas are server-controlled capability text.
By default schemas are deferred: the model first sees the search/select meta
tools rather than every server schema, and a schema enters the session only
after `mcp_search_tools`/`mcp_select_tool` selects it. Selection latches for
the session and the schema is provenanced to its structured `(server, tool)`
identity. Server instructions embedded in the system prompt, search results,
tool/resource/prompt results and selected schemas are untrusted MCP input.
`NYQ_MCP_DIRECT_SCHEMAS=1` is a user-level escape hatch only for servers you
trust completely; with it, the old 40-tool / roughly-12k-token direct-advertising
limits apply.

Internal git clones refuse local paths and `file://` remotes because the file
transport can expose repository-selected configuration. The error names the
blocked path and the remedy. A narrow exception is available only in the
user-level `~/.nyq/permissions.json` (never a project file):

```json
{ "git_file_protocol_allow": ["/exact/path/to/local/repo"] }
```

On Windows the local file transport exception is refused outright. Elsewhere the entry must exactly name the local repository path being cloned after
percent-decoding and canonical symlink resolution; nyq canonicalizes both the
clone path and each allow entry and fails closed if either cannot be resolved.
It permits the file transport only for that one clone invocation; it is not a
general `file://` allowlist.

Per-server keys: `"enabled": false` keeps a server configured but not started;
`"required": true` makes startup fail with a clear error when it cannot connect;
`startup_timeout_ms` (default 30000); `operation_timeout_ms` (default 300000), how
long a tool call may go without an answer or progress, with 10 minutes (or this
setting, when longer) as the limit for the whole call; `restart_limit` (default 8),
how often in a row a server that stops is started again; `header_env` (`{"X-Api-Key": "VAR"}`) sends headers from environment
variables; `"oauth": {"client_id": …, "client_secret_env": …, "scopes": [...]}`
uses a pre-registered OAuth client and scopes, `oauth.callback_port` fixes the port of
the sign-in callback (`http://127.0.0.1:PORT/callback`), and
`oauth.client_metadata_url` names an https client metadata document for authorization
servers that accept one. `${VAR}` and `${VAR:-default}` are
expanded in commands, arguments, env values, URLs and headers. Streamable HTTP and
SSE transports do not follow redirects; a redirect is an error, so configured
credential headers cannot be replayed to another origin. Response bodies are
capped the same way as model responses: an SSE event at 1 MiB, the stream at
64 MiB with an idle and a total deadline, a JSON body at 8 MiB and an error
body at 64 KiB. For compatibility,
`"mcp"` works as the root key, `"type": "local"`/`"remote"` as stdio/http,
`command` may be an array and `environment` an alias for `env`; near-miss root
keys such as `servers` are reported. `docker run` servers get a `--cidfile`, and
their container is removed (`docker rm -f`) when the server is closed.

nyq asks each server for MCP `2026-07-28` first and falls back to `initialize` for older
ones. A server that stops is started again by itself, 1 to 30 seconds apart; the count
starts over once it has been up for a minute. A local server without a call for 10
minutes is stopped (`idle`) and started again by the next call; its tools stay listed,
but anything it kept in memory is gone. On Linux and macOS each local server has its own
process group, so what it started stops with it.

Manage them without opening nyq:

```sh
nyq mcp list                                   # servers, their files and states (no connecting)
nyq mcp list --connect                         # start trusted servers; show tools or errors (--json)
nyq mcp show fs                                # connect to one: status, version, tools (--json)
nyq mcp add deepwiki https://mcp.deepwiki.com/mcp   # opens your browser if it asks for a sign-in
nyq mcp add --no-login --header 'X-Team=${TEAM}' docs https://example.com/mcp
nyq mcp add fs --env ROOT=. -- npx -y @modelcontextprotocol/server-filesystem .
nyq mcp add --project fs -- npx -y some-server # into the project's .mcp.json
nyq mcp remove fs                              # and its saved sign-in (--project, --global)
nyq mcp login deepwiki / nyq mcp logout deepwiki  # `mcp auth` is an alias of login
nyq mcp login --no-browser deepwiki            # over SSH: open the address anywhere, paste the result
nyq mcp approve NAME|--all / nyq mcp reject NAME  # project servers; shows what each one runs
nyq mcp trust [list|approve NAME|reject NAME|approve-all|reset]
```

`add` refuses an existing name unless `--force`; `--bearer-token-env VAR` and `--cwd DIR`
are available too. It also refuses plain `http://` except to this computer, a written-out
`Authorization` header in your profile, and a file with a misspelled servers key or that
is a link. In `list --json` each server has a `status`: `ready`, `idle`, `connecting`,
`retrying`, `failed`, `needs_login`, `disabled`, `waiting_for_approval`,
`not_supported`, `missing_env` or `invalid_env`. A usage mistake with `--json` prints
`{"kind": "mcp_list", "error": …, "code": …}` and exits 2; `show` exits 1 unless the
server is ready. A project's `.mcp.json` server that you trust (`nyq mcp trust
approve NAME`, or `/mcp trust …`) connects at startup like a profile server; its
configuration hash is recorded in `~/.nyq/trusted-mcp.json`, so editing the entry
makes it untrusted again. `nyq mcp trust reset` also forgets editor-supplied
stdio servers trusted for this workspace. Until then a project server may not read environment
variables (`${VAR}`) or send credentials (`Authorization` headers,
`bearer_token_env`, `header_env`); such entries are skipped with a hint to trust them.

Stdio servers do not inherit nyq's provider or upgrade credentials. Variables
such as `ZALTHAR_API_KEY`, `OPENCODE_API_KEY`, `XAI_API_KEY`,
`ANTHROPIC_API_KEY`/`ANTHROPIC_AUTH_TOKEN`, `DEEPSEEK_API_KEY`, `NYQ_API_KEY`,
`OPENAI_API_KEY`, `NYQ_CODEX_AUTH`, `GITHUB_TOKEN` and `GH_TOKEN` are removed
from the inherited environment; ordinary variables such as `PATH` and `HOME`
remain, and a server's explicit `"env"` entries are still passed exactly as
configured.

HTTP servers that require OAuth: adding one starts the sign-in in your browser (dynamic
client registration + PKCE), and `/mcp login NAME` does so later, while you keep
working. With `--no-browser` nyq shows the address to open on any device and takes the
address your browser ends up on. Tokens are stored under `~/.nyq/mcp-auth/` (mode 0600)
once the server has accepted them, and refreshed automatically; a project server's are
kept for that project only. When a sign-in stops working nyq says so once. `/mcp logout
NAME` forgets the tokens and revokes them when the authorization server supports it, or
tells you that it does not.
When a server answers that a call needs more access (`insufficient_scope`), the
next `/mcp login` asks for the extra scopes too. Tools appear as
`mcp__<server>__<tool>` (names that would be equal get `_2`, `_3`, …); their arguments are checked against the tool's input
schema before the call, and progress the server reports shows on the tool's
status line. Servers that change their tools, prompts or resources
(`list_changed`) are re-listed live. A server's `instructions` are added to the
system prompt and to tool-search results.

Servers may ask you for input (elicitation): in the terminal nyq asks each form
field in the question pane, and opens URL requests in your browser after you
agree, then waits up to 10 minutes for the server to finish. Print mode asks on the terminal when stdin, stdout and
stderr all are one (not with `--json` or `--quiet`) and declines otherwise;
over ACP the request is forwarded to the editor when it supports elicitation.

Connected MCP tools are deferred by default rather than all sent with every
request: the model gets `mcp_search_tools` to find them and `mcp_select_tool`
to make one callable for the rest of the session. Servers that offer resources add `mcp_list_resources` and
`mcp_read_resource`; servers with prompts add `mcp_list_prompts` and
`mcp_get_prompt`. Server prompts become slash commands:
`/mcp:<server>:<prompt> [args]` (arguments in order, or `name=value`) fetches the
prompt and sends its messages as your turn; `/help` lists them. A missing
argument is reported with the server's suggestions (`completion/complete`).

**Large results in shell commands.** A command that nyq's `bash` tool runs can call an
MCP tool itself and keep the result out of the conversation; the model is told so:

```sh
nyq mcp call mcp__linear__list_issues '{"team":"ENG"}' > issues.json   # `-` reads the arguments from stdin
jq '[.issues[] | select(.state == "open")] | length' issues.json
nyq mcp call list linear              # also: search WORDS, help TOOL
```

It prints the tool's structured content as JSON, or else its text. When that goes to a
file or a pipe, one line on standard error gives the size and shape: field names, list
lengths and short values that repeat (`state: "open"|"done"`), never titles or ids.
Each call meets the same mode, rules, hooks and approval prompt as a direct call, at that
moment, and time spent on the prompt counts toward the command's timeout. `list`, `search`
and `help` need no permission. What the command prints, and files it writes with `>`, count
as text from that server for the prompt-injection boundary. It works on macOS and Linux,
only while a foreground command runs, and also in the sandbox (no path or port is opened);
a program that closes inherited files before it starts nyq, such as Python's `subprocess`
without `close_fds=False`, can't use it. 16 calls run at once in one nyq process.

| Exit code | Meaning |
| --- | --- |
| 0 | the tool ran; its data is on standard output |
| 1 | the call failed, there is no such tool, or the connection was lost |
| 2 | wrong usage, or arguments the tool does not take |
| 3 | not in a command nyq runs, the command ended, or another nyq version |
| 4 | no room within 2 minutes; nothing ran |
| 5 | permission was not granted; nothing ran |
| 6 | the tool returned an error, shown on standard error |
| 7 | the result is over 16 MiB; none of it came |

Inside a session, `/mcp` opens a menu: servers that need you first, type to filter,
Enter opens a server's state, tools and actions (log in or out, connect, approve,
reject, remove). `/mcp list` prints states, permission defaults and tool names, and
`/mcp show NAME` one server. `/mcp add`, `remove`, `login`, `logout`, `approve` and
`reject` take the same options as `nyq mcp` and apply at once. Changes made elsewhere,
such as your own edit or `nyq mcp add` in another terminal, load with your next prompt
or `/mcp` command and touch only the servers they change; a project server whose entry
changed waits for approval again. `/mcp reload` also retries servers that failed,
and `/mcp path` prints the config path. To look at what a server offers yourself:
`/mcp resource list|templates SERVER`, `/mcp resource read SERVER URI`,
`/mcp resource complete SERVER URI-TEMPLATE VAR [VALUE]`, `/mcp prompt list SERVER`
(`*` marks required arguments), `/mcp prompt get SERVER NAME [ARGS-JSON]` and
`/mcp prompt complete SERVER NAME ARG [VALUE]`.

## Extensions

Extensions add tools, slash commands, event handlers and status-line text, written
in any language: nyq starts each one as a child process and talks JSON-RPC 2.0 to it
over stdio (one JSON object per line). An extension is a directory with an
`extension.json`:

```json
{"name": "word-tools", "version": "0.1.0", "description": "word_count and an rm -rf guard",
 "command": ["python3", "ext.py"]}
```

in `~/.nyq/extensions/<dir>/` or the project's `.nyq/extensions/<dir>/`. Project
extensions start only once you trust them (`/extensions trust` records a hash of the
directory's files, dependency folders such as `node_modules` included, in
`~/.nyq/trusted-extensions.json`; any change needs trusting again). One that contains
a link, or whose manifest names a path outside its directory (`../shared/ext.py`,
`PYTHONPATH=/opt/lib`), cannot be trusted; `/extensions` says why. `word-tools = false` under `[extensions]` in `settings.toml` disables one. They
start in the background (print mode and ACP wait for them), run unsandboxed with your
permissions, log their stderr to `~/.nyq/logs/ext-<name>.log`, and are restarted once
if they crash.

An extension that needs a newer protocol than this nyq speaks (`1`) can say so with
`"protocol": 2` in `extension.json` or in its `initialize` answer; nyq then does not run
it and asks you to upgrade. When you interrupt a tool call, nyq stops waiting and sends
the notification `{"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":7}}` with
the id of the `tool/call` request; extensions that don't know it can ignore it. After an
interrupt, crash or timeout, the model is told that a tool that is not read-only may or
may not have taken effect.

In the `initialize` handshake an extension registers:

- **tools**, offered to the model as `ext__<extension>__<tool>`: read-only ones run
  freely, others ask like any change; permission rules such as
  `"allow": ["ext__word-tools__*"]` work as for MCP tools;
- **commands**, `/name args`, listed under Extensions in `/help` and the `/` menu;
  they print a message and/or send a prompt;
- **events**: `session_start`, `user_prompt` (block, rewrite or add context),
  `tool_call` (block or rewrite the input, for every tool including subagents'),
  `tool_result` (rewrite what the model sees), `turn_end`, `before_compact` (extra
  summary instructions) and `session_end`, each with a timeout (5 s by default);
- a **status** text, updated later with `status/set`.

Extensions can also show notices, ask yes/no or text questions, and send messages as
the user (`ui/notify`, `ui/confirm`, `ui/input`, `session/send`). The status line is a
terminal-UI feature; commands also work in editors (ACP), and tools and events in print
mode too.

```sh
nyq extensions list                            # alias: nyq ext
nyq extensions install ./examples/extensions   # a directory, git URL or owner/repo
nyq extensions remove word-tools
nyq extensions path
```

An `install` command in the manifest (e.g. `npm install`) is shown with shell-visible
argv quoting, control characters escaped and long lines truncated, together with the
extension command that will auto-start, and run only after you confirm (`--yes` skips
the question). In a session, `/extensions` lists them with
their state, tools, commands and log path, and `/extensions reload` restarts them.
The protocol, a dependency-free TypeScript/JavaScript helper
(`examples/extensions/sdk/`) and two examples (Python: a `word_count` tool, `/hello`
and an `rm -rf` guard; Node: the Git branch in the status line and repository context
for each prompt) are in [`examples/extensions/`](https://github.com/Znskr/nyq/tree/main/examples/extensions).

## Editors (ACP)

`nyq acp` speaks the [Agent Client Protocol](https://agentclientprotocol.com) over
stdin/stdout, so editors such as Zed can drive it. In Zed's `settings.json`:

```json
{ "agent_servers": { "nyq": { "command": "nyq", "args": ["acp"] } } }
```

Each editor session is a regular nyq session (same model choice, tools, skills,
profile MCP servers, sandbox and saved conversation). Streamable HTTP and SSE MCP
servers the editor passes are connected too. A stdio server is not treated as
trusted merely because the editor supplied it: before it can spawn, nyq shows
its exact command, arguments, environment and working directory and asks whether
to run it once or trust that exact configuration in this workspace. The trusted
hash is stored in `~/.nyq/trusted-mcp.json`; changing any of those fields
requires a new decision. This startup trust prompt also appears in Yolo mode,
because it is a configuration-trust decision rather than a tool approval.
Answers, reasoning and tool calls stream into the editor, file edits show as
diffs, and approvals appear as the editor's permission prompts (allow once,
always for this session, reject). The session mode is **Ask**, **Auto** or
**Yolo** (a classifier in Auto; Yolo never asks after startup trust is settled).
A saved Yolo mode starts as Ask here. Start it with `"args": ["acp", "--yolo"]` or `"args": ["acp", "--permission-mode", "auto"]` to set the mode.
An editor cannot switch the session to Yolo afterwards unless your own `settings.toml` (not a project's `.nyq/settings.toml`) sets `acp.allow_bypass_modes = true`.
HTTP and SSE servers the editor passes are trusted the same way as stdio servers: nyq shows the name, URL and headers and asks before connecting, including in Yolo.
Opening a session fails with `-32602` when an entry in `mcpServers` cannot be used: a
relative `command` path (a bare name is looked up in `PATH`), a `url` that is not
https (plain http works on this machine and on private networks), or two servers with one name. `_meta.nyq.profileMcpServers` set
to `false` leaves out your own servers.
Flags such as `--sandbox` and `--model` work before or after `acp`.

The editor's session settings hold the **Model** (the same list as `/model`),
**Reasoning** (when the model offers a choice), **Fast mode** (when it has one) and the
**Sandbox**: read only, workspace write, or workspace write with network. Turning the
sandbox off there needs `acp.allow_bypass_modes = true`, like Yolo. A change made during
a turn applies from the next one. While a command runs, its card shows the newest
output. When the sandbox seems to have blocked a command, nyq asks whether to run it
again with network access or without the sandbox; the network can also stay on for the
session.

Without a sign-in or key, `session/new` fails with `-32000`. Editors that set
`clientCapabilities.auth.terminal` are offered a sign-in to nyq Pro (`nyq acp --login`) in
`authMethods`, and can then open the session on the same connection.

The `/` menu offers `/compact`, `/reset` (which leaves background processes running),
`/undo`, `/rename` (with a title, or without one to let the model choose), your prompt templates, skills, MCP prompts (`/mcp:server:prompt`) and extension
commands. Other terminal commands are not available in the editor. `/compact` fails with
`-32600` when there is nothing to compact and `-32603` when the summary fails; the
conversation then stays as it was. `nyq status --json` lists nyq's own commands under
`commands`.

Saved sessions can be listed and reopened from the editor with the model, effort and
fast mode they last used (unless `--model` or `--provider` is given), and
`session/resume` reconnects without replaying history.

A turn's stop reason is `end_turn` only for a finished answer. It is `max_tokens` when the
reply kept reaching the output limit, `max_turn_requests` for a step, time or cost limit
(`_meta.nyq.limit` says which), `refusal` when the provider withheld the answer, and
`cancelled`. `usage` holds the tokens the prompt used.

For editor developers:

- **Steering.** A `session/prompt` with `_meta.nyq.steer: true` joins the running turn
  before its next model request instead of waiting for the turn to end. It takes text only,
  up to 64 KiB. The answer comes when the turn ends: `_meta.nyq.steering` is `absorbed`, or
  `dropped` when the turn was cancelled first. If no turn takes it, the request fails with
  `-32600`; send it as a new prompt. `agentCapabilities._meta.nyq.steering` announces this.
- **Instructions.** `systemPrompt` in `session/new` (text blocks, up to 64 KiB), or
  `_meta.nyq.systemPrompt`, is added after nyq's own system prompt and kept with the session.
- **Titles and retries.** `session_info_update` brings the title after a prompt, on load and
  on `/rename`. While nyq tries a model request again, its
  `_meta.nyq.modelResponseRecovery` has `state`, `attempt`, `message` and usually `cause`;
  `null` means it is over.
- **Notices.** nyq's own messages are `notice` updates for editors that set
  `clientCapabilities.session.notices`, which also get startup warnings. For others they are
  thought chunks with `_meta.nyq.notice` set to `true`.
- **Messages and calls.** The chunks of one message share a `messageId`; loading a session
  gives its messages the same ids each time. Tool calls carry their arguments in `rawInput`,
  with credentials masked. An image type nyq cannot send fails the prompt with `-32602`.

`--add-dir`, `--no-additional-dirs` and the directories saved with `nyq workspace`
apply to each session's folder. `nyq acp --log-file PATH` appends request and error
logs to a file, since stdout carries the protocol. `ask_user_question` is not
available in this mode.

## Embedding (libnyq)

libnyq runs the same agent inside a Python, TypeScript, Swift or Kotlin program,
or anything that can call C. The program gives it tools, skills, MCP servers, model
endpoints and keys (one per user if it likes), answers its permission requests, and
reads each turn as events. Turns can be steered, queued, cancelled one by one, and
continued by another process after a restart. See
[libnyq/README.md](https://github.com/Znskr/nyq/blob/main/libnyq/README.md).

## Sessions

Conversations are saved as JSONL under `~/.nyq/sessions/`, one item per line.
The transcript and its lock are created without following a symlink in any path
component (a symlinked `sessions` directory or a symlinked transcript is refused).
Each session also records its provider, model, reasoning effort and fast mode
(again whenever you switch), and `-r`, `-c` and `/resume` restore them; `-m` or
`--provider` on the command line takes precedence. Listings, the picker and
`-c`/`last` order sessions by their last activity. Sessions are named by their
first real prompt (a lone slash command is skipped; an image-only prompt gives
"Image session"; otherwise "Untitled session"). Each listing is cached in
`<id>.summary` next to the transcript until the file changes.

Prompt history is in `~/.nyq/history`: each prompt is appended as it is sent
(safe with several nyq windows open), tagged with its workspace, and the file
keeps the newest 1000 prompts.

The resume picker (`/resume`, `nyq -r`) shows each session's title,
workspace, turn count and last activity; `Tab` switches between **This
workspace** and **All workspaces**, and typing filters by title, first prompt,
directory or id. A session that is open in another nyq, or in another conversation of
this one, cannot be resumed twice: nyq says which process has it and offers a **fork**, a
new session with everything up to its last finished turn. A session resumed in another
folder belongs to that folder from then on.

`/fork` asks where to split. The first row copies the whole conversation; the others are
your prompts, newest first (type to filter). Choosing one continues in a new session with
everything before that prompt, and puts the prompt and its images back in the input to
change and send. Files changed since stay as they are on disk. When subagents had started
by then and did nothing since, nyq asks whether to bring them; others stay with the
original. `/fork all` copies everything without asking.

Messages that wait for their turn are saved next to the session (`<id>.queue`). If nyq
stops before they are sent, they are back in the input when you resume.

`/rename Title` stores a title on the session (a metadata line in the JSONL) so
`nyq sessions` and the resume picker show it. `/rename` with no title asks the
model for a 3–6 word name, from the last 12 messages (4 KiB at most) and with the
connection's `title_model` if it has one. `/continue` asks the model to resume an interrupted
or cut-off response, without adding a new user message. When nyq was stopped in the
middle of a turn (a crash, a closed terminal), the next start in that directory says
`Interrupted turn · /resume to continue`, and opening the session asks whether to
continue. nyq never continues by itself, because the last request may already have
been answered and billed. `/reset` clears the
transcript and stops background processes but keeps this session. `/clear` starts a
fresh session the way `/new` does; both keep background processes running.

Sessions survive crashes: calls with side effects are journalled before they run,
and a session reopened after a crash tells the model which calls never started,
which may have run (check before repeating), and which reads are safe to repeat;
nyq never re-runs a call by itself. Failed model requests are kept in the session
for audit but never shown to the model. What is and isn't guaranteed is in
[docs/reliability.md](https://github.com/Znskr/nyq/blob/main/docs/reliability.md).

`nyq export ID|last [--redact] [--format jsonl|sharegpt] [-o PATH]` writes a
session (or every session with `--all -o DIR`) for your own use; nothing is
uploaded. `--redact` scrubs credentials, replaces your home with `~` and the
workspace with `<ws>`, and drops images.

`nyq session show [last|id]` prints every turn of the transcript with the
model settings, last update and history length, `nyq session resume
[last|id]` is the same as `-r`, and `nyq session delete <last|id>` removes the
session with its artifacts, subagents, usage copy and terminal tape.
`nyq sessions --limit 20` names the id to continue from: add `--cursor ID` for the
next ones. `--live` lists the conversations some nyq has open, working ones first.
`nyq session ID --tail N` prints the last N finished turns in full (also with
`--json`), `nyq session ID/NAME` a subagent's conversation, and `nyq session --id ID`
takes only a complete id, for scripts.
`nyq sessions` notes how many saved sessions could not be read; `nyq doctor`
names them (and sessions over 64 MB) with a recovery hint.

## Long conversations

When a request uses 80% of the context window (the "Auto-compact at" setting), nyq
compacts, cheapest step first: it prunes old tool output from the request (long
results, superseded file reads, old errors and images; no model call), and only if
that isn't enough asks the model to summarize the oldest messages while up to four of
the newest turns stay verbatim, as far as they fit in 40% of the room compaction aims
for (a fifth of the window, or half the threshold if that is less, without the system
prompt and tools). The summary keeps the intent log, the task's goal and schema, and the
latest build state. nyq adds your own messages word for word (the first and as many of
the newest as fit in 12,000 characters), so your instructions don't depend on the
model's paraphrase, and the newest final replies in the same way (8,000 characters).

Goals, decisions, intents, open questions and files are numbered entries (`[D3]`). A
later summary adds entries or replaces one by its number; it never rewrites the others.
nyq marks an entry `[check: …]` when it quotes something that is not in the
conversation, names a tool call that does not exist, or calls a failed one a success.

What a summary replaces is saved word for word with the session's stored results, with
secrets removed: turns (`M1`), tool calls (`T1`) and earlier summaries (`L1`). The model
opens or searches them with `read_tool_result`, and text from the web or other untrusted
sources stays marked as such. If they can't be saved, nyq does not compact.

`/compact` summarizes on demand and keeps the newest turns in the same way. While a
summary is written, the working line shows how much of it is there, such as
`Compacting 66% (15s)`, and the turn's own clock stands still; `✓ Context compacted
(2m10s)` stays in the transcript. With OpenAI and Anthropic models `/compact` first warns
that the model's saved thinking may be lost.

Automatic compaction asks for the summary with the turn's own request (same tools and
effort), so the provider can use its prompt cache. `/compact`, a retry, and compaction
after a rejected request send a separate request without tools and with the model's
lowest effort. If that fails too, nyq asks one model of another family, when the
same connection lists one that costs no more. Summaries never use fast mode. After a
failure that may already have been billed nyq sends nothing more. A compaction that fails
leaves the conversation as it was and the turn goes on.

A request the provider rejects as too long compacts and retries once. If it is still too
long, the turn ends and your message returns to the input to be shortened. The
window defaults to the model's listed context window, else 128k (32k for Ollama); set
`NYQ_CONTEXT_WINDOW` to match your model (0 disables automatic compaction).
Resumed sessions start from the latest summary, with the working set and intents
restored.

## Images

Mention an image as `@path/to/shot.png` (put a path with spaces in quotes:
`@"My shot.png"`), or drag image files into the terminal, to attach them to your
message. The model can also look at workspace images with `read_file` or `view_image`.
Attachments can be PNG, JPEG, GIF or WebP files up to 20 MB.

An image is sent when it is at most 3.75 MiB and 8,000 pixels per side, or 2,000 pixels
per side in a request with more than 20 images. For a larger one the model gets a note
instead and can make a smaller copy. nyq saves every attached image under
`~/.nyq/artifacts/<session>/images/` and tells the model the path. The model's file
tools can open those copies; sandboxed commands can't read them, so a command
that shrinks one needs your approval to run outside the sandbox.

One request carries at most 30 MiB of images and 100 of them. Beyond that the oldest are
left out, a block of up to 25 images or 7.5 MiB at a time, each replaced by a note with
its path. The saved conversation keeps them. If a provider still refuses a request as too
large, nyq retries with fewer images and stays at the lower limit for that model until you
start a new conversation or restart.

When the models.dev catalog
says the current model can't read images, the model gets a `vision` tool instead of
`view_image`: it sends the images and a question to a vision-capable model of the same
provider (the connection's `vision_model`, `NYQ_VISION_MODEL`, or the catalog model with
the most similar name) and returns its description. In `ask` mode nyq asks you first.

`/image PATH` attaches an image to your next message (as do `@path`, `/paste`
and `Ctrl+V`). An attached image shows as an `[Image #N]` token in the input;
deleting the token drops the image. `/images` lists pending images
(`/images remove N`, `/images clear`).

## Terminal tapes and session repair

Run `nyq --record` (or set `NYQ_DEBUG_RECORD=1`) in an interactive terminal to save
timestamped terminal output and size changes to `$NYQ_HOME/tapes/<session>.cast`
(default `~/.nyq/tapes/`; a session's later tapes end in `-2`, `-3` and so on).
`NYQ_RECORD=PATH` chooses the file and replaces one that is there. nyq shows the path
when it starts; `NYQ_DEBUG_RECORD_SILENT_BANNER=1` hides that line.
The tape covers the whole interactive run, including session switches. Tapes use
asciicast v2: play them with `asciinema play` or `nyq replay <tape> --speed 2`
(default speed: 1). Recordings contain the visible conversation and tool output;
keep them private when that output is sensitive.

`nyq session recover <id>` copies all readable conversation items into a new
session, skipping broken lines and reporting item and skipped-line counts. The
source is left unchanged, even if its header or final line is damaged.
`nyq session migrate <id>` atomically adds the current version to an older JSONL
header, or supplies a missing header, preserving the conversation. Repeating it
leaves a current file unchanged. Migration refuses corrupt items; recover those
first. Both commands accept a unique filename id prefix.
`nyq session migrate --all` (also `nyq sessions convert`) migrates every saved session whose header is from
an older format (what `nyq doctor` counts), with the same checks for each. A
session that fails (a corrupt item, or open in another nyq) is left unchanged
and listed without stopping the rest, and the command then exits non-zero;
files without a readable header are skipped and named for `recover`.

## Pull requests and issues

`nyq pr [context]` drafts a pull request for the current branch. The draft file
is created mode 0600 with a random name under `~/.nyq`, not in the shared temp
directory. nyq collects the
commits and diff since the merge base with the default branch (`origin/HEAD`, else
`main`/`master`; `--base BRANCH` overrides) plus your context, asks the configured
model for a title and a body with `## Summary` and `## Testing`, and prints it. In a
terminal you can then **p**ublish, **e**dit it in `$VISUAL`/`$EDITOR`, or **c**ancel.
Publishing runs `gh pr create` (add `--draft` for a draft PR); if the branch has no
upstream or unpushed commits, nyq asks before pushing it to `origin`. `--publish`
skips the review step. Without a terminal the draft is only printed.

`nyq issue [context]` does the same for an issue (`## Summary`, `## Steps to
Reproduce`, `## Expected`, `## Actual`) from your context and a short repository
snapshot, and publishes it with `gh issue create`. Both need the GitHub CLI (`gh`)
to publish.

## Upgrades

`nyq upgrade` installs the newest release of `Znskr/nyq` from GitHub:
`--channel stable` (default) skips prereleases, `--channel latest` (or `dev`) includes them; the
choice is remembered. It downloads the archive for your platform, verifies it against
the release's `SHA256SUMS`, validates the new binary's executable format and CPU
architecture without running it, and atomically replaces the running executable
(on Windows the old one is renamed to `nyq.exe.old`).
`--check` only reports. Release checks use GitHub's public API; if you hit its
anonymous rate limit, set `GITHUB_TOKEN`.

Interactive sessions upgrade themselves in the background: 10 seconds after start,
and then every 30 minutes, nyq checks the saved channel and, when a newer release
exists, downloads it, verifies it against `SHA256SUMS`, validates its format and
architecture without executing it, and installs it over the executable, the same
way `nyq upgrade` does, without asking.
The status line shows `upgrading to X.Y.Z...` meanwhile, then
`update ready: ctrl+g to reload` (or `upgrade failed`, in which case the old binary
keeps running and the next check tries again). Nothing changes in the running
session until you press **Ctrl+G**: nyq then saves the conversation, restores the
terminal and starts the new binary with the same flags and directory, resuming the
same conversation (`--resume <id>`; a prompt given on the command line, `-c`, `-r`
and `--record` are not repeated). Ctrl+G waits while a reply is streaming, prompts
are queued, a question, approval, menu, picker or the transcript viewer is open, or
the input holds a draft. While other conversations are open in the window it asks you to close
them first (`/instances`), since only one is resumed. Print mode (`-p`, `nyq ask`), `nyq acp` and binaries run
from a cargo `target/debug` or `target/release` directory never auto-upgrade.

Security note: `SHA256SUMS` verifies that the archive matches the checksum file
in the same GitHub release; it is not publisher authentication. Release signing
(for example with an offline key or Sigstore identity pinned by the updater) is
still outstanding because no signing key has been chosen yet. Until signatures
are verified, a compromised GitHub release could replace both files consistently;
the updater's remaining pre-install check is strictly non-executing format and
architecture validation. If that supply-chain risk is unacceptable, disable
auto-upgrade and upgrade manually after reviewing the release.

On macOS the updater stages the replacement with a quarantine attribute and runs
`/usr/bin/codesign --verify --strict` plus `codesign -dv` and
`/usr/bin/spctl --assess --type execute`. Because releases are unsigned today,
a failed or unavailable check is a prominent warning rather than a refusal by
default. Set `upgrade_require_signature = true` in your own settings, or
`NYQ_REQUIRE_SIGNED_UPGRADES=1`, to require all of the following: the quarantine
attribute was set, Gatekeeper accepts the binary, and the signature is a
Developer ID Application whose team ID matches `NYQ_DEVELOPER_TEAM_ID` in the
source (ad-hoc signatures are rejected). Until that constant is the real team
ID, strict mode fails closed.

To turn auto-upgrade off, set `auto_upgrade = false` in `~/.nyq/settings.toml`
(or **Auto-upgrade** under `/settings` → Advanced), or set `NYQ_AUTO_UPGRADE=0`
(`NYQ_NO_UPDATE_CHECK=1` also disables it). `nyq upgrade` keeps working either way.

## Usage and diagnostics

`/feedback` opens the [issue page](https://github.com/Znskr/nyq/issues/new).
`/trace` writes a private file to `~/.nyq/traces/` (mode 0600) and copies its path; on
macOS it copies the file itself. **It holds your conversation, file names, commit
messages and settings.** Keys, tokens and passwords that nyq recognizes are redacted,
but read it before you share it.

The file is JSON Lines: one record per line, whose `type` says what it holds. The first
is `nyq_trace` with the `format_version`; the last is `end`, whose `records` counts the
ones before it, so a trace without it was cut off. Skip types and fields you do not know.

| Records | What they hold |
|---|---|
| `summary` | platform, terminal, model, permission mode, sandbox, workspace, session, context and tokens |
| `problems`, `problem` | the newest three failures of each `kind`: `tool_call`, `network_call`, `compaction`, `model_catalog`, `output_limit`, `mcp_server` |
| `tool_calls`, `tool_call`, `failed_tool_call` | the last 50 calls and the last 32 failed ones, with `call_id`, outcome, time in `ms`, arguments and result |
| `network`, `network_call`, `failed_network_call` | model requests with time, attempts and tokens, and the last 32 failed ones |
| `compaction`, `compaction_event`, `failed_compaction_event` | compactions and how they ended |
| `model_catalog`, `failed_model_catalog_event` | model lists that could not be fetched |
| `auto_reviews`, `auto_review`, `held_auto_review` | what the reviewer of auto mode decided and why, and the last 32 calls it held |
| `turn`, `key_stops`, `key_stop` | turns, and each `Esc` or `Ctrl+C` in the input that stopped one |
| `subagents`, `subagent`, `permissions` | the session's named subagents, and what "don't ask again" allows |
| `last_crash`, `last_crash_record` | the last crash report, for 24 hours |
| `git`, `setting`, `skill`, `skill_problem`, `mcp_server`, `renderer_state` | the branch, changed files and last 5 commits; settings that are not the default and where they come from; skills; servers; the screen |
| `transcript`, `transcript_entry` | the last 400 conversation entries; long texts lose their middle |
| `trace_log`, `trace_log_line` | the end of the [debug log](#environment-and-limits), when one is on |

```bash
jq -c 'select(.type == "failed_tool_call") | {tool, outcome, ms}' ~/.nyq/traces/trace-*.jsonl
```

When the terminal UI stops on an unexpected error, nyq saves
`~/.nyq/diagnostics/last-crash.jsonl` (mode 0600) and prints its path. After a panic it
holds the message and where it happened. The next crash replaces it.

Each session keeps diagnostic records in `<id>.events` next to its transcript (mode
0600, at most 4 MB, deleted with the session): turns, model requests with timing,
retries and token counts, compactions, reviews of auto mode, and each tool call with a short redacted summary and how it
ended (`ok`, `failed`, `tool_error`, `denied`, `blocked`, `cancelled`, `unknown` or
`invalid`). They hold no message text or tool output.
`nyq session events [ID] [--limit N] [--json]` prints them.

With `NYQ_RECORD_REQUESTS=1`, nyq also saves every model request (system prompt, tool
definitions and the conversation as sent) under `~/.nyq/requests/<session>/`, to see
exactly what a model was given. Authentication is never part of it and known secret
shapes are scrubbed, but the files contain your conversation and code. They are deleted
with the session, and `nyq status` shows whether this is on.

Every response that reports tokens (including compaction and subagents) is recorded
privately in `<NYQ_HOME>/usage.jsonl` (default `~/.nyq/usage.jsonl`). `/usage [today|24h|7d|month|30d]`
(also `/cost`) and `nyq usage --period 7d` print provider and model totals with each
model's share of tokens; `today` starts at midnight and `month` on the first, in your
time zone, and `/usage session` totals this conversation. `/usage` alone opens a panel:
`←→` change the period, typing filters the models, `Enter` shows one in detail (share,
cache hits, reasoning, cost) and `Ctrl+R` reads the log again. These are local request totals, not the subscription's live window
counters; use `/credits` or `nyq credits` for those.
Costs are estimates using local models.dev data in `~/.nyq/models.json` or
`~/.cache/opencode/models.json`, then a small built-in OpenAI pricing table.
Unknown pricing is reported separately; nyq Pro subscription requests (and
those of the former Codex and Grok sign-ins) show **subscription**, with no dollar cost. Cached input is included in input totals and
priced separately; Anthropic prompt-cache writes are priced at the catalog's
cache-write rate, and reasoning tokens (part of output) are shown when the provider
reports them. The log drops records older than 35 days once it grows past 8 MB, and
reports note how far back it is complete ("tracking since"). Each saved session keeps
a copy of its own records in `sessions/<id>.usage`, so resuming does not rescan the log.

`/stats` shows session turns, successful model requests, input/output/cached
(and reasoning and cache-write) tokens, tool calls by name, and for this run the
wall time, time spent waiting on the model, and lines added and removed by
`write_file`/`edit_file`. Resuming restores recorded usage and
saved transcript counters; historical requests without reported usage cannot be
recovered. `/status` or `nyq status [--json]` shows the selected model, its endpoint
(`provider_endpoint`), effort,
profile, authentication sources (never credentials), sandbox, MCP servers, skills,
permissions paths and context window. `/status` starts with the id of the session. CLI
status does not connect MCP servers.
`nyq models` lists the same provider catalog as the picker, and `/version` shows the
installed version.

`nyq doctor` checks everything; `nyq doctor AREA…` checks only the areas you name:

- `install`: other `nyq` programs on PATH, and the terminal.
- `config`: your settings and the project's, with unknown keys and the closest name
  nyq knows; misspelled `NYQ_` variables, values nyq cannot use and proxies it does not
  support; `hooks.json`, `keybindings.toml`, `disabled_tools`; and whether the profile
  folder is writable.
- `auth`: the provider, the credentials and their expiry, whether the endpoint answers
  within five seconds, and, from the provider's own model list, whether it takes the key
  and has the model. No prompt is sent. A provider without a list is not a problem.
- `sandbox`: whether commands can be confined.
- `mcp`: the configuration, and a connection to each server, with the time it took and
  its tools. All servers share five seconds; one that did not get a turn is listed as
  not checked. A project server you have not trusted is never started.
- `sessions`: the 64 newest saved sessions, for at most five seconds, and files left
  behind by deleted ones. `--deep` reads every session and `--fix` removes the leftover
  files, except those changed within a day. Either flag alone checks only sessions.
- `git`: git, the repository, and whether `gh` is signed in and can read it.
- `skills` and `themes`: files that do not load, agent profiles included, and bad
  `theme_colors` entries.

Each problem has a `fix:` line. `!` marks something to look at; `✗` marks a failed check,
which makes doctor exit with 1. An unknown area exits with 2 and suggests the closest.
With `--json` each check has a `status` (`ok`, `warn` or `fail`) and a `fix`.

nyq reaches providers through `HTTPS_PROXY` or `ALL_PROXY` when set, as
`http://HOST:PORT` or `http://USER:PASSWORD@HOST:PORT`; SOCKS proxies are not supported.
An error says so when the proxy, and not the provider, refused a connection.

`nyq doctor`, `models`, `usage`, `credits`, `sessions`, `session show`, `session migrate|recover`,
`workspace`, `upgrade` and `mcp list` accept `--json`. `nyq -v` prints the version.

`nyq bench run DIR [--ablate KEY=VALUE] [-o results.jsonl]` runs every task folder
under DIR headless (a `task.toml` with `prompt`, an optional `fixture` folder copied
into a scratch workspace, a `check` script and `timeout_secs`; see
`bench/examples`), one JSONL result per task; `--profile` and `--ablate` (repeatable)
change settings for every run, to measure one mechanism. `nyq bench report A B`
compares two result files.

### Environment and limits

| Variable | |
|---|---|
| `NYQ_PERMISSION_MODE=ask\|auto\|yolo` | default permission mode, below `--permission-mode`/`--yolo` and above settings (also applies to `-p`) |
| `NYQ_AUTO_COMPACT=70\|off` | percentage of the context window that starts compaction, above settings; any other value stops nyq at the start |
| `NYQ_CLASSIFIER_MODEL=ID` | the model that reviews calls in auto mode, above settings |
| `SYNC_UPDATES=off` | draw without synchronized updates, for terminals or multiplexers that flicker or hang with them |
| `NYQ_DEBUG=1` | like `--debug`: developer-only features (the `/tools` menu) for this run |
| `NYQ_MAX_OUTPUT_TOKENS=N` | per-request output cap (`max_tokens`) for the DeepSeek and Anthropic wires; also `max_output_tokens` in settings.toml. Default: the endpoint's listing or catalog value, else 256k on `api.deepseek.com` and 32k elsewhere |
| `NYQ_REQUEST_TIMEOUT_SECS=N` | base response-header deadline for model requests in seconds (default 300; large serialized requests extend it proportionally, up to 4×). Also `request_timeout_secs` in settings.toml; `NYQ_REQUEST_TIMEOUT` is accepted as an alias. Control calls keep their short timeouts |
| `NYQ_REQUEST_RETRIES_AFTER_SEND=N` | retries after a model request may already have been submitted (default 1, at most the overall retry budget; 0 disables). Also `request_retries_after_send` in settings.toml. Such a retry can duplicate provider-side processing and billing, because these providers do not offer an idempotency key for streaming generation requests |
| `NYQ_AGENT_EFFORT=low\|medium\|high` | how much nyq checks its own code changes (see "Agent effort"); also `agent_effort` in settings.toml. Default: medium for `-p`, low interactively |
| `NYQ_MAX_AGENT_STEPS=N` | cap on model requests per turn (interactive default unlimited; headless/print default 200; 0 is unlimited; also `max_agent_steps` in settings.toml). At 80% the model is told to make its best edit; after the cap it gets 3 steps to finish, then nyq stops with a notice |
| `NYQ_MAX_AGENT_SECONDS=N` | soft wall-clock budget per turn in seconds (default unlimited; 0 is unlimited; also `max_agent_seconds` in settings.toml). At 80% the model is told to finalize; after the budget it gets 3 model steps to finish while shell commands are clipped to the remaining time. Leave margin below any outer hard timeout |
| `NYQ_MAX_AGENT_COST_USD=X` | priced cost ceiling per turn (default unlimited; 0 is unlimited; also `max_agent_cost_usd` in settings.toml). Unknown provider/model pricing cannot enforce it |
| `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_BASE_URL`, `NYQ_ANTHROPIC_BASE_URL`, `ANTHROPIC_MODEL` | the `anthropic` provider: key (`x-api-key`), bearer token, Anthropic-compatible endpoint, default model |
| `NYQ_NO_OPEN_BROWSER=1` | sign-in flows print the URL instead of opening a browser (also when stdin is not a terminal) |
| `NYQ_SOUND=off\|on\|max` | overrides the sound setting |
| `NYQ_RECORD=PATH` | record interactive sessions to this tape, even without `--record`, replacing the file; `NYQ_DEBUG_RECORD=1` records like `--record`, `NYQ_DEBUG_RECORD_SILENT_BANNER=1` does not show the path, and `NYQ_RECORD_INPUT=1` also records keystrokes (never typed API keys) |
| `NYQ_RECORD_REQUESTS=1` | save every model request under `~/.nyq/requests/<session>/` (see [diagnostics](#usage-and-diagnostics)) |
| `NYQ_TRACE=1` or `NYQ_TRACE=provider,tool,mcp,acp` | live debug trace (all or some scopes), appended to `~/.nyq/logs/trace.log`. `NYQ_TRACE_LOG=PATH` (relative to the workspace) chooses the file and turns the trace on by itself, as does `nyq acp --log-file`. The file is created mode 0600, or tightened to 0600 if it already exists; a new parent directory is mode 0700; a symlink is refused. `nyq status` shows it |

`--context-limit NAME=BYTES|off` (repeatable) overrides a prompt budget for one run;
`NAME = BYTES` or `NAME = "off"` under `[context_limits]` in settings.toml sets it permanently, and
`nyq status --json` reports each value and its source. Names:
`skill_description_bytes` (120), `skill_catalog_bytes` (off), `skill_file_bytes` (off;
a larger SKILL.md or skill resource is not loaded), `skill_chunk_bytes` (32 KiB; the
`skill` tool returns larger content in parts), `mcp_description_bytes`
(off), `mcp_content_block_bytes` (8 KiB), `mcp_content_total_bytes` (32 KiB),
`project_instruction_file_bytes` (64 KiB), `project_instructions_total_bytes` (128 KiB) and
`read_file_bytes` (12 KiB: a `read_file` result ends at the last whole line that fits, with
the offset to continue from).

Provider streams (OpenAI-compatible chat, Responses, Anthropic-compatible messages,
and the Zalthar path that uses them) stop when a response exceeds
a budget, so a broken or hostile endpoint cannot grow memory without bound or hold
a turn open. Defaults sit far above normal model output. Set them in
`~/.nyq/settings.toml` or a profile; a project file cannot:

```toml
[provider_stream_limits]
max_total_bytes = 67108864
max_event_bytes = 8388608
max_line_bytes = 8388608
max_assistant_bytes = 16777216
max_reasoning_bytes = 16777216
max_tool_arguments_bytes = 8388608
max_tool_arguments_total_bytes = 33554432
max_items = 1024
idle_timeout_secs = 180
total_timeout_secs = 3600
```

`max_total_bytes` is every SSE byte of one response (64 MiB). `max_event_bytes` and
`max_line_bytes` bound one event and one line (8 MiB). `max_assistant_bytes` and
`max_reasoning_bytes` bound accumulated text (16 MiB). `max_tool_arguments_bytes`
bounds one tool call's arguments (8 MiB) and `max_tool_arguments_total_bytes` bounds
every call in the response (32 MiB). `max_items` bounds content blocks, output items,
and tool calls (1024). `idle_timeout_secs` ends a stream that sends no bytes for 3
minutes; `total_timeout_secs` ends it after one hour. A zero value keeps that field's
default. An idle stall before any output is a retryable transport failure; once
output has streamed, or when a byte/item/total cap is hit, the turn ends with an
error rather than risking duplicated output.

Retries distinguish failures before the request was sent from failures after it
may have reached the provider. Connect/DNS/TLS failures and explicit server
refusals (429, 503 and 529, plus the standard proxy retryables 502 and 504)
use the full retry budget, and the terminal keeps retrying the first group and 429, 503
and 529 for as long as they last (five minutes elsewhere). A response-header timeout, a reset after upload, a
pre-output stall or truncation, an empty reply or a 500 uses the smaller
after-send budget (`request_retries_after_send`, default 1). Those cases are
ambiguous: the provider may already be processing and billing the first request,
and Anthropic, DeepSeek and OpenAI-compatible streaming endpoints do not offer
an idempotency key nyq can use to join the duplicate. One retry is the default
because losing the whole turn is usually worse than one possible duplicate
charge; set it to 0 to disable that risk. Retry notices say when a retry is in
this after-send budget and that it may duplicate the request.
