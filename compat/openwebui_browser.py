"""Browser part of openwebui_e2e.py: deploy/openwebui/loader.js and temporary chats in Chromium.

Runs in the Playwright container. Arguments: the Open WebUI address and the token of a user.
"""

import json
import sys

from playwright.sync_api import sync_playwright

BUTTON = "#model-selector-model-button"


def main(address: str, token: str) -> None:
    with sync_playwright() as playwright:
        context = playwright.chromium.launch().new_context(locale="en-US")
        # Without a language the container's browser breaks the dates of the page.
        context.add_init_script(
            f"localStorage.token = {json.dumps(token)}; localStorage.locale = 'en-US'"
        )
        page = context.new_page()
        uploads: list[str] = []

        def seen(request) -> None:
            if request.method == "POST" and "/api/v1/files/" in request.url:
                uploads.append(request.url.rpartition("process=")[2])

        page.on("request", seen)

        def check(name: str, passed: bool, detail: object = "") -> None:
            print(("ok    " if passed else "FAIL  ") + name, "" if passed else detail, flush=True)

        def attach(name: str) -> None:
            file = {"name": name, "mimeType": "text/plain", "buffer": b"from the browser"}
            page.locator("input[type=file]").first.set_input_files(file)
            page.wait_for_timeout(1500)

        def upload(name: str, processed: bool) -> None:
            before = len(uploads)
            attach(f"{name}.txt")
            got = uploads[before:]
            check(f"browser upload: {name}", got == [str(processed).lower()], got)

        def choose(model: str) -> None:
            page.locator(BUTTON).first.click()
            page.locator(f'button[data-value="{model}"]').click()
            page.wait_for_timeout(700)
            page.keyboard.press("Escape")

        def send(text: str) -> None:
            page.locator("#chat-input").click()
            page.keyboard.insert_text(text)
            page.keyboard.press("Enter")

        def go(url: str) -> None:
            page.goto(url)
            try:
                page.wait_for_selector(BUTTON)
            except Exception:
                check(f"browser: the chat page opens at {url}", False, page.inner_text("body"))
                raise
            page.wait_for_timeout(1500)

        go(f"{address}/?models=hsr_files")
        upload("hsr", False)
        send(json.dumps({"cells": ["open('browser.txt', 'w').write('x')"]}))
        try:
            page.get_by_role("link", name="browser.txt").wait_for(timeout=60_000)
            answered = True
        except Exception:
            answered = False
        check("browser: hsr answers about an unprocessed file", answered, page.inner_text("body"))
        chat = page.url
        # The command comes with an attachment, and it must still be a command.
        attach("with a command.txt")
        send("/files")
        try:
            page.get_by_text(" used.").first.wait_for(timeout=30_000)
            listed = True
        except Exception:
            listed = False
        check("browser: a command with an attachment", listed, page.inner_text("body"))
        # Questions of the model: a choice, a typed answer after the run limit, and a closed form.
        ask = {"questions": [
            {"question": "По какому столбцу считать?", "choices": ["Сумма", "Количество"]},
            {"question": "За какой год?"},
        ]}
        send(json.dumps({"cells": [ask, "open('asked.txt', 'w').write('x')"]}))

        def shown(locator, seconds: int = 30) -> bool:
            try:
                locator.last.wait_for(timeout=seconds * 1000)
                return True
            except Exception:
                return False

        option = page.get_by_role("button", name="Количество")
        typed = page.get_by_placeholder("Type your answer")
        offered = shown(option)
        if offered:
            option.last.click()
        check("browser: a question with choices", offered and shown(page.get_by_text("За какой год?")),
              page.inner_text("body"))
        page.wait_for_timeout(18_000)  # longer than HSR_STALL_SECONDS
        typed.last.fill("2025")
        page.get_by_role("button", name="Submit answers").last.click()
        check("browser: the run goes on after a late answer",
              shown(page.get_by_role("link", name="asked.txt")), page.inner_text("body"))
        quotes = page.locator("blockquote").all_inner_texts()
        check("browser: questions and answers stay in the chat",
              any("Количество" in q for q in quotes) and any("2025" in q for q in quotes), quotes)
        page.wait_for_timeout(1500)
        send(json.dumps({"cells": [{"questions": [{"question": "Ещё вопрос?"}]}]}))
        asked = shown(typed)
        if asked:
            page.get_by_role("button", name="Cancel").last.click()
        check("browser: a closed form skips the question",
              asked and shown(page.get_by_text("no answer")), page.inner_text("body"))
        page.wait_for_timeout(1500)
        # A tool of an MCP server: allowed until the end of the answer, once, and refused.
        def call(name: str, client: str) -> dict:
            return {"tool": f"mcp__openwebui__crm_{name}", "arguments": {"name": client}}

        def press(label: str, client: str) -> bool:
            button = page.get_by_role("button", name=label)
            if not shown(page.get_by_text(f"name: {client}")) or not shown(button):
                return False
            button.last.click()
            page.wait_for_timeout(1000)
            return True

        go(f"{address}/?models=hsr_files&tools=server:mcp:crm")
        send(json.dumps({"cells": [
            call("search", "Anna"), call("search", "Boris"), call("delete", "Clara"),
            call("delete", "Dmitri"), "open('called.txt', 'w').write('x')",
        ]}))
        check("browser: an MCP call waits for a permission", press("Allow this tool", "Anna"),
              page.inner_text("body"))
        check("browser: another tool asks again", press("Allow once", "Clara"), page.inner_text("body"))
        check("browser: a call allowed once asks again", press("Decline", "Dmitri"), page.inner_text("body"))
        check("browser: the answer goes on after a refusal",
              shown(page.get_by_role("link", name="called.txt")), page.inner_text("body"))
        page.wait_for_timeout(1500)
        choose("plain")
        upload("switched to another model", True)
        choose("hsr_files")
        upload("switched back", False)
        go(f"{address}/?models=plain")
        upload("another model", True)
        go(f"{address}/?models=hsr_files,plain")
        upload("both models", True)
        go(chat)
        upload("saved chat", False)
        go(f"{address}/?models=hsr_preset")
        upload("workspace model", False)

        go(f"{address}/?models=hsr_files&temporary-chat=true")
        attach("temporary.txt")
        send("hi")
        try:
            page.get_by_text("Open a regular chat").wait_for(timeout=30_000)
            warned = True
        except Exception:
            warned = False
        check("browser: a temporary chat explains the missing file", warned, page.inner_text("body"))

        # A person whose browser is Russian and who has never chosen a language.
        context = playwright.chromium.launch().new_context(locale="ru-RU")
        context.add_init_script(f"localStorage.token = {json.dumps(token)}")
        page = context.new_page()
        go(f"{address}/?models=hsr_files")
        send("/files")
        check("browser: Russian messages in a Russian interface", shown(page.get_by_text("Занято")),
              page.inner_text("body"))


if __name__ == "__main__":
    main(*sys.argv[1:])
