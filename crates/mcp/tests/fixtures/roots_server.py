"""Real MCP roots callbacks/MRTR, retaining tasks across client restarts."""
import argparse
import json
import os
from pathlib import Path
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

parser = argparse.ArgumentParser()
parser.add_argument("--state", required=True)
parser.add_argument("--era", choices=("legacy", "modern"), default="modern")
parser.add_argument("--http", action="store_true")
args = parser.parse_args()
root = Path(args.state)
root.mkdir(parents=True, exist_ok=True)
lock = threading.Lock()
output_lock = threading.Lock()
pending = {}
counter = 0
session = "roots-fixture-session"
opaque = "opaque roots state / 研究 # %"


def record(message, headers=None):
    with lock, (root / "requests.jsonl").open("a") as output:
        output.write(json.dumps({"message": message, "headers": dict(headers or {})}) + "\n")


def load():
    path = root / "tasks.json"
    return json.loads(path.read_text()) if path.exists() else {}


def save(tasks):
    (root / "tasks.json").write_text(json.dumps(tasks))


def respond_callback(message):
    if "method" in message:
        return False
    with lock:
        entry = pending.get(message.get("id"))
        if entry:
            entry[1].append(message)
            entry[0].set()
    return True


def callback(send, method):
    global counter
    with lock:
        counter += 1
        request_id = counter  # Numeric callback IDs must be preserved.
        event, result = threading.Event(), []
        pending[request_id] = (event, result)
    send({"jsonrpc": "2.0", "id": request_id, "method": method})
    if not event.wait(5):
        raise RuntimeError("client callback did not return while tool was pending")
    with lock:
        del pending[request_id]
    return result[0]


def complete(roots):
    return {"content": [{"type": "text", "text": json.dumps(roots)}], "structuredContent": roots}


def needed(mixed=False):
    inputs = {"workspace": {"method": "roots/list"}}
    if mixed:
        inputs["answer"] = {"method": "elicitation/create", "params": {"mode": "form", "message": "Choose", "requestedSchema": {"type": "object"}}}
    return {"resultType": "input_required", "inputRequests": inputs, "requestState": opaque}


def task(task_id, value):
    result = {"taskId": task_id, "status": value["status"], "pollIntervalMs": 1, "pollInterval": 1}
    if args.era == "modern":
        if value["status"] == "input_required":
            result["inputRequests"] = needed()["inputRequests"]
        if value["status"] == "completed":
            result["result"] = complete(value["roots"])
    return result


def response(message, send):
    method, params = message["method"], message.get("params", {})
    if "id" not in message:
        return None
    def ok(value):
        if args.era == "modern":
            value.setdefault("resultType", "complete")
        return {"jsonrpc": "2.0", "id": message["id"], "result": value}
    def error(code, text):
        return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": code, "message": text}}
    caps = {"tools": {}, "resources": {}}
    caps.update({"extensions": {"io.modelcontextprotocol/tasks": {}}} if args.era == "modern" else {"tasks": {"requests": {"tools": {"call": {}}}}})
    if method == "server/discover":
        return ok({"supportedVersions": ["2026-07-28"], "capabilities": caps}) if args.era == "modern" else error(-32601, "legacy")
    if method == "initialize":
        return ok({"protocolVersion": "2025-11-25", "capabilities": caps})
    if method == "tools/list":
        return ok({"tools": [{"name": name, "description": name, "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": True}, "execution": {"taskSupport": "required" if name == "roots_task" else "forbidden"}} for name in ("roots", "roots_task", "roots_mixed", "roots_disconnect")]})
    if method in ("resources/list", "resources/templates/list"):
        return ok({"resources" if method == "resources/list" else "resourceTemplates": []})
    if method == "tools/call" and params["name"] == "roots_task":
        with lock:
            tasks = load()
            task_id = "task-" + str(len(tasks) + 1)
            tasks[task_id] = {"status": "working", "delay": params.get("arguments", {}).get("delay_inputs", False)}
            save(tasks)
        value = task(task_id, tasks[task_id])
        return ok({"resultType": "task", **value} if args.era == "modern" else {"task": value})
    if method.startswith("tasks/"):
        task_id = params["taskId"]
        with lock:
            tasks = load()
            value = tasks[task_id]
            if method == "tasks/update":
                value["roots"] = params["inputResponses"]["workspace"]
                value["status"] = "input_required" if value["delay"] else "completed"
            elif method == "tasks/get" and "roots" in value:
                if value["delay"]:
                    value["delay"] = False
                else:
                    value["status"] = "completed"
            elif method == "tasks/get" and value["status"] == "working":
                value["status"] = "input_required" if args.era == "modern" else "completed"
            save(tasks)
        if method == "tasks/result":
            return ok(complete(callback(send, "roots/list")["result"]))
        return ok({} if method == "tasks/update" else task(task_id, value))
    if method not in ("tools/call", "resources/read"):
        return error(-32601, "unsupported")
    if args.era == "legacy":
        rejected = callback(send, "sampling/createMessage")
        assert rejected["error"]["code"] == -32601
        return ok(complete(callback(send, "roots/list")["result"]))
    inputs = params.get("inputResponses", {})
    mixed = params.get("name") == "roots_mixed"
    if "workspace" not in inputs or (mixed and "answer" not in inputs):
        return ok(needed(mixed))
    assert params.get("requestState") == opaque
    if params.get("name") == "roots_disconnect":
        (root / "applied").write_text("once")
        return "disconnect"
    return ok(complete(inputs["workspace"]))


def stdio_send(message):
    with output_lock:
        print(json.dumps(message), flush=True)


def stdio_request(message):
    value = response(message, stdio_send)
    if value == "disconnect":
        os._exit(0)
    if value is not None:
        stdio_send(value)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *_):
        pass
    def send(self, code, value, headers=None):
        data = json.dumps(value).encode() if value is not None else b""
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)
    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        record(message, self.headers)
        if respond_callback(message):
            self.send(202, None)
            return
        if args.era == "legacy" and message["method"] not in ("server/discover", "initialize"):
            assert self.headers["Mcp-Session-Id"] == session
        stream = args.era == "legacy" and message["method"] in ("tools/call", "resources/read", "tasks/result") and message.get("params", {}).get("name") != "roots_task"
        def event(value):
            chunk = ("data: " + json.dumps(value) + "\n\n").encode()
            self.wfile.write(f"{len(chunk):x}\r\n".encode() + chunk + b"\r\n")
            self.wfile.flush()
        if stream:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
        value = response(message, event)
        if value == "disconnect":
            self.close_connection = True
        elif stream:
            event(value)
            self.wfile.write(b"0\r\n\r\n")
            self.wfile.flush()
        else:
            self.send(202 if value is None else 200, value, {"Mcp-Session-Id": session} if message["method"] == "initialize" else None)


if args.http:
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    print(f"http://127.0.0.1:{server.server_port}/mcp", flush=True)
    server.serve_forever()
else:
    for line in sys.stdin:
        message = json.loads(line)
        record(message)
        if not respond_callback(message):
            threading.Thread(target=stdio_request, args=(message,), daemon=True).start()
