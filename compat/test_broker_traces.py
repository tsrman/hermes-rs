"""Traces for Langfuse: what leaves the broker, and that a broken Langfuse does not matter."""

import json
import sys
import unittest
import unittest.mock
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "deploy" / "openwebui"))

try:
    import aiohttp
    from aiohttp import web

    import traces
except ImportError:
    traces = None

SECRET = "СЕКРЕТ"


def sse(*events) -> bytes:
    return b"".join(b"data: " + json.dumps(event).encode() + b"\n\n" for event in events)


def choice(delta, reason=None) -> dict:
    return {"choices": [{"index": 0, "delta": delta, "finish_reason": reason}]}


@unittest.skipIf(traces is None, "aiohttp is not installed")
class TracesTest(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.seen, self.status = [], 200

        async def take(request):
            self.seen.append((dict(request.headers), await request.json()))
            return web.json_response({}, status=self.status)

        app = web.Application(client_max_size=1 << 26)
        app.router.add_post("/lf/api/public/otel/v1/traces", take)
        self.runner = web.AppRunner(app)
        await self.runner.setup()
        site = web.TCPSite(self.runner, "127.0.0.1", 0)
        await site.start()
        port = site._server.sockets[0].getsockname()[1]
        self.url = f"http://127.0.0.1:{port}/lf"

    async def asyncTearDown(self):
        await self.runner.cleanup()

    def make(self, content, url="", **more):
        env = {
            "LANGFUSE_BASE_URL": url or self.url,
            "LANGFUSE_PUBLIC_KEY": "pk-test",
            "LANGFUSE_SECRET_KEY": "sk-test",
            "LANGFUSE_CONTENT": content,
            **more,
        }
        made = traces.from_env(env, lambda path: True, "hsr")
        made.http = aiohttp.ClientSession()
        return made

    def a_run(self, made):
        run = traces.Run(made, "user-hash", "chat-1", f"вопрос {SECRET}")
        body = {
            "model": "m",
            "stream": True,
            "tools": [{}],
            "messages": [
                {"role": "system", "content": "промпт"},
                {"role": "user", "content": "старое"},
                {"role": "assistant", "content": "ответ"},
                {
                    "role": "user",
                    "content": [
                        {"type": "text", "text": SECRET},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,PICTURE"}},
                    ],
                },
            ],
        }
        call = {"index": 0, "id": "1", "function": {"name": "write_file", "arguments": SECRET}}
        data = sse(
            choice({"content": SECRET}),
            choice({"tool_calls": [call]}),
            choice({}, "length"),
            {
                "choices": [],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 3,
                    "prompt_tokens_details": {"cached_tokens": 4},
                },
            },
        )
        reply = traces.Reply(made.content, True)
        # Parts end anywhere, also inside a letter.
        for start in range(0, len(data), 7):
            reply.feed(data[start : start + 7])
        run.model(1, body, reply, 200, "")
        run.tool({"event": "tool.started", "tool": "write_file", "call_id": "1", "preview": SECRET})
        run.tool({"event": "tool.completed", "tool": "write_file", "call_id": "1",
                  "preview": SECRET, "is_error": True})  # fmt: skip
        run.finish("run.completed", "", f"ответ {SECRET}", {"model_calls": 1})
        run.finish("stopped")

    def spans(self) -> dict:
        found = {}
        for _, body in self.seen:
            for span in body["resourceSpans"][0]["scopeSpans"][0]["spans"]:
                values = {a["key"]: next(iter(a["value"].values())) for a in span["attributes"]}
                found[span["name"]] = (span, values)
        return found

    async def test_without_content_only_numbers_and_names_are_sent(self):
        made = self.make("")
        self.a_run(made)
        await made.close()
        headers, _ = self.seen[0]
        self.assertTrue(headers["Authorization"].startswith("Basic "))
        sent = json.dumps(self.seen, ensure_ascii=False)
        self.assertNotIn(SECRET, sent)
        self.assertNotIn("PICTURE", sent)
        spans = self.spans()
        self.assertEqual(set(spans), {"hsr", "model step", "write_file"})
        root, step = spans["hsr"][0], spans["model step"]
        self.assertEqual(step[0]["parentSpanId"], root["spanId"])
        self.assertNotIn("parentSpanId", root)
        usage = json.loads(step[1]["langfuse.observation.usage_details"])
        self.assertEqual(usage, {"input": 6, "output": 3, "input_cached_tokens": 4})
        self.assertEqual(step[1]["langfuse.observation.level"], "WARNING")
        self.assertEqual(step[1]["langfuse.observation.metadata.finish_reason"], "length")
        self.assertEqual(step[1]["langfuse.observation.metadata.pictures"], "1")
        self.assertEqual(spans["write_file"][1]["langfuse.observation.level"], "ERROR")
        for _, values in spans.values():
            self.assertEqual((values["user.id"], values["session.id"]), ("user-hash", "chat-1"))

    async def test_with_content_texts_are_sent_but_no_pictures(self):
        made = self.make("on", LANGFUSE_PROJECT_ID="p1")
        self.a_run(made)
        await made.close()
        headers, _ = self.seen[0]
        self.assertEqual(headers["Authorization"], "Bearer sk-test")
        self.assertEqual(headers["langfuse-project-id"], "p1")
        self.assertNotIn("PICTURE", json.dumps(self.seen))
        step = self.spans()["model step"][1]
        asked = json.loads(step["langfuse.observation.input"])
        self.assertEqual(len(asked), 1)  # only what is new to the model
        self.assertEqual(asked[0]["content"], f"{SECRET}\n[image_url, not sent]")
        said = json.loads(step["langfuse.observation.output"])
        self.assertEqual(said["content"], SECRET)
        self.assertEqual(said["tool_calls"], [{"name": "write_file", "arguments": SECRET}])

    async def test_a_broken_langfuse_costs_only_the_traces(self):
        self.status = 401
        made = self.make("")
        self.a_run(made)
        with self.assertLogs("hsr-broker", "WARNING") as logged:
            self.assertIs(await made.deliver(made.batch()), False)
        self.assertNotIn("sk-test", str(logged.output))
        self.status = 503
        self.a_run(made)
        with self.assertLogs("hsr-broker", "WARNING"):
            self.assertIsNone(await made.deliver(made.batch()))
            await made.close()
        made = self.make("", "http://127.0.0.1:9")
        self.a_run(made)
        with self.assertLogs("hsr-broker", "WARNING"):
            await made.close()

    async def test_a_stopped_broker_sends_what_was_waiting(self):
        self.status = 503
        made = self.make("")
        self.a_run(made)
        with unittest.mock.patch.object(traces, "SEND_SECONDS", 0):
            made.task = traces.asyncio.create_task(made.send_all())
            with self.assertLogs("hsr-broker", "WARNING"):
                while not self.seen:
                    await traces.asyncio.sleep(0.01)
                await traces.asyncio.sleep(0.1)
            self.seen.clear()
            self.status = 200
            await made.close()
        self.assertEqual(set(self.spans()), {"hsr", "model step", "write_file"})
        self.assertEqual(made.size, 0)

    def test_the_system_prompt_is_not_repeated(self):
        prompt = {"role": "system", "content": "x" * 50}
        sent = traces.new_messages([prompt, {"role": "user", "content": "q"}])
        self.assertEqual(sent[0]["content"], "[system prompt, 50 characters]")
        self.assertEqual(sent[1]["content"], "q")

    async def test_waiting_traces_do_not_fill_the_memory(self):
        made = self.make("")
        for _ in range(40):
            made.put({"text": "x" * 1024 * 1024})
        self.assertLessEqual(made.size, traces.MAX_WAITING_BYTES)
        self.assertGreater(made.dropped, 0)
        self.assertEqual(made.size, sum(map(len, made.waiting)))
        await made.http.close()

    async def test_strange_answers_are_ignored(self):
        reply = traces.Reply(True, True)
        reply.feed(b'data: [DONE]\ndata: {"choices": [1]}\ndata: []\ndata: {"choices": 5}\n')
        reply.feed(b"x" * (traces.MAX_LINE + 1))
        reply.end()
        self.assertIsNone(reply.tokens())

    def test_the_address_may_be_given_in_three_ways(self):
        wanted = "https://lf.example/api/public/otel/v1/traces"
        for given in ("", "/", "/api/public/otel", "/api/public/otel/v1/traces"):
            self.assertEqual(traces.endpoint("https://lf.example" + given), wanted)

    def test_settings_are_checked(self):
        self.assertIsNone(traces.from_env({}, None, "hsr"))
        for env in (
            {"LANGFUSE_BASE_URL": "lf.example"},
            {"LANGFUSE_BASE_URL": "https://lf.example"},
            {"LANGFUSE_BASE_URL": "https://lf.example", "LANGFUSE_SECRET_KEY": "s"},
        ):
            with self.assertRaises(SystemExit):
                traces.from_env(env, lambda path: True, "hsr")


if __name__ == "__main__":
    unittest.main()
