"""Optional traces of the runs for Langfuse, sent by the broker over OpenTelemetry (OTLP/HTTP, JSON).

One run is one trace; every model request and every tool call is an observation in it. Without
`content` only numbers and names leave the broker: no questions, answers, file names or tool
arguments. Pictures and sound are never sent.

Traces must not disturb the runs: they wait in memory, a background task sends them, and what cannot
be delivered is dropped with a warning in the log.
"""

from __future__ import annotations

import asyncio
import base64
import json
import logging
import secrets
import ssl
import time
from collections import deque

import aiohttp

log = logging.getLogger("hsr-broker")

SEND_SECONDS = 5
MAX_BATCH_BYTES = 2 * 1024 * 1024
MAX_WAITING_BYTES = 32 * 1024 * 1024
MAX_TEXT = 20_000  # characters of one message
MAX_KEPT = 200_000  # characters of one input or output
MAX_LINE = 4 * 1024 * 1024
NAME = "hsr"


def endpoint(url: str) -> str:
    """The address of Langfuse, or its OTLP address, with or without the last part."""
    url = url.rstrip("/")
    if url.endswith("/v1/traces"):
        return url
    if not url.endswith("/api/public/otel"):
        url += "/api/public/otel"
    return f"{url}/v1/traces"


def value_of(value) -> dict:
    if isinstance(value, bool):
        return {"boolValue": value}
    if isinstance(value, int):
        return {"intValue": str(value)}
    if isinstance(value, float):
        return {"doubleValue": value}
    if isinstance(value, (list, tuple)):
        return {"arrayValue": {"values": [value_of(item) for item in value]}}
    if isinstance(value, dict):
        return {"stringValue": json.dumps(value, ensure_ascii=False)}
    return {"stringValue": str(value)}


def attributes(values: dict) -> list[dict]:
    return [{"key": k, "value": value_of(v)} for k, v in values.items() if v is not None]


def cut(text: str, limit: int = MAX_TEXT) -> str:
    left_out = len(text) - limit
    return text if left_out <= 0 else f"{text[:limit]}… [{left_out} more characters]"


def readable(message) -> dict:
    """A chat message without pictures and sound, and not too long."""
    if not isinstance(message, dict):
        return {}
    kept = {"role": message.get("role")}
    content = message.get("content")
    if isinstance(content, list):
        parts = []
        for part in content:
            kind = part.get("type") if isinstance(part, dict) else None
            text = part.get("text") if kind == "text" else None
            parts.append(cut(text) if isinstance(text, str) else f"[{kind or 'part'}, not sent]")
        kept["content"] = "\n".join(parts)
    elif isinstance(content, str):
        kept["content"] = cut(content)
    calls = message.get("tool_calls")
    if isinstance(calls, list) and calls:
        functions = [call.get("function") or {} for call in calls if isinstance(call, dict)]
        kept["tool_calls"] = [
            {"name": f.get("name"), "arguments": cut(str(f.get("arguments") or ""))}
            for f in functions
        ]
    return kept


def new_messages(messages: list) -> list[dict]:
    """What the model sees for the first time: every request repeats the whole conversation."""
    start = 0
    for at, message in enumerate(messages):
        if isinstance(message, dict) and message.get("role") == "assistant":
            start = at + 1
    kept, size = [], 0
    for message in reversed(messages[start:]):
        message = readable(message)
        if message.get("role") == "system":  # the same in every run
            length = len(str(message.get("content") or ""))
            message["content"] = f"[system prompt, {length} characters]"
        size += len(json.dumps(message, ensure_ascii=False))
        if size > MAX_KEPT:
            kept.append({"role": "system", "content": "[earlier messages are left out]"})
            break
        kept.append(message)
    return kept[::-1]


def pictures(messages: list) -> int:
    return sum(
        1
        for message in messages
        if isinstance(message, dict) and isinstance(message.get("content"), list)
        for part in message["content"]
        if isinstance(part, dict) and part.get("type") == "image_url"
    )


