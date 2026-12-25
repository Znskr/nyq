# Changelog

## Unreleased

- **Signed upgrades.** `nyq upgrade` and automatic upgrades only install a release signed
  by the maintainer, with an Ed25519 and a post-quantum ML-DSA-65 signature.
- **Subagents work while you do.** In the terminal a turn can end while subagents
  still work, and their report starts the next one. `Esc` stops only those started in the
  interrupted turn; `/new`, `/resume` and quitting stop them all. Up to eight run at once (was
  three), without the 15-minute limit when you are there to stop them. A message to a
  working subagent reaches it before its next step, `/agents send` starts it at once, and
  `/agents close NAME` forgets one.
- **Agent profiles.** `~/.nyq/agents/NAME/profile.toml` and `prompt.md` save a setup for
  subagents: instructions, tools, MCP servers, permission mode, model and effort. A profile
  can only narrow what a subagent may do, and a project's in `.nyq/agents` is untrusted.
- **Skills and instruction files are found in more places.** Project skills and
  `AGENTS.md`/`CLAUDE.md` now come from every parent folder below your home directory,
  with or without a repository. `~/.nyq/AGENTS.md` and linked skills may live anywhere in
  your home, such as a dotfiles folder; `skill_symlink_authorities` allows more folders. A
  new or changed skill works in your next message, `$fixlint` finds `fix-lint`, and "don't
  use $name" no longer loads the skill.
- **Instruction files have a size limit.** One is cut at 64 KiB, and files over 128 KiB
  together are left out whole, yours and the closest kept first.
  `--context-limit project_instruction_file_bytes=off` and
  `project_instructions_total_bytes=off` go back to no limit.
- **More for scripts.** `nyq ask --stream-events` prints a JSON line as each tool call
  starts and ends, and the result last. `--json` adds `partial`, `recovery`,
  `auth_failure`, `subagents` and cache counts, and tool calls have ids, arguments and
  times. `--timeout SECONDS` limits every shell command, and `--no-color` turns colors
  off. On a terminal `nyq ask` names the model, shows that it is working, styles the
  answer and asks for permissions instead of denying them; redirected runs are as before.
- **Editors.** A message can steer the running turn, session titles and retries show in the
  editor, and `/rename` is new. An editor that supports it offers the sign-in when none is
  there. Tool calls show their arguments, reopened sessions their images, and editors can
  add instructions to a session. MCP entries nyq cannot use now fail when the session opens
  instead of being skipped.
- **Fork where you like.** `/fork` lists your prompts: pick one to go on from before it, with
  the prompt back in the input. `/fork all` copies everything, as before. A session that is
  open in another nyq can be forked from the `/resume` list instead of failing.
- **Nothing you typed is lost.** Messages still waiting when nyq stops are back in the input
  when you resume. A session resumed in another folder now belongs to that folder.
- **Several conversations.** `↑↓` in the instance list shows each conversation as you go and
  `Esc` returns; `/` searches; rows name the model and say finished, failed or stopped.
  Resuming one conversation of a window brings back the others. `/close` on the last one
  ends nyq.
- **`/usage` opens a panel** with periods, a filter and details per model; with a period it
  prints as before.
- **`/allowlist add` is for this workspace unless you say `global`** (it was for every
  workspace). New: `web-fetch-domain`, quoted patterns, and `workspace` and `global` as scopes.
- **Questions.** `Esc` no longer throws away an answer you typed: twice clears it.
- **Full transcript.** The full view of `Ctrl+O` shows each model request and how long tools
  took, and loads earlier parts of a resumed conversation as you scroll up. `/rename`
  without a title sends only the last messages, and uses the connection's `title_model`.
- **Keys and pickers.** `@` finds folders too: `Tab` opens one, `Enter` takes it. `Ctrl+J`
  and `Ctrl+K` move in menus. `↑` on an empty input takes a queued message back, and goes to
  the start of a draft before the history. New: `Alt+↑`/`Alt+↓` by paragraph, `PgUp`/`PgDn`
  in a long input, `Ctrl+H`, `Ctrl+Backspace`, `Cmd+R` and `/resume all`. `Ctrl+C` on an
  approval now answers no and lets the turn go on; `Esc` still stops it.
- **libnyq, the library.** Prompts take images and resources, wait for each other, can be
  steered and cancelled alone, and report token usage. Keys, endpoints, effort, skills,
  MCP servers and instructions can come from code, for the agent or one session; a
  callback can give each user's key. `builtinTools` leaves the agent only the tools you
  pass. Tools get a context, hear of a cancel and return images. A turn can go on in
  another process, and `checkpoint`, `fork` and `stream` read a conversation back. Errors
  have a `code`. All four packages have the same features. Changed: a turn you stop
  reading keeps running in Swift and Kotlin too, and `prompt` throws in Swift.
- **MCP servers, easier to set up.** `nyq mcp add NAME URL` signs in when the server asks
  (`--no-login` skips it), `login --no-browser` works over SSH, and `show`, `approve` and
  `reject` are new; `add` and `remove` take `--project`. `/mcp` opens a menu, signing in
  no longer blocks the session, and edits to the config files load with your next prompt.
