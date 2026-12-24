# Интерфейс расширений Hermes CLI (Rust)

Rust-версия Hermes запускает штатные сценарии без установленного Python. Пользовательские расширения и интеграции с Python работают через **изолированные внешние процессы с версионированными контрактами**, а не через загрузку Python-модулей внутрь процесса агента.

Поддерживаются пять точек расширения (основной бинарник — `hsr`; в ранних версиях до `v0.5.1` назывался `hermes`):

1. **Markdown-навыки (`skills/`)** — декларативные инструкции и справочные материалы.
2. **Пользовательские инструменты, ресурсы и промпты через MCP** — внешний процесс или HTTP-сервер (Python или любой другой язык) по JSON-RPC 2.0 (`stdio`, `Streamable HTTP` или legacy `sse`).
3. **Программные вычисления на Python (`execute_code`)** — постоянное ядро системного CPython (Linux, macOS, Windows) или встроенного песочного RustPython (по умолчанию на Windows, опционально `--features embedded-python` на Unix) с RPC-мостом `hermes_tools` и нативными Rust-хелперами (`xlsx`, `docx`, `pptx`, `pdf_read`).
4. **Программный запуск агента из Python (замена `AIAgent`)** — версионированный поток JSON Lines (`hsr chat --events-json`) и лёгкая Python SDK-обёртка.
5. **Локальный HTTP/SSE Runs API (`hsr gateway run`)** — сервис `POST /v1/runs`, `GET /v1/runs/{id}/events`, `/stop`, `/clarify` для внешних оркестраторов и релеев (с кэшем сжатия `conversation_history` по SHA-256 префиксу).

---

## 1. Markdown-навыки (`skills/`)

Формат навыков эталона сохранён полностью: каталог навыка с файлом `SKILL.md` (YAML frontmatter `name`, `description`, `metadata.hermes.*`), а также вспомогательными подкаталогами (`references/`, `templates/`, `scripts/`, `assets/`).

- **Поиск и приоритет**: доверенный проект (`skills.project_discovery`, `skills.trusted_project_dirs`), `skills/` выбранного профиля, `skills.create_dir`, `skills.external_dirs`.
- **Настройки**: `skills.auto_load`, `skills.template_vars` (`${HERMES_SKILL_DIR}`, `${HERMES_SESSION_ID}` для уже сохранённой сессии), `skills.config.*`, `skills.disabled`, `skills.index_desc_limit`.
- **Инструменты**: `skills_list`, `skill_view`, `skill_manage` (в порте каждая запись через `skill_manage` запрашивает подтверждение).
- **Намеренное отличие**: `skills.inline_shell` (выполнение `` !`cmd` `` при чтении `SKILL.md`) **не исполняется** — CLI печатает предупреждение и оставляет текст как есть, чтобы файл навыка не мог запускать команды в обход политики одобрений.

---

## 2. Пользовательские инструменты и ресурсы на Python (MCP)

Основной способ добавить собственные инструменты на Python — подключить их как MCP-сервер в `config.yaml` выбранного профиля. Клиент реализует MCP JSON-RPC 2.0 (`protocolVersion: 2025-06-18`) поверх `stdio`, `Streamable HTTP` и legacy `sse`.

Пример конфигурации профиля (`<HERMES_HOME>/config.yaml`) с готовым примером [python_mcp_plugin.py](../examples/extensions/python_mcp_plugin.py):

```yaml
mcp_servers:
  pyext:
    command: python3
    args:
      - "-I"
      - "/path/to/examples/extensions/python_mcp_plugin.py"
    env:
      PLUGIN_TOKEN: "${PLUGIN_TOKEN}"
    timeout: 60
    connect_timeout: 10
```

### Контракт и гарантии

