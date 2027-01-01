"""End-to-end check of deploy/openwebui against a real Open WebUI. Needs Docker; GitHub runs it in docker.yml.

    docker build --build-arg HSR_FEATURES=embedded-python -t hermes-rs:embedded .
    python3 -m compat.openwebui_e2e --hsr-image hermes-rs:embedded

With --browser, the chat page is checked in Chromium instead of the API (downloads the Playwright image, 1 GB).
Everything runs in a throwaway Compose project with synthetic keys and a scripted model server.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import io
import json
import pathlib
import re
import secrets
import shutil
import struct
import subprocess
import tempfile
import time
import urllib.error
import urllib.request
import uuid
import zipfile

from compat import openwebui_mcp

ROOT = pathlib.Path(__file__).resolve().parent.parent
UPSTREAM_KEY = "UPSTREAM-CANARY-KEY"
SPEECH_KEY = "SPEECH-CANARY-KEY"
PLAYWRIGHT = "1.49.0"
MODEL_SERVER = (
    "import sys; sys.path.insert(0, '/compat'); import model_server as m; "
    "s = m.ThreadingHTTPServer(('0.0.0.0', 9000), m.Handler); "
    "s.scenario = 'code'; s.requests = []; s.authorizations = []; "
    # HTTPS for the broker, plain HTTP for the checks below.
    "import ssl, threading; t = m.ThreadingHTTPServer(('0.0.0.0', 9443), m.Handler); "
    "t.scenario, t.requests, t.authorizations = s.scenario, s.requests, s.authorizations; "
    "c = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER); c.load_cert_chain('/tls/server.pem', '/tls/server.key'); "
    "t.socket = c.wrap_socket(t.socket, server_side=True); "
    "threading.Thread(target=t.serve_forever, daemon=True).start(); "
    # Speech-to-text is another server with another key.
    "v = m.ThreadingHTTPServer(('0.0.0.0', 9001), m.Handler); v.requests = []; "
    "threading.Thread(target=v.serve_forever, daemon=True).start(); "
    "import openwebui_mcp as o; threading.Thread(target=o.server().serve_forever, daemon=True).start(); "
    "s.serve_forever()"
)


PROXY = """
server {
    listen 443 ssl;
    ssl_certificate /etc/nginx/tls/server.pem;
    ssl_certificate_key /etc/nginx/tls/server.key;
    client_max_body_size 110m;
    location /test/broker/ {
        proxy_pass http://hsr-broker:8080/;
        proxy_http_version 1.1;
        proxy_buffering off;
        proxy_request_buffering off;
        proxy_read_timeout 600s;
        proxy_send_timeout 600s;
    }
}
"""


def run(*argv: str, check: bool = True, timeout: int = 120) -> str:
    done = subprocess.run(argv, capture_output=True, text=True, timeout=timeout)
    if check and done.returncode:
        raise RuntimeError(f"{argv[:4]}: {done.stderr[-2000:]}")
    return done.stdout


def make_certificates(directory: pathlib.Path) -> None:
    """A private CA and a certificate of the host `fake` signed by it."""
    directory.mkdir()

    def openssl(*argv: str) -> None:
        subprocess.run(["openssl", *argv], cwd=directory, check=True, capture_output=True)

    key = ["-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes"]
    # Not marked critical, as in many corporate CAs: strict checks of Python 3.13 refuse it.
    openssl("req", "-x509", *key, "-subj", "/CN=Test corporate CA", "-days", "2",
            "-keyout", "ca.key", "-out", "ca.pem", "-addext", "basicConstraints=CA:TRUE")
    openssl("req", "-new", *key, "-subj", "/CN=fake", "-keyout", "server.key", "-out", "server.csr")
    (directory / "server.ext").write_text("subjectAltName=DNS:fake,DNS:proxy\n")
    openssl("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-days", "2",
            "-CAcreateserial", "-extfile", "server.ext", "-out", "server.pem")


def make_video(seconds: int = 6) -> bytes:
    """An AVI file: one uncompressed frame a second, white and then black, with a loud sound."""
    width, height, rate = 160, 90, 16000

    def chunk(kind: bytes, data: bytes) -> bytes:
        return kind + struct.pack("<I", len(data)) + data + b"\0" * (len(data) % 2)

    def stream(kind: bytes, scale: int, per_second: int, length: int, size: int, form: bytes) -> bytes:
        head = kind + struct.pack("<4sIHHIIIIIIiI4H", b"\0" * 4, 0, 0, 0, 0, scale, per_second, 0,
                                  length, 0, -1, size, 0, 0, width, height)
        return chunk(b"LIST", b"strl" + chunk(b"strh", head) + chunk(b"strf", form))

    frame = width * height * 3
    main = struct.pack("<14I", 1_000_000, 0, 0, 0, seconds, 0, 2, frame, width, height, 0, 0, 0, 0)
    video = struct.pack("<IiiHHIIiiII", 40, width, height, 1, 24, 0, frame, 0, 0, 0, 0)
    audio = struct.pack("<HHIIHH", 1, 1, rate, rate * 2, 2, 16)
    headers = b"hdrl" + chunk(b"avih", main) + stream(b"vids", 1, 1, seconds, 0, video)
    headers += stream(b"auds", 1, rate, rate * seconds, 2, audio)
    movie = b"movi"
    for second in range(seconds):
        movie += chunk(b"00db", (b"\xff" if second < seconds // 2 else b"\0") * frame)
        movie += chunk(b"01wb", struct.pack("<hh", 9000, -9000) * (rate // 2))
    return chunk(b"RIFF", b"AVI " + chunk(b"LIST", headers) + chunk(b"LIST", movie))


def expect(name: str, condition: bool, detail: object = "") -> None:
    print(("ok    " if condition else "FAIL  ") + name, "" if condition else detail, flush=True)
    if not condition:
        expect.failed.append(name)


expect.failed = []


class WebUi:
    def __init__(self, port: int, token: str = "") -> None:
        self.port, self.token = port, token

    def call(self, method, path, body=None, data=None, kind="application/json", timeout=120):
        headers = {"Content-Type": kind}
        if self.token:
            headers["Authorization"] = f"Bearer {self.token}"
        if body is not None:
            data = json.dumps(body).encode()
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", data, headers, method=method
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as reply:
                return reply.status, reply.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    def json(self, *args, **kwargs):
        status, body = self.call(*args, **kwargs)
        if status != 200:
            raise RuntimeError(f"{args[:2]} -> {status}: {body[:500]!r}")
        return json.loads(body)

    def upload(self, name: str, data: bytes) -> str:
        edge = uuid.uuid4().hex
        body = (
            f'--{edge}\r\nContent-Disposition: form-data; name="file"; filename="{name}"\r\n'
            "Content-Type: application/octet-stream\r\n\r\n"
        ).encode() + data + f"\r\n--{edge}--\r\n".encode()
        kind = f"multipart/form-data; boundary={edge}"
        return self.json("POST", "/api/v1/files/?process=false", data=body, kind=kind)["id"]

    def ask(self, content, files=(), timeout=120, earlier=(), language="") -> str:
        body = {
            "model": "hsr_files",
            "stream": False,
            "messages": [*earlier, {"role": "user", "content": content}],
            "files": [{"type": "file", "id": i, "name": n} for i, n in files],
        }
        if language:  # as the chat page sends it
            body["variables"] = {"{{USER_LANGUAGE}}": language}
        reply = self.json("POST", "/api/chat/completions", body, timeout=timeout)
        if "choices" not in reply:
            raise RuntimeError(reply)
        return reply["choices"][0]["message"]["content"]

    def start_chat(self, content, files=(), folder=None, tools=()) -> tuple[str, str]:
        """Send a message the way the browser does: a saved chat answered by a background task."""
        question, answer = str(uuid.uuid4()), str(uuid.uuid4())
        attached = [{"type": "file", "id": i, "name": n} for i, n in files]
        message = {"id": question, "role": "user", "content": content, "files": attached,
                   "parentId": None, "childrenIds": [answer], "timestamp": int(time.time())}
        reply = self.json("POST", "/api/chat/completions", {
            "model": "hsr_files", "stream": True, "parent_id": None, "id": answer,
            "session_id": uuid.uuid4().hex, "user_message": message, "files": attached,
            "messages": [{"role": "user", "content": content}],
            **({"folder_id": folder} if folder else {}),
            **({"tool_ids": list(tools)} if tools else {}),
        })
        return reply["chat_id"], answer

    def message(self, chat: str, answer: str) -> dict:
        saved = self.json("GET", f"/api/v1/chats/{chat}")["chat"]
        return saved.get("history", {}).get("messages", {}).get(answer) or {}

    def wait_message(self, chat: str, answer: str, seconds: int = 40) -> dict:
        deadline = time.monotonic() + seconds
        while not (found := self.message(chat, answer)).get("done"):
            if time.monotonic() > deadline:
                break
            time.sleep(0.5)
        return found

    def cells(self, *cells: str | dict, **kwargs) -> str:
        return self.ask(json.dumps({"cells": cells}), **kwargs)


def small_docx(text: str) -> bytes:
    """The smallest Word document with one paragraph."""
    kind = "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml"
    office = "http://schemas.openxmlformats.org"
    parts = {
        "[Content_Types].xml": f'<Types xmlns="{office}/package/2006/content-types">'
        '<Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>'
        f'<Override PartName="/word/document.xml" ContentType="{kind}"/></Types>',
        "_rels/.rels": f'<Relationships xmlns="{office}/package/2006/relationships"><Relationship Id="rId1" '
        f'Type="{office}/officeDocument/2006/relationships/officeDocument" Target="word/document.xml"/></Relationships>',
        "word/document.xml": f'<w:document xmlns:w="{office}/wordprocessingml/2006/main"><w:body><w:p><w:r>'
        f"<w:t>{text}</w:t></w:r></w:p></w:body></w:document>",
    }
    out = io.BytesIO()
    with zipfile.ZipFile(out, "w") as archive:
        for name, body in parts.items():
            archive.writestr(name, '<?xml version="1.0" encoding="UTF-8"?>' + body)
    return out.getvalue()


def checks(project: str, port: int) -> None:
    admin = WebUi(port)
    for _ in range(150):
        try:
            if admin.call("GET", "/health", timeout=2)[0] == 200:
                break
        except OSError:
            pass
        time.sleep(1)
    person = {"name": "Admin", "email": "admin@example.com", "password": "synthetic-pass-1"}
    admin.token = admin.json("POST", "/api/v1/auths/signup", person)["token"]
    pipe = (ROOT / "deploy/openwebui/pipe.py").read_text(encoding="utf-8")
    form = {"id": "hsr_files", "name": "Files", "content": pipe, "meta": {"description": "test"}}
    admin.json("POST", "/api/v1/functions/create", form)
    admin.json("POST", "/api/v1/functions/id/hsr_files/toggle", {})
    people = []
    for name in ("alice", "bob"):
        form = {"name": name, "email": f"{name}@example.com", "password": "synthetic-pass-1"}
        form["role"] = "user"
        people.append(WebUi(port, admin.json("POST", "/api/v1/auths/add", form)["token"]))
    alice, bob = people
    for person in (admin, alice, bob):
        person.json("GET", "/api/models")

    def last_request(port: int = 9000) -> dict:
        script = f"import urllib.request as u; print(u.urlopen('http://127.0.0.1:{port}/requests').read().decode())"
        return json.loads(run("docker", "exec", f"{project}-fake-1", "python", "-c", script))[-1]

    def last_results() -> str:
        messages = last_request()["messages"]
        return "\n".join(str(m["content"]) for m in messages if m["role"] == "tool")

    # An attachment goes in, results come out with links only the owner can open.
    file_id = alice.upload("Продажи.csv", "a;b\n1;2\n".encode())
    answer = alice.cells(
        "import glob\nfrom hermes_tools import xlsx_write\n"
        "text = open(glob.glob('uploads/*.csv')[0], encoding='utf-8').read()\n"
        "rows = [r.split(';') for r in text.split()]\n"
        "print(xlsx_write('result.xlsx', rows=rows))\n"
        "open('Отчёт [1].txt', 'w', encoding='utf-8').write('secret of alice')",
        files=[(file_id, "Продажи.csv")],
    )
    links = dict(re.findall(r"- \[(.+?)\]\((/api/v1/files/[^)]+)\)", answer))
    expect("result files are linked", len(links) == 2 and "result.xlsx" in links, answer)
    expect("the attachment is not returned as a result", "uploads/" not in answer, answer)
    if len(links) == 2:
        text_link = next(v for k, v in links.items() if k != "result.xlsx")
        expect("owner downloads", alice.call("GET", text_link)[1] == b"secret of alice")
        expect("xlsx is valid", alice.call("GET", links["result.xlsx"])[1][:2] == b"PK")
        expect("another user cannot download", bob.call("GET", text_link)[0] == 404)

    offered = {t["function"]["name"] for t in last_request()["tools"]}
    expect("scans can be read", "vision_analyze" in offered, offered)

    # Only a run without progress is stopped, and one that never ends.
    slow = {"cells": ["print('step')"] * 4, "pause": 6}
    answer = alice.ask(json.dumps(slow))
    expect("a slow run that gets on is not stopped", "остановлен" not in answer, answer)
    answer = alice.ask(json.dumps({"cells": [], "pause": 27}))
    expect("a stalled run is stopped", "долго не отвечают" in answer, answer)
    name = "Итог 2025 (A+B) EN.docx"
    make = f"open({name!r}, 'w').write('x')\nopen('other.txt', 'w').write('x')"
    answer = alice.ask(json.dumps(slow | {"cells": [make] + slow["cells"] * 3}))
    expect("an endless run is stopped", "общее время" in answer, answer)
    expect("a stopped run links its files", f"[{name}](" in answer, answer)
    answer = alice.ask(json.dumps({"cells": [], "say": f"Готово. Файл: /workspace/{name}"}))
    expect("a named file of an earlier run is linked",
           f"[{name}](" in answer and "other.txt" not in answer, answer)
    alice.ask(f"/delete {name}")
    alice.ask("/delete other.txt")

    answer = alice.ask(json.dumps({"cells": ["print('step')"] * 30, "say": "Осталось проверить"}))
    expect("running out of steps is explained", "предел шагов" in answer and "вернули ошибку" not in answer, answer)

    # A rate limit is waited out; when it lasts, the person is told what to do.
    refused = {"cells": ["print('after the limit')"], "refuse": 5}
    alice.ask(json.dumps(refused))
    expect("a rate limit is waited out", "after the limit" in last_results(), last_results())
    answer = alice.ask(json.dumps(refused | {"refuse": 99}))
    expect("a lasting rate limit is explained", "лимит запросов" in answer, answer)
    dropped = {"cells": ["print('after the break')"], "drop": 2}
    alice.ask(json.dumps(dropped))
    expect("a broken connection is asked again", "after the break" in last_results(), last_results())
    answer = alice.ask(json.dumps(dropped | {"drop": 99}))
    expect("a lasting break is explained", "обрывает связь" in answer, answer)

    # A document is translated in place.
    answer = alice.cells(
        "from hermes_tools import docx_write, docx_read, docx_edit\n"
        "docx_write('old.docx', 'Отчёт за **2025** год')\n"
        "found = docx_read('old.docx', segments=True)['segments']\nprint(found)\n"
        "print(docx_edit('old.docx', 'new.docx', replace={found[0]['id']: 'Report for <1>2025</1>'}))\n"
        "print(docx_read('new.docx')['paragraphs'])"
    )
    results = last_results()
    expect("a document is changed in place",
           "Отчёт за <1>2025</1> год" in results and "['Report for 2025']" in results, results)
    expect("the changed document is linked", "[new.docx](" in answer, answer)
    alice.ask("/delete *.docx")

    # A video becomes a Word document with the spoken text and pictures.
    file_id = alice.upload("запись.avi", make_video())
    answer = alice.cells(
        "import glob\nfrom hermes_tools import docx_write, transcribe, video_frames\n"
        "video = glob.glob('uploads/*.avi')[0]\nspeech = transcribe(video, language='ru')\nprint(speech)\n"
        "shots = video_frames(video, times=[s['start'] for s in speech['segments']] + [1, 4])\nprint(shots)\n"
        "print(docx_write('manual.docx', blocks=[speech['segments'][0]['text']] + ["
        "{'type': 'image', 'path': f['path']} for f in shots['frames']]))",
        files=[(file_id, "запись.avi")],
    )
    results = last_results()
    expect("speech is transcribed", "меню заказов" in results and "exact" in results, results)
    expect("repeated frames are skipped", "'images_written': 2" in results, results)
    expect("the document is linked, the frames are not", "manual.docx" in answer and ".jpg" not in answer, answer)
    sent = last_request(9001)
    expect("the speech server gets its own key and model",
           sent["authorization"] == f"Bearer {SPEECH_KEY}" and sent["model"] == "speech-fixture", sent)
    expect("the speech server gets sound and settings",
           sent["bytes"] > 190_000 and sent["response_format"] == "verbose_json" and sent["language"] == "ru", sent)
    alice.ask("/delete uploads/*.avi")
    answer = alice.cells(
        "import os\nos.makedirs('a')\nfor i in range(12): open(f'a/{i}.txt', 'w').write('x')\n"
        "open('z.txt', 'w').write('x')"
    )
    expect("files at the top are listed first", "](" in answer and "[z.txt]" in answer, answer)
    alice.ask("/delete a")
    alice.ask("/delete z.txt")

    # The model does not see the links of earlier answers, or it would write such links itself.
    link = "[a\\_b.docx](/api/v1/files/0000/content?attachment=true)"
    earlier = [{"role": "user", "content": "first"},
               {"role": "assistant", "content": f"Done: {link}\n\n**Файлы:**\n\n- {link} (1.0 КБ)"}]
    alice.cells("print(1)", earlier=earlier)
    said = [m["content"] for m in last_request()["messages"] if m["role"] == "assistant"]
    expect("earlier links are not shown to the model", said[0] == "Done: a_b.docx", said)

    # Knowledge bases of Open WebUI are read with the rights of the person, by the Pipe.
    def knowledge(readers: list[WebUi], title: str, name: str, text: str | bytes) -> tuple[str, str]:
        grants = [
            {"principal_type": "user", "principal_id": reader.json("GET", "/api/v1/auths/")["id"], "permission": "read"}
            for reader in readers
        ]
        form = {"name": title, "description": title, "access_grants": grants}
        base = admin.json("POST", "/api/v1/knowledge/create", form)["id"]
        file = admin.upload(name, text if isinstance(text, bytes) else text.encode())
        # The slim image extracts no text from Word files: pass it.
        given = {"content": title} if isinstance(text, bytes) else {}
        admin.json("POST", "/api/v1/retrieval/process/file", {"file_id": file, **given})
        admin.json("POST", f"/api/v1/knowledge/{base}/file/add", {"file_id": file})
        return base, file

    def tool(name: str, /, **arguments) -> dict:
        return {"tool": f"mcp__openwebui__{name}", "arguments": arguments}

    knowledge([alice], "Регламенты", "отпуск.txt", "Заявление на отпуск подают за 14 дней.")
    hidden_base, hidden = knowledge([bob], "Личное", "секрет.txt", "Пароль Боба: СИНИЦА.")
    cells = [
        tool("list_knowledge_bases"), tool("query_knowledge_files", query="заявление на отпуск"),
        tool("view_knowledge_file", file_id=hidden), tool("grep_knowledge_files", pattern="СИНИЦА"),
        tool("query_knowledge_files", query="пароль", knowledge_ids=[hidden_base]),
    ]
    message = alice.wait_message(*alice.start_chat(json.dumps({"cells": cells})))
    request = last_request()
    results = last_results()
    offered = {t["function"]["name"] for t in request["tools"]}
    expect("knowledge tools are offered", "mcp__openwebui__query_knowledge_files" in offered, offered)
    expect("other Open WebUI tools are not",
           not any(w in n for n in offered for w in ("memory", "note", "search_web", "chat", "calendar")), offered)
    expect("a knowledge base is found and read", "Регламенты" in results and "за 14 дней" in results, results)
    expect("the knowledge of others is not", "Пароль Боба" not in results and "Личное" not in results
           and "Access denied" in results, results)
    expect("the sources are shown", "отпуск.txt" in json.dumps(message.get("sources"), ensure_ascii=False), message)
    expect("the status names the tool plainly", "mcp__" not in str(message.get("statusHistory")), message)
    def script(code: str) -> dict:
        """Run Python in a saved chat: only there Open WebUI gives its built-in tools."""
        return alice.wait_message(*alice.start_chat(json.dumps({"cells": [code]})))

    script(
        "from hermes_tools import kb_search, kb_read\n"
        "r = kb_search(['заявление на отпуск', 'vacation request'], exact=['14 дней', 'СИНИЦА'])\n"
        "print(r); print(kb_read(r['passages'][0]['file_id'], find=['заявления']))\n"
        f"print(kb_read('{hidden}'))")
    results = last_results()
    expect("a script searches in several wordings", "'found_by': 2" in results and "отпуск.txt:1" in results, results)
    expect("a script reads only what the person may", "СИНИЦА" not in results.replace("for \"СИНИЦА\"", "")
           and "Access denied" in results, results)
    _, template = knowledge([alice], "Шаблоны", "приказ.docx", small_docx("Приказ для {{ФИО}}"))
    message = script(
        "from hermes_tools import kb_save, docx_edit, docx_read\n"
        f"print(kb_save('{hidden}'))\n"
        f"path = kb_save('{template}')['path']; print(path)\n"
        "docx_edit(path, 'приказ Иванов.docx', find_replace={'{{ФИО}}': 'Иванов'})\n"
        "print(docx_read('приказ Иванов.docx')['paragraphs'])")
    results = last_results()
    expect("an original file is saved and filled in", "Приказ для Иванов" in results, results)
    expect("that of others is not", "Access denied" in results, results)
    shown = str(message.get("content"))
    expect("only the result is offered", "приказ Иванов.docx" in shown and f"{template}-" not in shown, shown)
    bob.wait_message(*bob.start_chat(json.dumps({"cells": [tool("view_knowledge_file", file_id=hidden)]})))
    expect("their owner reads it", "Пароль Боба" in last_results(), last_results())
    # A folder brings its own prompt, and narrows the knowledge to the bases attached to it.
    menu, _ = knowledge([alice], "Столовая", "меню.txt", "По четвергам в столовой борщ.")
    folder = alice.json("POST", "/api/v1/folders/", {"name": "Обеды", "data": {
        "system_prompt": "Отвечай как повар.",
        "files": [{"type": "collection", "id": menu, "name": "Столовая"}],
    }})["id"]
    cells = [tool("list_knowledge"), tool("query_knowledge_files", query="заявление на отпуск или борщ")]
    alice.wait_message(*alice.start_chat(json.dumps({"cells": cells}), folder=folder))
    system = str(last_request()["messages"][0]["content"])
    expect("the prompt of the folder is used", "Отвечай как повар." in system, system[-600:])
    results = last_results()
    expect("the knowledge of the folder is read", "Столовая" in results and "борщ" in results, results)
    expect("other bases are not mixed in", "за 14 дней" not in results, results)

    # Servers of MCP that the admin has connected; nobody can allow a call here.
    reader = alice.json("GET", "/api/v1/auths/")["id"]
    form = {"TOOL_SERVER_CONNECTIONS": [openwebui_mcp.connection(reader)]}
    admin.json("POST", "/api/v1/configs/tool_servers", form)
    valves = {"mcp_without_asking": "wiki_*, crm_search"}
    admin.json("POST", "/api/v1/functions/id/hsr_files/valves/update", valves)

    # The model's reasoning stays off the page until the admin turns it on.
    thinking = json.dumps({"cells": ["print(7)"], "think": "First I count."})
    for shown in (False, True):
        settings = {**valves, "show_reasoning": shown}
        admin.json("POST", "/api/v1/functions/id/hsr_files/valves/update", settings)
        found = alice.wait_message(*alice.start_chat(thinking))
        saved = json.dumps(found, ensure_ascii=False)
        expect(f"reasoning in a chat, shown: {shown}", ("First I count." in saved) == shown, saved[-800:])
        answer = alice.ask(thinking)
        expect(f"no reasoning in a plain answer, shown: {shown}",
               "First I count." not in answer and "reasoning" not in answer, answer[-800:])
    admin.json("POST", "/api/v1/functions/id/hsr_files/valves/update", valves)

    def crm_calls() -> list[str]:
        script = "import urllib.request as u; print(u.urlopen('http://127.0.0.1:9002/calls').read().decode())"
        return json.loads(run("docker", "exec", f"{project}-fake-1", "python", "-c", script))

    crm = ["server:mcp:crm"]
    cells = [tool("crm_delete", name="Иванов"), tool("crm_search", name="Петров")]
    alice.wait_message(*alice.start_chat(json.dumps({"cells": cells}), tools=crm))
    request, results = last_request(), last_results()
    offered = {t["function"]["name"] for t in request["tools"]}
    expect("tools of an MCP server are offered", "mcp__openwebui__crm_search" in offered, offered)
    expect("their names fit a model server", max(map(len, offered)) <= 64
           and any(n.startswith("mcp__openwebui__crm_a_tool") for n in offered), offered)
    system = str(request["messages"][0]["content"])
    expect("the model reads about them", "Clients are in the CRM." in system, system[-900:])
    expect("a listed tool is called", "CRM: search Петров" in results and "only text" in results, results)
    expect("another needs a permission", "did not allow" in results and crm_calls() == ["search Петров"], results)
    bob.wait_message(*bob.start_chat(json.dumps({"cells": cells}), tools=crm))
    offered = {t["function"]["name"] for t in last_request()["tools"]}
    expect("a server of others is not offered", not any("crm" in n for n in offered) and len(crm_calls()) == 1, offered)

    alice.cells("print(1)")
    offered = {t["function"]["name"] for t in last_request()["tools"]}
    expect("without a browser there are no such tools", not any("openwebui" in n for n in offered), offered)

    # Users are separated, and the provider key is not in the sandbox.
    probe = (
        "import glob, os\nfound = []\n"
        "for p in glob.glob('/proc/[0-9]*/environ'):\n"
        "    try: found.append(open(p, 'rb').read())\n"
        "    except OSError: pass\n"
        "print('KEY_SEEN=', any(b'CANARY' in f for f in found))\n"
        "print('FILES=', sorted(os.listdir('.')))"
    )
    bob.cells(probe)
    results = last_results()
    expect("bob sees an empty workspace", "FILES= []" in results, results)
    expect("provider key is not readable", "KEY_SEEN= False" in results, results)
    alice.cells(probe)
    expect("alice's files persist", "result.xlsx" in last_results(), last_results())
    asked = [m for m in last_request()["messages"] if m["role"] == "user"]
    expect("a new conversation starts without the previous one", len(asked) == 1, asked)

    script = "import urllib.request as u; print(u.urlopen('http://127.0.0.1:9000/authorizations').read().decode())"
    seen = json.loads(run("docker", "exec", f"{project}-fake-1", "python", "-c", script))
    expect("the provider gets the real key", set(seen) == {f"Bearer {UPSTREAM_KEY}"}, set(seen))

    # Network and container limits, checked from inside a sandbox.
    chosen = ["docker", "ps", "-q", "--filter", f"label=hsr-broker.instance={project}"]
    boxes = run(*chosen).split()
    expect("one sandbox per user", len(boxes) == 2, boxes)
    details = json.loads(run("docker", "inspect", *boxes))
    host = details[0]["HostConfig"]
    limited = (
        host["ReadonlyRootfs"] and host["CapDrop"] == ["ALL"] and host["Memory"] > 0
        and host["PidsLimit"] > 0 and not host["Binds"] and not host["PortBindings"]
    )
    expect("the sandbox is locked down", bool(limited), host)
    other = next(iter(details[1]["NetworkSettings"]["Networks"].values()))["IPAddress"]
    networks = json.loads(run("docker", "inspect", f"{project}-open-webui-1"))[0]
    webui = next(iter(networks["NetworkSettings"]["Networks"].values()))

    def curl(url: str) -> str:
        argv = ["curl", "-s", "-m", "3", "-o", "/dev/null", "-w", "%{http_code}", url]
        return run("docker", "exec", boxes[0], *argv, check=False).strip()

    expect("no internet", curl("http://1.1.1.1/") == "000")
    expect("no other sandbox", curl(f"http://{other}:8642/health") == "000")
    expect("no Open WebUI", curl(f"http://{webui['IPAddress']}:8080/health") == "000")
    expect("no host", curl(f"http://{webui['Gateway']}:{port}/health") == "000")
    expect("no broker control API", curl("http://broker:8080/v1/files") == "403")
    expect("the tools of Open WebUI need a token", curl("http://broker:8081/mcp") in ("401", "405"))
    expect("the model API needs a token", curl("http://broker:8081/v1/chat/completions") in ("401", "405"))

    # Nobody can answer a question asked through the API: the run goes on without waiting.
    started = time.monotonic()
    answer = alice.cells({"questions": [{"question": "Какой год?"}, {"question": "Какой месяц?"}]}, "print('WENT', 'ON')")
    expect("a question without a person is skipped", "Какой месяц?" in answer and "WENT ON" in last_results(), answer)
    expect("the model learns that it was skipped", "skipped" in last_results(), last_results())
    expect("a skipped question does not wait", time.monotonic() - started < 30, time.monotonic() - started)

    # The browser path: a saved chat, status events, a picture in the message and the Stop button.
    ticket = alice.upload("заметка.txt", b"from the browser")
    code = (
        "import glob\nprint(open(glob.glob('uploads/*заметка.txt')[0]).read())\n"
        "open('ui.txt', 'w').write('ui result')"
    )
    chat, reply_id = alice.start_chat(json.dumps({"cells": [code]}), [(ticket, "заметка.txt")])
    message = alice.wait_message(chat, reply_id)
    expect("a saved chat gets the answer and the link", "ui.txt](/api/v1/files/" in str(message.get("content")), message)
    expect("streamed text is shown once", str(message.get("content")).count("Ответ модели") == 1, message)
    expect("the attachment of a saved chat arrives", "from the browser" in last_results(), last_results())
    expect("progress is shown", "execute_code" in str(message.get("statusHistory")), message)

    pixel = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"
    look = json.dumps({"cells": ["import glob\nprint('IMAGES=', len(glob.glob('uploads/*.png')))"]})
    alice.ask([{"type": "text", "text": look}, {"type": "image_url", "image_url": {"url": pixel}}])
    expect("a picture is saved as a file", "IMAGES= 1" in last_results(), last_results())

    wait = json.dumps({"cells": ["import time\nfor _ in range(600): time.sleep(0.1)"]})
    chat, reply_id = alice.start_chat(wait)
    time.sleep(3)
    expect("the run is active", "ещё выполняется" in alice.cells("print(1)"))
    alice.json("POST", f"/api/tasks/chat/{chat}/stop", {})
    time.sleep(4)
    answer = alice.cells("print('AFTER', 'STOP')")
    expect("the Stop button ends the run", "ещё выполняется" not in answer, answer)

    alice.cells("import os\nos.symlink('/etc/passwd', 'link')")
    answer = alice.ask("/get link")
    expect("/get does not follow links", "/api/" not in answer, answer)

    # Commands.
    listing = alice.ask("/files")
    expect("/files", "result.xlsx" in listing and "Занято" in listing, listing)
    expect("/get", "/api/v1/files/" in alice.ask("/get result.xlsx"))
    expect("/get refuses to leave the workspace", "/api/" not in alice.ask("/get ../etc/passwd"))
    alice.cells("open('Отчёт за год 100%.txt', 'w').write('x')")
    saved = alice.ask("/get Отчёт за год 100%.txt").split("/api/v1/files/")[1].split("/")[0]
    name = alice.json("GET", f"/api/v1/files/{saved}")["filename"]
    expect("a Russian file name is kept", name == "Отчёт за год 100%.txt", name)
    alice.ask("/delete Отчёт за год 100%.txt")
    alice.ask("/delete result.xlsx")
    expect("/delete", "result.xlsx" not in alice.ask("/files"))

    alice.cells(
        "import os\nos.makedirs('m/deep', exist_ok=True)\n"
        "for p in ('a.tmp', 'b.tmp', 'm/c.tmp', 'm/deep/d.tmp', 'm/keep.txt', '[1].tmp', 'x.tmpl'):\n"
        "    open(p, 'w').write('x')"
    )
    listing = alice.ask("/files *.tmp")
    expect("/files with a mask", "a.tmp" in listing and "m/c.tmp" not in listing, listing)
    answer = alice.ask("/delete ?.tmp")
    expect("/delete with a mask", "Удалено файлов: 2" in answer and "b.tmp" in answer, answer)
    answer = alice.ask("/delete **/*.tmp")
    listing = alice.ask("/files")
    expect("/delete in all folders", "Удалено файлов: 3" in answer and ".tmp " not in listing, answer)
    expect("other files stay", "m/keep.txt" in listing and "x.tmpl" in listing, listing)
    expect("a mask without matches", "не подходит" in alice.ask("/delete *.tmp"))
    expect("a mask stays in the workspace", "Удал" not in alice.ask("/delete ../*"))
    made = alice.cells(
        "import os\nfor p in ('t1/x/y', 't2', 'keep/t3'):\n"
        "    os.makedirs(p, exist_ok=True)\n    open(p + '/f.txt', 'w').write('x')"
    )
    listing = alice.ask("/files t*/")
    expect("/files with folders", "t1/x/y/f.txt" in listing and "keep" not in listing, (made, listing))
    answer = alice.ask("/delete t*/")
    expect("/delete with folders", "папок: 2, файлов в них: 2" in answer, answer)
    answer = alice.ask("/delete m")
    expect("/delete of a folder", "папок: 1, файлов в них: 1" in answer, answer)
    listing = alice.ask("/files")
    expect("other folders stay", "keep/t3/f.txt" in listing and "m/keep.txt" not in listing, listing)

    # One run per user; a closed connection stops the run.
    slow = json.dumps({"cells": ["import time\nfor _ in range(600): time.sleep(0.1)"]})
    body = {"model": "hsr_files", "stream": True, "messages": [{"role": "user", "content": slow}]}
    connection = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    headers = {"Authorization": f"Bearer {alice.token}", "Content-Type": "application/json"}
    connection.request("POST", "/api/chat/completions", json.dumps(body), headers)
    reply = connection.getresponse()
    time.sleep(4)
    expect("a second run is refused", "ещё выполняется" in alice.cells("print(1)"))
    reply.close()
    connection.close()
    deadline = time.monotonic() + 40
    while "ещё выполняется" in (answer := alice.cells("print('again')")):
        if time.monotonic() > deadline:
            break
        time.sleep(1)
    expect("Stop ends the run", "ещё выполняется" not in answer and "**" not in answer, answer)

    # Limits do not break the next request.
    with concurrent.futures.ThreadPoolExecutor() as pool:
        big = pool.submit(alice.cells, "x = [bytes(50_000_000) + b'1' for _ in range(40)]\nprint(len(x))")
        fill = pool.submit(
            bob.cells,
            "import time\nwith open('big.bin', 'wb') as f:\n"
            "    for _ in range(40): f.write(bytes(1_000_000))\n"
            "for _ in range(200): time.sleep(0.1)",
        )
        expect("a cell without memory does not end the run", "Ответ модели" in big.result(), big.result())
        expect("the quota stops a run", "превысила допустимый размер" in fill.result(), fill.result())
    alice.cells("print('ALIVE', 6 * 7)")
    expect("works after memory exhaustion", "ALIVE 42" in last_results(), last_results())
    expect("a full workspace is explained", "/delete" in bob.cells("print(1)"))
    bob.ask("/delete big.bin")
    bob.cells("print('FREE', 6 * 7)")
    expect("works after cleaning", "FREE 42" in last_results(), last_results())

    argv = ["docker", "logs", f"{project}-hsr-broker-1"]
    logs = subprocess.run(argv, capture_output=True, text=True).stderr
    expect("the broker log has no tracebacks", "Traceback" not in logs, logs[-3000:])

    # Without a language the messages are Russian; with one they follow it, those of the broker too.
    said = [bob.ask("/files", language=code) for code in ("en-US", "de-DE", "ru-RU")]
    expect("the messages follow the language", ["used." in x for x in said] == [True, True, False]
           and ["Занято" in x for x in said] == [False, False, True], said)
    said = [bob.ask(text, language="en-US") for text in ("/get no.txt", "/delete *.none", "/clear")]
    expect("messages of the broker are in English", "File not found." in said[0] and "Nothing matches" in said[1]
           and "/clear yes" in said[2], said)
    answer = bob.cells("open('en.txt', 'w').write('x')", language="en-US")
    expect("an answer in English", "**Files:**" in answer and "1 B" in answer and "Файлы" not in answer, answer)
    answer = bob.ask(json.dumps({"cells": ["print('step')"] * 30, "say": "x"}), language="en-US")
    expect("a problem of a run in English", "step limit" in answer and "Работа" not in answer, answer)

    # Clearing asks first and touches only the person's own files.
    bob.cells("import os\nos.makedirs('d')\nopen('d/f.txt', 'w').write('x')\nos.chmod('d', 0o500)")
    answer = bob.ask("/clear")
    expect("/clear asks first", "/clear да" in answer and "d/f.txt" in bob.ask("/files"), answer)
    answer = bob.ask("/clear да")
    listing = bob.ask("/files")
    expect("/clear deletes everything", "очищена" in answer and "Файлов нет" in listing, answer)
    bob.cells("open('again.txt', 'w').write('x')")
    answer, listing = (bob.ask(text, language="en-US") for text in ("/clear yes", "/files"))
    expect("/clear yes deletes everything", "empty now" in answer and "No files." in listing, answer)
    bob.cells("open('new.txt', 'w').write('x')")
    expect("works after clearing", "new.txt" in bob.ask("/files"))
    expect("/clear leaves other users alone", "Отчёт" in alice.ask("/files"))
    user_id = bob.json("GET", "/api/v1/auths/")["id"]
    argv = ["bash", "-c", "printf '%s\\0%s' \"$1\" \"$2\" | sha256sum | cut -c1-32", "_", project, user_id]
    volumes = run("docker", "volume", "ls", "-q", "--filter", f"label=hsr-broker.workspace={project}")
    expect("the volume name in README is right", f"{project}-ws-{run(*argv).strip()}" in volumes, volumes)

    # Sandboxes that this broker does not know are removed, those of another broker are not.
    # The broker waits meanwhile: it could remove a network before its container exists.
    lost = {}
    run("docker", "pause", f"{project}-hsr-broker-1")
    for instance in (project, f"{project}-old", f"{project}-other"):
        name = lost[instance] = f"{instance}-{'0' * 8}"
        label = f"hsr-broker.instance={instance}"
        run("docker", "network", "create", "--label", label, name)
        run("docker", "run", "-d", "--name", name, "--label", label, "--network", name,
            "--entrypoint", "sleep", "pgvector/pgvector:pg17", "600")
    run("docker", "unpause", f"{project}-hsr-broker-1")
    time.sleep(8)
    alive = run("docker", "ps", "-a", "--format", "{{.Names}}").split()
    nets = run("docker", "network", "ls", "--format", "{{.Name}}").split()
    other = lost.pop(f"{project}-other")
    expect("lost sandboxes are removed", not any(n in alive or n in nets for n in lost.values()), alive)
    expect("those of another broker stay", other in alive and other in nets, alive)
    run("docker", "rm", "-f", other)
    run("docker", "network", "rm", other)

    # An idle sandbox goes away and the files stay.
    deadline = time.monotonic() + 60
    while run(*chosen).split() and time.monotonic() < deadline:
        time.sleep(1)
    expect("idle sandboxes are removed", not run(*chosen).split())
    networks = ["docker", "network", "ls", "-q", "--filter", f"label=hsr-broker.instance={project}"]
    # A network goes a moment after its container.
    while (left := run(*networks)).split() and time.monotonic() < deadline + 10:
        time.sleep(1)
    expect("their networks are removed", not left.split(), left)
    expect("files survive", "Отчёт" in alice.ask("/files"))


PLAIN_PIPE = """
class Pipe:
    async def pipe(self, body):
        return "plain"