- **MCP servers, steadier.** nyq speaks MCP `2026-07-28` with servers that do. A server that
  stops is restarted by itself, and a local one unused for 10 minutes rests until its next
  call. A tool call may now go 5 minutes without an answer or progress (was 10 in all);
  `operation_timeout_ms` raises it. `restart_limit` defaults to 8.
- **MCP tools in shell commands.** A command the `bash` tool runs can call
  `nyq mcp call TOOL 'JSON' > file`, so a large result goes to a file or a filter instead of
  to the model. Permissions and approvals are those of a direct call.
- **MCP sign-ins.** A project server's sign-in is kept for that project only, so sign in to
  such servers once more. Nothing is saved when the server refuses a new sign-in.
- **Newer Claude models in turns with several steps.** Claude 5.1 and later refuse
  saved thinking once anything before it has changed, which could end a turn after
  its first tool call. nyq now only adds to a conversation: the session state, the
  working set and MCP server instructions are sent once and then only when they
  change, a changed file as a diff. Saved thinking goes back to these models as long as
  nothing before it changed, and prompt caches of all providers reach further. After
  compaction, a changed tool list or a resume, the thinking from before is left out.
- **Fast mode works.** `/fast` runs Claude Opus 5.5, Fable 5.2 and Mythos 5.2 faster on
  Anthropic's own API, at twice the price, which the cost shown includes. Choosing another
  model turns it off. With `--model`, `--provider` or `NYQ_MODEL` it is not saved.
  The model switcher asks for the effort and speed of the model you choose.
- **Debug log and recordings.** `NYQ_TRACE=1` writes `~/.nyq/logs/trace.log` instead of
  over the screen, and `NYQ_TRACE_LOG=PATH` alone turns the log on. A recording shows its
  path, `NYQ_RECORD=PATH` replaces an existing file, and `NYQ_DEBUG_RECORD=1` records like
  `--record`, which now also works when a recorded session is resumed.
- **More in `/trace`.** It now writes JSON Lines with the transcript, tool calls with
  their timing, arguments and results, the last failures of each kind, reviews of auto
  mode, git, settings with their origin, skills, MCP servers and subagents. On macOS the
  file itself is copied. A crash of the terminal UI saves a report, prints its path and is
  in traces for a day.
- **Fixes.** One wrong value in `settings.toml` no longer discards the whole file.
  `nyq mcp add NAME https://…` adds a remote server instead of a command, and
  `/mcp add NAME -- COMMAND` works. Trusted project MCP servers start in editors
  too. `/fast` takes `on` and `off`. `Ctrl+D` no longer ends nyq while a turn
  runs. An unusable `SSL_CERT_FILE` gives an error instead of a crash, and
  `nyq session ID` shows control characters in saved text instead of sending
  them to the terminal. In libnyq, `provider`, `models` and `effort` in
  `settings` take effect, and choosing a model leaves the terminal's default alone.
- **The first sandboxed command in a workspace starts at once.** nyq no longer copies
  the package caches first: they are linked, and prepared for writing in the
  background. Unpacked packages stay links, so a private cache takes far less space,
  and those of workspaces unused for 30 days are removed.
- **More ways to look at sessions.** `nyq sessions --live` lists the open ones with
  their subagents, `--cursor` pages through long lists, `nyq session ID --tail N`
  prints the last turns in full and `nyq session ID/NAME` a subagent's conversation.
  `nyq usage` and `/usage` take `today` and `month`. A flag given twice takes its last
  value, so `--fast --no-fast` and `--ask --auto` no longer fail; `--config` is
  another name for `--set`, and `nyq pr` and `nyq issue` follow `--effort` and `--fast`.
- **`nyq doctor` looks deeper.** `mcp` connects to every approved server and lists its
  tools, `auth` checks the key and model against the provider's list, `config` finds
  unknown settings, misspelled `NYQ_` variables and unusable proxies and suggests the
  right name, and `git` checks that `gh` is signed in. `sessions` reads the newest 64;
  `--deep` reads all and `--fix` removes files that deleted sessions left behind. The
  report has a `fix:` line per problem and totals; `--json` adds `status` and `fix`.
- **`nyq config` shows and checks more.** Values set by `NYQ_` variables, `--global`,
  `--workspace` and `--project` to look at one source, `--workspace` to save for this
  folder only, `on` and `off` for switches, and `nyq config schema` for editors. An
  optional setting that is not set prints `not set` instead of an error. Shell completion
  offers setting keys and fixed values.
- **Starting is easier.** Without any model, `nyq` in a terminal asks how to connect
  instead of failing. The installer adds its folder to PATH in your shell's startup file
  and takes a version: `… | sh -s -- 0.0.1`. `nyq upgrade` links to what changed.
- **Providers.** nyq remembers the model you last picked for each provider.
  `/provider NAME` switches the running conversation too, and `/logout` of the provider in
  use moves to another connected one. `/status` starts with the session's id.
