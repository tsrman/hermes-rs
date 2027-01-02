"""Claude's signed thinking and the encrypted reasoning of the Responses API go back unchanged."""

from __future__ import annotations

import http.server
import json
import os
import pathlib
import sqlite3
import subprocess
import tempfile
import threading
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
HSR = ROOT / "target/debug" / ("hsr.exe" if os.name == "nt" else "hsr")
USAGE = {"input_tokens": 100, "output_tokens": 7}


def claude(step: int, last: bool) -> list[dict]:
    """Thinking, some text, a call, a hidden thought and another call."""
    thought = {"type": "thinking", "thinking": "", "signature": ""}
    blocks = [(thought, [{"type": "thinking_delta", "thinking": f"Plan {step}."},
                         {"type": "signature_delta", "signature": f"SIGN-{step}"}]),
              ({"type": "text", "text": ""}, [{"type": "text_delta", "text": "ALL DONE" if last else "Next."}])]
    if not last:
        for at, name in enumerate(("a.txt", "b.txt")):
            if at:
                blocks.append(({"type": "redacted_thinking", "data": f"HIDDEN-{step}"}, []))
            call = {"type": "tool_use", "id": f"call_{step}_{at}", "name": "read_file", "input": {}}
            blocks.append((call, [{"type": "input_json_delta", "partial_json": json.dumps({"path": name})}]))
    events = [{"type": "message_start", "message": {"usage": {"input_tokens": 100}}}]
    for index, (block, deltas) in enumerate(blocks):
        events.append({"type": "content_block_start", "index": index, "content_block": block})
        events += [{"type": "content_block_delta", "index": index, "delta": d} for d in deltas]
        events.append({"type": "content_block_stop", "index": index})
    reason = {"stop_reason": "end_turn" if last else "tool_use"}
    return [*events, {"type": "message_delta", "delta": reason, "usage": {"output_tokens": 7}},
            {"type": "message_stop"}]


def responses(step: int, last: bool) -> list[dict]:
    """An encrypted item, then a call or the answer."""
    item = {"type": "reasoning", "id": f"rs_{step}", "summary": [], "encrypted_content": f"SEALED-{step}"}
    events = [{"type": "response.output_item.done", "output_index": 0, "item": item}]
    if last:
        events.append({"type": "response.output_text.delta", "output_index": 1, "delta": "ALL DONE"})
    else:
        call = {"type": "function_call", "call_id": f"call_{step}", "name": "read_file",
                "arguments": json.dumps({"path": "a.txt"})}
        events.append({"type": "response.output_item.done", "output_index": 1, "item": call})
    usage = {**USAGE, "input_tokens_details": {"cached_tokens": 60}}
    return [*events, {"type": "response.completed", "response": {"usage": usage}}]


class Provider(http.server.ThreadingHTTPServer):
    def __init__(self, steps: int):
        super().__init__(("127.0.0.1", 0), Handler)
        self.steps, self.refuse = steps, 0
        self.requests: list[dict] = []
        self.refused = 0


class Handler(http.server.BaseHTTPRequestHandler):
    server: Provider

    def log_message(self, *_args) -> None:
        pass

    def do_GET(self) -> None:
        self.send_error(404)

    def answer(self, status: int, kind: str, data: bytes) -> None:
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self) -> None:
        server = self.server
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if server.refuse and any(mark in json.dumps(request) for mark in ("SIGN-", "SEALED-")):
            server.refuse -= 1
            server.refused += 1
            message = "messages.1.content.0: Invalid `signature` in `thinking` block."
            error = {"type": "error", "error": {"type": "invalid_request_error", "message": message}}
            self.answer(400, "application/json", json.dumps(error).encode())
            return
        server.requests.append(request)
        step = len(server.requests)
        make = claude if self.path.endswith("/messages") else responses
        events = make(step, step > server.steps)
        data = "".join(f"event: {e['type']}\ndata: {json.dumps(e)}\n\n" for e in events)
        self.answer(200, "text/event-stream", data.encode())


