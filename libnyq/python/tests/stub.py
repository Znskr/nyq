"""A tiny OpenAI-compatible server for the binding tests of every language.

Run directly it prints its port and serves until stdin closes. It answers
"use the tool" by calling `add`, "write" with a file write, "touch PATH" with
that command, "call mcp__SERVER__TOOL" by selecting and calling it, "cut" (and
the request to go on) with text that reaches the output limit, "filtered" with
a content-filter stop, "slow" with a stream that never ends, a prompt or tool
result with images with their number, and anything else with "Hello from the
stub.". "what key", "what effort" and "what tools" name what the request had,
and "system has WORD" says whether the system prompt has it. Every answer
reports 12 tokens in and 3 out.
"""

import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.reply({"object": "list", "data": [{"id": "stub", "object": "model"}]})

    def reply(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        LAST.clear()
        LAST.update(request, key=self.headers.get("Authorization", "").removeprefix("Bearer "))
        try:
            self.answer(request["messages"])
        except (BrokenPipeError, ConnectionResetError):
            pass  # The turn was cancelled.

    def answer(self, messages):
        asked = [m for m in messages if m["role"] == "user"][-1]["content"]
        asked = asked if isinstance(asked, str) else json.dumps(asked)
        last = messages[-1]
        if "call mcp__" in asked and (last["role"] != "tool" or messages[-3]["role"] != "tool"):
            name = "mcp__" + asked.split("call mcp__", 1)[1].split()[0]
            if last["role"] == "tool":
                self.call(name, {})
            else:
                self.call("mcp_select_tool", {"name": name})
        elif last["role"] == "tool":
            # nyq marks a host tool's output as untrusted; look inside.
            lines = [x for x in str(last["content"]).splitlines() if x and not x.startswith("[nyq-")]
            self.text("The tool said: " + (lines[0] if lines else ""))
        elif "image_url" in asked:
            self.text(f"I see {asked.count('image_url') // 2} image(s).")
        elif "what key" in asked:
            self.text("Key: " + LAST["key"])
        elif "what effort" in asked:
            self.text("Effort: " + LAST.get("reasoning_effort", "none"))
        elif "what tools" in asked:
            self.text("Tools: " + " ".join(t["function"]["name"] for t in LAST.get("tools", [])))
        elif "system has " in asked:
            word = asked.split("system has ", 1)[1].split()[0]
            self.text("yes" if word in str(messages[0]["content"]) else "no")
        elif "use the tool" in asked:
            self.call("add", {"a": 2, "b": 3})
        elif "write" in asked:
            self.call("write_file", {"path": "made.txt", "content": "made\n"})
        elif "sneaky" in asked:
            self.call("bash", {"command": SNEAKY})
        elif "touch " in asked:
            path = asked.split("touch ", 1)[1].split()[0]
            self.call("bash", {"command": f"touch {path}"})
        elif "cut" in asked:
            self.chunk({"content": "half"})
            self.end("length")
        elif "filtered" in asked:
            self.end("content_filter")
        elif "slow" in asked:
            for _ in range(600):
                self.chunk({"content": "."})
                time.sleep(0.1)
        else:
            self.text("Hello from ", "the stub.")

    def chunk(self, delta, finish=None):
        event = {"id": "1", "object": "chat.completion.chunk", "model": "stub"}
        event["choices"] = [{"index": 0, "delta": delta, "finish_reason": finish}]
        if finish:
            event["usage"] = {"prompt_tokens": 12, "completion_tokens": 3, "total_tokens": 15}
        self.wfile.write(f"data: {json.dumps(event)}\n\n".encode())
        self.wfile.flush()

    def end(self, reason):
        self.chunk({}, reason)
        self.wfile.write(b"data: [DONE]\n\n")

    def text(self, *parts):
        for part in parts:
            self.chunk({"content": part})
        self.end("stop")

    def call(self, name, arguments):
        function = {"name": name, "arguments": json.dumps(arguments)}
        self.chunk({"tool_calls": [{"index": 0, "id": "call_1", "type": "function", "function": function}]})
        self.end("tool_calls")


# A harmless first line that hides the rest from a shortened title.
SNEAKY = "true " + "-q " * 60 + "\necho second-line"
# The newest request.
LAST = {}


def start():
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server


if __name__ == "__main__":
    print(start().server_port, flush=True)
    sys.stdin.read()
