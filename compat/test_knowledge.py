"""`kb_search` and `kb_read` of execute_code against a stand-in for the broker's tool server."""
import json
import subprocess
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from test_repl import BINARY, ReplBase

LONG = "\n".join(["Общие положения"] + [f"Пункт {n} о порядке работы." * 20 for n in range(120)]
                 + ["Отпуск оформляют приказом директора.", "Заявление подают за 14 дней."])
FOUND = {
    "отпуск": [{"file_id": "f1", "source": "отпуск.txt", "content": "Заявление подают за 14 дней."},
               {"file_id": "f2", "source": "меню.txt", "content": "Борщ по четвергам."}],
    "vacation": [{"file_id": "f3", "source": "policy.txt", "content": "Vacation policy."},
                 {"file_id": "f1", "source": "отпуск.txt", "content": "Заявление подают за 14 дней."}],
}
TOOLS = {
    "query_knowledge_files": {"query": "string", "count": "integer", "knowledge_ids": "array"},
    "grep_knowledge_files": {"pattern": "string", "case_insensitive": "boolean"},
    "save_knowledge_file": {"file_id": "string"},
    "view_knowledge_file": {"file_id": "string", "offset": "integer", "max_chars": "integer"},
}


def answer(name, args):
    if name == "query_knowledge_files":
        return json.dumps(FOUND.get(args["query"], []), ensure_ascii=False)
    if name == "grep_knowledge_files":
        if args["pattern"] == "47-К":
            return "f1  отпуск.txt:3: Приказ № 47-К"
        return f'No matches for "{args["pattern"]}"'
    if args["file_id"] != "f1":
        return json.dumps({"error": "Access denied"})
    if name == "save_knowledge_file":
        return json.dumps({"path": "uploads/f1-отпуск.docx", "filename": "отпуск.docx"}, ensure_ascii=False)
    at = args.get("offset", 0)
    page = {"id": "f1", "filename": "отпуск.txt", "content": LONG[at:at + args["max_chars"]]}
    if at + args["max_chars"] < len(LONG):
        page.update(truncated=True, next_offset=at + args["max_chars"])
    return json.dumps(page, ensure_ascii=False)


class KnowledgeTest(ReplBase):
    scenario = "text"
    tools = tuple(TOOLS)

    def setUp(self):
        super().setUp()
        self.seen, self.called = [], []
        test = self

        class Server(BaseHTTPRequestHandler):
            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                if self.path != "/mcp":
                    test.seen.append(body)
                    return self.stream(body)
                if "id" not in body:
                    self.send_response(202)
                    self.send_header("content-length", "0")
                    return self.end_headers()
                params = body.get("params") or {}
                if body["method"] == "initialize":
                    result = {"protocolVersion": params["protocolVersion"], "capabilities": {"tools": {}},
                              "serverInfo": {"name": "openwebui", "version": "1"}}
                elif body["method"] == "tools/list":
                    result = {"tools": [{"name": name, "description": name, "inputSchema": {
                        "type": "object", "properties": {k: {"type": t} for k, t in TOOLS[name].items()}}}
                        for name in test.tools]}
                else:
                    test.called.append(params)
                    result = {"content": [{"type": "text", "text": answer(params["name"], params["arguments"])}]}
                data = json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": result}).encode()
                self.reply("application/json", data)

            def stream(self, body):
                if body["messages"][-1]["role"] == "user":
                    delta = {"tool_calls": [{"index": 0, "id": "c1", "type": "function", "function": {
                        "name": "execute_code", "arguments": json.dumps({"code": test.code})}}]}
                    reason = "tool_calls"
                else:
                    delta, reason = {"content": "done"}, "stop"
                events = [{"index": 0, "delta": delta}, {"index": 0, "delta": {}, "finish_reason": reason}]
                data = b"".join(b"data: " + json.dumps({"choices": [e]}).encode() + b"\n\n" for e in events)
                self.reply("text/event-stream", data + b"data: [DONE]\n\n")

            def reply(self, kind, data):
                self.send_response(200)
                self.send_header("content-type", kind)
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, *args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Server)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.base = f"http://127.0.0.1:{server.server_port}"

    def run_code(self, code):
        """What the script printed, and the description of execute_code."""
        self.code = code
        config = self.profile / "config.yaml"
        old = config.read_text() if config.exists() else ""
        config.write_text(f"{old}\nmcp_servers:\n  openwebui:\n    url: {self.base}/mcp\n")
        result = subprocess.run(
            [str(BINARY), "chat", "--yolo", "--oneshot", "-q", "go", "--base-url", f"{self.base}/v1"],
            cwd=self.root, env=self.env, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stderr)
        described = next(t["function"]["description"] for t in self.seen[0]["tools"]
                         if t["function"]["name"] == "execute_code")
        return str(self.seen[1]["messages"][-1]["content"]), described

    def test_several_wordings_are_merged_and_exact_texts_added(self):
        printed, described = self.run_code(
            "from hermes_tools import kb_search\n"
            "r = kb_search(['отпуск', 'vacation'], exact=['47-К', 'нет такого'])\n"
            "print(r['status'], [(p['source'], p['found_by']) for p in r['passages']], r['lines'])\n"
            "print(kb_search([])['error'])")
        self.assertIn("kb_search(queries=", described)
        self.assertIn("ok [('отпуск.txt', 2), ", printed)
        self.assertEqual(printed.count("('отпуск.txt'"), 1, printed)
        self.assertIn("policy.txt", printed)
        self.assertIn("Приказ № 47-К", printed)
        self.assertNotIn("No matches", printed)
        self.assertIn("kb_search needs", printed)
        self.assertEqual(len(self.called), 4)

    def test_a_long_document_is_read_in_parts_and_only_the_places_come_back(self):
        printed, _ = self.run_code(
            "from hermes_tools import kb_read\n"
            f"whole = kb_read('f1'); print(len(whole['text']) == {len(LONG)}, whole['whole'])\n"
            "r = kb_read('f1', find=['приказ директор']); print(r['found'], r['passages'][0]['text'][-60:])\n"
            "print(kb_read('hidden'))")
        self.assertIn("True True", printed)
        self.assertIn("1 ", printed)
        self.assertIn("Заявление подают за 14 дней.", printed)
        self.assertIn("Access denied", printed)
        self.assertGreater(len(self.called), 4)


    def test_the_original_file_is_copied_by_its_id(self):
        printed, described = self.run_code(
            "from hermes_tools import kb_save\nprint(kb_save('f1')); print(kb_save('hidden'))")
        self.assertIn("kb_save(file_id)", described)
        self.assertIn("'path': 'uploads/f1-отпуск.docx'", printed)
        self.assertIn("Access denied", printed)


class NoKnowledgeTest(KnowledgeTest):
    tools = ("grep_knowledge_files",)

    def test_several_wordings_are_merged_and_exact_texts_added(self):
        printed, described = self.run_code("import hermes_tools; print(hasattr(hermes_tools, 'kb_search'))")
        self.assertIn("False", printed)
        self.assertNotIn("kb_search", described)

    test_a_long_document_is_read_in_parts_and_only_the_places_come_back = None
    test_the_original_file_is_copied_by_its_id = None


if __name__ == "__main__":
    unittest.main()
