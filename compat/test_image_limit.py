"""Pictures on the way to the model: how many, how large, and in which format."""

from __future__ import annotations

import base64
import http.server
import json
import os
import pathlib
import socket
import struct
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.request
import zlib

ROOT = pathlib.Path(__file__).resolve().parent.parent
HSR = ROOT / "target/debug" / ("hsr.exe" if os.name == "nt" else "hsr")
LIMIT = 6
KEY = "compat-gateway-secret-0123456789"


def png(shade: int, width: int = 64, height: int = 64) -> bytes:
    def chunk(kind: bytes, data: bytes) -> bytes:
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

    rows = (b"\0" + bytes([shade, 50, 90]) * width) * height
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))


def data_url(shade: int) -> str:
    return "data:image/png;base64," + base64.b64encode(png(shade)).decode()


def size(url: str) -> tuple[int, int]:
    """Of a PNG in a data URL."""
    assert url.startswith("data:image/png;base64,"), url[:40]
    return struct.unpack(">II", base64.b64decode(url.split(",", 1)[1])[16:24])


class Provider(http.server.ThreadingHTTPServer):
    """Opens `steps` pictures one after another, then answers."""

    def __init__(self, steps: int):
        super().__init__(("127.0.0.1", 0), Handler)
        self.steps = steps
        self.refused: list[int] = []
        # The pictures of each accepted request.
        self.accepted: list[list[str]] = []
        # Their messages as JSON.
        self.texts: list[str] = []
        # Larger requests are answered with 413 and a web page, as a proxy does.
        self.max_bytes: int | None = None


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
        raw = self.rfile.read(int(self.headers["Content-Length"]))
        body = json.loads(raw)
        messages = body["messages"]
        pictures = [part["image_url"]["url"] for message in messages
                    if isinstance(message["content"], list)
                    for part in message["content"] if part["type"] == "image_url"]
        if server.max_bytes and len(raw) > server.max_bytes:
            server.refused.append(len(pictures))
            self.reply(413, "text/html", "<html>413 Request Entity Too Large</html>")
            return
        if len(pictures) > LIMIT:
            server.refused.append(len(pictures))
            self.reply(400, "application/json", json.dumps({
                "message": f"Provider returned error: Too many images: at most {LIMIT} per request.",
                "type": "invalid_request_error", "param": None,
                "code": "provider_request_rejected",
            }))
            return
        server.accepted.append(pictures)
        server.texts.append(json.dumps(messages))
        step = sum(message["role"] == "tool" for message in messages)
        if step < server.steps:
            delta, finish = {"tool_calls": [{
                "index": 0, "id": f"call_{step}", "type": "function", "function": {
                    "name": "vision_analyze",
                    "arguments": json.dumps({"image_url": f"{step}.png", "question": "What?"}),
                }}]}, "tool_calls"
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


