import json
import os
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen


ROOT = Path(__file__).resolve().parent.parent
BINARY = ROOT / "target" / "debug" / ("hsr.exe" if os.name == "nt" else "hsr")


def _free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def _http_json(url: str, method: str = "GET", key: str | None = None, payload: dict | None = None):
    headers = {}
    data = None
    if key is not None:
        headers["Authorization"] = f"Bearer {key}"
    if payload is not None:
        headers["Content-Type"] = "application/json"
        data = json.dumps(payload).encode("utf-8")
    req = Request(url, data=data, headers=headers, method=method)
    try:
        with urlopen(req, timeout=15) as resp:
            return resp.status, json.loads(resp.read().decode("utf-8"))
    except HTTPError as exc:
        body = exc.read().decode("utf-8", errors="replace")
        try:
            return exc.code, json.loads(body)
        except Exception:
            return exc.code, body


class GatewayCliTest(unittest.TestCase):
    def setUp(self):
        self.tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmpdir.cleanup)
        self.workdir = Path(self.tmpdir.name)
        (self.workdir / "fixture.txt").write_text("fixture content\n", encoding="utf-8")
        self.profile = self.workdir / "profile"
        self.profile.mkdir()

        self.model_proc = subprocess.Popen(
            [sys.executable, str(ROOT / "compat" / "model_server.py"), "--scenario", "tool"],
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(self._stop_proc, self.model_proc)
        self.model_addr = self.model_proc.stdout.readline().strip()
        self.assertTrue(self.model_addr.startswith("http://"), f"unexpected model addr: {self.model_addr!r}")

    def _stop_proc(self, proc: subprocess.Popen):
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)
        for stream in (proc.stdout, proc.stderr):
            if stream is not None:
                stream.close()

    def test_hsr_gateway_run_serves_runs_api_and_sse_stream(self):
        gw_port = _free_port()
        api_key = "compat-gateway-secret-0123456789"
        config = {
            "model": {
                "provider": "custom",
                "base_url": f"{self.model_addr}/v1",
                "default": "fixture",
                "api_key": "test-model-key",
            },
            "approvals": {"mode": "off"},
            "agent": {"image_input_mode": "text"},
            "platforms": {
                "api_server": {
                    "enabled": True,
                    "extra": {
                        "host": "127.0.0.1",
                        "port": gw_port,
                        "key": api_key,
                    },
                }
            },
        }
        (self.profile / "config.yaml").write_text(json.dumps(config), encoding="utf-8")

        env = os.environ.copy()
        env["HERMES_HOME"] = str(self.profile)
        gw_proc = subprocess.Popen(
            [str(BINARY), "gateway", "run"],
            cwd=str(self.workdir),
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        self.addCleanup(self._stop_proc, gw_proc)

        base_url = f"http://127.0.0.1:{gw_port}"
        deadline = time.monotonic() + 10.0
        ready = False
        while time.monotonic() < deadline:
            if gw_proc.poll() is not None:
                err = gw_proc.stderr.read() if gw_proc.stderr else ""
                self.fail(f"hsr gateway run exited early ({gw_proc.returncode}): {err}")
            try:
                status, body = _http_json(f"{base_url}/health")
                if status == 200 and body.get("status") == "ok":
                    ready = True
                    break
            except Exception:
                time.sleep(0.1)
        self.assertTrue(ready, "gateway /health did not become ready in time")

        # Auth check
        status, _ = _http_json(f"{base_url}/v1/runs", method="POST", payload={"input": "Read fixture.txt"})
        self.assertEqual(status, 401)

        # Start run
        status, run = _http_json(
            f"{base_url}/v1/runs",
            method="POST",
            key=api_key,
            payload={"input": "Read fixture.txt", "session_id": "compat-sess-1"},
        )
        self.assertEqual(status, 200, f"unexpected run create: {run}")
        run_id = run["run_id"]
        self.assertTrue(run_id)

        # Stream SSE events until close
        req = Request(
            f"{base_url}/v1/runs/{run_id}/events",
            headers={"Authorization": f"Bearer {api_key}"},
            method="GET",
        )
        events = []
        with urlopen(req, timeout=20) as resp:
            self.assertEqual(resp.status, 200)
            for raw_line in resp:
                line = raw_line.decode("utf-8", errors="replace").strip()
                if line.startswith("data:"):
                    events.append(json.loads(line[5:].strip()))

        event_names = [e.get("event") for e in events]
        self.assertIn("tool.started", event_names, f"events={events}")
        self.assertIn("tool.completed", event_names, f"events={events}")
        self.assertIn("run.completed", event_names, f"events={events}")

        # Verify final run snapshot
        status, final = _http_json(f"{base_url}/v1/runs/{run_id}", key=api_key)
        self.assertEqual(status, 200)
        self.assertEqual(final["status"], "completed")
        self.assertTrue(final["output"])

    def _start_gateway(self, model_url: str, port: int, key: str, origins: list[str]):
        config = {
            "model": {"provider": "custom", "base_url": f"{model_url}/v1", "default": "fixture",
                      "api_key": "test-model-key"},
            "agent": {"api_max_retries": 1},
            "display": {"streaming": False},
            "platforms": {"api_server": {"enabled": True, "extra": {
                "host": "127.0.0.1", "port": port, "key": key, "cors_origins": origins}}},
        }
        (self.profile / "config.yaml").write_text(json.dumps(config), encoding="utf-8")
        env = os.environ.copy()
        env["HERMES_HOME"] = str(self.profile)
        proc = subprocess.Popen([str(BINARY), "gateway", "run"], cwd=str(self.workdir), env=env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(self._stop_proc, proc)
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            try:
                if _http_json(f"http://127.0.0.1:{port}/health")[0] == 200:
                    return proc
            except OSError:
                time.sleep(0.1)
        self.fail("hsr gateway run did not become ready")

    def _run(self, base: str, key: str, text: str):
        status, run = _http_json(f"{base}/v1/runs", "POST", key, {"input": text, "session_id": "s/../1"})
        self.assertEqual(status, 200, run)
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline:
            final = _http_json(f"{base}/v1/runs/{run['run_id']}", key=key)[1]
            if final["status"] in ("completed", "failed", "cancelled", "interrupted"):
                return final
            time.sleep(0.05)
        self.fail("the run did not end")

    def test_a_turn_the_provider_failed_is_kept_unless_the_provider_rejected_it(self):
        requests, replies = [], []

        class Model(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                requests.append(body["messages"])
                status, message = replies.pop(0)
                finish = "tool_calls" if message.get("tool_calls") else "stop"
                data = json.dumps({"choices": [{"message": message, "finish_reason": finish}],
                                   "usage": {"prompt_tokens": 1, "completion_tokens": 1}}).encode()
                self.send_response(status)
                self.send_header("content-type", "application/json")
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        self.addCleanup(model.server_close)
        self.addCleanup(model.shutdown)
        key, port = "compat-gateway-secret-0123456789", _free_port()
        base = f"http://127.0.0.1:{port}"
        model_url = f"http://127.0.0.1:{model.server_port}"
        gateway = self._start_gateway(model_url, port, key, [])
        call = {"role": "assistant", "content": None, "tool_calls": [{
            "id": "c1", "type": "function",
            "function": {"name": "read_file", "arguments": '{"path": "fixture.txt"}'}}]}
        done = {"role": "assistant", "content": "done"}

        # The tool ran, then the provider failed: the next turn still sees the steps.
        replies[:] = [(200, call), (403, {})]
        self.assertEqual(self._run(base, key, "first")["status"], "failed")
        replies[:] = [(200, done)]
        self.assertEqual(self._run(base, key, "second")["status"], "completed")
        self.assertEqual([m["role"] for m in requests[-1]],
                         ["system", "user", "assistant", "tool", "assistant", "user"])
        self.assertEqual(requests[-1][1]["content"], "first")

        # A request rejected as invalid would be rejected again, so it is not replayed.
        replies[:] = [(400, {})]
        self.assertEqual(self._run(base, key, "rejected")["status"], "failed")
        # Nor does the history depend on the process that wrote it.
        self._stop_proc(gateway)
        self._start_gateway(model_url, port, key, [])
        replies[:] = [(200, done)]
        self.assertEqual(self._run(base, key, "third")["status"], "completed")
        self.assertEqual([m["content"] for m in requests[-1] if m["role"] == "user"],
                         ["first", "second", "third"])

    def test_answers_to_an_unfinished_request_carry_cors_headers(self):
        key, port = "compat-gateway-secret-0123456789", _free_port()
        self._start_gateway(self.model_addr, port, key, ["https://app.example"])

        def send(head: bytes) -> str:
            with socket.create_connection(("127.0.0.1", port), timeout=15) as conn:
                conn.sendall(head)
                reply = b""
                while chunk := conn.recv(4096):
                    reply += chunk
                return reply.decode()

        start = b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: %s\r\n"
        allowed, other = start % b"https://app.example", start % b"https://evil.example"
        header = "Access-Control-Allow-Origin: https://app.example"
        timed_out = send(allowed)
        self.assertTrue(timed_out.startswith("HTTP/1.1 408"), timed_out)
        self.assertIn(header, timed_out)
        too_large = send(allowed + b"X: " + b"a" * 70_000)
        self.assertTrue(too_large.startswith("HTTP/1.1 431"), too_large)
        self.assertIn(header, too_large)
        refused = send(other + b"X: " + b"a" * 70_000)
        self.assertTrue(refused.startswith("HTTP/1.1 431"), refused)
        self.assertNotIn("Access-Control-Allow-Origin", refused)


if __name__ == "__main__":
    unittest.main()
