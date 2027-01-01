"""News for the user during long work, and the tokens a session has used."""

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
REMINDER = "has not had a word from you"


class Provider(http.server.ThreadingHTTPServer):
    """Reads a file in each step; `says` are the steps in which it also writes some text."""

    def __init__(self, steps: int, says: set[int]):
        super().__init__(("127.0.0.1", 0), Handler)
        self.steps, self.says = steps, says
        self.requests: list[dict] = []
        self.field, self.refuses, self.refused = "reasoning_content", False, 0


class Handler(http.server.BaseHTTPRequestHandler):
    server: Provider

    def log_message(self, *_args) -> None:
        pass

    def do_GET(self) -> None:
        self.send_error(404)

    def do_POST(self) -> None:
        server = self.server
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if server.refuses and any(server.field in m for m in request["messages"]):
            server.refused += 1
            data = b'{"error": {"message": "messages.2.reasoning_content: unknown field"}}'
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
            return
        server.requests.append(request)
        step = len(server.requests)
        delta = {"role": "assistant", "content": "Half is done." if step in server.says else "",
                 server.field: f"Thought {step}."}
        if step <= server.steps:
            call = {"name": "read_file", "arguments": json.dumps({"path": f"{step}.txt"})}
            delta["tool_calls"] = [
                {"index": 0, "id": f"call_{step}", "type": "function", "function": call}]
        else:
            delta["content"] = "ALL DONE"
        finish = "tool_calls" if step <= server.steps else "stop"
        events = [
            {"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]},
            {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 7,
                                      "prompt_tokens_details": {"cached_tokens": 60}}},
        ]
        data = "".join(f"data: {json.dumps(event)}\n\n" for event in events) + "data: [DONE]\n\n"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(data.encode())))
        self.end_headers()
        self.wfile.write(data.encode())


@unittest.skipUnless(HSR.exists(), "build hsr first")
class ProgressTest(unittest.TestCase):
    def run_turn(self, steps: int, says: set[int] = frozenset(), config: str = "",
                 model: str = "fixture", field: str = "reasoning_content",
                 refuses: bool = False) -> Provider:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = pathlib.Path(folder.name)
        self.home = root / "home"
        self.home.mkdir()
        (self.home / "config.yaml").write_text(config, encoding="utf-8")
        (root / "work").mkdir()
        for step in range(1, steps + 1):
            (root / "work" / f"{step}.txt").write_text(f"text {step}", encoding="utf-8")
        server = Provider(steps, set(says))
        server.field, server.refuses = field, refuses
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        run = subprocess.run(
            [HSR, "chat", "--oneshot", "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
             "--model", model, "--save-session", "--events-json", "-q", "Read the files"],
            cwd=root / "work", capture_output=True, text=True, encoding="utf-8", timeout=60,
            env={**os.environ, "HERMES_HOME": str(self.home), "HERMES_API_KEY": "synthetic"},
        )
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        self.assertIn("ALL DONE", run.stdout)
        self.output = run.stdout
        return server

    def reminded(self, server: Provider) -> list[int]:
        """The steps whose results carry the reminder."""
        results = [m for m in server.requests[-1]["messages"] if m["role"] == "tool"]
        return [at for at, m in enumerate(results, 1) if REMINDER in m["content"]]

    def test_a_silent_agent_is_reminded_of_the_user(self) -> None:
        self.assertEqual(self.reminded(self.run_turn(25)), [10, 20])

    def test_an_agent_that_gives_news_is_left_alone(self) -> None:
        self.assertEqual(self.reminded(self.run_turn(25, says={8, 16, 24})), [])

    def test_the_reminder_can_be_turned_off(self) -> None:
        server = self.run_turn(12, config="agent:\n  stall_guards: false\n")
        self.assertEqual(self.reminded(server), [])

    def test_the_prompt_asks_for_news(self) -> None:
        prompt = self.run_turn(1).requests[0]["messages"][0]["content"]
        self.assertIn("# Keeping the user informed", prompt)
        self.assertNotIn("no narrating tool calls", prompt)

    def test_a_model_that_needs_its_reasoning_gets_it_back(self) -> None:
        server = self.run_turn(3, model="deepseek-test")
        steps = [m for m in server.requests[-1]["messages"] if m["role"] == "assistant"]
        self.assertEqual([m["reasoning_content"] for m in steps],
                         ["Thought 1.", "Thought 2.", "Thought 3."])
        with sqlite3.connect(self.home / "state.db") as db:
            (session,), *_ = db.execute("SELECT id FROM sessions").fetchall()
        # It is still there when the saved session goes on.
        before = len(server.requests)
        server.steps = before
        run = subprocess.run(
            [HSR, "chat", "--oneshot", "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
             "--model", "deepseek-test", "--resume", session, "-q", "And now?"],
            cwd=self.home, capture_output=True, text=True, encoding="utf-8", timeout=60,
            env={**os.environ, "HERMES_HOME": str(self.home), "HERMES_API_KEY": "synthetic"},
        )
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        steps = [m for m in server.requests[before]["messages"] if m.get("tool_calls")]
        self.assertEqual([m["reasoning_content"] for m in steps],
                         ["Thought 1.", "Thought 2.", "Thought 3."])

    def test_any_model_gets_its_reasoning_in_the_field_it_came_in(self) -> None:
        for field in ("reasoning_content", "reasoning"):
            server = self.run_turn(3, field=field)
            steps = [m for m in server.requests[-1]["messages"] if m["role"] == "assistant"]
            self.assertEqual([m[field] for m in steps], ["Thought 1.", "Thought 2.", "Thought 3."])

    def test_a_server_that_refuses_the_reasoning_gets_none(self) -> None:
        server = self.run_turn(3, refuses=True)
        self.assertEqual(server.refused, 1)
        self.assertNotIn("Thought", json.dumps(server.requests))

    def test_the_tokens_of_a_session_are_saved(self) -> None:
        self.run_turn(3)
        self.assertIn('"cached_tokens":240', self.output.replace(" ", ""))
        with sqlite3.connect(self.home / "state.db") as db:
            used = db.execute("SELECT input_tokens, cache_read_tokens, output_tokens,"
                              " api_call_count FROM sessions").fetchall()
        self.assertEqual(used, [(160, 240, 28, 4)])


if __name__ == "__main__":
    unittest.main()