- **Themes.** `off` uses the terminal's own colors. `nyq theme check` takes a name too and
  lists every problem with suggestions, `nyq theme show` says what chose the theme and
  for which background, and `nyq theme schema` helps editors. `/theme` completes your own
  themes, `NAME_dark.json` and `NAME_light.json` are a pair, a color's alpha is mixed with
  the theme's background, and an unusable `NYQ_THEME` is reported instead of ignored.
- New settings `context` (leave out project instruction files) and
  `max_tool_result_bytes`, and variables `NYQ_AUTO_COMPACT`, `NYQ_CLASSIFIER_MODEL` and
  `SYNC_UPDATES=off`. Context limits take `0`, stop at 64 MiB and cut text after a whole
  line. With `TERM=dumb` nyq says to use `nyq ask` instead of drawing garbage.
- An error caused by an HTTP proxy names the proxy, and a proxy that asks for a
  password is not tried again.
- **Compatible providers can say more about themselves.** In `providers.json` a
  connection can use the OpenAI Responses API, read its key and extra headers from
  environment variables, set its own timeouts, declare its models (context window,
  output limit, tools, vision, named effort levels, extra request fields), and name
  models for titles, images and reviews. Existing files work as they are. See
  "Tell nyq more about a connection" in the manual.
- **Safer connections.** nyq no longer sends a key over plain HTTP to a public host;
  change that connection's `base_url` to `https://`. Private networks and this
  computer are not affected. A session stops with an explanation, instead of going
  elsewhere, when its connection was removed or its URL, protocol or auth changed.
- `nyq status --json` has `provider_endpoint`. Reasoning tokens that a server counts
  only in its total are now included in output and reasoning usage.
- **Cut-off replies are continued.** A reply that hits the output limit no longer
  passes for a finished answer: nyq keeps the text, runs only complete tool calls and
  asks the model to go on. After three in a row the turn ends with an error.
- **How a turn ended is reported truthfully.** `nyq ask --json` has `stop_reason`.
  Editors and libnyq get `max_tokens`, `max_turn_requests` or `refusal` instead of
  `end_turn`, and libnyq has a `notice` event for nyq's own messages. A reply
  withheld by a content filter is reported as refused.
- **Steering takes effect at once.** A message sent while nyq works stops the reply
  being written, and moves a running command to the background, instead of waiting for
  the step to end. A message with an image or a skill gets its own turn right after.
  `/model`, `/effort`, `Ctrl+P` and `Ctrl+T` work during a turn and apply to the next.
- **Longer waits for a provider.** While a provider cannot be reached or turns requests
  away (429, 503, 529), the terminal keeps retrying with a countdown, and print mode,
  editors and libnyq do for five minutes. Out of credits, over a usage limit or with a
  refused login, the terminal asks whether to try again.
- **Interrupted turns are pointed out.** After a crash nyq says that a turn was
  interrupted, and asks whether to continue it when you open the session.
- **libnyq: nyq as a library.** A small C interface with packages for Python,
  TypeScript, Swift and Kotlin: streaming turns, saved sessions, permission
  callbacks and tools written in the host language. See `libnyq/README.md`.
- **Several conversations in one window.** `nyq --instances N` or `/launch` opens
  more, each with its own session, permission grants, queue and background
  processes. `Ctrl+X`, `↓` on an empty input or `/instances` lists them with their
  state and switches; `/close` closes one. One in the background keeps working,
  and its approvals wait until you switch to it.
- **Default keys changed.** `Ctrl+P` opens the model switcher (was `Ctrl+L`),
  `Ctrl+T` cycles the effort (was `Shift+Tab`), `Shift+Tab` cycles the permission
  mode for the session, `Ctrl+L` redraws, and `Esc` interrupts a turn when pressed
  twice. `keybindings.toml` still overrides all of them.
- **`full-access`** is the new name of the `yolo` permission mode. `--yolo`,
  `/yolo` and saved settings keep working. New flags: `--ask`, `--auto`,
  `--full-access`, `--effort LEVEL`, `--fast` and `--no-fast`.
- **New commands:** `nyq config`, `nyq completion bash|zsh|fish`, `/fork`,
  `/theme` and `/provider`; `nyq update` and `/balance` are aliases. A one-word
  typo such as `nyq stauts` suggests the command instead of going to the model.
- **Named themes.** `/theme` previews and saves one of `dusk`, `harbor`,
  `ink` and `moss`, or your own from `~/.nyq/themes`, including VS Code theme
  files. `nyq theme` lists, checks and sets them.
- **`nyq doctor AREA`** checks one part, such as `nyq doctor mcp`. The report is
  grouped by area and now covers other copies of nyq on PATH, skills and themes.
- **Calmer transcript.** Tool rows read "Reading a.rs" while running and "Read
  a.rs" after; groups read "Read 2 files, ran a command". The status line starts
  with the permission mode and the model. `/mdl` finds `/model`.
