"""Loopback-only OAuth + MCP integration peer; no real account or model calls.

Run ``python3 -u oauth_server.py`` and use the printed MCP config. Authorization
automatically grants this test connection. All tokens are synthetic. GET/POST
the printed control URL to inspect counters/change test failure conditions.
"""
import argparse
import base64
import hashlib
import json
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlencode, urlsplit, unquote_plus

parser = argparse.ArgumentParser()
parser.add_argument("--port", type=int, default=0)
args = parser.parse_args()
lock = threading.RLock()
state = {"registrations": [], "exchanges": 0, "refreshes": 0, "calls": 0,
         "tokens": {}, "codes": {}, "tasks": {}, "version": 0, "min_version": 0,
         "required_scope": "research", "refresh_error": None, "token_malformed": False,
         "issuer_mismatch": False, "resource_mismatch": False, "no_pkce": False,
         "oidc_append_only": False, "omit_challenge": False, "redirect_metadata": False,
         "auth_methods": ["none", "client_secret_basic", "client_secret_post"],
         "as_credentials": [], "metadata_paths": [], "model": 0, "model_replies": [],
         "last_scope": None, "last_resource": None, "last_client_method": None,
         "mcp_redirect": False, "landing_hits": 0, "legacy_sse": False,
         "list_scope": None, "omit_auth_methods": False}


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def send(self, status, body=None, headers=None):
        data = json.dumps(body).encode() if body is not None else b""
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Connection", "close")
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)

    def challenge(self, status=401, error=None):
        value = 'Basic realm="irrelevant, quoted", Bearer resource_metadata = "' + resource + '/metadata", scope="' + state["required_scope"] + '"'
        if error:
            value += ', error="' + error + '"'
        self.send(status, {"error": error or "authorization_required"},
                  {} if state["omit_challenge"] else {"WWW-Authenticate": value})

    def do_GET(self):
        with lock:
            path = urlsplit(self.path).path
            query = {k: v[0] for k, v in parse_qs(urlsplit(self.path).query).items()}
            if path == "/fixture":
                self.send(200, {k: v for k, v in state.items() if k not in ("tokens", "codes")})
            elif path == "/landing":
                state["landing_hits"] += 1
                self.send(200, {})
            elif self.server is resource_server:
                if path in ("/metadata", "/.well-known/oauth-protected-resource/mcp", "/.well-known/oauth-protected-resource"):
                    state["metadata_paths"].append(path)
                    if state["redirect_metadata"]:
                        self.send(302, headers={"Location": issuer + "/landing"})
                    else:
                        self.send(200, {"resource": resource + ("/wrong" if state["resource_mismatch"] else "/mcp"),
                                        "authorization_servers": [issuer], "scopes_supported": ["research"]})
                else:
                    self.challenge()
            elif path in ("/.well-known/oauth-authorization-server/auth", "/.well-known/openid-configuration/auth", "/auth/.well-known/openid-configuration"):
                state["metadata_paths"].append(path)
                state["as_credentials"].append(self.headers.get("Authorization"))
                if state["oidc_append_only"] and path != "/auth/.well-known/openid-configuration":
                    self.send(404)
                else:
                    self.send(200, {"issuer": issuer + ("/wrong" if state["issuer_mismatch"] else ""),
                                    "authorization_endpoint": issuer + "/authorize",
                                    "token_endpoint": issuer + "/token", "registration_endpoint": issuer + "/register",
                                    "response_types_supported": ["code"], "code_challenge_methods_supported": [] if state["no_pkce"] else ["S256"],
                                    **({} if state["omit_auth_methods"] else {"token_endpoint_auth_methods_supported": state["auth_methods"]}),
                                    "authorization_response_iss_parameter_supported": True})
            elif path == "/auth/authorize":
                assert query["response_type"] == "code" and query["code_challenge_method"] == "S256"
                assert query["resource"] == resource + "/mcp"
                code = "code-" + str(len(state["codes"]) + 1)
                state["codes"][code] = query
                state["last_scope"] = query.get("scope", "")
                state["last_resource"] = query["resource"]
                self.send(302, headers={"Location": query["redirect_uri"] + "?" + urlencode({"code": code, "state": query["state"], "iss": issuer})})
            else:
                self.send(404)

    def do_POST(self):
        data = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        path = urlsplit(self.path).path
        with lock:
            if path == "/fixture":
                state.update(json.loads(data))
                self.send(200, {})
            elif path == "/auth/register":
                state["as_credentials"].append(self.headers.get("Authorization"))
                request = json.loads(data)
                state["registrations"].append(request)
                value = {"client_id": "dynamic-client", "token_endpoint_auth_method": request["token_endpoint_auth_method"]}
                if value["token_endpoint_auth_method"] != "none":
                    value["client_secret"] = "fixture-client-secret"
                self.send(201, value)
            elif path == "/auth/token":
                request = {k: v[0] for k, v in parse_qs(data.decode()).items()}
                authorization = self.headers.get("Authorization")
                if authorization:
                    assert authorization.startswith("Basic ")
                    client, secret = [unquote_plus(part) for part in base64.b64decode(authorization[6:]).decode().split(":", 1)]
                    assert secret == "fixture-client-secret" and client == request["client_id"]
                    state["last_client_method"] = "client_secret_basic"
                else:
                    assert request.get("client_secret", "fixture-client-secret") == "fixture-client-secret"
                    state["last_client_method"] = "client_secret_post" if "client_secret" in request else "none"
                assert request["resource"] == resource + "/mcp"
                if request["grant_type"] == "authorization_code":
                    state["exchanges"] += 1
                    authorization = state["codes"].pop(request["code"], None)
                    if not authorization:
                        self.send(400, {"error": "invalid_grant"})
                        return
                    challenge = base64.urlsafe_b64encode(hashlib.sha256(request["code_verifier"].encode()).digest()).decode().rstrip("=")
                    assert authorization["code_challenge"] == challenge
                    assert authorization["redirect_uri"] == request["redirect_uri"]
                    assert authorization["client_id"] == request["client_id"]
                    scopes = authorization.get("scope", "")
                else:
                    assert request["grant_type"] == "refresh_token"
                    state["refreshes"] += 1
                    previous = state["tokens"].get(request["refresh_token"])
                    error = state["refresh_error"]
                    if error or not previous:
                        self.send(503 if error == "temporary" else 400,
                                  {"error": "invalid_grant", "error_description": "private-fixture-error-must-not-escape"})
                        return
                    scopes = previous["scopes"]
                    del state["tokens"][request["refresh_token"]]
                state["version"] += 1
                version = state["version"]
                token = {"version": version, "scopes": scopes}
                state["tokens"]["access-" + str(version)] = token
                state["tokens"]["refresh-" + str(version)] = token
                if state["token_malformed"]:
                    self.send(200, {"token_type": "broken", "private": "private-fixture-error-must-not-escape"})
                else:
                    self.send(200, {"token_type": "Bearer", "access_token": "access-" + str(version),
                                    "refresh_token": "refresh-" + str(version), "expires_in": 3600, "scope": scopes})
            elif path.endswith("/chat/completions"):
                index = state["model"]
                state["model"] += 1
                self.send(200, state["model_replies"][index])
            elif path == "/mcp":
                if state["mcp_redirect"]:
                    self.send(307, headers={"Location": issuer + "/landing"})
                    return
                authorization = self.headers.get("Authorization", "")
                token = state["tokens"].get(authorization.removeprefix("Bearer "))
                if not token or token["version"] < state["min_version"]:
                    self.challenge(401, "invalid_token")
                    return
                if not set(state["required_scope"].split()).issubset(token["scopes"].split()):
                    self.challenge(403, "insufficient_scope")
                    return
                request = json.loads(data)
                method, params = request["method"], request.get("params", {})
                if "id" not in request:
                    self.send(202)
                    return
                if method == "initialize":
                    value = {"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": {"name": "oauth-fixture", "version": "1"}}
                elif method == "server/discover":
                    value = {"supportedVersions": ["2026-07-28"], "capabilities": {"tools": {}, "extensions": {"io.modelcontextprotocol/tasks": {}}}}
                elif method == "tools/list":
                    if state["list_scope"] and state["list_scope"] not in token["scopes"].split():
                        state["required_scope"] = "research " + state["list_scope"]
                        self.challenge(403, "insufficient_scope")
                        return
                    value = {"tools": [{"name": name, "inputSchema": {"type": "object"}, "execution": {"taskSupport": "required" if name == "task" else "forbidden"}} for name in ("echo", "task")]}
                elif method == "tools/call":
                    state["calls"] += 1
                    if state["legacy_sse"]:
                        state["min_version"] = token["version"] + 1
                        state["refresh_error"] = "invalid"
                        payload = b'id: retained-1\ndata: {"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}\n\n'
                        self.send_response(200)
                        self.send_header("Content-Type", "text/event-stream")
                        self.send_header("Content-Length", str(len(payload)))
                        self.end_headers()
                        self.wfile.write(payload)
                        return
                    if params["name"] == "task":
                        task = "task-" + str(state["calls"])
                        state["tasks"][task] = True
                        value = {"resultType": "task", "taskId": task, "status": "working", "ttlMs": 3600000, "pollIntervalMs": 1}
                    else:
                        value = {"content": [{"type": "text", "text": authorization.removeprefix("Bearer ")}], "structuredContent": {"ok": True}}
                elif method == "tasks/get":
                    assert params["taskId"] in state["tasks"]
                    value = {"taskId": params["taskId"], "status": "completed", "ttlMs": 3600000,
                             "result": {"resultType": "complete", "content": [{"type": "text", "text": "same task resumed"}]}}
                elif method == "tasks/cancel":
                    value = {}
                else:
                    self.send(200, {"jsonrpc": "2.0", "id": request["id"], "error": {"code": -32601, "message": "fixture method unavailable"}})
                    return
                value.setdefault("resultType", "complete")
                self.send(200, {"jsonrpc": "2.0", "id": request["id"], "result": value})
            else:
                self.send(404)


resource_server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
auth_server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
resource = "http://127.0.0.1:" + str(resource_server.server_port)
issuer = "http://127.0.0.1:" + str(auth_server.server_port) + "/auth"
threading.Thread(target=auth_server.serve_forever, daemon=True).start()
print(json.dumps({"resource": resource + "/mcp", "issuer": issuer, "control": resource + "/fixture",
                  "model": resource + "/v1", "config": {"server_id": "oauth-fixture", "transport": "streamable_http", "url": resource + "/mcp", "oauth": {}}}), flush=True)
resource_server.serve_forever()
