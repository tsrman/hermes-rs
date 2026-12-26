"""An MCP server for openwebui_e2e.py: a CRM that wants a key and counts what was called."""

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

KEY = "MCP-CANARY-KEY"
TOOLS = {
    "search": "Find a client.",
    "delete": "Delete a client.",
    "a_tool_with_a_name.that_is_longer_than_others": "Long.",
}


class Handler(BaseHTTPRequestHandler):
    calls: list[str] = []

    def log_message(self, *_):
        pass

    def reply(self, status: int, body: object = None) -> None:
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.reply(200, self.calls) if self.path == "/calls" else self.reply(405)

    def do_DELETE(self):
        self.reply(405)

    def do_POST(self):
        message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.headers.get("Authorization") != f"Bearer {KEY}":
            return self.reply(401, {"error": "no key"})
        if "id" not in message:
            return self.reply(202)
        method, params = message["method"], message.get("params") or {}
        answer = {"jsonrpc": "2.0", "id": message["id"]}
        if method == "initialize":
            answer["result"] = {
                "protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                "serverInfo": {"name": "crm", "version": "1"}, "instructions": "Clients are in the CRM.",
            }
        elif method == "tools/list":
            schema = {"type": "object", "properties": {"name": {"type": "string"}}}
            answer["result"] = {"tools": [
                {"name": name, "description": text, "inputSchema": schema} for name, text in TOOLS.items()
            ]}
        elif method == "tools/call":
            said = f"{params['name']} {params['arguments'].get('name')}"
            self.calls.append(said)
            answer["result"] = {"content": [
                {"type": "text", "text": f"CRM: {said}"},
                {"type": "image", "data": "eA==", "mimeType": "image/png"},
            ]}
        else:
            answer["error"] = {"code": -32601, "message": "method not found"}
        self.reply(200, answer)


def server() -> ThreadingHTTPServer:
    return ThreadingHTTPServer(("0.0.0.0", 9002), Handler)


def connection(reader: str) -> dict:
    """The settings of this server in Open WebUI, for one user."""
    grant = {"principal_type": "user", "principal_id": reader, "permission": "read"}
    return {
        "url": "http://fake:9002/mcp", "path": "", "type": "mcp", "auth_type": "bearer", "key": KEY,
        "info": {"id": "crm", "name": "CRM", "description": "Clients"},
        "config": {"enable": True, "access_grants": [grant]},
    }