- **Interrupting says what happened.** The status reads "Stopping" until processes
  have ended and results are saved. An interrupted command keeps its output and is
  marked as possibly half done, calls that had not started are marked as not run, and
  the notice names subagents that stopped too.
- **Your messages survive compaction word for word.** nyq adds them to the summary
  itself instead of relying on the model's paraphrase.
- **Compaction loses less.** Summaries keep numbered entries that later ones add to
  instead of rewriting, carry the newest final replies word for word, and mark claims
  the conversation doesn't support. The replaced turns, tool calls and summaries are
  saved with the session, and the model can open or search them.
- **Calmer compaction.** The working line shows `Compacting 66%` with its own time.
  Up to four of the newest turns stay word for word, also with `/compact`. Automatic
  summaries reuse the prompt cache; others run without reasoning, and fall back once to a
  model of another family on the same connection. A failed compaction no longer ends the
  turn, and a message that is too long even afterwards returns to the input.
  With Claude 5.1 and later, kept turns are sent without their saved thinking, which
  those models reject once a summary has replaced what came before it.
  `NYQ_AUTO_COMPACT_PERCENT` (10 to 80) sets the threshold for one run.
- **Images that don't break requests.** nyq sends an image only when it is at most
  3.75 MiB and 8,000 pixels per side, keeps a request within 30 MiB and 100 images, and
  retries with fewer when a provider still refuses the size. What it leaves out becomes a
  note with the path of a saved copy. Dragging image files into the terminal attaches
  them, paths with spaces work, `read_file` shows images, and `ask` mode asks before
  images go to another model for a description.
- **Diagnostic records.** `nyq session events` shows a session's turns, model requests,
  retries and tool outcomes; `/trace` includes the newest. `NYQ_RECORD_REQUESTS=1`
  also saves each full model request.
- **More control from editors.** `nyq acp` offers reasoning effort, fast mode and the
  sandbox as session settings, a `/` menu, live command output, and a prompt to run a
  command the sandbox blocked again with fewer restrictions. Reopened sessions keep
  their model, effort and fast mode.
- **Stricter project extensions.** One whose manifest names a path outside its
  directory can no longer be trusted, and trust is checked again right before the
  start. Extensions can declare the `protocol` they need and are sent
  `$/cancelRequest` when you interrupt a call.
- **Rewritten calls are visible.** When a hook or extension changes a call's input, the
  model is told what ran.
- **"Save this exact action" saves only that action.** For a shell command it
  used to save the broader session rule, such as every `npm run` command. It now
  saves the exact command for this workspace, and is not offered for calls
  without an exact rule, such as file edits. Rules saved earlier are unchanged.
- **Unix sockets stay closed in the Linux sandbox** with `--allow-network` too, so
  a command cannot use your SSH agent, keyring or Docker. Set
  `NYQ_SANDBOX_UNIX=1` if you need them. The sandbox also hides the credentials
  of `git`, `gh`, `glab`, `tea` and `hub` in more locations.
- **Secret environment variables no longer reach sandboxed commands.** Names such
  as `GITHUB_TOKEN`, `AWS_SECRET_ACCESS_KEY` and `SSH_AUTH_SOCK` are dropped. List the
  ones your commands need in `sandbox_env_passthrough` in `~/.nyq/settings.toml`.
- **Concurrent sandboxed commands no longer fail with "File exists"** when nyq
  runs in several containers that share a temp directory. The directory used to
  hide credentials now has a random name.
- **`nyq login --api-key` refuses a key that cannot run inference**, such as a
  read-only one, instead of reporting a successful sign-in. An account without a
  verified email is told to verify it.

## v0.0.3

nyq 0.0.3 fixes startup after `nyq login` for profiles that remembered another
provider from an older nyq.


### Agent efficiency

- **Leaner verification rounds.** Headless bug-fix guidance now asks for a cheap,
  focused reproduction and one environment attempt, discouraging upstream answer
  hunting and one-lookup-at-a-time exploration. Verify and review notes are
  narrower: they reuse evidence already collected, avoid repeating passing tests,
  and the high-effort self-review is proportional to production-code changes
  rather than regression-test size.
- **Shorter tool-use turns.** The base prompt notes that shell commands start
  in the workspace. A redundant leading `cd <workspace> &&` is removed before
  a shell command is stored or run. The bug-fix approach note asks for one
  combined reproduction/environment probe.
- **Earlier off-task steering.** Drift detection now intervenes after 8 quiet
  tool rounds instead of 15, and repeated environment setup exhausts its grace
  after 4 calls instead of 8.
- **Environment setup steering.** A second environment-setup round whose
  results succeed or are mixed gets one advisory hint to inspect dependency
  declarations and batch the remaining installs. Two consecutive failed setup,
  installation or build attempts instead produce a stronger steer back to the
  strongest local check and the code. The failure steer takes precedence
  whenever they coincide and consumes any unused advisory for that turn, so
  the two never both answer the same setup situation. Package-version probes
  and operating system package updates count as setup for the existing
  install-loop drift.