class Reply:
    """Reads along with an answer of the model server while it is passed on."""

    def __init__(self, content: bool, stream: bool) -> None:
        self.content, self.stream = content, stream
        self.buffer = b""
        self.lost = False
        self.first = 0  # when the first token came
        self.finish: str | None = None
        self.usage: dict = {}
        self.text: list[str] = []
        self.size = 0
        self.calls: dict[int, dict] = {}

    def feed(self, chunk: bytes) -> None:
        if self.lost:
            return
        self.buffer += chunk
        if self.stream:
            *lines, self.buffer = self.buffer.split(b"\n")
            for line in lines:
                if line.startswith(b"data:"):
                    self.read(line[5:])
        if len(self.buffer) > MAX_LINE:
            self.buffer, self.lost = b"", True

    def end(self) -> None:
        if not self.stream and self.buffer:
            self.read(self.buffer)
        self.buffer = b""

    def read(self, data: bytes) -> None:
        # Whatever a server sends, it must not disturb the request.
        try:
            self.understand(json.loads(data))
        except (ValueError, KeyError, TypeError, AttributeError, IndexError):
            pass

    def understand(self, event: dict) -> None:
        if isinstance(event.get("usage"), dict):
            self.usage = event["usage"]
        for choice in event.get("choices") or []:
            if choice.get("finish_reason"):
                self.finish = str(choice["finish_reason"])
            delta = choice.get("delta") or choice.get("message") or {}
            text = delta.get("content")
            calls = delta.get("tool_calls") or []
            thought = delta.get("reasoning_content") or delta.get("reasoning")
            if not self.first and (text or calls or thought):
                self.first = time.time_ns()
            if self.content and isinstance(text, str) and self.size < MAX_KEPT:
                self.text.append(text)
                self.size += len(text)
            for at, call in enumerate(calls):
                kept = self.calls.setdefault(
                    call.get("index", at), {"name": "", "arguments": "", "size": 0}
                )
                function = call.get("function") or {}
                arguments = str(function.get("arguments") or "")
                kept["name"] += str(function.get("name") or "")
                kept["size"] += len(arguments)
                if self.content and len(kept["arguments"]) < MAX_TEXT:
                    kept["arguments"] += arguments

    def tokens(self) -> dict | None:
        def count(source, name: str) -> int:
            found = source.get(name) if isinstance(source, dict) else None
            return found if isinstance(found, int) and not isinstance(found, bool) else 0

        entered, written = count(self.usage, "prompt_tokens"), count(self.usage, "completion_tokens")
        if not entered and not written:
            return None
        cached = min(count(self.usage.get("prompt_tokens_details"), "cached_tokens"), entered)
        # The kinds must not overlap: Langfuse adds them up.
        tokens = {"input": entered - cached, "output": written}
        if cached:
            tokens["input_cached_tokens"] = cached
        return tokens


