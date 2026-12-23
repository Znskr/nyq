"""Run with NYQ_LIBRARY=path/to/libnyq_ffi.so python -m unittest discover tests"""

import json
import os
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

sys.path[:0] = [str(Path(__file__).parent), str(Path(__file__).parent.parent)]
import nyq
import stub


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
        deadline = time.monotonic() + 5
        while True:
            try:
                self.assertEqual(session.prompt("hi").result().text, "Hello from the stub.")
                break
            except nyq.NyqError:
                self.assertLess(time.monotonic(), deadline, "the session stayed busy")
                time.sleep(0.05)

    def test_a_failed_turn_keeps_failing(self):
        agent = self.agent()
        turn = agent.session().prompt("slow")
        turn._events.put(nyq._CLOSED)
        turn._pending.message = {"error": {"message": "broken"}}
        turn._pending.ready.set()
        for _ in range(2):
            with self.assertRaisesRegex(nyq.NyqError, "broken"):
                turn.result()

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

    def test_cancel_and_busy(self):
        session = self.agent().session()
        turn = session.prompt("slow")
        with self.assertRaisesRegex(nyq.NyqError, "already answering"):
            session.prompt("hi")
        events = iter(turn)
        while next(events).type != "text_delta":
            pass
        session.cancel()
        self.assertEqual(turn.result().stop_reason, "cancelled")
        self.assertEqual(session.prompt("hi").result().text, "Hello from the stub.")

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

    def test_resume(self):
        agent = self.agent()
        first = agent.session()
        first.prompt("hi").result()
        agent.close()
        resumed = self.agent().session(resume=first.id)
        self.assertEqual(resumed.prompt("hi").result().text, "Hello from the stub.")

    def test_errors(self):
        with self.assertRaisesRegex(nyq.NyqError, "built-in"):
            self.agent(tools=[nyq.Tool("bash", "x", str)])
        with self.assertRaisesRegex(nyq.NyqError, "permission mode"):
            self.agent(permission_mode="never")
        self.agent()
        with self.assertRaisesRegex(nyq.NyqError, "already running"):
            self.agent()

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