- **Oracle-preserving patch review.** A small production change no longer skips
  the high-effort diff review when tracked test files were edited or deleted.
  The review asks for unrequested test edits to be reverted, required
  expectation updates to be kept deliberate, or worthwhile regression coverage
  to move into a new focused file. Bug-fix guidance now also stresses exact
  externally visible semantics, conservative fixes over broader inference, and
  moving from a narrow cause to a testable edit instead of open-ended analysis
  or repository-history archaeology.
- **Wall-clock turn budgets.** `max_agent_seconds` (or `NYQ_MAX_AGENT_SECONDS`)
  gives unattended turns a soft time budget. At 80% the agent is told to stop
  exploring and finalize its best patch; at the budget it gets three model
  steps to finish, verification/review and drift notes stop reopening the
  answer, and foreground shell commands are clipped to the remaining time.
  This lets a supervisor pass a deadline slightly inside its own hard kill
  instead of losing the final answer to post-completion diligence.
- **Cache-stable prompt-injection boundaries.** Tool-result and project-
  instruction boundary nonces are stable within a process (keyed by a random
  per-process secret) instead of changing on every request, preserving provider
  prompt-cache prefixes without making the boundary predictable to content.

### Tools

- **Shell exit status is command output, not a tool failure.** A command that
  runs to completion is now a successful `bash` tool call even when it exits
  non-zero; the final `exit code N` line remains machine-readable. This stops
  ordinary failing tests, reproduction scripts, grep misses and dependency
  diagnostics from being reported to the model as tool errors. Timeouts,
  cancellation, spawn failures and sandbox-tamper detection remain errors.
- **Fewer edit round trips.** `edit_file`, `multi_edit` and patch updates no
  longer require a separate `read_file` first: because the exact replacement or
  patch context itself proves the target bytes, the file is read while
  computing the edit and its approval diff. The file's content hash is checked
  again immediately before its atomic replacement, so an external write in that
  window is refused instead of silently discarded. Whole-file overwrites,
  deletes and regex-range edits still require a prior read, and any external
  change since the file was seen is still refused. `edit_file`/`multi_edit`
  also accept a
  whitespace-normalized match only when exactly one line-aligned match exists,
  never guessing among ambiguous matches; when no match exists the error shows
  the closest matching lines and the one-step recovery.
- **More forgiving arguments.** Common aliases are canonicalized before schema
  validation (`file_path`/`filename` → `path`, `start_line`/`max_lines` for
  `read_file`, `timeout` → `timeout_secs`, and common `grep`/`glob` output-mode
  spellings). `list_dir` accepts `limit` (1-500).
- **DeepSeek Flash versioned names are recognized as vision-capable.** Names
  such as `DeepSeek-V4.1-Flash-1017` no longer degrade to the text-only vision
  fallback path solely because they are not spelled exactly `deepseek-flash`.

### Safety

- **Toolchain caches work inside the shell sandbox without opening shared
  caches.** `workspace-write` shell commands now receive per-workspace cache
  locations for Cargo, npm/pnpm/Yarn, pip/uv, Go, Gradle/Maven, pre-commit,
  ccache/sccache, Homebrew cache files and `XDG_CACHE_HOME` in general. A
  networkless sandbox removes a sccache `RUSTC_WRAPPER` with a one-line note
  because sccache's daemon needs loopback TCP; `--allow-network` keeps it.
  Existing cache data is seeded read-through with copy-on-write clones where
  available, copies for small metadata, and fail-closed symlinks for large
  immutable artifacts; new writes stay private to the workspace rather than
  poisoning caches other projects trust. Package-manager credential files are
  included in the credential masks and are never seeded. The user-only
  `sandbox_shared_caches = true` setting is an explicit shared-cache opt-in,
  and sandbox write errors now name the denied path and the relevant override
  when it can be identified.

### Models

- **Signing in makes nyq Pro the default.** A successful `nyq login` (browser
  or `--api-key`), `/login` or setup sign-in saves nyq Pro as the default
  provider, as `nyq provider zalthar` does (`settings.toml` `provider` and
  `last-model.json`), and says so; `/login` also switches the running session.
  When `NYQ_PROVIDER` or `NYQ_BASE_URL` overrides it, the sign-in says that
  too. A failed sign-in changes nothing.
- **A remembered provider without a key no longer blocks startup.** A
  `last-model.json` or `settings.toml` choice naming a hosted service whose API
  key is not set (for example Anthropic without `ANTHROPIC_API_KEY`), or nyq
  Pro without a sign-in, gives way to the provider nyq detects (the nyq Pro
  sign-in, then API keys in the environment) with a one-line notice; with
  nothing else configured its own missing-key error is shown as before.
  `--provider`, `NYQ_PROVIDER`, `--model` and endpoint-based providers
  (`openai`, `ollama`, compatible providers) are never skipped. `nyq status`,
  `nyq doctor`, `nyq setup` and `nyq provider` report the same provider as
  startup.