class Run:
    """The trace of one run."""

    def __init__(self, traces: Traces, user: str, chat: str, question: str) -> None:
        self.traces = traces
        self.trace, self.root = secrets.token_hex(16), secrets.token_hex(8)
        self.started = time.time_ns()
        self.question = question
        self.tools: dict[str, tuple[int, str, str]] = {}
        self.finished = False
        # Langfuse filters by these only when every observation has them.
        self.common = {
            "langfuse.trace.name": NAME,
            "langfuse.trace.tags": [NAME, f"instance:{traces.instance}"],
            "user.id": user,
            "session.id": chat,
        }

    def add(self, name: str, kind: str, started: int, more: dict, problem: str = "",
            level: str = "", span: str = "") -> None:  # fmt: skip
        ended = max(time.time_ns(), started)
        parent = {} if span else {"parentSpanId": self.root}
        values = {
            **self.common,
            "langfuse.observation.type": kind,
            "langfuse.observation.level": level or None,
            "langfuse.observation.status_message": cut(problem, 500) or None,
            **more,
        }
        self.traces.put(
            {
                "traceId": self.trace,
                "spanId": span or secrets.token_hex(8),
                **parent,
                "name": name,
                "kind": 1,
                "startTimeUnixNano": str(started),
                "endTimeUnixNano": str(ended),
                "attributes": attributes(values),
                "status": {"code": 2 if level == "ERROR" else 0},
            }
        )

    def model(self, started: int, body: dict, reply: Reply, status: int, problem: str) -> None:
        """A request to the model server; `status` 0 means that there was no answer."""
        reply.end()
        messages = body.get("messages")
        messages = messages if isinstance(messages, list) else []
        seen, tools = pictures(messages), body.get("tools") or []
        names = [call["name"] for call in reply.calls.values()]
        level = ""
        if problem or status >= 400:
            level, problem = "ERROR", problem or f"HTTP {status}"
        elif reply.finish not in ("stop", "tool_calls"):
            level = "WARNING"
            problem = f"finish_reason: {reply.finish}" if reply.finish else "the answer was not finished"
        settings = ("temperature", "top_p", "max_tokens", "max_completion_tokens", "reasoning_effort")
        first = None
        if reply.first:
            second, rest = divmod(reply.first, 1_000_000_000)
            first = f"{time.strftime('%Y-%m-%dT%H:%M:%S', time.gmtime(second))}.{rest // 1_000_000:03}Z"
        more = {
            "langfuse.observation.model.name": body.get("model"),
            "langfuse.observation.model.parameters": {
                name: body[name] for name in settings if body.get(name) is not None
            },
            "langfuse.observation.usage_details": reply.tokens(),
            "langfuse.observation.completion_start_time": first,
            "langfuse.observation.metadata.finish_reason": reply.finish,
            "langfuse.observation.metadata.http_status": status or None,
            "langfuse.observation.metadata.messages": len(messages),
            "langfuse.observation.metadata.pictures": seen,
            "langfuse.observation.metadata.tools_offered": len(tools),
            "langfuse.observation.metadata.tools_called": ", ".join(names) or None,
            "langfuse.observation.metadata.arguments_size": sum(
                call["size"] for call in reply.calls.values()
            ),
        }
        if self.traces.content:
            calls = [
                {"name": call["name"], "arguments": cut(call["arguments"])}
                for call in reply.calls.values()
            ]
            output = {"role": "assistant", "content": cut("".join(reply.text), MAX_KEPT)}
            if calls:
                output["tool_calls"] = calls
            more["langfuse.observation.input"] = json.dumps(
                new_messages(messages), ensure_ascii=False
            )
            more["langfuse.observation.output"] = output
        # The step of the agent has tools; reading a picture and a summary have none.
        name = "model step" if tools else "vision" if seen else "model"
        self.add(name, "generation", started, more, problem, level)

    def tool(self, event: dict) -> None:
        call, name = str(event.get("call_id") or ""), str(event.get("tool") or "tool")
        preview = str(event.get("preview") or "")
        if event["event"] == "tool.started":
            self.tools[call] = (time.time_ns(), name, preview)
        elif event["event"] == "tool.completed":
            started, _, asked = self.tools.pop(call, (time.time_ns(), name, ""))
            self.tool_done(name, started, asked, preview, event.get("is_error") is True)

    def tool_done(self, name: str, started: int, asked: str, said: str, failed: bool,
                  problem: str = "") -> None:  # fmt: skip
        more = {}
        if self.traces.content:
            more["langfuse.observation.input"] = cut(asked) or None
            more["langfuse.observation.output"] = cut(said) or None
        level = "ERROR" if failed else "WARNING" if problem else ""
        self.add(name, "tool", started, more, problem or ("the tool failed" if failed else ""), level)

    def finish(self, status: str, problem: str = "", answer: str = "", numbers: dict | None = None) -> None:
        if self.finished:
            return
        self.finished = True
        for started, name, asked in self.tools.values():
            self.tool_done(name, started, asked, "", False, "not finished")
        self.tools.clear()
        more = {f"langfuse.trace.metadata.{k}": v for k, v in (numbers or {}).items()}
        more["langfuse.trace.metadata.status"] = status
        if self.traces.content:
            question, answer = cut(self.question, MAX_KEPT), cut(answer, MAX_KEPT)
            for place in ("trace", "observation"):
                more[f"langfuse.{place}.input"] = question or None
                more[f"langfuse.{place}.output"] = answer or None
        level = {"run.completed": "", "run.failed": "ERROR"}.get(status, "WARNING")
        self.add(NAME, "agent", self.started, more, problem or (status if level else ""), level, self.root)


