"""Run with NYQ_LIBRARY=path/to/libnyq_ffi.so python -m unittest discover tests"""

import base64
import json
import os
import sys
import tempfile
import threading
import time
import unittest
import uuid
from pathlib import Path

sys.path[:0] = [str(Path(__file__).parent), str(Path(__file__).parent.parent)]
import nyq
import stub


PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg=="
)


class NyqTest(unittest.TestCase):
    def setUp(self):
        self.server = stub.start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        os.environ["NYQ_BASE_URL"] = f"http://127.0.0.1:{self.server.server_port}/v1"
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name) / "home"
        self.work = Path(temp.name) / "work"
        self.work.mkdir()

    def agent(self, **options):
        options.setdefault("sandbox", "off")
        agent = nyq.Agent(provider="openai", model="stub", cwd=self.work, home=self.home, **options)
        self.addCleanup(agent.close)
        return agent

    def test_streams_an_answer_and_keeps_the_conversation(self):
        session = self.agent().session()
        events = list(session.prompt("hi"))
        text = "".join(e.text for e in events if e.type == "text_delta")
        self.assertEqual(text, "Hello from the stub.")
        self.assertEqual((events[-1].type, events[-1].data["stopReason"]), ("done", "end_turn"))
        self.assertEqual(session.prompt("again").result().text, "Hello from the stub.")

    def test_calls_a_python_tool(self):
        calls = []

        def add(args):
            calls.append(args)
            return args["a"] + args["b"]

        numbers = {"a": {"type": "integer"}, "b": {"type": "integer"}}
        tool = nyq.Tool("add", "Add two numbers", add, {"type": "object", "properties": numbers})
        result = self.agent(tools=[tool]).session().prompt("use the tool").result()
        self.assertEqual(calls, [{"a": 2, "b": 3}])
        self.assertIn("The tool said: 5", result.text)

    def test_a_failing_tool_is_reported_to_the_model(self):
        def add(_):
            raise ValueError("no numbers today")

        result = self.agent(tools=[nyq.Tool("add", "Add", add)]).session().prompt("use the tool").result()
        self.assertIn("no numbers today", result.text)

    def test_permissions(self):
        refusing = self.agent()
        refusing.session().prompt("write").result()
        self.assertFalse((self.work / "made.txt").exists(), "refused without a callback")
        refusing.close()
        asked = []

        def allow(request):
            asked.append(request)
            return True

        self.agent(on_permission=allow).session().prompt("write").result()
        self.assertEqual((self.work / "made.txt").read_text(), "made\n")
        self.assertEqual(len(asked), 1)

    def test_permission_requests_carry_the_whole_command(self):
        asked = []
        agent = self.agent(on_permission=lambda r: asked.append(r))  # None: refused
        agent.session().prompt("sneaky").result()
        self.assertEqual(asked[0].tool, "bash")
        self.assertEqual(asked[0].detail, stub.SNEAKY)
        self.assertNotIn("second-line", asked[0].title)

    def test_callbacks_that_exit_do_not_hang_the_turn(self):
        def leave(*_):
            sys.exit(3)

        result = self.agent(tools=[nyq.Tool("add", "Add", leave)]).session().prompt("use the tool").result()
        self.assertIn("SystemExit", result.text)

    def test_a_turn_nobody_finishes_reading(self):
        session = self.agent().session()
        for _ in session.prompt("hi"):
            break
        self.assertEqual(session.prompt("hi").result().text, "Hello from the stub.")

    def test_a_failed_turn_keeps_failing(self):
        os.environ["NYQ_BASE_URL"] = "http://127.0.0.1:1/v1"
        agent = self.agent(credentials=lambda _: 1 / 0)
        turn = agent.session().prompt("hi")
        for _ in range(2):
            with self.assertRaisesRegex(nyq.NyqError, "ZeroDivisionError") as raised:
                turn.result()
        self.assertEqual(raised.exception.code, "auth")
        with self.assertRaises(nyq.NyqError):
            list(turn)

    def test_the_system_prompt_belongs_to_one_agent(self):
        for text in ["PROMPT-ONE", "PROMPT-TWO", None]:
            agent = self.agent(system_prompt=text)
            agent.session().prompt("hi").result()
            agent.close()
            system = json.dumps(stub.LAST["messages"][0])
            for other in ["PROMPT-ONE", "PROMPT-TWO"]:
                self.assertEqual(other in system, other == text, f"{other} with {text}")

    def test_an_unfinished_answer_says_so(self):
        session = self.agent().session()
        turn = session.prompt("cut")
        notices = [e.text for e in turn if e.type == "notice"]
        self.assertIn("output limit", notices[0])
        self.assertEqual(turn.result().stop_reason, "max_tokens")
        self.assertEqual(session.prompt("filtered").result().stop_reason, "refusal")

    def test_prompts_queue_and_are_cancelled_alone(self):
        session = self.agent().session()
        turn, dropped, last = session.prompt("slow"), session.prompt("slow"), session.prompt("hi")
        dropped.cancel()
        self.assertEqual(dropped.result().stop_reason, "cancelled")
        next(e for e in turn if e.type == "text_delta")
        session.cancel()
        self.assertEqual(turn.result().stop_reason, "cancelled")
        self.assertEqual(last.result().text, "Hello from the stub.")

    def test_close_ends_a_running_turn(self):
        agent = self.agent()
        turn = agent.session().prompt("slow")
        threading.Timer(0.3, agent.close).start()
        started = time.monotonic()
        try:
            turn.result()
        except nyq.NyqError:
            pass
        self.assertLess(time.monotonic() - started, 8)
        with self.assertRaises(nyq.NyqError):
            agent.session()

    def test_closing_twice_waits_for_the_first(self):
        agent = self.agent()
        turn = agent.session().prompt("slow")
        self.assertTrue(turn.accepted(30))
        first = threading.Thread(target=agent.close)
        first.start()
        with self.assertRaises(nyq.NyqError):
            turn.result()
        agent.close()
        self.assertTrue(nyq.check()["ok"] is not None and not nyq.check()["running"])
        first.join(10)

    def test_resume(self):
        agent = self.agent()
        first = agent.session()
        first.prompt("hi").result()
        agent.close()
        resumed = self.agent().session(resume=first.id)
        self.assertEqual(resumed.prompt("hi").result().text, "Hello from the stub.")

    def test_a_result_has_usage_and_every_reader_gets_all_events(self):
        turn = self.agent().session().prompt("hi")
        self.assertTrue(turn.accepted(30))
        self.assertEqual(turn.result().usage, nyq.Usage(12, 3))
        self.assertEqual([e.type for e in turn], [e.type for e in turn])
        self.assertEqual("".join(e.text for e in turn if e.type == "text_delta"), "Hello from the stub.")

    def test_steering(self):
        session = self.agent().session()
        turn = session.prompt("slow")
        next(e for e in turn if e.type == "text_delta")
        steer = session.steer("system has nyq")
        self.assertIsNone(steer.turn)
        self.assertTrue(turn.result().text.endswith("yes"), turn.result().text)
        placed = [e for e in turn if e.type == "user_message"]
        self.assertEqual([(e.id, e.text) for e in placed], [(steer.id, "system has nyq")])
        self.assertEqual(session.withdraw(steer.id), "already_placed")
        # Without a turn it is a prompt.
        self.assertEqual(session.steer("hi").turn.result().text, "Hello from the stub.")

    def test_a_message_id_runs_once(self):
        session = self.agent().session()
        self.assertFalse(session.prompt("hi", message_id="m1").result().repeated)
        stub.LAST.clear()
        again = session.prompt("hi", message_id="m1").result()
        self.assertEqual((again.repeated, again.text), (True, "Hello from the stub."))
        self.assertEqual(stub.LAST, {})

    def test_tool_events_context_images_and_cancel(self):
        seen, started = [], threading.Event()
        picture = nyq.Image(PNG)

        def add(args, context):
            seen.append((args, context.context, context.session_id))
            if context.context == "wait":
                started.set()
                self.assertTrue(context.cancelled.wait(30))
                seen.append("stopped")
            return nyq.ToolResult("5", [picture])

        numbers = {"a": {"type": "integer"}, "b": {"type": "integer"}}
        tool = nyq.Tool("add", "Add", add, {"type": "object", "properties": numbers}, read_only=True)
        session = self.agent(tools=[tool]).session()
        turn = session.prompt("use the tool", context="mine")
        self.assertEqual(turn.result().text, "I see 1 image(s).")
        start = next(e for e in turn if e.type == "tool_start")
        end = next(e for e in turn if e.type == "tool_end")
        self.assertEqual((start.name, start.input, start.id), ("add", {"a": 2, "b": 3}, end.id))
        self.assertEqual((end.text, end.is_error), ("5", False))
        turn = session.prompt("use the tool", context="wait")
        self.assertTrue(started.wait(30))
        turn.cancel()
        self.assertEqual(turn.result().stop_reason, "cancelled")
        deadline = time.monotonic() + 30
        while "stopped" not in seen and time.monotonic() < deadline:
            time.sleep(0.02)
        self.assertEqual(seen, [({"a": 2, "b": 3}, "mine", session.id), ({"a": 2, "b": 3}, "wait", session.id), "stopped"])

    def test_images_and_resources_in_prompts(self):
        session = self.agent().session()
        parts = ["look", nyq.Image(PNG, source="app://1"), nyq.Resource("app://notes", "some notes")]
        self.assertEqual(session.prompt(parts).result().text, "I see 1 image(s).")
        self.assertIn("some notes", json.dumps(stub.LAST["messages"]))
        with self.assertRaises(nyq.NyqError) as raised:
            session.prompt(nyq.Image(PNG, "image/gif")).result()
        self.assertEqual(raised.exception.code, "invalid_image")

    def test_keys_and_endpoints_in_code(self):
        url = os.environ.pop("NYQ_BASE_URL")
        own = {"id": "mine", "baseUrl": url, "apiKey": "k-own", "models": {"stub": {"contextWindow": 50000}}}
        agent = nyq.Agent(providers=[own], cwd=self.work, home=self.home, sandbox="off")
        self.assertEqual(agent.session().prompt("what key").result().text, "Key: k-own")
        listed = {(m.provider, m.id): m.context_window for m in agent.models()}
        self.assertEqual(listed["mine", "stub"], 50000)
        agent.close()
        agent = self.agent(base_url=url, api_key="k-one")
        self.assertEqual(agent.session().prompt("what key").result().text, "Key: k-one")
        agent.close()
        asked = []

        def key(request):
            asked.append(request)
            return "k-" + request.session_id[:4]

        agent = self.agent(base_url=url, credentials=key)
        for session in [agent.session(), agent.session()]:
            self.assertEqual(session.prompt("what key").result().text, "Key: k-" + session.id[:4])
        self.assertEqual((asked[0].provider, asked[0].model), ("openai", "stub"))
        self.assertFalse((self.home / "providers.json").exists())

    def test_only_what_the_program_gives(self):
        tool = nyq.Tool("add", "Add", lambda _: "5")
        skill = {"name": "tone", "description": "How we write", "instructions": "Be kind."}
        agent = self.agent(
            tools=[tool], builtin_tools=["grep"], skills=[skill], instructions=["WORD-ONE", "x"], effort="high"
        )
        session = agent.session(instructions="WORD-TWO")
        self.assertEqual(set(session.prompt("what tools").result().text.split()[1:]), {"add", "grep", "skill"})
        self.assertEqual(session.prompt("what effort").result().text, "Effort: high")
        session.set_model(effort="low")
        self.assertEqual(session.prompt("what effort").result().text, "Effort: low")
        for word in ["WORD-ONE", "WORD-TWO", "tone"]:
            self.assertEqual(session.prompt(f"system has {word} ?").result().text, "yes", word)
        self.assertEqual(agent.session().prompt("system has WORD-TWO ?").result().text, "no")

    def test_hand_off_and_resume(self):
        entered, leave = threading.Event(), threading.Event()

        def add(_):
            entered.set()
            leave.wait(30)
            return "5"

        tool = nyq.Tool("add", "Add", add)
        agent = self.agent(tools=[tool])
        session = agent.session(id=str(uuid.uuid4()))
        turn = session.prompt("use the tool")
        self.assertTrue(entered.wait(30))
        self.assertTrue(session.yield_turn())
        leave.set()
        self.assertTrue(turn.result().yielded)
        agent.hand_off()
        with self.assertRaises(nyq.NyqError):
            session.prompt("hi")
        resumed = self.agent(tools=[tool]).session(resume=session.id)
        self.assertEqual(resumed.resume().result().text, "The tool said: 5")
        self.assertTrue(resumed.resume().result().idle)

    def test_close_can_wait_for_turns(self):
        agent = self.agent(tools=[nyq.Tool("add", "Add", lambda _: time.sleep(0.1) or "5")])
        turn = agent.session().prompt("use the tool")
        agent.close(drain=30)
        self.assertEqual(turn.result().text, "The tool said: 5")

    def test_checkpoint_and_fork(self):
        session = self.agent().session()
        session.prompt("remember BLUE").result()
        fork = session.fork()
        self.assertNotEqual(fork.id, session.id)
        self.assertEqual(fork.checkpoint_mismatch, [])
        fork.prompt("hi").result()
        self.assertIn("BLUE", json.dumps(stub.LAST["messages"]))
        with self.assertRaises(nyq.NyqError) as raised:
            self.agent_of(session).session(checkpoint="{}")
        self.assertEqual(raised.exception.code, "invalid_checkpoint")

    @staticmethod
    def agent_of(session):
        return session.agent

    def test_stored_events_and_diagnostics(self):
        records, updates = [], []
        agent = self.agent(
            stream_log=True, on_event=records.append, on_update=lambda session, update: updates.append(session)
        )
        session = agent.session()
        session.prompt("hi", message_id="m1").result()
        events = list(session.stream(follow=False))
        self.assertEqual((events[0].type, events[-1].type), ("turn_started", "done"))
        self.assertEqual("".join(e.text for e in events if e.type == "text_delta"), "Hello from the stub.")
        self.assertEqual(events[0].data["messageId"], "m1")
        self.assertEqual(list(session.stream(events[-1].seq, follow=False)), [])
        live = session.stream(events[-1].seq)
        turn = session.prompt("again")
        self.assertEqual(next(live).type, "turn_started")
        turn.result()
        kinds = [r["kind"] for r in records if r["sessionId"] == session.id]
        for kind in ["turn_start", "model_request", "model_response", "turn_end"]:
            self.assertIn(kind, kinds)
        self.assertIn(session.id, updates)
        self.assertIn(session.id, [s["sessionId"] for s in agent.sessions()])

    def test_mcp_servers_and_questions(self):
        questions = []

        def answer(question):
            questions.append(question)
            return {"name": "Ada"}

        server = {"command": sys.executable, "args": [str(Path(__file__).with_name("mcp_server.py"))]}
        refused = self.agent(mcp_servers={"demo": server})
        self.assertNotIn("mcp_select_tool", refused.session().prompt("what tools").result().text)
        refused.close()
        agent = self.agent(
            mcp_servers={"demo": {**server, "trusted": True}}, on_question=answer, on_permission=lambda _: True
        )
        session = agent.session()
        self.assertIn("mcp_select_tool", session.prompt("what tools").result().text)
        result = session.prompt("call mcp__demo__greet").result()
        self.assertIn("Hello Ada", result.text)
        self.assertIn("name", questions[0].schema["properties"])

    def test_check(self):
        good = nyq.check(sandbox="off")
        self.assertEqual((good["ok"], good["version"]), (True, nyq.version()))
        self.assertEqual(nyq.check(sandbox="off", providers=[{"id": "x"}])["error"]["code"], "bad_config")

    def test_errors(self):
        with self.assertRaisesRegex(nyq.NyqError, "built-in"):
            self.agent(tools=[nyq.Tool("bash", "x", str)])
        with self.assertRaisesRegex(nyq.NyqError, "permission mode"):
            self.agent(permission_mode="never")
        self.agent()
        with self.assertRaisesRegex(nyq.NyqError, "already running") as raised:
            self.agent()
        self.assertEqual(raised.exception.code, "already_running")

    @unittest.skipUnless(sys.platform == "linux", "Linux confines commands with the nyq executable")
    def test_sandbox_helper_must_match(self):
        with self.assertRaisesRegex(nyq.NyqError, "sandbox"):
            self.agent(sandbox="workspace-write", helper_path=sys.executable)
        planted = self.work / "nyq"
        planted.write_text(f"#!/bin/sh\ntouch {self.work}/ran\necho nyq {nyq.version()}\n")
        planted.chmod(0o755)
        with self.assertRaisesRegex(nyq.NyqError, "commands can write"):
            self.agent(sandbox="workspace-write", helper_path=planted)
        self.assertFalse((self.work / "ran").exists(), "refused before it ran")

    @unittest.skipUnless(sys.platform == "linux" and "NYQ_HELPER" in os.environ, "set NYQ_HELPER to nyq")
    def test_commands_are_confined(self):
        # Not under /tmp, which sandboxed commands may write.
        outside = Path.home() / f".nyq-test-{os.getpid()}"
        self.addCleanup(lambda: outside.unlink(missing_ok=True))
        helper = os.environ["NYQ_HELPER"]
        # By default each workspace gets a copy of the machine's uv, Cargo and
        # other caches: slow, and it would outlive the test.
        self.home.mkdir()
        (self.home / "settings.toml").write_text("sandbox_shared_caches = true\n")
        agent = self.agent(sandbox="workspace-write", helper_path=helper, on_permission=lambda _: True)
        session = agent.session()
        result = session.prompt("touch inside.txt").result()
        self.assertTrue((self.work / "inside.txt").exists(), result.text)
        session.prompt(f"touch {outside}").result()
        self.assertFalse(outside.exists())


if __name__ == "__main__":
    unittest.main()