- `nyq login --api-key` no longer prints the plan and usage lines twice.
- `read_file` follows symlinks whose target stays inside the workspace (or an
  added workspace directory) on Linux, matching workspace writes; links that
  leave the workspace are still refused.
- Exact shell approvals (`bash:=v3`) now work as session grants, including
  commands with leading `NAME=value` environment assignments, and the approval
  menu shows the exact argv instead of the encoded rule.
- **Slow and overloaded endpoints no longer lose a turn.** Model requests now
  wait minutes, not 30 seconds, for response headers (`request_timeout_secs`,
  default 300, or `NYQ_REQUEST_TIMEOUT_SECS`; large prompts extend it
  proportionally), while catalog/sign-in/update control calls keep short
  timeouts. Connect failures and explicit retryable server refusals
  (429/502/503/504/529) use the full retry budget. Header timeouts, drops after
  submission, pre-output stream stalls and 500 replies are ambiguous because
  the provider may already be processing and billing the request; they retry at
  most once by default (`request_retries_after_send`, or
  `NYQ_REQUEST_RETRIES_AFTER_SEND`, 0 disables), the notice says they may
  duplicate the request, and retries use bounded exponential backoff and jitter
  and honor `Retry-After`. Anthropic, DeepSeek and OpenAI-compatible streaming
  endpoints do not offer an idempotency key for joining such a duplicate, so
  this is a deliberate small duplicate-billing tradeoff against losing a turn.

### First-run and upgrade UX

- **Provider errors name their source and a repair that works.** A stale
  `NYQ_PROVIDER`, `settings.toml` or `last-model.json` value says where it came
  from; saved choices are repaired with `nyq provider NAME`, while an
  environment choice says to unset or replace `NYQ_PROVIDER`. First-run setup
  guidance names `nyq setup` rather than a TUI-only command, and removed
  ChatGPT/Codex or Grok sign-ins are explained without a wall of provider
  instructions.
- **Non-Pro login mistakes are short and specific.** `nyq login anthropic` and
  similar commands name that provider's exact key or setup path instead of
  listing every configuration mechanism.
- **Old sessions fall back or recover clearly.** Resuming a session saved with
  a removed provider now prints one calm notice naming the replacement model,
  not a multi-line restoration error. Opening a headerless old or corrupt
  session points directly to `nyq session recover ID` instead of claiming no
  session exists.
- **Billing problems point at billing.** Login, setup and the new credits
  report mark inactive, expired, past-due and similar nyq Pro plan states with
  the console billing link; a gateway `subscription_inactive` refusal does the
  same instead of stopping at a bare 403.
- **`/credits` and `nyq credits [--json]` show the live nyq Pro plan.** They
  report the account, plan state and remaining rolling usage windows; `/usage`
  remains the local token and cost history. Without a sign-in the error is one
  clear `nyq login` instruction.
- **Logout tells you when an environment key still applies.** Because
  `ZALTHAR_API_KEY` takes precedence over stored credentials, `nyq logout` now
  warns when it is still set (without printing it) instead of implying nyq Pro
  can no longer be used.
- **The TUI sign-in link is clickable.** Long browser-login URLs are emitted
  as OSC 8 hyperlinks and remain clickable across soft-wrapped lines.
- **Standalone reports use stdout.** Human-readable `nyq models`, `nyq status`
  and `nyq usage` output can be piped or redirected like their `--json` forms;
  warnings and errors stay on stderr.
- **Partial model catalogs say so.** When the nyq Pro gateway catalog cannot
  be loaded, the configured model remains selectable as before but `nyq
  models` and `/model` warn that they are showing only that fallback.
- **Exhausted retries end with the next step.** Transport failures say to
  check the network or endpoint, server failures say to try again later,
  retry counts use correct singular grammar, and after-submission retry limits
  explain that nyq stopped rather than risking another duplicate request.

## v0.0.2

nyq 0.0.2 adds typed tasks that finish only when a validator accepts the result,
a working set and intent log in place of re-reading files, crash-safe sessions,
and orchestration (typed and isolated subagents, external agents, a team task
graph, scripts). Old sessions, settings and permission files keep loading.

### Models

- **Sign-in is nyq Pro only.** `nyq login` (and `/login`) signs in to nyq Pro
  and nothing else; the ChatGPT (Codex) and Grok subscription sign-ins and
  their `codex` and `grok` providers are gone, as are `nyq login
  anthropic|deepseek|opencode-go|opencode|xai|custom`. Other providers are
  configured with their API key environment variable (`ANTHROPIC_API_KEY`,
  `DEEPSEEK_API_KEY`, `OPENCODE_API_KEY`, `XAI_API_KEY`, or `NYQ_BASE_URL`,
  `NYQ_MODEL` and `NYQ_API_KEY`) or /setup → Connections → Add compatible
  provider. nyq no longer reads the OpenCode CLI's login or keys older versions
  stored in `auth.json` for those services; `nyq logout` deletes them along
  with leftover `chatgpt-auth.json` and `grok-auth.json` files.
