# Reliability: interruption, resume, compaction, diagnostics

What nyq does when work is interrupted, crashes, is resumed, compacted or
delegated, and what it does not guarantee. How to use these features is in the
[manual](../www/src/docs/manual.md).

## Calls that can change something

Every call except a pure read (`agent::journal::is_pure_read`) is tracked in
`<id>.calls`, next to the transcript `<id>.jsonl`:

```
requested ──► started ──► settled
(call saved)  (synced,    (result saved;
              then run)    entry removed)
```

`Session::call_started` syncs the transcript, then replaces the journal
atomically, before the tool runs. When a session is loaded, a call without a
result gets one that says what is known:

| Journal | The model is told | You see |
|---|---|---|
| requested | it did not run | "never started and did not run" |
| started | outcome unknown; check the current state before repeating it | "may have run", with the command |
| no entry, pure read | no side effects, safe to repeat | "did not finish" |
| no entry, anything else | outcome unknown; nothing says whether it started | "may have run" |

nyq never runs such a call again by itself. A half-written last line is cut off, a
damaged line elsewhere is skipped and stays in the file for `nyq session recover`,
and results without a call are left out. The terminal, print mode and editors show
the same findings (`Recovery::notes`).

## Interruption

Interrupting cancels a token. The terminal shows **Stopping** until the turn has
returned, with processes ended and results saved, and then **Interrupted**, naming
the named subagents it cut short. No model request or compaction starts after the
stop, and messages queued meanwhile go back to the input instead of being sent.

| What was running | Its result |
|---|---|
| nothing yet | "Not run: the user interrupted the turn before this call started" |
| `bash` | the output so far, and that it may have partly completed; its process group gets SIGTERM, then SIGKILL |
| an MCP tool | that nyq asked the server to cancel (`notifications/cancelled`), which may still complete it |
| an extension tool | nyq sends `$/cancelRequest`; unless the tool is read-only, whether it took effect is unknown |
| another tool | a read had no side effects; for anything else, whether it took effect is unknown |

A named subagent stops with its parent's turn and keeps its transcript, which is
saved around every call that can change something, so `resume` goes on after its
last saved step. Subagents have no call journal: after a crash, their unanswered
calls count as possibly run.

## Compaction

A summary is written by the model, so nyq adds what must not depend on it: your own
messages word for word (the first, and the newest that fit in 12,000 characters,
each cut at 2,000; less with a small context window) and the session's named
subagents. Later compactions carry the messages on. Text in the summary cannot pass
for one of them: the markers are neutralized (`agent/carry.rs`). A call is never
separated from its result, and an interrupted compaction changes nothing.

## Extensions and hooks

Both run unsandboxed with your permissions. Permission rules judge the input a hook
or extension **left**, not the original, and the result tells the model what ran.

A project extension runs only while its directory matches the hash you trusted. The
hash covers every file, dependency folders included, and is checked again right
before the start. It cannot be trusted when it contains a link, when its manifest
names a path outside its directory, or when it is too large to verify. The programs
it finds on `PATH` and whatever it loads at run time are not covered.

## Diagnostics

`<id>.events` (`src/events.rs`) holds one JSON line per turn start and end, model
request, response, retry and error, and finished call. Records of one turn share an
id; a subagent's carry its name and the parent's call id. They hold sizes, timings,
outcomes and short redacted summaries, never message text or tool output. Each log
belongs to one session, also when several run in one process, and stops growing at
4 MB. `NYQ_RECORD_REQUESTS=1` separately saves full model requests, before any
authentication is added.

## Not guaranteed

- Exactly-once execution. A call that started may or may not have finished; nyq says
  so instead of guessing.
- Surviving a power loss in full. Only the step from requested to started is synced,
  so the newest other lines can be lost.
- That an MCP server or extension honors a cancellation.
- That redaction catches every secret. It knows common token shapes and assignments.