"""


def browser_checks(port: int) -> None:
    admin = WebUi(port)
    for _ in range(150):
        try:
            if admin.call("GET", "/health", timeout=2)[0] == 200:
                break
        except OSError:
            pass
        time.sleep(1)
    person = {"name": "Admin", "email": "admin@example.com", "password": "synthetic-pass-1"}
    admin.token = admin.json("POST", "/api/v1/auths/signup", person)["token"]
    pipe = (ROOT / "deploy/openwebui/pipe.py").read_text(encoding="utf-8")
    for name, content in (("hsr_files", pipe), ("plain", PLAIN_PIPE)):
        form = {"id": name, "name": name.title(), "content": content, "meta": {"description": "t"}}
        admin.json("POST", "/api/v1/functions/create", form)
        admin.json("POST", f"/api/v1/functions/id/{name}/toggle", {})
    admin.json("POST", "/api/v1/models/create", {
        "id": "hsr_preset", "base_model_id": "hsr_files", "name": "Preset", "meta": {}, "params": {},
    })
    user = {"name": "carol", "email": "carol@example.com", "password": "synthetic-pass-1", "role": "user"}
    token = admin.json("POST", "/api/v1/auths/add", user)["token"]
    reader = WebUi(port, token).json("GET", "/api/v1/auths/")["id"]
    form = {"TOOL_SERVER_CONNECTIONS": [openwebui_mcp.connection(reader)]}
    admin.json("POST", "/api/v1/configs/tool_servers", form)
    # The rich text editor would change the JSON that the scripted model expects.
    settings = {"ui": {"richTextInput": False}}
    WebUi(port, token).json("POST", "/api/v1/users/user/settings/update", settings)
    script = (
        f"pip install -q --break-system-packages --root-user-action=ignore playwright=={PLAYWRIGHT} "
        '&& exec python /check.py "$@"'
    )
    output = run(
        "docker", "run", "--rm", "--network", "host", "--ipc", "host",
        "-v", f"{ROOT / 'compat/openwebui_browser.py'}:/check.py:ro",
        f"mcr.microsoft.com/playwright/python:v{PLAYWRIGHT}-noble",
        "bash", "-c", script, "_", f"http://127.0.0.1:{port}", token, check=False, timeout=600,
    )
    print(output, end="")
    expect("all browser checks ran", output.count("ok    browser") + output.count("FAIL  browser") >= 18, output)
    expect.failed += [line for line in output.splitlines() if line.startswith("FAIL")]


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--hsr-image", required=True)
    parser.add_argument("--webui-image", default="ghcr.io/open-webui/open-webui:v0.12.5-slim")
    parser.add_argument("--port", type=int, default=18099)
    parser.add_argument("--browser", action="store_true", help="check the chat page instead of the API")
    parser.add_argument("--https", action="store_true", help="reach the broker through an HTTPS proxy")
    args = parser.parse_args()
    project = f"hsre2e{secrets.token_hex(3)}"
    with tempfile.TemporaryDirectory(prefix="hsr-owui-") as directory:
        work = pathlib.Path(directory)
        shutil.copytree(ROOT / "deploy/openwebui", work / "hsr")
        make_certificates(work / "tls")
        (work / "docker-compose.yml").write_text(json.dumps({"services": {
            "open-webui": {
                "image": args.webui_image,
                "ports": [f"127.0.0.1:{args.port}:8080"],
                "depends_on": {"vectors": {"condition": "service_healthy"}},
                "environment": {
                    "WEBUI_SECRET_KEY": "synthetic", "OFFLINE_MODE": "true",
                    "ENABLE_OLLAMA_API": "false", "ENABLE_OPENAI_API": "false",
                    "BYPASS_MODEL_ACCESS_CONTROL": "true",
                    "RAG_EMBEDDING_ENGINE": "openai", "RAG_EMBEDDING_MODEL": "fixture",
                    # The slim image has no vector store of its own.
                    "VECTOR_DB": "pgvector", "PGVECTOR_DB_URL": "postgresql://postgres:synthetic@vectors/postgres",
                    "RAG_OPENAI_API_BASE_URL": "http://fake:9001/v1", "RAG_OPENAI_API_KEY": "synthetic",
                },
            },
            "vectors": {
                "image": "pgvector/pgvector:pg17", "environment": {"POSTGRES_PASSWORD": "synthetic"},
                "healthcheck": {"test": "pg_isready -h 127.0.0.1 -U postgres", "interval": "1s", "retries": 60},
            },
            "fake": {
                "image": "python:3.13-slim", "command": ["python", "-c", MODEL_SERVER],
                "volumes": [f"{ROOT / 'compat'}:/compat:ro", f"{work / 'tls'}:/tls:ro"],
                "environment": {"PYTHONDONTWRITEBYTECODE": "1"},
            },
        }}))
        (work / ".env").write_text("\n".join([
            f"HSR_BROKER_SECRET={secrets.token_hex(32)}",
            "HSR_UPSTREAM_BASE_URL=https://fake:9443/v1",
            "HSR_UPSTREAM_CA_FILE=./tls/ca.pem",
            f"HSR_UPSTREAM_API_KEY={UPSTREAM_KEY}",
            "HSR_UPSTREAM_MODEL=fixture",
            "HSR_STT_BASE_URL=http://fake:9001/v1",
            f"HSR_STT_API_KEY={SPEECH_KEY}",
            "HSR_STT_MODEL=speech-fixture",
            f"HSR_IMAGE={args.hsr_image}",
            f"HSR_BROKER_IMAGE={project}-broker",
            f"HSR_INSTANCE={project}",
            f"HSR_SUBNET_POOL=10.214.{76 if args.browser else 78 if args.https else 77}.0/24",
            "HSR_IDLE_SECONDS=20",
            "HSR_CLEANUP_SECONDS=3",
            f"HSR_CLEANUP_INSTANCES={project}-old",
            "HSR_WORKSPACE_MB=20",
            "HSR_MAX_MODEL_CALLS_PER_RUN=20",
            # The browser check answers a question later than this.
            f"HSR_STALL_SECONDS={15 if args.browser else 20}",
            f"HSR_RUN_SECONDS={15 if args.browser else 45}",
        ]))
        # The broker under a path: the proxy takes the path off, and without a proxy it is passed on.
        over = {}
        if args.https:
            (work / "nginx.conf").write_text(PROXY)
            address = {"HSR_BROKER_URL": "https://proxy/test/broker/v1", "SSL_CERT_FILE": "/tls/ca.pem"}
            over["open-webui"] = {"environment": address, "volumes": [f"{work / 'tls'}:/tls:ro"]}
            over["proxy"] = {
                "image": "nginx:1.29-alpine", "depends_on": ["hsr-broker"],
                "volumes": [f"{work / 'nginx.conf'}:/etc/nginx/conf.d/default.conf:ro",
                            f"{work / 'tls'}:/etc/nginx/tls:ro"],
            }
        elif not args.browser:
            address = {"HSR_BROKER_URL": "http://hsr-broker:8080/test/broker/v1/"}
            over["open-webui"] = {"environment": address}
        (work / "over.yml").write_text(json.dumps({"services": over}))
        compose = [
            "docker", "compose", "-p", project, "--project-directory", str(work),
            "-f", str(work / "docker-compose.yml"), "-f", str(work / "hsr/compose.hsr.yaml"),
            "-f", str(work / "over.yml"),
        ]
        try:
            run(*compose, "up", "-d", "--build", timeout=600)
            browser_checks(args.port) if args.browser else checks(project, args.port)
        except Exception:
            print(run(*compose, "logs", "--tail", "60", "open-webui", "hsr-broker", check=False))
            raise
        finally:
            if expect.failed:
                print(run(*compose, "logs", "--tail", "80", "hsr-broker", check=False))
            run(*compose, "down", "-v", "--rmi", "local", check=False)
            run("docker", "image", "rm", f"{project}-broker", check=False)
            label = f"label=hsr-broker.workspace={project}"
            volumes = run("docker", "volume", "ls", "-q", "--filter", label).split()
            if volumes:
                run("docker", "volume", "rm", *volumes, check=False)
    if expect.failed:
        raise SystemExit(f"failed: {', '.join(expect.failed)}")
    print("all checks passed")


if __name__ == "__main__":
    main()