- **Имена инструментов**: `mcp__<сервер>__<инструмент>` (очистка `[^A-Za-z0-9_]` → `_`, обрезка свыше 64 символов с 8-значным хешем SHA-256). При объявлении `capabilities.resources` и `tools.resources != false` автоматически добавляются `mcp__<сервер>__list_resources` и `mcp__<сервер>__read_resource`.
- **Ограничение доступа к профилю и окружению**: дочерний процесс получает только минимальный список базовых переменных (`PATH`, `HOME`, `USER`, `LOGNAME`, `LANG`, `LC_ALL`, `TERM`, `SHELL`, `TMPDIR`/`TEMP`/`TMP` и Windows-эквиваленты) плюс явный словарь `mcp_servers.<имя>.env`. Ключи модели (`HERMES_API_KEY`, `OPENAI_API_KEY` и т. п.), `HERMES_HOME` и посторонние переменные родителя процессу плагина не передаются.
- **Отмена и очистка процессов**: при `Ctrl+C`, отмене через локального владельца или таймауте вызова CLI отправляет серверу `notifications/cancelled` (`{"requestId": <id>, "reason": "caller cancelled"}`) и после завершения хода останавливает всю группу процессов сервера (включая порождённых потомков).
- **Отсутствие интерпретатора**: если `command` (например `python3` или указанный виртуальный интерпретатор) не найден, `hermes` не падает — он выводит предупреждение `MCP server "<имя>" is unavailable: ...` (в `--events-json` это событие `warning`), пропускает этот сервер и продолжает ход со встроенными инструментами и остальными серверами.
- **Поддержанные возможности**: `tools/list`, `tools/call`, `resources` (`tools.resources`, включая подписки `resources/subscribe`/`unsubscribe` и буфер `notifications/resources/updated`), `prompts` (`tools.prompts`), отложенная загрузка через `tool_search` (`defer: true` / `tools.tool_search.defer_mcp: true`), живой прогресс `notifications/progress` (с редакцией секретов), `notifications/tools/list_changed`, автоматический выключатель (3 сбоя подряд → пауза 30 с), per-server подтверждения (`trust: full|untrusted`, `approval: off|writes|ask|bool`, оба fail-closed), opt-in `sampling/createMessage` (bool или `{enabled, max_rpm, timeout, max_tokens_cap, model, allowed_models}`, до 5 вызовов за tool call, без инструментов), opt-in `elicitation/create` (bool или `{enabled}`, через `Clarify`, в non-interactive → `decline`), интерактивный OAuth-вход `hsr auth login mcp:<сервер>` (RFC 9728 / RFC 8414 / RFC 7591 DCR / PKCE S256, хранение `0600` в `<профиль>/mcp_oauth/<сервер>.json`), кэш медиа-блоков `MEDIA:` и бинарных ресурсов (`<профиль>/cache/documents`), дисковый spillover крупных ответов (`<профиль>/cache/spillover`, `<persisted-output>`), постоянный пул `McpPool` с авто-переподключением упавших stdio-серверов (`ensure_healthy`) и обновлением истёкшей HTTP-сессии.
- **Намеренные отличия от эталона**: `sampling` и `elicitation` по умолчанию **выключены** (`false`, opt-in на сервер; в эталоне включены по умолчанию), пауза выключателя 30 с (в эталоне 60 с), MCP OAuth требует `https://` для всех endpoint-ов, кроме loopback, а серверные `initialize.instructions` добавляются в системный промпт (с очисткой невидимых символов и лимитом 4 000 знаков) только для доверенных серверов (для `trust: untrusted` исключаются).

---

## 3. Программные вычисления на Python (`execute_code`)

Инструмент `execute_code` поддерживает два бэкенда с общим RPC-мостом `hermes_tools`, который пересылает вызовы обратно в Rust через обычную таблицу инструментов (с теми же одобрениями, `approvals.deny`, редактированием секретов и проверками путей) и предоставляет нативные Rust-хелперы `xlsx_read`/`xlsx_write`, `docx_read`/`docx_write` (с картинками PNG/JPEG/GIF: блок `image` или строка `![подпись](файл.png)`), `pptx_read`/`pptx_write`, `pdf_read`:

- **Системный CPython** (по умолчанию на Linux, macOS и Windows при наличии `python3` / `python.exe` в `VIRTUAL_ENV`, `CONDA_PREFIX` или `PATH`):
  - на Unix — обмен по сокетной паре (дескриптор 3) в своей группе процессов;
  - на Windows — обмен по локальному TCP `127.0.0.1` с 256-битным токеном (ограниченное чтение рукопожатия 4096 байт) и очисткой дерева процессов через Win32 Job Object.
  - Каждая ячейка требует подтверждения `RunCode` (по политике `approvals.code`, кроме `--yolo` / `approvals.mode: off`).
- **Встроенное песочное ядро RustPython** (`embedded_python.rs`):
  - на Windows включено всегда — используется автоматически при отсутствии системного Python или при `HERMES_PYTHON_ENGINE=embedded`;
  - на Linux и macOS вынесено за опциональную Cargo-фичу `--features embedded-python` (релизные и дефолтные сборки Linux/macOS собираются без RustPython для компактности бинарника). Если в сборке без этой фичи явно задать `HERMES_PYTHON_ENGINE=embedded` (или `rustpython`), инструмент возвращает явную ошибку (fail-closed) и не откатывается молча на системный `python3`.