- **nyq Pro (Zalthar subscription).** `nyq login` signs in through the
  browser (loopback callback, state and PKCE; `--no-browser` prints the URL,
  `--api-key` pastes a key checked against `/api/cli/whoami`), stores the key
  and account details in `auth.json`, and `nyq logout` removes them.
  The `zalthar` provider (`--provider zalthar`, aliases `nyq-pro`, `nyqpro`)
  talks to the OpenAI-compatible gateway at `api.zalthar.com/v1` with the
  plan's default model, `nyq-pro/deepseek-flash` (DeepSeek Flash V4.1, 1M
  context, 65,536 max output) unless it says otherwise. Plan usage is reported
  as subscription requests with no per-token cost; a `plan_quota_exceeded`
  429 is never retried and reports when the window resets. `nyq setup` shows
  the plan and remaining window quotas from whoami.
- **Native DeepSeek provider.** `DEEPSEEK_API_KEY`, then `--provider deepseek`. It speaks DeepSeek's Messages API with its extensions:
  reasoning effort `off|low|high|max`, in-history system prompt updates and
  mid-conversation tool changes that keep the cached prefix, and DeepSeek's own
  cache usage counters.

### Editing

- **`multi_edit`**: a list of exact replacements applied to one file
  atomically (all or nothing).
- **`apply_patch`**: a unified diff or Codex-style patch across one or more files.
- **`edit_range`**: replace a line range found by start and end regexes, with
  nearest-line hints, robust when line numbers drift.
- **Read-before-edit guard**: an edit or overwrite of an existing file needs a
  read of it earlier in the session (`read_file`, `open` or `focus`; for a
  binary file, being listed is enough), and is refused if the file changed on
  disk since (`read_before_edit = false` turns it off). Each subagent keeps its
  own record.


### Safety

- **Sandbox hardening**: on Linux a seccomp filter denies UDP and Unix-domain
  sockets next to Landlock; `.git/hooks`, `.git/config` and `.git/info` are
  read-only inside the sandbox; the banner and `nyq status --json` report
  `partial` enforcement and why.
- **Taint rules**: every tool result carries provenance labels (web, file, MCP
  server, child, exec). `ask`/`deny` rules can be conditional, such as
  `"deny": ["exec when tainted-by:web"]`, and apply in every mode. The
  classifier now reviews every tool, not only `bash`. `"taint": {"mode":
  "strict"}` turns on built-in rules. Workspace files remain trusted by
  default, directory listings never taint, and ordinary local development
  commands (tests, builds, package installs, workspace git operations) no
  longer become `web:net` merely because they may use the network. `web:net`
  is reserved for downloaded remote content without a parseable host; direct
  `curl`/`wget` output to stdout and remote text displayed by clients such as
  `gh pr view` are web provenance. Shell commands are split into simple
  commands before fetcher options are interpreted, so an output option in a
  later command cannot hide response bytes, while opaque nested or dynamic
  shell forms fail closed. Child reports are trusted when the child
  was untainted and propagate the child's original labels when it was not.
  Explicit yolo trusts the structural prompt-injection boundary outside the
  fail-closed CI profile; deny rules, conditional taint rules, and tainted
  external-agent tasks still require their configured/person approval. Taint follows a delegated task into the
  subagent (and across a named child's later messages and resumes), sticks to
  every later call of a script that read untrusted content, and stays on a
  script's result. An external agent's report and the files it changed (found
  from git) carry `external:<name>` and its task's taint; a tainted task for
  one always needs a person's approval (denied headless) and runs in its own
  worktree when it can. The main agent's taint (files written from untrusted
  content) is saved with the session and still applies after `--resume` or
  `--continue`.
- **Scrubbed MCP environments**: stdio MCP servers no longer inherit nyq's
  provider API keys, Codex auth-file path, or GitHub upgrade tokens. `PATH`,
  `HOME` and other ordinary variables remain, and explicit server `"env"`
  entries can still pass a credential deliberately to that server.
- **Safer upgrade install**: the updater no longer executes a downloaded
  release binary with `--version` before installing it. Installation instead
  uses a non-executing executable-format and CPU-architecture check. Release
  signing remains outstanding (the checksum file and archive still come from
  the same GitHub release).
- **ACP MCP server trust**: a stdio MCP server supplied by an editor no longer
  starts automatically when a session opens. nyq first shows the exact command,
  arguments, environment and working directory and asks whether to run it once
  or trust that exact configuration in the workspace; edits require a new trust
  decision.
- **Per-agent external grants**: an external agent's call has its own
  permission key, `subagent:external:<name>`, so "always" covers only that
  agent, never another external agent or an `explore`/`general` child. An
  older `subagent:explore` grant or rule no longer covers external agents.
- **Parallel waves and argument validation**: each tool declares its effects.
  Reads run in parallel, writes to disjoint paths run together, commands run
  alone. Arguments are checked against the tool's schema before anything runs
  or asks. MCP `readOnlyHint`/`destructiveHint` annotations are server-supplied
  metadata only: they never skip approval or relax scheduling. Auto-approval of
  an MCP tool requires an explicit allow rule or session grant.