@unittest.skipUnless(HSR.exists(), "build hsr first")
class ReasoningBlocksTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.home = pathlib.Path(folder.name) / "home"
        self.work = pathlib.Path(folder.name) / "work"
        self.home.mkdir()
        self.work.mkdir()
        for name in ("a.txt", "b.txt"):
            (self.work / name).write_text(f"text of {name}", encoding="utf-8")

    def provider(self, mode: str, steps: int, refuse: int = 0) -> Provider:
        server = Provider(steps)
        server.refuse = refuse
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.mode, self.port = mode, server.server_port
        return server

    def turn(self, *more: str) -> str:
        provider = "anthropic" if self.mode == "anthropic_messages" else "custom"
        config = {"model": {"default": "fixture", "provider": provider, "api_mode": self.mode,
                            "base_url": f"http://127.0.0.1:{self.port}/v1"}}
        (self.home / "config.yaml").write_text(json.dumps(config), encoding="utf-8")
        run = subprocess.run(
            [HSR, "chat", "--oneshot", *(more or ["--save-session"]), "-q", "Read the files"],
            cwd=self.work, capture_output=True, text=True, encoding="utf-8", timeout=60,
            env={**os.environ, "HERMES_HOME": str(self.home), "HERMES_API_KEY": "synthetic",
                 "ANTHROPIC_API_KEY": "synthetic"},
        )
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        self.assertIn("ALL DONE", run.stdout)
        with sqlite3.connect(self.home / "state.db") as db:
            return db.execute("SELECT id FROM sessions").fetchone()[0]

    def test_claude_gets_its_thinking_back_in_place(self) -> None:
        server = self.provider("anthropic_messages", 2)
        session = self.turn()
        steps = [m["content"] for m in server.requests[2]["messages"] if m["role"] == "assistant"]
        self.assertEqual(len(steps), 2)
        for number, step in enumerate(steps, 1):
            self.assertEqual([b["type"] for b in step],
                             ["thinking", "text", "tool_use", "redacted_thinking", "tool_use"])
            self.assertEqual(step[0], {"type": "thinking", "thinking": f"Plan {number}.",
                                       "signature": f"SIGN-{number}"})
            self.assertEqual(step[3], {"type": "redacted_thinking", "data": f"HIDDEN-{number}"})
        # The saved session goes on with them.
        server.steps = 3
        self.turn("--resume", session)
        self.assertIn("SIGN-2", json.dumps(server.requests[3]))
        # Another model never sees them, and neither does a changed conversation.
        server.steps = len(server.requests)
        self.turn("--resume", session, "--model", "another")
        self.assertEqual(server.requests[server.steps]["model"], "another")
        self.assertNotIn("SIGN-", json.dumps(server.requests[server.steps]))

    def test_an_edited_conversation_leaves_the_later_thinking_out(self) -> None:
        server = self.provider("anthropic_messages", 2)
        session = self.turn()
        with sqlite3.connect(self.home / "state.db") as db:
            first = db.execute("SELECT min(id) FROM messages WHERE role = 'tool'").fetchone()[0]
            db.execute("UPDATE messages SET content = 'shortened' WHERE id = ?", (first,))
        server.steps = 3
        self.turn("--resume", session)
        again = json.dumps(server.requests[3])
        self.assertIn("SIGN-1", again)
        self.assertNotIn("SIGN-2", again)

    def test_responses_gets_its_encrypted_items_back(self) -> None:
        server = self.provider("codex_responses", 2)
        session = self.turn()
        items = server.requests[2]["input"]
        kinds = [item.get("type", "message") for item in items]
        step = ["reasoning", "function_call", "function_call_output"]
        self.assertEqual(kinds, ["message", *step, *step])
        self.assertEqual(items[1], {"type": "reasoning", "summary": [], "encrypted_content": "SEALED-1"})
        with sqlite3.connect(self.home / "state.db") as db:
            used = db.execute("SELECT input_tokens, cache_read_tokens, output_tokens FROM sessions")
            self.assertEqual(used.fetchall(), [(120, 180, 21)])
        server.steps = 3
        self.turn("--resume", session)
        self.assertIn("SEALED-2", json.dumps(server.requests[3]))

    def test_a_refusal_costs_the_thinking_and_not_the_turn(self) -> None:
        for mode, mark in (("anthropic_messages", "SIGN-"), ("codex_responses", "SEALED-")):
            server = self.provider(mode, 3, refuse=1)
            self.turn()
            self.assertEqual(server.refused, 1)
            self.assertNotIn(mark, json.dumps(server.requests[1]))
            self.assertIn(f"{mark}2", json.dumps(server.requests[2]))
            # A server that always refuses is not asked again and again.
            server = self.provider(mode, 5, refuse=99)
            self.turn()
            self.assertEqual(server.refused, 2)


if __name__ == "__main__":
    unittest.main()