- **Границы RustPython**: `code_execution.read_scope: workspace` разрешает читать только рабочую папку, временную папку ядра, а в профиле — `skills/`, `cache/documents/` и `cache/spillover/` (по умолчанию для HTTP API), `system` — любые незащищённые файлы (по умолчанию в остальных режимах). `/proc`, `/sys`, `/dev` и `/run` закрыты всегда. `code_execution.max_memory_mb` (по умолчанию 2048, `0` — без лимита) ограничивает память процесса ядра в Linux и Windows: при превышении ядро завершается, следующая ячейка получает новое. На системный Python и `terminal` эти настройки не действуют.
- **Строгий режим системного Python**: задайте `HERMES_PYTHON_ENGINE=system` (или `cpython`) в окружении процесса либо в `.env` профиля, либо `code_execution.python_engine: system` в `config.yaml` (приоритет: переменная окружения процесса > `.env` профиля > `config.yaml`). В этом режиме `execute_code` и `browser_exec` никогда не откатываются на встроенный RustPython и при отсутствии рабочего системного Python возвращают явную ошибку (fail-closed).
- **Границы доступа**: окружение фильтруется как в `terminal` — ключи моделей (`HERMES_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY` и др.) не передаются.
- **Отсутствие интерпретатора**: при отсутствии системного Python (и без встроенного fallback) инструмент не роняет процесс, а возвращает структурированный ответ `{"status": "error", "error": "...", "tool_calls_made": 0, "duration_seconds": 0}`.
- **Платформы**: Linux, macOS и Windows.

### Аудио и видео (`media`)

Набор `media` добавляет два инструмента, доступных и модели, и коду в `execute_code`. Ни в один набор по умолчанию он не входит: его нужно назвать в `platform_toolsets`. Нужен `ffmpeg` в `PATH`; в Docker-образе `-embedded` он есть.

- `transcribe` — текст записи с таймкодами. Звук уходит на сервер из раздела `stt` частями до 5 минут.
- `video_frames` — кадры видео в JPEG. Новый кадр сохраняется, только если картинка изменилась.

```yaml
platform_toolsets:
  cli: [hermes-cli, media]
stt:
  provider: custom
  base_url: https://speech.example.com/v1
  model: whisper-large-v3
  api_key: ${STT_API_KEY}
  timeout: 300
  # allow_http: true   # разрешить http:// не только на этой машине; ключ и звук пойдут без шифрования
```

---

## 4. Программная интеграция из Python (вместо `AIAgent`)

Вместо прямого импорта `from run_agent import AIAgent` внешние Python-приложения запускают бинарник `hermes` в режиме версионированного потока событий:

```bash
hermes chat --events-json -q "Прочитай fixture.txt" --save-session
```

Флаг `--events-json` требует `-q`/`--query`, автоматически включает `--oneshot` (без интерактивных вопросов в терминале) и пишет в `stdout` строго по одному JSON-объекту на строку (NDJSON) с полем `"version": 1`. Работает как напрямую, так и через локального владельца `hermes owner`.

### Протокол событий (`version: 1`)

| `event` | Поля | Когда отправляется |
| --- | --- | --- |
| `text` | `text: string` | Потоковый фрагмент ответа модели |
| `tool_started` | `name: string` | Начало вызова встроенного или MCP-инструмента |
| `tool_finished` | `name: string`, `succeeded: bool` | Завершение вызова инструмента |
| `fallback` | `model: string` | Переключение на резервный маршрут |
| `context_compressed` | `reason: "overflow" \| "midturn" \| "skipped"` | Сжатие истории до хода или внутри хода |
| `iteration_limit` | `limit: int` | Исчерпан бюджет итераций, запрошена сводка |
| `warning` | `message: string` | Предупреждение (например, недоступный MCP-сервер или отключённое редактирование секретов) |
| `usage` | `input_tokens: int`, `output_tokens: int` | Суммарные токены завершённого хода |
| `session` | `id: string` | Идентификатор сохранённой или продолженной сессии |
| `cancelled` | `exit_code: 130` | Ход прерван по `SIGINT` |
| `error` | `message: string` | Ошибка подготовки запроса или исполнения хода |
| `done` | `exit_code: int`, `status: "completed" \| "iteration_limit" \| "cancelled" \| "error"` | Заключительное событие каждого запуска |

### Python SDK-обёртка

Готовая обёртка без сторонних зависимостей находится в [examples/extensions/hermes_sdk.py](../examples/extensions/hermes_sdk.py):

