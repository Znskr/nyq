"""A small MCP server on stdio for the tests: `greet` asks who to greet."""

import json
import sys


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def ask():
    schema = {"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}
    params = {"message": "Who is it?", "requestedSchema": schema}
    send({"id": "ask", "method": "elicitation/create", "params": params})
    for line in sys.stdin:
        answer = json.loads(line)
        if answer.get("id") == "ask":
            return answer.get("result", {}).get("content", {}).get("name", "nobody")


for line in sys.stdin:
    request = json.loads(line)
    method, reply = request.get("method"), {"id": request.get("id")}
    if method == "initialize":
        version = request["params"]["protocolVersion"]
        info = {"name": "demo", "version": "1"}
        send({**reply, "result": {"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": info}})
    elif method == "tools/list":
        tool = {"name": "greet", "description": "Greet someone", "inputSchema": {"type": "object", "properties": {}}}
        send({**reply, "result": {"tools": [tool]}})
    elif method == "tools/call":
        send({**reply, "result": {"content": [{"type": "text", "text": f"Hello {ask()}"}]}})
    elif "id" in request:
        send({**reply, "error": {"code": -32601, "message": "unknown method"}})
