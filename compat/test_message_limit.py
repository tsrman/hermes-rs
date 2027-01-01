"""A provider that limits the number of messages in a request, whatever they weigh."""

from __future__ import annotations

import http.server
import json
import os
import pathlib
import subprocess
import tempfile
import threading
import unittest

ROOT = pathlib.Path(__file__).resolve().parent.parent
HSR = ROOT / "target/debug" / ("hsr.exe" if os.name == "nt" else "hsr")
LIMIT = 256
REQUEST = "Read all of the files"
SUMMARY = "\n\n".join(
    f"## {heading}\nFiles were read."
    for heading in (
        "Historical Task Snapshot", "Goal", "Constraints & Preferences", "Completed Actions",
        "Active State", "Historical In-Progress State", "Blocked", "Key Decisions",
        "Resolved Questions", "Historical Pending User Asks", "Relevant Files",
        "Historical Remaining Work", "Critical Context",
    )
)


class Provider(http.server.ThreadingHTTPServer):
    """Asks for `calls` files in each of `steps` steps, then answers."""

    def __init__(self, steps: int, calls: int, limited: bool = True):
        super().__init__(("127.0.0.1", 0), Handler)
        self.steps, self.calls, self.limited = steps, calls, limited
        self.step = 0
        self.refused: list[int] = []
        self.accepted: list[int] = []
        self.problems: list[str] = []


class Handler(http.server.BaseHTTPRequestHandler):
    server: Provider

    def log_message(self, *_args) -> None:
        pass

    def do_GET(self) -> None:
        self.send_error(404)

    def reply(self, status: int, kind: str, body: str) -> None:
        data = body.encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self) -> None:
        server = self.server
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        messages = body["messages"]
        if server.limited and len(messages) > LIMIT:
            server.refused.append(len(messages))
            self.reply(400, "application/json", json.dumps({
                "message": f"prompt is too long: {len(messages)} messages > {LIMIT} maximum. "
                "Compact the conversation and retry.",
                "type": "invalid_request_error", "param": None, "code": "context_length_exceeded",
            }))
            return
        if not body.get("tools"):
            delta, finish = {"content": SUMMARY}, "stop"
        else:
            server.accepted.append(len(messages))
            self.check(messages)
            if server.step < server.steps:
                server.step += 1
                delta, finish = {"tool_calls": [
                    {"index": i, "id": f"call_{server.step}_{i}", "type": "function", "function": {
                        "name": "read_file",
                        "arguments": json.dumps({"path": f"{server.step}_{i}.txt"}),
                    }} for i in range(server.calls)
                ]}, "tool_calls"
            else:
                delta, finish = {"content": "ALL DONE"}, "stop"
        choice = {"index": 0, "finish_reason": finish}
        if body.get("stream"):
            choice["delta"] = {"role": "assistant", **delta}
            event = json.dumps({"id": "x", "choices": [choice]})
            self.reply(200, "text/event-stream", f"data: {event}\n\ndata: [DONE]\n\n")
        else:
            choice["message"] = {"role": "assistant", **delta}
            self.reply(200, "application/json", json.dumps({"id": "x", "choices": [choice]}))

    def check(self, messages: list[dict]) -> None:
        """What a strict provider checks, and what the model needs to go on."""
        asked: set[str] = set()
        for message in messages:
            if message["role"] == "tool":
                if message["tool_call_id"] not in asked:
                    self.server.problems.append(f"no call for {message['tool_call_id']}")
                asked.discard(message["tool_call_id"])
            elif asked:
                self.server.problems.append(f"no results for {sorted(asked)}")
                asked = set()
            asked |= {call["id"] for call in message.get("tool_calls") or []}
        if not any(REQUEST in str(m["content"]) for m in messages if m["role"] != "system"):
            self.server.problems.append("the request of the person is gone")


@unittest.skipUnless(HSR.exists(), "build hsr first")
class MessageLimitTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = pathlib.Path(folder.name)
        (self.root / "work").mkdir()
        (self.root / "home").mkdir()

    def provider(self, steps: int, calls: int, size: int, limited: bool = True) -> Provider:
        for step in range(1, steps + 1):
            for call in range(calls):
                text = f"{step} {call} " + "x " * (size // 2)
                (self.root / "work" / f"{step}_{call}.txt").write_text(text, encoding="utf-8")
        server = Provider(steps, calls, limited)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server

    def chat(self, server: Provider, prompt: str, *options: str) -> subprocess.CompletedProcess:
        environment = {**os.environ, "HERMES_HOME": str(self.root / "home"),
                       "HERMES_API_KEY": "synthetic"}
        return subprocess.run(
            [HSR, "chat", "--oneshot", "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
             "--model", "fixture", *options, "-q", prompt],
            cwd=self.root / "work", env=environment, capture_output=True, text=True,
            encoding="utf-8", timeout=120,
        )

    def finished(self, server: Provider, run: subprocess.CompletedProcess) -> None:
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        self.assertIn("ALL DONE", run.stdout)
        self.assertEqual(server.problems, [])
        self.assertLessEqual(max(server.accepted), LIMIT)

    def test_a_long_turn_of_short_messages_ends(self) -> None:
        server = self.provider(steps=80, calls=10, size=10)
        self.finished(server, self.chat(server, REQUEST))
        # The limit is known after the first refusal.
        self.assertEqual(len(server.refused), 1, server.refused)

    def test_a_long_turn_of_long_messages_ends(self) -> None:
        server = self.provider(steps=80, calls=10, size=4000)
        self.finished(server, self.chat(server, REQUEST))
        self.assertEqual(len(server.refused), 1, server.refused)

    def test_a_step_of_many_calls_keeps_its_results(self) -> None:
        server = self.provider(steps=6, calls=150, size=10)
        self.finished(server, self.chat(server, REQUEST))
        self.assertEqual(len(server.refused), 1, server.refused)

    def test_a_saved_conversation_goes_on(self) -> None:
        server = self.provider(steps=40, calls=10, size=10, limited=False)
        run = self.chat(server, REQUEST, "--save-session")
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        server.limited, server.accepted, server.problems = True, [], []
        self.finished(server, self.chat(server, f"{REQUEST} again", "--continue"))
        self.assertEqual(len(server.refused), 1, server.refused)
        # Half of the limit is free for the next steps.
        self.assertLessEqual(max(server.accepted), LIMIT // 2 + 8)
        # The shorter conversation is saved.
        server.refused.clear()
        self.finished(server, self.chat(server, f"{REQUEST} once more", "--continue"))
        self.assertEqual(server.refused, [])


if __name__ == "__main__":
    unittest.main()