```python
from examples.extensions.hermes_sdk import HermesClient

client = HermesClient(
    binary="/path/to/hermes",
    profile_home="/path/to/isolated-profile",
    workdir="/path/to/project",
)

first = client.run_turn(
    "Прочитай fixture.txt",
    save_session=True,
    on_event=lambda ev: print(ev.event, ev.data),
)
second = client.run_turn(
    "Продолжи разбор",
    resume=first.session_id,
)
```

- **Изоляция профиля**: `HermesClient` формирует минимальное окружение дочернего процесса (не пробрасывает случайные ключи и чужой `HERMES_HOME` из окружения вызывающего процесса) и привязывает вызов к явному `profile_home` или `profile` (`-p`).
- **Отмена**: `TurnHandle.cancel()` или `cancel_event: threading.Event` отправляют `SIGINT` процессу `hermes` (при подключении через `hermes owner` сигнал передаётся владельцу, освобождается аренда SQLite и отменяются активные MCP-вызовы), возвращается событие `cancelled` и код `130`.
- **Отсутствие бинарника**: при недоступном пути к `hermes` выбрасывается `HermesBinaryNotFoundError`.

---

## 5. Плагины эталона с зависимостью от внутренних Python-объектов

Плагины Python-эталона, которые импортируют внутренние классы или регистрируют колбэки в памяти процесса Python, не загружаются в Rust CLI напрямую. Ниже перечислены категории таких расширений и требуемые изменения:

| Категория плагина в эталоне | Зависимость от внутренних Python-объектов | Статус в Rust CLI | Требуемые изменения |
| --- | --- | --- | --- |
| Markdown-навыки (`skills/*/SKILL.md`) | Нет (кроме `inline_shell`) | Поддержано | Без изменений; вынести команды из `inline_shell` в явный инструмент или MCP-сервер |
| Пользовательские инструменты (`tools/registry.py`, `register_tool`) | Внутренний реестр инструментов и контекст `AIAgent` | Замена через MCP | Обернуть инструмент в MCP-сервер (`stdio` или `Streamable HTTP`) и подключить в `mcp_servers` |
| Скрипты, вызывающие `AIAgent.run_conversation` | Класс `AIAgent`, синхронные Python-колбэки событий | Замена через `--events-json` / SDK | Перейти на `hermes chat --events-json` или [hermes_sdk.py](../examples/extensions/hermes_sdk.py); при необходимости хранить историю в профиле через `--save-session` / `--resume` |
| Хуки жизненного цикла (`plugins/`, `hooks/`: `pre_tool_call`, `post_turn` и др.) | Прямая мутация сообщений, аргументов и состояния `AIAgent` в памяти | Не поддержано | Перенести проверку/логику во внешний MCP-инструмент, политику `approvals.*` или обёртку поверх `--events-json` (хуки мутации внутри цикла хода в CLI не предусмотрены) |
| Плагины памяти (`memory_provider`, `holographic`, `fact_store`) | Python-интерфейс `MemoryProvider`, прямое чтение контекста хода | Не поддержано | Оставаться на встроенной памяти `MEMORY.md`/`USER.md` или вынести внешнее хранилище фактов в MCP-сервер (с инструментами поиска/записи) |
| Платформенные адаптеры (Telegram, Discord, Slack и др.) | `plugins/platforms/`, `gateway/` | Частично (`hsr gateway run` HTTP/SSE API готов; адаптеры — этап 6) | Для HTTP/SSE-интеграций использовать `hsr gateway run`; платформенные адаптеры переносятся на этапе 6 (или подключаются внешним мостом поверх `hsr gateway run` / `--events-json` / `hsr owner`) |
| Пользовательские провайдеры LLM (`providers/`) | Классы адаптеров и хуки модификации тела/сообщений | Частично (`providers:` / `custom_providers:`, NVIDIA NIM, Bedrock, Vertex и встроенный OAuth поддержаны) | Для OpenAI/Anthropic/Responses-совместимых API описать маршрут в `providers:` (`base_url`, `extra_body`, `extra_headers`); NVIDIA NIM и встроенные OAuth-провайдеры (`openai-codex`, `nous`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`) работают из коробки; произвольные Python-классы адаптеров требуют реализации в `hermes-runtime` или локального HTTP-прокси |
| Расширения CLI/TUI (`quick_commands`, кастомные slash-команды, `display.*`) | Внутренний цикл `cli.py` / Ink TUI | Не поддержано | Использовать внешние shell-алиасы или обёртку поверх CLI; для `quick_commands` и `inline_shell` требуется отдельное решение по политике подтверждений |

---

## Проверка

Сквозной набор тестов для всех пунктов контракта находится в [compat/test_extensions.py](../compat/test_extensions.py):

```bash
cargo build --locked -p hermes-cli
python3 -m unittest -v compat.test_extensions
```