class Traces:
    def __init__(self, url: str, public_key: str, secret_key: str, project: str,
                 tls: ssl.SSLContext | bool, content: bool, instance: str) -> None:  # fmt: skip
        self.url, self.tls = endpoint(url), tls
        self.content, self.instance = content, instance
        self.headers = {"Content-Type": "application/json", "x-langfuse-ingestion-version": "4"}
        if project:
            self.headers["Authorization"] = f"Bearer {secret_key}"
            self.headers["langfuse-project-id"] = project
        else:
            keys = base64.b64encode(f"{public_key}:{secret_key}".encode()).decode()
            self.headers["Authorization"] = f"Basic {keys}"
        self.waiting: deque[bytes] = deque()
        self.size = self.dropped = 0
        self.http: aiohttp.ClientSession | None = None
        self.task: asyncio.Task | None = None

    def open(self) -> None:
        self.http = aiohttp.ClientSession(timeout=aiohttp.ClientTimeout(total=20))
        self.task = asyncio.create_task(self.send_all())

    async def close(self) -> None:
        if self.task:
            self.task.cancel()
            await asyncio.gather(self.task, return_exceptions=True)
        if self.http:
            try:
                async with asyncio.timeout(5):
                    while self.waiting and await self.deliver(self.batch()):
                        pass
            except TimeoutError:
                pass
            if self.waiting:
                log.warning("langfuse: %s observations were not delivered", len(self.waiting))
            await self.http.close()

    def put(self, span: dict) -> None:
        data = json.dumps(span, ensure_ascii=False).encode("utf-8", "replace")
        self.waiting.append(data)
        self.size += len(data)
        while self.size > MAX_WAITING_BYTES:
            self.size -= len(self.waiting.popleft())
            self.dropped += 1

    def batch(self) -> list[bytes]:
        spans, size = [], 0
        while self.waiting and (not spans or size + len(self.waiting[0]) <= MAX_BATCH_BYTES):
            spans.append(self.waiting.popleft())
            size += len(spans[-1])
        self.size -= size
        return spans

    async def send_all(self) -> None:
        while True:
            await asyncio.sleep(SEND_SECONDS)
            while self.waiting:
                spans = self.batch()
                try:
                    # Pauses for a short restart of Langfuse; new traces go on waiting meanwhile.
                    for pause in (5, 20, 60, 0):
                        delivered = await self.deliver(spans)
                        if delivered is not None or not pause:
                            break
                        await asyncio.sleep(pause)
                except asyncio.CancelledError:
                    # The broker stops: `close` tries once more. A repeated span replaces the first.
                    self.waiting.extendleft(reversed(spans))
                    self.size += sum(map(len, spans))
                    raise
                if not delivered:
                    self.dropped += len(spans)
            if self.dropped:
                log.warning("langfuse: %s observations were not delivered", self.dropped)
                self.dropped = 0

    async def deliver(self, spans: list[bytes]) -> bool | None:
        """Was the batch accepted? None: it may help to try again."""
        resource = json.dumps(attributes({"service.name": "hsr-broker"}))
        body = (
            f'{{"resourceSpans":[{{"resource":{{"attributes":{resource}}},'
            '"scopeSpans":[{"scope":{"name":"hsr-broker"},"spans":['
        ).encode() + b",".join(spans) + b"]}]}]}"
        try:
            async with self.http.post(
                self.url, data=body, headers=self.headers, ssl=self.tls, allow_redirects=False
            ) as reply:
                if reply.status < 300:
                    return True
                said = (await reply.content.read(300)).decode(errors="replace")
                log.warning("langfuse: HTTP %s: %s", reply.status, said)
                return None if reply.status == 429 or reply.status >= 500 else False
        except (aiohttp.ClientError, TimeoutError, OSError) as error:
            log.warning("langfuse: %s: %s", type(error).__name__, error)
            return None


def from_env(env, tls_context, instance: str) -> Traces | None:
    """Traces are sent only when an address is configured."""
    url = env.get("LANGFUSE_BASE_URL", "").strip()
    if not url:
        return None
    public_key, secret_key = env.get("LANGFUSE_PUBLIC_KEY", ""), env.get("LANGFUSE_SECRET_KEY", "")
    project = env.get("LANGFUSE_PROJECT_ID", "")
    if not url.startswith(("http://", "https://")):
        raise SystemExit("LANGFUSE_BASE_URL must start with http:// or https://")
    if not secret_key or not (public_key or project):
        raise SystemExit("LANGFUSE_SECRET_KEY and LANGFUSE_PUBLIC_KEY are required for traces")
    content = env.get("LANGFUSE_CONTENT", "").strip().lower()
    if content not in ("", "0", "off", "false", "no", "1", "on", "true", "yes"):
        raise SystemExit("LANGFUSE_CONTENT must be on or off")
    return Traces(
        url, public_key, secret_key, project, tls_context(env.get("LANGFUSE_CA_FILE", "")),
        content in ("1", "on", "true", "yes"), instance,
    )  # fmt: skip