### Typed tasks

- **`--schema FILE|JSON`**: the task ends when the model calls `submit` with a
  value matching the schema. nyq prints it on stdout and exits 0. A spent budget
  or an escalation exits 2 with a JSON report on stderr.
- **`--validate CHECK`** (repeatable): `build`, `tests`, `lint`, `cmd:<shell>`,
  `exists:<json-pointer>`, `judge:<rubric>`, `touched:<paths>`. Checks run on
  each submission, and a failure goes back to the model as feedback.
  `TaskValidate` hooks run after the built-in checks.
- **`--budget`**: `syntax=N,semantic=N,steps=N,tokens=N,cost=X,wall=S`.
  Malformed and rejected submissions are counted separately.
- **`--memo`** / `--memo-file`: reuse the result of an identical earlier task,
  keyed by the prompt, schema, checks, model and workspace (the listed files'
  contents, or the git state). The checks run again on a cached result before
  it is used. Results live in `~/.nyq/cache/`, never in the workspace.
- **Escalation ladder**: when a task stalls (repeated failures, a loop, a
  budget running low), nyq climbs a ladder: nudge, progress check, diagnosis,
  context reset, a higher model tier (`[tier]` settings), then escalation.
- **Background verifier**: after writes, a debounced build (and optionally the
  tests) of the detected project (cargo, go, uv/pytest, npm/pnpm, cmake,
  make). The latest result is shown to the model on every request. A build that
  breaks during a task reframes it as "fix the build first". It is on for tasks
  with a build, tests or lint check, with `[verify] auto = true`, and under the
  `ci` profile.
- **Intents**: mutating tools take an optional `intent` (`did`, `why`,
  `next`), and `note_intent` records one directly. The recent intents are shown
  on every request, kept across compaction and resume, and feed loop detection.
  `[intents] required = true` makes them mandatory.

### Sessions and context

- **Call-journal crash recovery**: side-effecting calls are journalled before
  they run. A session reopened after a crash tells the model which calls never
  started, whose outcome is unknown, and which reads are safe to repeat. nyq
  never re-runs a call by itself. Failed model attempts are kept for audit.
- **`session_search`**: the model can search the whole saved transcript,
  including parts already compacted into a summary.
- **Tiered compaction**: first prune old tool output from the request (no
  model call), then summarize only the oldest span and keep the newest
  messages verbatim. Compaction never switches itself off, and an overflow
  error compacts and retries. The summary keeps the intent log, the task's goal
  and schema, and the latest build state.
- **Working set and outlines**: `open`, `focus`, `unfocus`, `close` and
  `workset` keep files in view. Each request shows them from disk: focused
  files in full, source files as outlines (signatures and types), docs pinned.
  The working set is saved with the session.
- **Trailing note**: live state (task and budget, build state, working set,
  intents, session state) is sent with each request and never stored, so the
  cached prompt prefix stays stable.

### Orchestration

- **Typed subagents**: `subagent` with `output_schema` and `validators` runs
  the child as a typed task. It finishes with `submit`, the checks run inside
  it, and the result comes back as JSON labelled as evidence.
- **Worktree subagents**: `isolation: "worktree"` gives a child its own git
  worktree. `action: "merge"` applies its changes as a patch (conflicts are
  reported, never resolved) and `stop` discards them.
- **External agents**: `mode: "external:<name>"` runs one task on an ACP agent
  configured as `[agents.external.<name>]` in your settings.toml.
- **Team graph**: `team_task_create`, `team_task_list`, `team_task_claim` and
  `team_task_update` share a task graph (compare-and-set on `rev`);
  `send_message` and `wait_agent` connect the parent and its children.
- **`run_code`**: a sandboxed JavaScript program (embedded QuickJS) calls your
  tools with `await tools.x(…)`; every call goes through the normal checks.
- **`workflow`**: a JavaScript program over subagents, with `task()`,
  `parallel()`, `pipeline()` and `phase()`.

### Configuration and tooling

- **Profiles**: `--profile NAME` (or `NYQ_PROFILE`) applies a settings overlay:
  `default`, `minimal` (bash, `view_image` and `submit` only, for benchmarks),
  `ci` (headless, no approvals, verification required) and `sdk`, or your own
  `~/.nyq/profiles/NAME.toml`. `--dump-config` prints every resolved setting
  and the layer it came from.
- **New hooks**: `PreStep` (before each model request), `PreCompact` (adds
  instructions to the summary), `TaskValidate` (checks a submitted result)
  and `SubagentStop`.
- **`nyq export`**: export a session (or `--all`) as JSONL or ShareGPT.
  `--redact` scrubs credentials, anonymizes paths and drops images. Nothing is
  uploaded.
- **`nyq bench`**: `bench run DIR` runs task folders headless (with `--ablate
  key=value`), and `bench report A B` compares two result files.
