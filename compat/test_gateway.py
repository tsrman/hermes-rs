import json
import os
import socket
import sqlite3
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

from model_server import SUMMARY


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
        started_ev = next(e for e in events if e.get("event") == "tool.started")
        completed_ev = next(e for e in events if e.get("event") == "tool.completed")
        self.assertTrue(
            isinstance(started_ev.get("preview"), str) and started_ev["preview"],
            f"tool.started must carry non-empty preview: {started_ev}",
        )
        self.assertIsInstance(completed_ev.get("duration"), (int, float))
        self.assertGreaterEqual(completed_ev["duration"], 0.0)
        self.assertIs(completed_ev.get("is_error"), False)
        self.assertIsInstance(completed_ev.get("preview"), str)

        # Verify final run snapshot
        status, final = _http_json(f"{base_url}/v1/runs/{run_id}", key=api_key)
        self.assertEqual(status, 200)
        self.assertEqual(final["status"], "completed")
        self.assertTrue(final["output"])

    def _start_gateway(self, model_url: str, port: int, key: str, origins: list[str],
                       extra: dict | None = None):
        config = {
            "model": {"provider": "custom", "base_url": f"{model_url}/v1", "default": "fixture",
                      "api_key": "test-model-key"},
            "agent": {"api_max_retries": 1},
            "display": {"streaming": False},
            "platforms": {"api_server": {"enabled": True, "extra": {
                "host": "127.0.0.1", "port": port, "key": key, "cors_origins": origins}}},
            **(extra or {}),
        }
        config["model"]["base_url"] = f"{model_url}/v1"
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

    def _streaming_gateway(self, script, extra=None):
        """A gateway whose model answers with what `script(request, chunk, event)` streams."""
        requests = []
        offered = self.offered = []

        class Model(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["content-length"])))
                requests.append(body["messages"])
                offered.append([tool["function"]["name"] for tool in body.get("tools", [])])
                self.send_response(200)
                self.send_header("content-type", "text/event-stream")
                self.end_headers()

                def event(value):
                    data = value if isinstance(value, str) else json.dumps(value)
                    self.wfile.write(f"data: {data}\n\n".encode())
                    self.wfile.flush()

                def chunk(delta, finish=None):
                    event({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})

                try:
                    script(body["messages"], chunk, event)
                except OSError:
                    disconnected.set()

        disconnected = threading.Event()
        model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        threading.Thread(target=model.serve_forever, daemon=True).start()
        self.addCleanup(model.server_close)
        self.addCleanup(model.shutdown)
        port = _free_port()
        self.key = "compat-gateway-secret-0123456789"
        self.model_url = f"http://127.0.0.1:{model.server_port}"
        self.gateway = self._start_gateway(self.model_url, port, self.key, [],
                            {"approvals": {"mode": "off"}, "display": {"streaming": True}, **(extra or {})})
        return f"http://127.0.0.1:{port}", requests, disconnected

    def _begin(self, base, text, session="s", history=None):
        body = {"input": text, "session_id": session}
        if history is not None:
            body["conversation_history"] = history
        status, run = _http_json(f"{base}/v1/runs", "POST", self.key, body)
        self.assertEqual(status, 200, run)
        return run["run_id"]

    def _end(self, base, run_id, seconds=20):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            final = _http_json(f"{base}/v1/runs/{run_id}", key=self.key)[1]
            if final["status"] in ("completed", "failed", "cancelled", "interrupted"):
                return final
            time.sleep(0.05)
        self.fail(f"the run did not end in {seconds} s: {final}")

    def _stop(self, base, run_id):
        self.assertEqual(_http_json(f"{base}/v1/runs/{run_id}/stop", "POST", self.key, {})[0], 200)
        final = self._end(base, run_id, 5)
        self.assertEqual(final["status"], "cancelled", final)
        return final

    def _wait(self, condition, what):
        deadline = time.monotonic() + 20
        while not condition():
            self.assertLess(time.monotonic(), deadline, what)
            time.sleep(0.05)

    @staticmethod
    def _done(chunk, event, text="done"):
        chunk({"content": text})
        chunk({}, "stop")
        event("[DONE]")

    @staticmethod
    def _calls(chunk, event, *calls):
        chunk({"tool_calls": [{"index": index, "id": f"c{index}", "function": {
            "name": name, "arguments": json.dumps(arguments)}} for index, (name, arguments) in enumerate(calls)]})
        chunk({}, "tool_calls")
        event("[DONE]")

    def test_stop_ends_a_streaming_reply_and_a_queued_run(self):
        streaming = threading.Event()

        def script(messages, chunk, event):
            if messages[-1]["content"] != "first":
                return self._done(chunk, event)
            chunk({"content": "partial answer"})
            streaming.set()
            for _ in range(300):
                time.sleep(0.1)
                chunk({"content": "."})

        base, requests, disconnected = self._streaming_gateway(script)
        first = self._begin(base, "first")
        self.assertTrue(streaming.wait(10))
        time.sleep(0.3)
        # A run of the same session that waits for the first one is stopped without it.
        self._stop(base, self._begin(base, "queued"))
        final = self._stop(base, first)
        self.assertTrue(final["output"].startswith("partial answer"), final)
        # The request is dropped, so that no more tokens are spent.
        self.assertTrue(disconnected.wait(5))
        self.assertEqual(self._end(base, self._begin(base, "second"))["status"], "completed")
        self.assertEqual([m["role"] for m in requests[-1]], ["system", "user", "assistant", "user"])
        self.assertTrue(requests[-1][2]["content"].startswith("partial answer"))

    def test_stop_before_the_first_word_of_a_reply(self):
        waiting = threading.Event()

        def script(messages, chunk, event):
            if messages[-1]["content"] == "first":
                waiting.set()
                time.sleep(8)
            self._done(chunk, event)

        base, requests, _ = self._streaming_gateway(script)
        first = self._begin(base, "first")
        self.assertTrue(waiting.wait(10))
        self._stop(base, first)
        self.assertEqual(self._end(base, self._begin(base, "second"))["status"], "completed")
        self.assertIn("interrupted", requests[-1][2]["content"])

    def _stop_during(self, calls, marker, ticking=True):
        """Stop a run while `calls` are made; whatever writes to `marker` must be gone afterwards."""
        def script(messages, chunk, event):
            if messages[-1]["content"] == "first":
                return self._calls(chunk, event, *calls)
            self._done(chunk, event)

        base, requests, _ = self._streaming_gateway(script)
        first = self._begin(base, "first")
        self._wait(marker.exists, "the tool did not start")
        self._stop(base, first)
        if ticking:
            time.sleep(0.3)
            size = marker.stat().st_size
            time.sleep(1)
            self.assertEqual(marker.stat().st_size, size, "the tool is still running")
        self.assertEqual(self._end(base, self._begin(base, "second"))["status"], "completed")
        # Every call of the stopped turn has a result, so the provider accepts the conversation.
        self.assertEqual([m["role"] for m in requests[-1]],
                         ["system", "user", "assistant"] + ["tool"] * len(calls) + ["assistant", "user"])
        return requests[-1]

    TICK = "while :; do echo x >> ticks; sleep 0.1; done"

    @unittest.skipUnless(os.name == "posix", "the command is for a POSIX shell")
    def test_stop_ends_a_command_with_its_children_and_skips_later_calls(self):
        messages = self._stop_during(
            [("terminal", {"command": f"({self.TICK}) & {self.TICK}"}),
             ("write_file", {"path": "late.txt", "content": "late"})], self.workdir / "ticks")
        self.assertIn("abandoned", messages[3]["content"])
        self.assertIn("skipped", messages[4]["content"])
        self.assertFalse((self.workdir / "late.txt").exists())

    @unittest.skipUnless(os.name == "posix", "the code starts a POSIX shell")
    def test_stop_ends_code_with_the_processes_it_started(self):
        self._stop_during([("execute_code", {
            "code": f"import subprocess\nsubprocess.run(['sh', '-c', {self.TICK!r}])"})], self.workdir / "ticks")

    @unittest.skipUnless(os.name == "posix", "the command is for a POSIX shell")
    def test_stop_ends_a_subagent_and_its_command(self):
        def script(messages, chunk, event):
            if messages[-1]["content"] == "first":
                return self._calls(chunk, event, ("delegate_task", {"tasks": [{"goal": "tick"}]}))
            if messages[-1]["content"] == "second":
                return self._done(chunk, event)
            self._calls(chunk, event, ("terminal", {"command": self.TICK}))

        base, _, _ = self._streaming_gateway(script)
        first = self._begin(base, "first")
        marker = self.workdir / "ticks"
        self._wait(marker.exists, "the subagent did not start")
        self._stop(base, first)
        time.sleep(0.3)
        size = marker.stat().st_size
        time.sleep(1)
        self.assertEqual(marker.stat().st_size, size, "the subagent is still running")
        self.assertEqual(self._end(base, self._begin(base, "second"))["status"], "completed")

    def test_a_skill_added_to_a_session_that_started_without_skills(self):
        shared = self.workdir / "shared"
        shared.mkdir()

        def script(messages, chunk, event):
            if messages[-1]["role"] == "user":
                return self._calls(chunk, event, ("skills_list", {}), ("skill_view", {"name": "first"}))
            self._done(chunk, event)

        config = {"display": {"streaming": True}, "skills": {"external_dirs": [str(shared)]},
                  "platform_toolsets": {"api_server": ["hermes-api-server"]}}
        base, requests, _ = self._streaming_gateway(script, config)

        def turn(base):
            final = self._end(base, self._begin(base, "list"))
            self.assertEqual(final["status"], "completed", final)
            # Not only the results: an unoffered tool that the model calls anyway answers too.
            for offered in self.offered[-2:]:
                self.assertTrue({"skills_list", "skill_view"} <= set(offered), offered)
            listed, viewed = (json.loads(m["content"]) for m in requests[-1][-2:])
            return [skill["name"] for skill in listed["skills"]], viewed["success"], requests[-1][0]["content"]

        names, viewed, prompt = turn(base)
        self.assertEqual((names, viewed), ([], False))
        self.assertNotIn("<available_skills>", prompt)
        skill = shared / "first"
        skill.mkdir()
        (skill / "SKILL.md").write_text("---\nname: first\ndescription: First\n---\nBody\n", encoding="utf-8")
        # The session keeps its prompt, so that the provider's cache still matches.
        self.assertEqual(turn(base), (["first"], True, prompt))

        # A restarted gateway reads the session, and its prompt, from the store.
        self._stop_proc(self.gateway)
        port = _free_port()
        self._start_gateway(self.model_url, port, self.key, [], config)
        names, viewed, _ = turn(f"http://127.0.0.1:{port}")
        self.assertEqual((names, viewed), (["first"], True))

    def test_clarify_answers_reach_the_model_as_typed(self):
        def script(messages, chunk, event):
            if messages[-1]["role"] == "user":
                return self._calls(chunk, event, ("clarify", {"questions": [{"question": "City?"}]}))
            self._done(chunk, event)

        base, requests, _ = self._streaming_gateway(
            script, {"platform_toolsets": {"api_server": ["hermes-api-server", "clarify"]}})
        for index, (answer, status, response) in enumerate((
                ("Rome", "answered", "Rome"), ("skip", "answered", "skip"), ("SKIP", "answered", "SKIP"),
                ("", "skipped", None), ("  ", "skipped", None))):
            run_id = self._begin(base, "ask", f"s{index}")
            run = f"{base}/v1/runs/{run_id}"
            self._wait(lambda: _http_json(run, key=self.key)[1]["status"] == "waiting_for_approval", "no question")
            # The first question of a run, as `clarify.request` names it.
            self.assertEqual(_http_json(f"{run}/clarify", "POST", self.key, {
                "request_id": "clarify_1_0", "execution_generation": 1, "answer": answer})[0], 200)
            self.assertEqual(self._end(base, run_id)["status"], "completed")
            result = json.loads(requests[-1][-1]["content"])
            self.assertEqual(result["outcome"], "submitted")
            self.assertEqual([(r["status"], r["user_response"]) for r in result["responses"]], [(status, response)])

    def _events(self, base, run_id):
        req = Request(f"{base}/v1/runs/{run_id}/events", headers={"Authorization": f"Bearer {self.key}"})
        with urlopen(req, timeout=30) as resp:
            return [json.loads(line[5:]) for line in resp if line.startswith(b"data:")]

    def test_run_events_stream_the_text_of_the_answer(self):
        def script(messages, chunk, event):
            if messages[-1]["role"] == "user":
                chunk({"content": "Let me look. "})
                self._calls(chunk, event, ("read_file", {"path": "fixture.txt"}))
                return
            for word in ("One ", "two ", "three."):
                chunk({"content": word})
                time.sleep(0.1)
            self._done(chunk, event, " End.")

        base, _, _ = self._streaming_gateway(script)
        run_id = self._begin(base, "Read it")
        events = self._events(base, run_id)
        names = [event["event"] for event in events]
        first_tool = names.index("tool.started")

        def text(part):
            return "".join(e["delta"] for e in part if e["event"] == "message.delta")

        self.assertEqual(text(events[:first_tool]), "Let me look. ")
        self.assertEqual(text(events[first_tool:]), "One two three. End.")
        self.assertGreater(names.count("message.delta"), 2, names)
        self.assertEqual(names[-1], "run.completed")
        self.assertEqual(events[-1]["output"], self._end(base, run_id)["output"])

    def test_images_reach_the_model_and_other_parts_are_refused(self):
        pixel = ("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk"
                 "+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
        base, requests, _ = self._streaming_gateway(
            lambda messages, chunk, event: self._done(chunk, event))
        ask = {"type": "text", "text": "What is it?"}
        image = {"type": "image_url", "image_url": {"url": pixel}}
        status, body = _http_json(f"{base}/v1/chat/completions", "POST", self.key, {
            "model": "fixture", "messages": [{"role": "user", "content": [ask, image]}]})
        self.assertEqual(status, 200, body)
        self.assertEqual(requests[-1][-1]["content"], [ask, image])
        # An earlier message keeps its image too, and the Responses form is read the same way.
        status, body = _http_json(f"{base}/v1/responses", "POST", self.key, {
            "model": "fixture", "input": [
                {"role": "user", "content": [ask, image]},
                {"role": "assistant", "content": "A dot."},
                {"role": "user", "content": [{"type": "input_text", "text": "And this?"},
                                             {"type": "input_image", "image_url": pixel}]}]})
        self.assertEqual(status, 200, body)
        asked = [m["content"] for m in requests[-1] if m["role"] == "user"]
        self.assertEqual(asked, [[ask, image], [{"type": "text", "text": "And this?"}, image]])
        # The saved conversation notes the image and does not hold its data.
        for path in self.profile.rglob("*.db*"):
            self.assertNotIn(pixel.split(",")[1].encode(), path.read_bytes(), path)
        sent = len(requests)
        for part in ({"type": "input_file", "file_id": "f"},
                     {"type": "image_url", "image_url": {"url": "file:///etc/passwd"}}):
            status, body = _http_json(f"{base}/v1/chat/completions", "POST", self.key, {
                "model": "fixture", "messages": [{"role": "user", "content": [ask, part]}]})
            self.assertEqual(status, 400, body)
        self.assertEqual(len(requests), sent)

    @unittest.skipUnless(os.environ.get("HSR_EMBEDDED_TESTS"), "needs hsr with embedded-python")
    def test_embedded_python_keeps_to_the_workspace_and_its_memory_limit(self):
        (self.profile / "secret.txt").write_text("other", encoding="utf-8")
        workspace = self.workdir / "files"
        workspace.mkdir()
        cells = [
            "import os\nfor p in ['/proc/GATEWAY/environ', '/proc/self/environ',"
            f" {str(self.profile / 'secret.txt')!r}]:\n"
            "    try:\n        open(p).read(); print('READ', p)\n"
            "    except PermissionError: print('refused')\n",
            "x = bytearray(1024 * 1024 * 1024)\nprint('allocated')",
            "print('alive', 6 * 7)",
        ]
        results = []

        def script(messages, chunk, event):
            if messages[-1]["role"] == "tool":
                results.append(messages[-1]["content"])
            if len(results) < len(cells):
                code = cells[len(results)].replace("GATEWAY", str(self.gateway.pid))
                self._calls(chunk, event, ("execute_code", {"code": code}))
            else:
                self._done(chunk, event)

        base, _, _ = self._streaming_gateway(script, {
            "code_execution": {"python_engine": "embedded", "max_memory_mb": 512},
            "terminal": {"cwd": str(workspace)}})
        self.assertEqual(self._end(base, self._begin(base, "go"), 90)["status"], "completed")
        self.assertEqual(results[0].count("refused"), 3, results[0])
        self.assertNotIn("READ", results[0])
        self.assertNotIn("allocated", results[1])
        self.assertRegex(results[1], "memory limit of 512 MB|MemoryError")
        self.assertIn("alive 42", results[2])

    def test_a_streamed_error_object_reaches_the_output_of_the_run(self):
        error = {}

        def script(messages, chunk, event):
            if error:
                return event({"error": error})
            self._done(chunk, event)

        base, requests, _ = self._streaming_gateway(script)
        error.update(message="upstream_error 402 free_request_quota_exhausted", type="upstream_error")
        final = self._end(base, self._begin(base, "quota"))
        self.assertEqual(final["status"], "failed")
        self.assertIn("upstream_error 402 free_request_quota_exhausted", final["output"])

        error.update(message="bad key sk-abcdefghijklmnop1234567890 " + "x" * 5000)
        final = self._end(base, self._begin(base, "leak", "other"))
        self.assertIn("bad key", final["output"])
        self.assertNotIn("sk-abcdefghijklmnop1234567890", final["output"])
        self.assertLess(len(final["output"]), 600)

        # A request refused as invalid is not replayed, as with the HTTP status 400.
        error.clear()
        error.update(message="bad request", type="invalid_request_error")
        self.assertEqual(self._end(base, self._begin(base, "rejected"))["status"], "failed")
        error.clear()
        self.assertEqual(self._end(base, self._begin(base, "last"))["status"], "completed")
        self.assertEqual([m["content"] for m in requests[-1] if m["role"] == "user"], ["quota", "last"])

    @staticmethod
    def _talk(*contents):
        return [{"role": ("user", "assistant")[i % 2], "content": text} for i, text in enumerate(contents)]

    def _ask(self, base, text, session="s", history=None):
        final = self._end(base, self._begin(base, text, session, history))
        self.assertEqual(final["status"], "completed", (text, session, final))
        return final["output"]

    def _echo(self, messages, chunk, event):
        """Answers `say:x` with `x`, and keeps `slow:x` coming until the run is stopped."""
        text = messages[-1]["content"]
        if messages[-1]["role"] == "user" and text == "tool":
            return self._calls(chunk, event, ("terminal", {"command": "sleep 20"}))
        if text.startswith("slow:"):
            for _ in range(100):
                chunk({"content": text[5:]})
                time.sleep(0.1)
        elif text == "402":
            event({"error": {"message": "upstream_error 402", "type": "upstream_error"}})
        else:
            self._done(chunk, event, text[4:] if text.startswith("say:") else f"re {text}")

    def test_the_history_of_each_run_is_what_the_model_receives(self):
        base, requests, _ = self._streaming_gateway(self._echo)
        histories = [
            self._talk("one", "a1"),
            self._talk("one", "a1", "two", "re two"),
            self._talk("one"),  # ends with a user message
            [{"role": "user", "content": "one"}, {"role": "user", "content": "two"}],
            self._talk("edited", "other", "more", "text"),
            self._talk(" padded ", "line\n"),
        ]
        for first in (True, False):
            session = f"first-{first}"
            if not first:
                self._ask(base, "without history", session)
            for number, history in enumerate(histories):
                self.assertEqual(self._ask(base, f"q{number}", session, history), f"re q{number}")
                sent = [(m["role"], m["content"]) for m in requests[-1][1:]]
                self.assertEqual(sent, [(m["role"], m["content"]) for m in history] + [("user", f"q{number}")])
        # An empty history is none: the session's own conversation continues.
        self._ask(base, "last", "first-False", [])
        sent = [m["content"] for m in requests[-1] if m["role"] == "user"]
        self.assertEqual(sent, ["without history", *(f"q{n}" for n in range(len(histories))), "last"])

    def test_text_with_outer_whitespace_does_not_break_the_session(self):
        base, _, _ = self._streaming_gateway(self._echo)
        for number, text in enumerate(("say:line\n", "say:\nline", "hello ", "\n hello", "say: padded \n")):
            for step in (text, "next", "last"):
                self._ask(base, step, f"s{number}")

    def test_a_session_continues_after_a_stop_or_a_failure_with_and_without_history(self):
        base, requests, _ = self._streaming_gateway(self._echo)
        history = self._talk("one", "a1")
        for end in ("slow:x ", "slow:\n", "slow:x", "tool", "402"):
            for before in (None, history):
                for after in (None, history):
                    session = f"{end!r}-{before is None}-{after is None}"
                    run = self._begin(base, end, session, before)
                    if end == "402":
                        self.assertEqual(self._end(base, run)["status"], "failed")
                    else:
                        time.sleep(0.5)
                        self._stop(base, run)
                    self._ask(base, "next", session, after)
                    if after:
                        self.assertEqual([m["content"] for m in requests[-1][1:]], ["one", "a1", "next"])
                    self._ask(base, "last", session)

    def test_a_restarted_gateway_continues_the_stored_conversation(self):
        base, requests, _ = self._streaming_gateway(self._echo)
        self._ask(base, "one", "s", self._talk("zero", "a0"))
        self._ask(base, "two ")
        self._stop_proc(self.gateway)
        port = _free_port()
        self._start_gateway(self.model_url, port, self.key, [], {"display": {"streaming": True}})
        self._ask(f"http://127.0.0.1:{port}", "three")
        self.assertEqual([m["content"] for m in requests[-1][1:]], ["one", "re one", "two", "re two", "three"])

    def test_a_compacted_caller_history_leaves_the_stored_rows_alone(self):
        compactions = []

        def script(messages, chunk, event):
            if messages[0]["content"].startswith("Summarize completed conversation history"):
                compactions.append(messages)
                return self._done(chunk, event, SUMMARY)
            self._done(chunk, event, "ok")

        base, _, _ = self._streaming_gateway(script, {
            "compression": {"enabled": True, "threshold_tokens": 8000, "protect_last_n": 2},
            "model": {"provider": "custom", "base_url": "REPLACED", "default": "fixture",
                      "api_key": "test-model-key", "context_length": 64000}})
        self._ask(base, "one")
        self._ask(base, "one more")
        history = self._talk(*(f"{n} " + "word " * 400 for n in range(40)))
        for _ in range(2):
            self._ask(base, "one again", "s", history)
        self.assertTrue(compactions, "the history was not compacted")
        with sqlite3.connect(self.profile / "state.db") as db:
            rows = db.execute("SELECT role, content, active FROM messages ORDER BY id").fetchall()
        self.assertEqual([r for r in rows if r[0] == "user"],
                         [("user", t, 1) for t in ("one", "one more", "one again", "one again")])
        self.assertEqual(len(rows), 8)

    def test_an_answer_in_place_of_a_summary_leaves_the_caller_history_whole(self):
        compactions, answers = [], []

        def script(messages, chunk, event):
            if messages[0]["content"].startswith("Summarize completed conversation history"):
                compactions.append(messages)
                return self._done(chunk, event, "RSL-8045")
            answers.append(messages)
            self._done(chunk, event, "ok")

        base, _, _ = self._streaming_gateway(script, {
            "compression": {"enabled": True, "threshold_tokens": 8000, "protect_last_n": 2},
            "model": {"provider": "custom", "base_url": "REPLACED", "default": "fixture",
                      "api_key": "test-model-key", "context_length": 64000}})
        history = self._talk(*(f"{n} " + "word " * 400 for n in range(40)))
        self._ask(base, "last", "s", history)
        self.assertEqual(len(compactions), 1)
        user = compactions[0][1]["content"]
        self.assertTrue(user.startswith("TRANSCRIPT TO SUMMARIZE"))
        self.assertNotIn("word", user.split("</transcript>")[1])
        self.assertEqual([m["content"] for m in answers[-1][1:]], [m["content"] for m in history] + ["last"])

    def test_a_session_in_use_elsewhere_is_continued_in_a_copy(self):
        base, requests, _ = self._streaming_gateway(self._echo)
        self._ask(base, "one")
        with sqlite3.connect(self.profile / "state.db") as db:
            db.execute("INSERT INTO session_turn_leases(conversation_id, holder, acquired_at, expires_at) "
                       "SELECT id, 'other', ?, ? FROM sessions", (time.time(), time.time() + 300))
        self._ask(base, "two")
        self._ask(base, "three")
        self.assertEqual([m["content"] for m in requests[-1][1:]], ["one", "re one", "two", "re two", "three"])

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