@unittest.skipUnless(HSR.exists(), "build hsr first")
class ImageLimitTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = pathlib.Path(folder.name)
        self.home, self.work = self.root / "home", self.root / "work"
        self.home.mkdir()
        self.work.mkdir()

    def provider(self, steps: int) -> Provider:
        for step in range(steps):
            (self.work / f"{step}.png").write_bytes(png(step))
        server = Provider(steps)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        return server

    def look(self, server: Provider) -> None:
        run = subprocess.run(
            [HSR, "chat", "--oneshot", "--base-url", f"http://127.0.0.1:{server.server_port}/v1",
             "--model", "fixture", "-q", "Look at all of them"],
            cwd=self.work, capture_output=True, text=True, encoding="utf-8", timeout=120,
            env={**os.environ, "HERMES_HOME": str(self.home), "HERMES_API_KEY": "synthetic"},
        )
        self.assertEqual(run.returncode, 0, run.stderr[-600:])
        self.assertIn("ALL DONE", run.stdout)

    def gateway(self, server: Provider):
        """A gateway in front of `server`: a function that sends it messages."""
        with socket.socket() as free:
            free.bind(("127.0.0.1", 0))
            port = free.getsockname()[1]
        (self.home / "config.yaml").write_text(json.dumps({
            "model": {"provider": "custom", "default": "fixture", "api_key": "synthetic",
                      "base_url": f"http://127.0.0.1:{server.server_port}/v1"},
            "platforms": {"api_server": {"enabled": True, "extra": {
                "host": "127.0.0.1", "port": port, "key": KEY}}},
        }), encoding="utf-8")
        process = subprocess.Popen(
            [HSR, "gateway", "run"], cwd=self.work,
            env={**os.environ, "HERMES_HOME": str(self.home)},
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        self.addCleanup(process.wait, 10)
        self.addCleanup(process.kill)
        base = f"http://127.0.0.1:{port}"
        deadline = time.monotonic() + 20
        while True:
            try:
                urllib.request.urlopen(f"{base}/health", timeout=5).close()
                break
            except OSError:
                self.assertLess(time.monotonic(), deadline, "the gateway did not start")
                time.sleep(0.1)

        def ask(messages: list[dict]) -> str:
            request = urllib.request.Request(
                f"{base}/v1/chat/completions",
                json.dumps({"model": "fixture", "messages": messages}).encode(),
                {"Authorization": f"Bearer {KEY}", "Content-Type": "application/json"},
            )
            with urllib.request.urlopen(request, timeout=60) as response:
                return json.load(response)["choices"][0]["message"]["content"]

        return ask

    @staticmethod
    def message(text: str, *shades: int) -> dict:
        return {"role": "user", "content": [{"type": "text", "text": text}] + [
            {"type": "image_url", "image_url": {"url": data_url(shade)}} for shade in shades]}

    def test_a_turn_that_opens_many_pictures_is_refused_once(self) -> None:
        server = self.provider(steps=16)
        self.look(server)
        # The limit is known after the first refusal, and the picture just opened is always there.
        self.assertEqual(server.refused, [LIMIT + 1])
        newest = [pictures[-1] for pictures in server.accepted[1:]]
        self.assertEqual(newest, [data_url(step) for step in range(16)])

    def test_the_oldest_pictures_of_the_person_go_first(self) -> None:
        server = self.provider(steps=0)
        ask = self.gateway(server)
        answer = {"role": "assistant", "content": "I see."}
        messages = [self.message("First", 1, 2, 3, 4), answer, self.message("Second", 5, 6, 7, 8)]
        self.assertEqual(ask(messages), "ALL DONE")
        self.assertEqual(server.refused, [8])
        self.assertEqual(server.accepted, [[data_url(shade) for shade in (5, 6, 7, 8)]])
        # The next question is sent without another refusal.
        self.assertEqual(ask([*messages, answer, self.message("Third", 9)]), "ALL DONE")
        self.assertEqual(server.refused, [8])
        self.assertEqual(server.accepted[-1], [data_url(shade) for shade in (7, 8, 9)])

    def test_large_pictures_are_made_smaller_and_bmp_is_converted(self) -> None:
        server = self.provider(steps=2)
        (self.work / "0.png").write_bytes(png(1, 3000, 1500))
        # Two pixels side by side, 24 bits each.
        row = b"\x10\x20\x30\x40\x50\x60\0\0"
        (self.work / "1.png").write_bytes(
            b"BM" + struct.pack("<IHHI", 54 + len(row), 0, 0, 54)
            + struct.pack("<IiiHHIIiiII", 40, 2, 1, 1, 24, 0, len(row), 0, 0, 0, 0) + row)
        self.look(server)
        self.assertEqual([size(url) for url in server.accepted[-1]], [(2000, 1000), (2, 1)])
        self.assertIn("Multiply coordinates by 1.50 to get those of the original file",
                      server.texts[-1])
        # Each picture is named.
        self.assertIn("0.png: What?", server.texts[-1])
        self.assertIn("1.png: What?", server.texts[-1])

    def test_the_size_limit_is_a_setting(self) -> None:
        for side, expected in ((500, (500, 250)), (0, (3000, 1500))):
            server = self.provider(steps=1)
            (self.work / "0.png").write_bytes(png(1, 3000, 1500))
            (self.home / "config.yaml").write_text(f"vision:\n  max_side: {side}\n")
            self.look(server)
            self.assertEqual([size(url) for url in server.accepted[-1]], [expected])

    def test_a_request_that_is_too_heavy_loses_old_pictures(self) -> None:
        server = self.provider(steps=4)
        for step in range(4):
            noise = os.urandom(300 * 300 * 3)
            rows = b"".join(b"\0" + noise[i:i + 900] for i in range(0, len(noise), 900))
            plain = png(0, 300, 300)
            start = plain.index(b"IDAT") - 4
            data = zlib.compress(rows)
            (self.work / f"{step}.png").write_bytes(
                plain[:start] + struct.pack(">I", len(data)) + b"IDAT" + data
                + struct.pack(">I", zlib.crc32(b"IDAT" + data)) + plain[-12:])
        server.max_bytes = 1_000_000
        self.look(server)
        self.assertEqual(server.refused, [3])
        newest = (self.work / "3.png").read_bytes()
        self.assertTrue(server.accepted[-1][-1].endswith(base64.b64encode(newest).decode()))


if __name__ == "__main__":
    unittest.main()
