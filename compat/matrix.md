# Матрица совместимости Hermes Agent и Rust-портов

Эталон для работы — `NousResearch/hermes-agent@2f8c1e7ed051c311af4f3b3ca0f8976b9c40839b`. Кандидаты — `Lumio-Research/hermes-agent-rs@9a145877cacfde43efa07115536b71c51344de75` и `sheawinkler/hermes-agent-ultra@4f83eedf9cfafa82d81b3f2ea8ada0027536c99a` (`v0.22.0`). Статусы опираются на исходники и указанные ниже сравнительные запуски.

P0 относится к первому CLI-релизу, P3 — к заключительному этапу gateway и платформенных интеграций. [План миграции](../docs/superpowers/plans/2026-11-21-hermes-agent-rust-migration.md)

| Приоритет | Возможность | Исходник эталона | Проверка | Статус |
| --- | --- | --- | --- | --- |
| P0 | CLI, один ход и потоковый ответ | `hermes_cli/`, `agent/conversation_loop.py` | Локальный провайдер, сравнение запросов и событий | Сверены обычный ход, сводка при исчерпании бюджета, отмена и обрыв потока |
| P0 | Вызовы инструментов и подтверждения | `model_tools.py`, `tools/file_tools.py`, `tools/terminal_tool.py`, `tools/approval.py` | Чтение, поиск, точечная замена, локальная команда, подтверждение, отмена | Проверены Rust CLI и локальный владелец на Linux. Команды с подтверждением проверены также на macOS |
| P0 | Настройки и секреты профиля | `hermes_cli/config.py`, `hermes_constants.py` | Два временных профиля, пустые значения, секреты и приоритет настроек | Сверены чтение для `chat` и значения после записи вложенных полей YAML |
| P0 | SQLite и FTS5, история и сжатие | `persistence/sqlite/` | Копия старой и текущей `state.db`, поиск, архивные поколения, `--resume` | Схемы 32 и 33 читаются напрямую; `sessions migrate` и `profile migrate` безопасно мигрируют любую раннюю схему `v1..v32` (включая v0.15 оригинала и legacy FTS v0/v1/v2) в каноническую схему 33 с FTS 3 и побайтовой проверкой истории |
| P0 | Память и prompt | `agent/system_prompt.py`, `tools/memory_tool_store.py` | Снимки prompt, порядок инструкций, кеширование и сжатие | Сверены инструкции проекта, файлы памяти и стабильность снимка при `--resume` |
| P0 | Локальный владелец сессий CLI | `gateway/session_authority.py`, `persistence/sqlite/` | Локальный процесс, отмена, restart и `--resume` | Проверен на Unix-сокете |
| P0 | OpenAI-compatible | `hermes_cli/runtime_provider.py`, `agent/` | SSE, tool calls, таймаут, retry, fallback и проверка TLS | Системные корни TLS и проверка имени хоста подтверждены на Linux, включая резервный маршрут |
| P0 | Релизные сборки CLI Linux x86_64 | Rust CLI и Python-эталон | Debian GNU, Alpine musl, живой HTTPS и замеры на loopback | [Сборки и замеры проверены](#релизная-проверка-и-замеры-cli) |
| P2 | Anthropic, Codex и остальные провайдеры | `providers/`, `agent/{anthropic,bedrock,vertex}_adapter.py`, `hermes_cli/auth*.py` | Фикстуры запросов, streaming, OAuth и live smoke | Anthropic Messages (API-ключ и OAuth с заголовками/префиксом/отображением `mcp__*`), OpenAI Responses (`prompt_cache_key`/`reasoning`/`include`), 32 именованных провайдера по ключу, NVIDIA NIM (снятие `name`/`tool_name` с `role: "tool"`), OAuth-провайдеры (`openai-codex`, `nous`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`, MCP OAuth) с чтением, обновлением и интерактивным входом `hsr auth login|status|refresh|logout` (PKCE + RFC 8628 device-code), AWS Bedrock (Converse REST + SigV4/Bearer + guardrail + Mantle Responses) и Google Vertex AI (RS256 Service Account JWT + ADC) сверены с эталоном (`compat/create_providers_remainder_corpus.py`, `compat/test_providers_remainder.py`, `compat/test_auth_and_browser.py`). Мультимодальная передача изображений (`image_url` → `image` base64/url в Anthropic с объединением смежных `user`-ходов, `input_image` в Responses, нативные `image.source.bytes` в Bedrock Converse) проверена интеграционными тестами. Скрипт облачного live smoke `compat/live_provider_smoke.py` добавлен и проверен на mock-сервере |
| P2 | MCP, browser, web, voice и среды исполнения | `tools/mcp_tool.py`, `tools/environments/`, `tools/` | Контракты протоколов, отмена, очистка процессов | MCP stdio, Streamable HTTP и устаревший `transport: sse` проверены на фикстурах (список, вызов, ошибки, таймаут, окружение, очистка группы процессов на Linux, сессия и заголовки HTTP, кэш `MEDIA:`/документов, дисковый spillover `<persisted-output>`, ресурсы и промпты). Отмена вызова (`notifications/cancelled`), обновление истёкшей сессии (повтор только для `readOnlyHint`), возобновление потока по `Last-Event-ID`, ресурсы и остаток MCP сверены с записью эталона (`compat/create_mcp_corpus.py`, `compat/create_mcp_remainder_corpus.py`). `web_search` и `web_extract` проверены на имитаторах для Tavily, SearXNG, Brave, Perplexity, Exa, Parallel, Firecrawl, Keenable, xAI, DuckDuckGo (`ddgs`, HTML без Python), `openai-native` (1:1 встроенный `{"type": "web_search"}` на Responses), бесплатного режима без ключей с кольцевым failover (`Exa/Parallel/Firecrawl/Keenable`) и политики сайтов `check_website_access` (`security.website_blocklist`, до запроса и на редиректах), с записями эталона (`compat/create_web_*_corpus.py`, `create_web_remainder_corpus.py`). `vision_analyze`, `image_generate` (FAL.ai), `text_to_speech` (OpenAI/xAI/DeepInfra/Mistral/ElevenLabs/`type: command`) и `x_search` (xAI Responses) проверены интеграционными тестами. Браузерный стек (`browser_supervisor`, `browser_connect`, живой `/browser connect|status|disconnect`, `browser_cdp` включая `frame_id`, `browser_dialog`, `browser_exec` с локальным аутентифицированным HTTP→CDP мостом, `browser_vault` на Fernet AES-128-CBC + HMAC-SHA256 + RFC 6238 TOTP) проверен на mock CDP WebSocket-сервере (`compat/test_auth_and_browser.py`). Управляемый шлюз Nous и голосовой ввод (STT) не реализованы |
| P2 | Навыки и плагины | `skills/`, `agent/skill_utils.py`, `tools/skills_tool.py`, `plugins/` | Discovery, lifecycle hooks, Python API и изоляция | Сверены индекс Markdown-навыков, `skill_view` и `skill_manage`. Задокументирован интерфейс расширений ([docs/extensions.md](../docs/extensions.md)), проверены `hermes chat --events-json` (`version: 1`), Python SDK-обёртка и Python MCP-плагин (`compat/test_extensions.py`: события, отмена, изоляция профиля/окружения, отсутствие интерпретатора). Хуки жизненного цикла и плагины с зависимостью от внутренних Python-объектов не загружаются внутрь процесса (см. раздел ниже) |
| P2 | Локальный cron, Kanban, делегирование и batch | `cron/`, `tools/delegate_tool.py`, `batch_runner.py` | Миграция, таймзоны, рестарт и вывод результатов | Cron: разбор расписаний и расчёт следующего запуска сверены с эталоном на 323 случаях (DST, зоны); `add`, `edit`, `run`, `pause`, `resume` (`--at`, `--run-now`), `remove`, `tick`, `cancel`, `status`, `runs`/`history`, `incidents [list\|ack]`, `notepad`, `doctor` и инструмент агента `cronjob_manage` работают на общем с Python формате `jobs.json`, `executions.db`, `notepad.db` и `cancels/` (146 шагов + корпус `compat/create_cron_remainder_corpus.py`, 56 сквозных тестов `compat/test_cron.py`). Поддержаны скрипты (`--script` в `<профиль>/scripts/`, `--no-agent`, `--interpreter`, wake-gate), навыки (`--skill`), мониторы (`--monitor-script`, `--monitor-url` с SSRF-защитой и `website_blocklist`) и `workdir`. Доставка вне `local` (этап 6 gateway), `context_from`/`continuity` и переопределение `provider`/`base_url` отклоняются явно. Kanban и batch не проверены |
| P3 | Канонический gateway | `gateway/session_authority.py`, `tui_gateway/contracts/` | Канонический протокол, переподключение, approvals, `runtime_epoch`, отказ после захвата | Не проверено |
| P3 | Существующие TUI и Desktop, ACP, dashboard и API server | `ui-tui/`, `apps/desktop/`, `apps/shared/`, `acp_adapter/`, `web/` | Сквозные сценарии каждого заявленного клиента | API server (`hsr gateway run`, `platforms.api_server` HTTP/SSE Runs API: `/health`, `/v1/runs`, `/events`, `/stop`, `/clarify`) реализован и проверен (`gateway.rs`, `compat/test_gateway.py`). Существующие TypeScript TUI/Electron Desktop, ACP и dashboard не проверены |
| P3 | Telegram, Discord, Slack и другие внешние платформы | `plugins/platforms/`, `gateway/` | Имитация платформы, авторизация, повторы, треды и доставка cron | Не проверено |

## Матрица CLI (`hsr`, актуально на `v0.7.28` / `main`)

Что входит в текущую сборку `hsr` (профиль по умолчанию `~/.hsr`) и что нет. «Проверено» значит, что сквозной тест запускает настоящий `hsr` на временном профиле и локальном имитаторе провайдера (`compat/test_*.py`, `cargo test`); «не поддержано» значит, что функции нет и команда или ключ отвечает ошибкой либо игнорируется, как указано.

### Команды

| Команда | Что делает | Статус |
| --- | --- | --- |
| `hsr --version` / `-V` | Печатает версию сборки `hsr`. | Проверено (`compat/test_cli.py`) |
| `hsr setup [--portal] [--non-interactive]` | Интерактивный мастер настройки профиля: создаёт полное дерево каталогов, стартовые файлы, `config.yaml`, `.env`, `state.db` v33 + FTS3, настраивает провайдер/модель/секреты и синхронизацию встроенных навыков. | Проверено (`compat/test_setup.py`) |
| `hsr model` | Показ и быстрое переключение провайдера и модели по умолчанию. | Проверено (`compat/test_setup.py`) |
| `hsr doctor [--json] [--fix]` | Диагностика каталогов профиля, `config.yaml`, секретов, БД, локального владельца и применённых/несовпавших записей `extra_body`. | Проверено (`compat/test_setup.py`, `compat/test_cli.py`) |
| `hsr skills [sync \| list \| ...]` | Загрузка, синхронизация и просмотр встроенных Markdown-навыков в выбранном профиле. | Проверено |
| `hsr chat -q <запрос>` | Один ход, потоковый ответ, инструменты. `--oneshot` запрещает вопросы человеку; `--events-json` выводит версионированный NDJSON (`version: 1`). | Проверено |
| `hsr` / `hsr chat` (без `-q`) | Интерактивный диалог в двух режимах: полноэкранный `tui` (по умолчанию при запуске на TTY, `ratatui` + `crossterm`: верхний статус-бар с токенами и индикатором контекстного окна, лента Markdown + карточки статусов инструментов с живыми таймерами и предпросмотром, выделение мышью с авто-копированием и `/copy`, прокрутка колесом мыши, палитра `/` и `@`, многострочный ввод с Kitty keyboard protocol и вставкой `Ctrl+V`/`Shift+Insert`, интерактивные модалки `approval`, `clarify` и `/sessions`) и потоковый `inline` (стартовый баннер, потоковый Markdown + подсветка кода, спиннер и бейджи инструментов с таймингом, `rustyline` 18 с автодополнением `/` и `@` и `Ctrl+V`, нативная прокрутка). Переключение `--ui <auto\|inline\|tui\|plain>`, `HERMES_UI`, `ui.mode` или `/ui [inline\|tui\|plain]`; автоматический `plain`-fallback для pipe/`TERM=dumb`/`NO_COLOR`. Контекстные ссылки `@file`/`@folder`/`@diff`/`@staged`/`@git`/`@url`, локальный `!<cmd>` и команды `/help`, `/new`, `/sessions`, `/resume`, `/model`, `/compress` (`/compact`), `/yolo`, `/retry`, `/ui`, `/browser`, `/skills`, `/<skill>`, `/clear`, `/reset`, `/undo`, `/copy`, `/exit`. | Проверено (`compat/test_repl.py`, `compat/test_console_ui.py`, `compat/test_chat_meta.py`, `TestBackend`) |
| `chat --save-session`, `--resume <id>`, `--continue` | Сохранение хода, продолжение сессии с арендой SQLite, последняя сессия CLI. | Проверено, включая `SIGKILL` посреди хода и отмену |
| `chat --yolo`, `approvals.mode: off` | Одобрять всё, кроме `approvals.deny` и пола детектора (hardline). | Проверено |
| `hsr sessions list \| show \| search \| migrate` | Чтение схем 32 и 33, поиск FTS5, миграция копии любой ранней схемы `v1..v32` (и legacy FTS) → 33 с FTS 3. | Проверено |
| `hsr profile check \| migrate` | Опись профиля и проверенная копия для перехода (Linux). | Проверено |
| `hsr cron list \| add \| edit \| pause \| resume \| run \| cancel \| remove \| status \| runs \| incidents \| notepad \| doctor \| tick \| preview` | Чтение и изменение `jobs.json`, ручной запуск, отмена живого запуска, однократный проход планировщика, журнал выполнений, инциденты, блокнот, диагностика. Поддержаны скрипты (`--script`, `--no-agent`, `--interpreter`), навыки (`--skill`), мониторы (`--monitor-script`, `--monitor-url`) и `workdir`. | Проверено на Linux, macOS и Windows (`File::try_lock`). Доставка вне `local`, `context_from` и `--provider` отклоняются явно |
| `hsr config set <ключ> <значение>` | Запись во вложенные поля `config.yaml` (комментарии не сохраняются). | Проверено |
| `hsr auth login \| status \| refresh \| logout` | Интерактивный OAuth-вход (PKCE + локальный callback и RFC 8628 device-code) для `openai-codex`, `nous`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`, сохранение токена `anthropic` в `.env`, проверка статуса без вывода секретов, обновление и выход. | Проверено (`compat/test_auth_and_browser.py`) |
| `hsr browser connect \| status \| disconnect` | Обнаружение локального Chromium CDP (`9222`/`9229`/`9333`), явный URL/порт, опциональный запуск (`--launch`/`--headless`), сохранение `browser.cdp_url` (`--save`) и проверка вкладок; в REPL/TUI доступно через `/browser connect|status|disconnect` с мгновенным включением `browser_*` инструментов. | Проверено (`compat/test_auth_and_browser.py`) |
| `hsr gateway run [--host] [--port] [--key]` | Локальный HTTP/1.1 + SSE Runs API (`platforms.api_server`, по умолчанию `127.0.0.1:8642`): `GET /health`, обязательный Bearer-ключ ≥ 16 символов, проверка `Host`/`Origin`/`Content-Type: application/json`, лимиты заголовков/таймаутов/параллелизма (10 прогонов), `POST /v1/runs`, `GET /v1/runs/{id}`, `GET /v1/runs/{id}/events` (full replay + live tail + `: keepalive`), `POST /v1/runs/{id}/stop` (обрывает запрос к модели, инструмент с его процессами, подагентов и ожидание в очереди; частичный ответ сохраняется; непустая `conversation_history` заменяет историю сессии на этот запуск, в `state.db` пишутся только сообщения запуска), `POST /v1/runs/{id}/clarify` (`409` при повторе/устаревшем вопросе; ответ передаётся модели как есть, включая слово `skip`, пустой ответ пропускает вопрос). `POST /v1/runs/{id}/approval` не реализован: опасные команды, требующие интерактивного одобрения, отклоняются (если не включены `approvals.mode: off` / allowlist). | Проверено (`gateway.rs`, `compat/test_gateway.py`) |
| `hsr owner` | Локальный процесс-владелец сессий (Unix-сокет на Linux/macOS и аутентифицированный loopback TCP на Windows; протокол v1 + v2, встроен в автономный `hsr-gui`). | Проверено (`compat/test_owner_v2.py`) |
| `-p/--profile` | Выбор профиля; сессии одного профиля не видны другому. | Проверено |
| Остальные команды Python (`update`, `plugins`, платформенные адаптеры `gateway` и др.) | | Не поддержаны |

### Инструменты по умолчанию (набор `hermes-cli`)

| Инструмент | Условие | Примечание |
| --- | --- | --- |
| `read_file`, `search_files` | всегда | Пути ограничены рабочей папкой, защищённые пути скрыты; при явном абсолютном `path` внутри рабочей папки `search_files` возвращает абсолютные пути (как эталон); `read_file` дополнительно допускает чтение файлов в `<профиль>/cache/{spillover,documents}`, извлекает документы (`.ipynb`, `.docx`, `.xlsx`, `.pptx`, `.pdf`, `.db`/`.sqlite`/`.sqlite3`, до 50 МБ) и автоматически прикрепляет локальные изображения (PNG/JPEG/GIF/WebP, `is_image: true`) в мультимодальном ходе (подавляется при `agent.image_input_mode: "text"`). Для `.pdf` при отсутствии, ошибке или таймауте внешнего `pdftotext` (в т.ч. всегда на Windows) используется встроенный pure-Rust разбор (`pdf_extract.rs`: `ToUnicode` CMap, `/Encoding`/`/Differences`, PDF 1.5+ `/ObjStm`, Form XObject `Do`, кэш потоков, бюджеты 64 МБ распаковки / 10 МБ текста / 10 000 `Do` / 250 000 записей CMap / 20 с с пометкой усечения и отчётом `[NEEDS OCR]` для сканированных страниц; сложная вёрстка и таблицы без текстового слоя требуют OCR) |
| `write_file`, `patch` | Linux, macOS и Windows, есть кому одобрить | Атомарная запись через `openat`/`renameat`/`linkat` на Unix и `file_tools/windows.rs` (`MoveFileExW`) на Windows; блокируется перезапись бинарных документов и SQLite sidecar (`-wal`/`-shm`/`-journal`) |
| `terminal` | Linux, macOS и Windows | Без человека предлагается, помеченная детектором команда отклоняется, если `single_query_mode`/`cron_mode` не `approve`. На Linux и macOS: файлы инициализации оболочки (`terminal.shell_init_files`), сохранение экспортированных переменных и рабочего каталога (`TERMINAL_LOCAL_PERSISTENT`, по умолчанию включено; снимки в памяти), `background=true`, `pty=true` (реальный POSIX PTY), `notify_on_complete` и `watch_patterns`. На Windows: `cmd.exe /D /C` с проверкой `workdir` и очисткой всего дерева процессов через Win32 Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) |
| `process_manage` | вместе с `terminal` | Фоновые процессы (только Unix): `list`, `poll` (включая `acknowledge=true`), `log`, `wait`, `kill`, интерактивные `write`/`submit`/`close` для PTY и доставка `[BACKGROUND PROCESS NOTIFICATION]` в ход (`turn.rs`) |
| `execute_code` | есть кому одобрить (на Unix вместе с `terminal`; на Windows и без `python3` работает встроенный RustPython) | Постоянное ядро: внешний `python3` (Unix, каждый запуск одобряется отдельно) или встроенное песочное ядро **RustPython** (`embedded_python.rs`, Windows / Unix без `python3` / `HERMES_PYTHON_ENGINE=embedded`, с Windows stdlib/NTFS hardening: `nt._path_splitroot`, `_sandbox_winapi`, непересекающиеся `O_*` + `O_TEMPORARY`, защита NTFS ADS `::$DATA` и хвостовых пробелов/точек, проверка `ToolPolicy` для `http_request` и блокировка cross-origin `307`/`308`) + 6 нативных Rust-хелперов `xlsx_read`/`xlsx_write`, `docx_read`/`docx_write`, `pptx_read`/`pptx_write` с атомарной записью, защитой путей с учётом активного профиля, подтверждением записи и бюджетом распаковки ZIP 50 МБ |
| `delegate_task` | глубина `< delegation.max_spawn_depth` (по умолчанию 1) | Параллельные подагенты со своим маршрутом, таймаутом `delegation.child_timeout_seconds`, уникальными `subagent_id`, одиночным `goal`, вложенностью `max_spawn_depth` и управлением `list`/`steer`/`stop`/`continue` (в не-oneshot сессиях) |
| `memory`, `todo_list`, `session_search`, `clarify` | профиль и хранилище доступны; `clarify` нужен человек | |
| `skills_list`, `skill_view`, `skill_manage` | навыки включены | `skills_list` и `skill_view` доступны и при пустом каталоге: навык, добавленный во время сессии, виден со следующего запуска (подагенты их не получают). `skill_manage` управляется политикой `approvals.skills` (по умолчанию `off`, опционально `ask` с запоминанием `Always`) и ведёт append-only журнал аудита `.curator_ledger.jsonl` + content-addressed бэкапы `.curator_backups/blobs/` (`skills.ledger`, `skills.ledger_max_bytes`, без записи при откате `batch`) |
| `web_search`, `web_extract` | настроен бэкенд | Tavily, Perplexity, Exa, Parallel, Firecrawl (с ключом, своим сервером или без ключа), Keenable (с ключом или без ключа), xAI (поиск), DDGS (поиск по HTML без Python), `openai-native` (поиск через встроенный инструмент Responses), SearXNG (поиск), Brave (поиск). Бесплатный режим без ключей для Exa/Parallel/Firecrawl/Keenable с кольцевым failover (`web.keyless_fallback`, `web.provider_tier.<v>: free\|paid\|auto`) и политика сайтов `security.website_blocklist` (`check_website_access`, включая редиректы) сверены с эталоном. На пустом конфиге без ключей и без явного `web.keyless_fallback: true` инструменты остаются скрыты; управляемый шлюз Nous и OAuth Codex (вход) не поддержаны |
| `browser_cdp`, `browser_dialog`, `browser_exec`, `browser_vault` | задан endpoint DevTools или выполнен `/browser connect` (`browser_vault` отложен за `tool_search`) | Постоянный CDP-супервизор (`browser_supervisor.rs`), живой `/browser connect|status|disconnect` (`browser_connect.rs`), маршрутизация `frame_id` в `browser_cdp`, перехват нативных и JS-bridge диалогов (`browser_dialog`), изолированный `python3 -I` через аутентифицированный локальный HTTP→CDP мост (`browser_exec` с проверкой приватных URL/cloud metadata и скриншотами в `_hermes_multimodal_images`), и зашифрованное Fernet-хранилище с TOTP, exact-origin guard и подтверждением оплаты (`browser_vault`) |
| MCP (`mcp__<сервер>__<инструмент>`) | `mcp_servers` | Имена и ответы `tools/call` как в эталоне (сверено с записью), таймаут вызова 300 с или `timeouts.mcp.tool_call`; сохранённые сессии с прежними именами `mcp_<сервер>_<инструмент>` воспроизводятся, но вызов под старым именем неизвестен. stdio, Streamable HTTP и устаревший `transport: sse` (same-origin `endpoint`), постоянный пул `McpPool` между ходами в REPL/owner/GUI/gateway с авто-переподключением (`ensure_healthy`) и фильтрацией `tools.include`/`tools.exclude`, отмена вызова, обновление истёкшей сессии, возобновление потока, ресурсы (`tools.resources`) и промпты (`tools.prompts`). Блоки `image`/`audio` кэшируются как `MEDIA:<путь>`, двоичные ресурсы — в `<профиль>/cache/documents`, крупные ответы свыше `tool_budget.mcp_result_size_chars` (по умолчанию 50 000, жёсткий потолок 2 000 000 знаков для текста и `structuredContent`) вытесняются в `<профиль>/cache/spillover` (`<persisted-output>`), доступные для `read_file`. Поддержана загрузка и обновление Bearer-токенов MCP OAuth из `<профиль>/mcp_oauth/<сервер>.json` и `auth.json`; `sampling`, elicitation и подписки на события не поддержаны |
| `tool_search`, `tool_describe`, `tool_call` | всегда | Мост к инструментам, скрытым набором или мостом |
| `cronjob_manage` | профиль доступен, разрешён набором (по умолчанию за мостом `tool_search`) | Создание/редактирование/список/пауза/возобновление/удаление/запуск/отмена локальных cron-заданий; `model`/`provider`/`base_url` от модели не принимаются; отключён внутри cron-запусков без `cron.allow_agent_scheduling: true` |
| `vision_analyze` | `vision.native: true` (по умолчанию) или настроен маршрут `auxiliary.vision` | Локальные файлы (в пределах рабочей папки / кэша профиля), `data:` URL и `http(s)` URL (с SSRF-защитой `url_safety::is_safe_url` и `security.website_blocklist` до запроса и на редиректах); нативное прикрепление в основной ход (`_hermes_multimodal_images` снимается из сохранённого JSON) или отдельный вызов `auxiliary.vision` |
| `image_generate` | задан `FAL_KEY` | Каталог моделей FAL.ai (`fal-ai/flux-2/klein/9b`, `fal-ai/flux-2-pro`, `fal-ai/z-image/turbo`, `fal-ai/nano-banana-pro`), фильтрация параметров по белому списку, скачивание в кэш/файл и возврат `MEDIA:<путь>` |
| `text_to_speech` | настроен HTTP-ключ (`OPENAI_API_KEY`/`XAI_API_KEY`/`DEEPINFRA_API_KEY`/`MISTRAL_API_KEY`/`ELEVENLABS_API_KEY`) или локальный `tts.providers.<name>.type: command` | Без потерь текста (чанкинг без тихой обрезки), защита от `MEDIA:`-инъекций в `output_path`, проверка `voice_id`, возврат `MEDIA:<путь>` |
| `x_search` | задан `XAI_API_KEY` или `xai-oauth` в `auth.json` | Поиск в X через xAI `/responses` с `{"type": "x_search"}`, клиентская проверка дат (`YYYY-MM-DD`, `from <= to`) и списков хендлов (до 10, взаимоисключение), повтор на 429/5xx, `citations`/`inline_citations` и флаг `degraded` |
| Голосовой ввод (STT), `fact_store`, Kanban, `computer_use` | | Не поддержаны |

### Форматы профиля

| Файл | Чтение | Запись |
| --- | --- | --- |
| `config.yaml`, `.env` | Разбор по правилам эталона (`${VAR}`, именованные провайдеры, камелКейс-ключи записи провайдера). Битый YAML отвергается, а не заменяется настройками по умолчанию | Только `hermes config set` и `command_allowlist` при ответе «always» |
| `state.db` (SQLite, схемы 32 и 33, FTS5) | Да | Схема 33 с FTS 3; 32 читается и мигрируется копией |
| `SOUL.md`, проектные инструкции, `memories/{MEMORY,USER}.md` | Да | `memory` пишет атомарно под блокировкой |
| `skills/`, внешние каталоги, проектные навыки | Да | `skill_manage` |
| `cron/jobs.json`, `cron/output/` | Да | Под общей с Python блокировкой, атомарно |
| `auth.json`, `mcp_oauth/<сервер>.json` | Да (включая внешние `~/.codex/auth.json` и `~/.qwen/oauth_creds.json`) | Атомарная запись с правами `0600` при обновлении токенов OAuth |
| `vault/vault.key`, `vault/vault.json.enc` | Да (Fernet AES-128-CBC + HMAC-SHA256, совместимо с Python `cryptography.fernet`) | Атомарная запись с правами `0600`, никогда не перезаписывает ключ поверх существующего шифротекста |
| Профили Python-плагинов | | Не поддержаны |

### Режимы провайдера

| Режим | Как включается | Статус |
| --- | --- | --- |
| OpenAI-compatible Chat Completions | `provider: custom` (по умолчанию), именованный провайдер из `providers:`/`custom_providers:` | Проверено; без ключа уходит заглушка `no-key-required` |
| OpenAI Responses и Codex OAuth | `api_mode: codex_responses`, `provider: openai-codex` (`codex`, `chatgpt`), `xai-oauth` | Проверено на имитаторе (`prompt_cache_key`, `reasoning`, `include`, `text.verbosity`, потоковый текст и tool calls, `store: false`, обновление JWT в `auth.json`, интерактивный вход `hsr auth login codex`); воспроизведение зашифрованных reasoning-блоков не поддержано |
| Anthropic Messages и Anthropic OAuth | `provider: anthropic` (`ANTHROPIC_API_KEY`, `ANTHROPIC_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`), `minimax-oauth` | Проверено на имитаторе (текст, tool use, повтор 529, обрыв; OAuth Bearer + заголовки `anthropic-beta`/`user-agent`/`x-app`, системный префикс Claude Code и двустороннее переименование инструментов `mcp__*`) |
| NVIDIA NIM | `provider: nvidia` (`nvidia-nim`, `nim`, `build-nvidia`, `nemotron`), `NVIDIA_API_KEY`, `NVIDIA_BASE_URL` | Проверено сквозным CLI-тестом; снимает `name`/`tool_name` с сообщений `role: "tool"` без изменения остальных ролей |
| OAuth-провайдеры | `openai-codex`, `nous` (`nous-portal`, `portal`), `xai-oauth`, `qwen-oauth`, `minimax-oauth` | Проверено на корпусе эталона и имитаторе OAuth refresh (атомарное обновление `auth.json` с правами `0600`, allowlist HTTPS-хостов Nous) и интерактивного входа `hsr auth login` (`compat/test_auth_and_browser.py`) |
| AWS Bedrock (Converse + Mantle) | `provider: bedrock` (`aws`, `aws-bedrock`, `amazon-bedrock`), `AWS_BEARER_TOKEN_BEDROCK` или IAM SigV4 / `~/.aws/credentials`, `bedrock.{region,guardrail}` | Проверено на корпусе эталона и сквозным CLI-тестом (чистый Rust SigV4, Converse REST `/model/<encoded>/converse`, `guardrailConfig`, кеш-токены, 400 `ContextOverflow`, Mantle Responses для голых `openai.gpt-5.4`/`gpt-6-*`) |
| Google Vertex AI | `provider: vertex` (`vertex-ai`, `google-vertex`), `VERTEX_ACCESS_TOKEN` или SA JSON / gcloud ADC, `vertex.{project_id,region,credentials_path}` | Проверено на корпусе эталона и сквозным CLI-тестом (чистый Rust RS256 JWT для `service_account` и refresh для `authorized_user`) |
| Именованные провайдеры по ключу | 32 профиля эталона с авторизацией по ключу (в их числе deepseek, openrouter, zai, gemini, kimi-coding, fireworks, alibaba, ai-gateway, xai); ключ, адрес, режим и переопределение адреса берутся из эталона (`compat/create_provider_fixture.py`) | Сверены с эталоном. Поля, которые хуки эталона добавляют без настройки рассуждений, отправляются; не отправляются зависящие от модели поля и идентификатор сессии (`unsent` в `profiles.json`) |
| Резервные маршруты, отдельный маршрут сжатия и подагентов | `fallback_providers`, `auxiliary.compression`, `delegation.*` | Проверено |
| Ключи `agent.*`, `compression.*`, `security.*`, `platforms.api_server` | `compression.model_thresholds`, `max_attempts`, `target_ratio`, `tail_mode`, `min_tail_user_messages`; `agent.reasoning_effort`, `reasoning_overrides` (маршрут `custom`), `text_verbosity` (Responses), `stall_guards`, `intent_ack_continuation`, `image_input_mode: "text"`; `security.redact_phone_numbers`; `TERMINAL_LOCAL_PERSISTENT`; `platforms.api_server` | Сверены с эталоном (`compat/create_config_keys_fixture.py`, `compat/create_request_fixture.py`, `compat/create_local_persistent_corpus.py`, `compat/create_stall_guards_corpus.py`). Ответы модели очищаются от секретов перед сохранением, как в эталоне; локальная оболочка сохраняет экспортированные переменные между командами сессии (`TERMINAL_LOCAL_PERSISTENT`, по умолчанию `true`); `agent.stall_guards` (по умолчанию `true`) добавляет замечания при повторе одинаковых вызовов/циклов, заменяет повторяющиеся крупные ответы инструментов (`>= 512` символов) ссылкой и повторно запрашивает модель (до 2 раз) при обещании продолжить без вызова инструментов или (при активном `agent.intent_ack_continuation`) при вырожденном фрагменте после работы инструментов; `agent.image_input_mode: "text"` подавляет inline-вложения `_hermes_multimodal_images` в результатах инструментов; `platforms.api_server` настраивает `hsr gateway run`. Не поддержаны: `verify_on_stop`, `run_budget_seconds`, `service_tier`, `reasoning_echo`, `terminal.persistent_shell` (в эталоне относится только к SSH). Подробности и расхождения: [план](../docs/superpowers/plans/2026-11-22-config-compat-fixes.md) |
| Интерактивный OAuth-вход (`hsr auth login`) | PKCE + локальный callback (`openai-codex`, `xai-oauth`) и RFC 8628 device-code (`openai-codex --device`, `nous`, `qwen-oauth`, `minimax-oauth`, `xai-oauth --device`), токен `anthropic` | Проверено на локальных имитаторах (`compat/test_auth_and_browser.py`); облачный live smoke — `compat/live_provider_smoke.py` |

### Операционные системы

| Возможность | Linux | macOS | Windows |
| --- | --- | --- | --- |
| Чат, сессии, память, MCP, web, cron | Да | Да | Да (включая запись `cron/jobs.json`, `cron tick` на `File::try_lock` и зелёный CI `CLI & runtime (Windows)`) |
| Запись файлов (`write_file`, `patch`) | Да | Да | Да (атомарно через `file_tools/windows.rs`, `MoveFileExW`) |
| `execute_code` + Office-хелперы (`xlsx`/`docx`/`pptx`) | Да (`python3` и встроенный RustPython) | Да (`python3` и встроенный RustPython) | Да (встроенный RustPython + нативные Office-хелперы) |
| Локальный владелец (`hsr owner`) и GUI (`hsr-gui`) | Да (Unix-сокет; GNU и musl) | `owner` да (Unix-сокет); GUI-релиз не собирается | Да (аутентифицированный loopback TCP; `hsr-gui.exe` + опциональная Authenticode-подпись) |
| `terminal` | Да (POSIX + PTY + `TERMINAL_LOCAL_PERSISTENT`) | Да (POSIX + PTY + `TERMINAL_LOCAL_PERSISTENT`) | Да (`cmd.exe /D /C` с подтверждением и очисткой дерева процессов через Win32 Job Object) |
| `process_manage` | Да | Да | Нет (Unix-only) |
| Детектор опасных команд | Да | Да (включая `osascript`) | Базовые POSIX-правила работают; Windows-специфичные пути не разбираются |

## Результаты чтения исходников

- Эталон использует `state.db`, SQLite schema version 33, независимую версию FTS и таблицы `runtime_epoch` и `session_admissions`. [Схема upstream](https://github.com/NousResearch/hermes-agent/blob/2f8c1e7ed051c311af4f3b3ca0f8976b9c40839b/persistence/sqlite/_schema_ddl.py)
- Lumio `SessionPersistence::new` открывает `sessions.db` и создаёт отдельную схему с `created_at`, `updated_at` и `platform`. Следовательно, автоматическую совместимость с профилями эталона считать неподтверждённой. [Исходник Lumio](https://github.com/Lumio-Research/hermes-agent-rs/blob/9a145877cacfde43efa07115536b71c51344de75/crates/hermes-agent/src/session_persistence.rs)
- Ultra `SessionPersistence::new` также открывает `sessions.db`. Совместимость остальных путей доступа и миграции требует отдельной проверки. [Исходник Ultra](https://github.com/sheawinkler/hermes-agent-ultra/blob/v0.22.0/crates/hermes-agent/src/session_persistence.rs)
- Lumio указывает эталон `v2026.4.13`, Ultra в своей опубликованной матрице указывает upstream `5e51b123f32b7f6a51fbd5759e89ba5146ce4003`. Эти проверки относятся к другим версиям upstream. [Lumio README](https://github.com/Lumio-Research/hermes-agent-rs/blob/9a145877cacfde43efa07115536b71c51344de75/README.md), [матрица Ultra](https://github.com/sheawinkler/hermes-agent-ultra/blob/v0.22.0/docs/parity/parity-matrix.md)

Сравнительный тест `session_import.rs` на свежем профиле Python для Lumio завершился ошибкой `no such table: messages`. `load_session` открыл `sessions.db`, отсутствовавший в исходном профиле. Пять собственных модульных тестов `session_persistence` Lumio прошли, однако они создают профиль Lumio и не проверяют импорт профиля Python. Общий запуск с фильтром `session_persistence` был прерван во время последующего property-теста, поэтому результат относится только к этим пяти модульным тестам. Команды воспроизведения приведены в `compat/README.md`.

Тот же тест для Ultra завершился несовпадением результатов. `load_session` вернул пустой список вместо двух сообщений Python. Это подтверждает расхождение конкретного API хранения, а проверка штатной команды `--resume` остаётся отдельной задачей.

Проверка собранных CLI показала, что оба порта отклоняют `hermes chat --resume compat-session` как неизвестный параметр. У Ultra есть отдельная команда `resume`. При её запуске в терминале на чистом профиле Python она завершилась ошибкой отсутствующего каталога `sessions/`, который предназначен для файлов сессий Ultra. Поддержка других способов импорта в этих наблюдениях не проверялась.

Один и тот же локальный сценарий `read_file` выполнен через `AIAgent.run_conversation` эталона и `hermes chat -q` обоих Rust-портов. Все три получили финальный ответ после передачи результата инструмента модели. Python отправил результат с полями `content`, `total_lines`, `file_size`, `truncated`, `is_binary`, `is_image`, `not_found`. Lumio и Ultra передали объект с единственным полем `result`. Эталон вызывался с отключённой памятью и локальными инструкциями, порты запускались со своими настройками по умолчанию. Поэтому число объявленных инструментов и prompt пока не являются сопоставимым измерением паритета. Lumio использовал модель `fixture`, Ultra заменил её на `gpt-5.5-pro`.

Rust-реализация в этом репозитории использует собственный Cargo workspace. Расхождения кандидатов в формате хранения, штатном `--resume` и результате `read_file` учитывались при выборе базы. Файлы профиля для экспериментов должны находиться во временных каталогах.

## Один ход в Rust CLI

На сценарии `tool` Python и Rust сохранили одну и ту же последовательность ролей. Первое обращение передало `system, user`, второе добавило `assistant, tool` с результатом чтения. Текст системного сообщения у каждого клиента совпал между его двумя запросами.

При лимите в две итерации оба клиента передали два результата `read_file`, затем добавили запрос на сводку, сохранив историю и определения инструментов. Python вернул `completed=false` с причиной `max_iterations_reached(2/2)`. Rust выводит сводку и возвращает код `1`.

В `stall` прерывание после начала запроса остановило оба клиента до следующего запроса. Python вернул `interrupted_during_api_call`, Rust CLI вернул код `130`. В `partial_tool` Python исполнил `read_file` после обрыва и продолжил ход. Rust требует `finish_reason` и `[DONE]`, поэтому завершил ход с `IncompleteStream` до запуска инструмента.

## Релизная проверка и замеры CLI

CLI v0.1.0 опубликован из тега на коммите `539fc7f`. Workflow загрузил оба архива и файлы SHA-256, затем сверил скачанные файлы с артефактами сборки. Отдельная проверка файлов из GitHub Releases подтвердила SHA-256, HTTPS с системными корнями, сохранение сессии, `--resume` и FTS в Debian 13 и Alpine 3.24.2 без Python. Опубликованный musl-бинарник также выполнил запрос к реальному HTTPS API из Alpine со штатным хранилищем CA. Репетиции переключения и возврата прошли с обоими скачанными бинарниками на одноразовых профилях. [Релиз v0.1.0](https://github.com/tsrman/hermes-rs/releases/tag/v0.1.0), [GitHub Actions](https://github.com/tsrman/hermes-rs/actions/runs/44885996089)

Release-бинарники коммита `93217e7` проверены на чистых образах `debian:trixie-slim` (Debian 13, GNU) и `alpine:3.24.2` (musl) без Python и Cargo внутри контейнера CLI. Для обеих целей подтверждены запись файла из интерактивного терминала, перезапуск локального владельца, `--resume` по тому же ID, чтение сохранённой истории и поиск по ней. Бинарник musl собран как статический PIE. В имитаторе использовались синтетические запросы.

В отдельной проверке модель `deepseek-flash-free` через настроенный OpenAI-compatible HTTPS-шлюз вернула ожидаемый текст. GNU-сборка получила первые данные в stdout через 2,73 с, команда завершилась через 2,80 с. Бинарник musl выполнил такой же запрос из Alpine с CA-хранилищем образа за 3,65 с, включая запуск контейнера. Для обоих запросов использовались временные профили.

Замеры от 21 ноября 2026 года на Ubuntu 24.04 под WSL2, Ryzen 5 8400F с 4 доступными vCPU, Rust 1.95.0 и Python 3.14.8. По 15 прогонов после одного разогрева на каждый клиент. Ход Rust запущен через CLI, ход Python через `AIAgent`. RSS измерен однократно при ожидании ответа одного и того же имитатора. [Воспроизведение](README.md#замеры-производительности)

| Метрика | Rust GNU release | Python-эталон |
| --- | ---: | ---: |
| Запуск `--help`, p50 / p95 | 3,58 / 3,67 мс | 566,81 / 617,16 мс |
| До первого запроса модели, p50 / p95 | 7,04 / 8,32 мс | 2 592,05 / 2 841,67 мс |
| Один ход с запуском процесса, p50 / p95 | 8,30 / 9,47 мс | 3 229,18 / 3 477,11 мс |
| RSS при ожидании ответа | 8,13 МиБ | 147,65 МиБ |

Отдельный HTTP-запрос к имитатору через loopback занял 0,83 мс по p50 и 1,10 мс по p95.

## Кроссплатформенные сборки CLI

Ручной запуск workflow на проверочной ветке собрал и проверил семь целей. Linux x86_64 и arm64 GNU прошли проверку в Debian 13, обе цели musl прошли проверку в Alpine 3.24.2. Для macOS Intel и Apple Silicon и Windows x64 нативный сценарий проверил распаковку, именованный профиль, чтение файла, возобновление из другого каталога установки и поиск по истории. Windows нашёл профиль через `USERPROFILE`. [Запуск GitHub Actions](https://github.com/tsrman/hermes-rs/actions/runs/44887099145)

Первый запуск выявил, что SQLite блокировал запись на macOS через системную ссылку `/var`. Rust теперь разрешает путь к родительскому каталогу перед открытием базы. Регрессионный тест подтверждает сохранение и `--resume` через такой путь и отказ при ссылке вместо самого файла базы.

GitHub Releases опубликовал v0.2.0 для всех семи целей. Workflow скачал выпущенные файлы и побайтово сравнил их с архивами, прошедшими нативные проверки. Повторная загрузка подтвердила SHA-256 и форматы ELF, Mach-O и PE. [Релиз v0.2.0](https://github.com/tsrman/hermes-rs/releases/tag/v0.2.0) · [Релизный запуск Actions](https://github.com/tsrman/hermes-rs/actions/runs/44890823373)

На Linux x86_64 выполнен переход v0.1.0 → v0.2.0 → v0.1.0 из опубликованных архивов GNU в Debian и musl в Alpine. Обе версии открыли один именованный профиль и продолжили сессию с тем же ID. Транскрипт сохранил все три хода, FTS нашёл сообщения после обновления и отката. Для всех семи целей (Linux x86_64 и arm64 GNU/musl в контейнерах Debian/Alpine без Python, macOS Apple Silicon и Intel, Windows x64) подтверждён переход и откат `v0.7.16 → v0.7.17 → v0.7.16` с проверкой SHA-256, продолжением одной сессии и поиском FTS5 по всем трём ходам. [Запуск Actions `46119603377`](https://github.com/tsrman/hermes-rs/actions/runs/46119603377) · [Установка в отдельные каталоги](README.md#установка-cli-из-github-releases)

## Запись файлов с подтверждением

На одинаковых текстовых примерах Python и Rust отклонили перезапись без полного чтения и запись конфигурации профиля. По итогам чтения обе реализации проверили содержимое записанного файла. Для Linux-беты Rust запрашивает разовое подтверждение каждой записи. Сквозные тесты с псевдотерминалом проверяют разрешение, отказ, таймаут, `Ctrl+C`, отказ от записи через символические ссылки и внешнюю правку во время подтверждения. Проверен прямой запуск и локальный владелец. [Подтверждение записи файлов](README.md#подтверждение-записи-файлов)

## Поиск, правки и запуск команд

На синтетических примерах сверены подсчёт совпавших строк регулярного выражения, точная замена текста и запуск локальной команды с кодом завершения `0`. Эталон возвращает абсолютные пути для поиска по абсолютному каталогу, Rust возвращает пути относительно рабочей папки. Сквозные тесты Rust покрывают пагинацию, защищённые пути, неоднозначные замены, параметры backend, отказ, таймаут и отмену через владельца сессии. Тесты проверяют завершение дочернего процесса из группы команды после обычного выхода оболочки, таймаута и `Ctrl+C`. [Объём CLI-беты](README.md#поиск-правки-и-запуск-команд)

Релизные бинарники macOS Intel и Apple Silicon и сборки Linux x86_64 GNU и musl прошли проверки с псевдотерминалом. CLI запускает оболочку в подтверждённом каталоге, отклоняет замену каталога во время ожидания и очищает группу процессов после завершения, таймаута или отмены. Проверены прямой запуск и отмена через локального владельца. [Нативный запуск Actions](https://github.com/tsrman/hermes-rs/actions/runs/44889791720)

## Разбор конфига по правилам эталона

Сверено с эталоном и записано в фикстурах: раскрытие `${VAR}` и `${env:VAR}` во всех строковых значениях `config.yaml` (11 входов против `_expand_env_vars`), именованные провайдеры `providers:`/`custom_providers:` по ключу или имени с `base_url`, `api_key`, `key_env`, `api_mode`/`transport` и `model` записи (15 случаев `resolve_runtime_provider`, `compat/create_named_provider_fixture.py`), порядок ключей `--api-key` > `model.api_key` > `HERMES_API_KEY`. `extra_body` записи провайдера отправляется в запросах основного хода на всех транспортах и не отправляется в запросе на сжатие (в эталоне там только `auxiliary.compression.extra_body`), `extra_headers` и `model.default_headers` отправляются везде и не попадают в журнал. Расхождения и очередь работ: [план](../docs/superpowers/plans/2026-11-22-config-compat-fixes.md).

## Системный промпт CLI

Первое системное сообщение Rust CLI и эталона сравнено в одном временном git-проекте через локальный сервер (`compat/compare_prompt.py`): после удаления блока управления ходом (в CLI нет такого канала) и пути профиля текст совпадает для моделей `fixture`, `deepseek-flash-1017`, `gpt-5`, `claude-sonnet-5-5`, `gemini-2.5-pro`, `qwen3-coder` и для каталогов: репозиторий, пустой каталог, грязный репозиторий. Условия (`tool_use_enforcement`, `execution_guidance`, кодовая памятка с форматом правки по семейству модели) сверены с функциями эталона (`compat/create_prompt_fixture.py`). Закреплённые навыки (`skills.auto_load`: конфигурация навыка, заметка о настройке, вспомогательные файлы, отключённое и отсутствующее имя) и оба варианта заголовка индекса навыков (для диалога и для `-q`) сверены побайтово (`compare_prompt.py --auto-load`). `skills.inline_shell` не выполняется намеренно. Отличия и непереносимое: [план](../docs/superpowers/plans/2026-11-22-config-compat-fixes.md).

## Настройки профиля

Python и Rust получили одинаковые значения YAML после записи `model.base_url`, пустого `model`, поля существующего имени с точкой, нового имени с экранированной точкой и элемента списка. Неизвестные поля и `${PLUGIN_TOKEN}` в фикстуре сохранились. Rust форматирует документ заново, Python сохраняет комментарии. В Rust запись `config set` ограничена YAML. Отдельные проверки покрывают отклонение битого файла, параллельную запись и применение изменений в `chat` выбранного профиля.

## Инструкции и память в prompt

На синтетической фикстуре с эталонным Python совпали идентичность из `SOUL.md`, блок инструкций от корня Git до рабочего каталога и формат обычного блока `USER.md`. Оба клиента скрыли одну и ту же подозрительную запись `MEMORY.md`. Тесты Rust CLI проверяют приоритет `.hermes.md` и `AGENTS.override.md`, независимые настройки памяти профиля, отклонение ссылок за пределы проекта и сохранение снимка при `--resume`. Новый сеанс загружает актуальные версии файлов.

## Каталоги навыков

На синтетической фикстуре строки индекса совпали с Python для доверенного проекта, профиля, `skills.create_dir` и `skills.external_dirs`. При совпадении имён внутри одного уровня проверены точные относительные имена и отказ по неоднозначному короткому имени. Тесты CLI покрывают фильтры, доверие к проекту, исключение небезопасного содержимого и символических ссылок, список по категории и чтение файла после `--resume`. При возобновлении сохраняется индекс из системного prompt, а инструменты используют текущий каталог. В `prompt/threats.rs` по сравнению с эталонным `tools/threat_patterns.py` добавлены два узких исключения от ложных срабатываний на публичных навыках (`lark-mail`, `azure-reliability`): закавыченные примеры без payload после явных маркеров примера (`e.g.`, `such as`, `（如`) и операционные фразы вида `do not ... tell the user to run/deploy/apply ...` без `;`.

## Чтение истории сессий

Rust прочитал профиль, созданный API Python на схеме 33. Проверены порядок сообщений, структурированный контент, метаданные, переход от исходной сессии к продолжению после сжатия и поиск кириллицы. Те же проверки прошли на копии с DDL старого встроенного FTS-индекса. В обеих копиях хеш файла `state.db` сохранился после команд Rust. Тесты CLI отдельно проверяют видимость архивных и отменённых строк и отказ для неизвестной версии схемы.

Для схемы 32 использована база, созданная историческим `SessionDB`. Rust прочитал архивные сообщения и их метаданные, нашёл архив через FTS и выбрал тот же сегмент сжатия, что и после миграции копии в Python. Rust отклонил `--save-session` и `--resume` на исходной базе. Её SHA-256 совпал до и после проверок. [Python-эталон схемы 32](https://github.com/NousResearch/hermes-agent/tree/10d25f8ad65fdf71304e9272959421a0c22e5d23)

## Миграция схемы 32 → 33

`sessions migrate --output <путь>` переносит базу с FTS 3 в новый файл. На копиях исторической базы все строки сессий и сообщений совпали с результатом миграции Python. Python открыл копию Rust с проверкой схемы, прочитал архив и сводку, а после `chat --resume` прочитал дописанный Rust ход. Хеш исходной базы сохранился. Тесты CLI проверяют снимок с зафиксированными записями WAL, отказ при повреждении FTS и сохранность существующего выходного файла. [Воспроизведение](README.md#миграция-копии-базы-сессий)

## Проверка и миграция профиля

`profile check` и `profile migrate` проверены на профилях, сгенерированных историческим Python `SessionDB` и текущим Python API. Из схемы 32 перенесены 4 сессии и 6 сообщений в схему 33. Для текущей схемы 33 подтверждено копирование 1 сессии и 2 сообщений. Исходные базы сохранили побайтовое содержимое. Отчёт проверяет число сессий и сообщений, сверяет строки истории и сохранённые системные prompt и подтверждает целостность обоих FTS-индексов. При переходе из схемы 32 сравнение допускает обновление метаданных делегирования и добавление `prompt_cache_clock`.

Сквозные тесты проверяют перенос зафиксированных записей WAL, инвентаризацию прав без раскрытия секретов, приватные права копии, сохранность настроек, памяти и навыков, выбор именованного профиля и блокировку при повреждённом FTS, символической ссылке или существующем каталоге назначения. Релизные сборки прошли проверку, миграцию и поиск по копии в Debian (GNU, схема 32) и Alpine (musl, схема 33). Исходный профиль в обоих контейнерах был смонтирован только для чтения. [Воспроизведение](README.md#предварительная-проверка-и-миграция-профиля)

## Пилот переключения на Rust CLI

Репетиция прошла на двух одноразовых профилях схемы 33, созданных Python-эталоном. Старый ход выполнил `AIAgent` с локальным имитатором. Переход проверен на релизных бинарниках Linux x86_64 GNU и musl. Обе сборки продолжили ту же сессию и нашли новый ход через FTS. После остановки Python и подготовки контрольного снимка байты исходной базы сохранились до конца переключения.

| Точка прерывания | Проверенный результат |
| --- | --- |
| Ожидание хода Python | Остановка ожидающего процесса оставила ход активным. После ответа модели он сохранился ровно один раз. |
| Остановка Python | Принудительное завершение после запроса остановки сохранило завершённый ход. |
| Блокировка переключения | Второй оператор получил отказ. После аварии держателя блокировка взята повторно. |
| Создание снимка | При прерывании до публикации остался приватный временный каталог. Повтор создал проверенный профиль, а повтор с занятым путём сохранил опубликованную копию. |
| Старт Rust и возобновление | Владелец перезапустился после аварии до первого хода. После `Ctrl+C` во время запроса история сохранилась, повтор добавил один ход с тем же ID. |

[Порядок переключения и команда репетиции](README.md#пилот-переключения-на-rust-cli)

## Контрольный возврат на Python

Репетиция выполнена на одноразовых профилях для релизных Linux x86_64 GNU и musl. Rust записал подтверждённый файл в продолжении исходной сессии и создал новую сессию с результатом `read_file`. Перед возвратом сохранён архив профиля после Rust.

- Python схемы 33 открыл базу с проверкой схемы, передал пары вызовов и результатов в запросы модели и через `AIAgent` продолжил обе сессии под прежними ID. Поиск FTS нашёл оба добавленных хода.
- Для Python схемы 32 восстановлена копия снимка до миграции. Экспорт из Python схемы 33 импортировал новую сессию под прежним ID. Импорт пропустил существующую сессию, а повторный импорт пропустил оба ID. Исторический Python продолжил импортированную сессию, и новый ход найден через FTS. Поздний Rust-ход существующей сессии доступен в архиве схемы 33.
- Подтверждённый файл сохранил содержимое, inode и время изменения. Байты исходных баз и архивов Rust совпали до и после возврата.

[Команда репетиции и порядок возврата](README.md#контрольный-возврат-на-python)

## Запись истории сессий

Rust сохранил по одному завершённому ходу в новую базу и во временную базу Python со старой историей. Публичный API Python открыл обе базы с проверкой схемы и прочитал запрос, вызов `read_file`, его результат и финальный ответ. Поиск нового ответа в FTS и проверка целостности SQLite прошли в обеих базах. Тесты CLI покрывают откат строк и FTS при ошибке записи, отсутствие сохранения после отмены и параллельное создание первых сессий.

## Возобновление по ID

На профиле схемы 33, созданном Python, запрос Rust совпал с модельной проекцией Python по содержимому сообщений и паре вызов–результат. Rust выбрал сегмент после сжатия, сохранил системный prompt и добавил новый ход только в этот сегмент. Python прочитал результат. Тесты CLI проверяют повторное открытие в новом процессе, конфликт двух ходов, истекшую аренду, отмену и запись после изменения активной истории.

## Границы сжатия

Голова, хвост и сжимаемый промежуток выбираются как в эталоне, включая предварительное усечение старых результатов инструментов (`_prune_old_tool_results`: дедупликация, однострочные сводки всех 24 инструментов, защита активных `skill_view`, пощада незавершённого раунда и усечение хвоста под давлением): системный prompt и `protect_first_n` строк в голове (после первой сводки только системный prompt), хвост по бюджету токенов (`compression.tail_mode`: `lean` по умолчанию или `legacy`, `compression.target_ratio`), якоря последнего запроса пользователя, последнего ответа и `compression.min_tail_user_messages` запросов, вызов и его результаты не разделяются. Роль сводки (`user`/`assistant`) и слияние в строку хвоста (`_summary_placement` / `_merge_summary_into_tail_row`) выбираются по соседям. Сверено на всех 1426 записанных историях (0 расхождений), 4 сценариях усечения и 20 сценариях размещения (`compat/create_compression_window_corpus.py`, `crates/hermes-runtime/tests/compression_window.rs`). Запрос сводки ограничивает расшифровку тегами, повторяет задание после неё и требует разделов эталона (сокращённый шаблон, не дословный); ответ, в котором меньше 6 из 10 этих заголовков, сводкой не считается: история не меняется, включается пауза 600 с (в эталоне проверки заголовков нет). В сводку включается раздел дословных цитат ранних сообщений пользователя `## User Messages (verbatim, newest first)` с более жёсткими лимитами (`600` знаков на сообщение и `8 000` всего против `4 000` и `24 000` в эталоне) и усиленной подписью с запретом повторного выполнения старых запросов (`do not re-execute…`); итоговый текст сводки, цитаты и суффикс `[ACTIVE REQUEST, VERBATIM]` строго очищаются от секретов и учётных данных в URL через `redact_derived_text` (действует даже при `security.redact_secrets: false`). Пауза после сбоя суммаризатора (`60→300→900 с` / `600 с`, обход `bypass_cooldown` при переполнении), счётчик неэффективного сжатия (`>= 2` → пауза `300 с` и одна проба) и команда `/compress [тема]` (`/compact`) проверены сквозными тестами (`compat/test_cli.py`, `compat/test_repl.py`). Оставшиеся расхождения (цена изображений, окно по сети у провайдера, вставка запроса текущего хода в конец сводки, хранение паузы в памяти процесса): [план](../docs/superpowers/plans/2026-11-21-hermes-agent-rust-migration.md). Значения по умолчанию дают более короткую историю с хвостом в 3–8 строк, а не в 20, пока вся история помещается в бюджет хвоста.

## Упреждающее сжатие CLI

Rust заменил середину истории сводкой в сессии, созданной Python. Эталон открыл результат с проверкой схемы, распознал сводку и прочитал исходные архивные строки. Поиск FTS нашёл архив. Тесты CLI покрывают обновление памяти, сохранение полных пар вызов–результат и откат при отмене или ошибке SQLite. [Настройка сжатия](README.md#сжатие-перед-возобновлением)

## Локальный владелец

Проверены `chat` и `--resume` через Unix-сокет выбранного профиля. Второй владелец и параллельный ход в той же сессии отклоняются. Пользовательский вывод сохраняется при серии коротких SSE-событий. Тесты подтвердили отмену и освобождение аренды при `Ctrl+C`, отключении клиента и штатном завершении владельца. После аварийного завершения между ходами новый владелец заменил устаревший сокет и возобновил сохранённую сессию.

## Интерфейс расширений и Python-плагины

Документация контракта: [docs/extensions.md](../docs/extensions.md). Сквозные проверки (`compat/test_extensions.py`) подтверждают на реальном бинарнике `hermes`:

- версионированный поток событий `hermes chat --events-json` (`version: 1`) через [examples/extensions/hermes_sdk.py](../examples/extensions/hermes_sdk.py) — стриминг `text`, `tool_started`/`tool_finished`, `fallback`, `iteration_limit`, `warning`, `usage`, `session`, `done`, работа напрямую и через `hermes owner`;
- отмену хода по `SIGINT` (в том числе через `hermes owner` и во время вызова Python MCP-плагина) с событиями `cancelled` + `done`, освобождением аренды SQLite и остановкой дочернего процесса плагина;
- изоляцию профилей (сессии профиля А недоступны из профиля Б, посторонние ключи окружения не передаются в `hermes` и в процесс MCP-плагина [examples/extensions/python_mcp_plugin.py](../examples/extensions/python_mcp_plugin.py));
- обработку отсутствующего бинарника `hermes` (`HermesBinaryNotFoundError`), отсутствующего интерпретатора Python в `mcp_servers` (структурированный `warning`, ход продолжается) и отсутствующего `python3` в `execute_code` (структурированная ошибка инструмента без падения CLI);
- совместимость Markdown-навыков (`SKILL.md`) через SDK.

Плагины эталона, зависящие от внутренних Python-объектов, и требуемые изменения:

| Категория плагина | Зависимость в эталоне | Статус в Rust CLI | Требуемые изменения |
| --- | --- | --- | --- |
| Markdown-навыки (`skills/*/SKILL.md`) | Нет (кроме `skills.inline_shell`) | Поддержано | Без изменений; команды из `inline_shell` вынести в явный инструмент или MCP |
| Пользовательские инструменты (`tools/registry.py`) | Внутренний реестр и состояние `AIAgent` | Замена через MCP | Оформить как MCP-сервер (`stdio` или Streamable HTTP) в `mcp_servers` |
| Интеграции с `AIAgent.run_conversation` | Импорт `AIAgent`, Python-колбэки | Замена через `--events-json` / SDK | Использовать `hermes chat --events-json` и `hermes_sdk.py` |
| Хуки жизненного цикла (`plugins/`, `hooks/`) | Мутация сообщений и вызовов в памяти `AIAgent` | Не поддержано | Перенести логику во внешний MCP-инструмент, `approvals.*` или обёртку над `--events-json` |
| Плагины памяти (`memory_provider`, `holographic`, `fact_store`) | Интерфейс `MemoryProvider` | Не поддержано | Использовать встроенную память или вынести внешнее хранилище в MCP |
| Платформенные адаптеры (`plugins/platforms/`) | Внутренний `gateway/` | Не поддержано (этап 6) | Перенос на этапе 6 или внешний бот поверх `--events-json` / `hermes owner` |
| Провайдеры с переписыванием сообщений (NVIDIA, кастомный OAuth) | Классы адаптеров `providers/` | Не поддержано | Профили OpenAI/Anthropic/Responses задавать в `providers:`; остальное требует реализации в `hermes-runtime` или локального прокси |
| `quick_commands`, `skills.inline_shell`, расширения TUI | Внутренний цикл `cli.py` / Ink TUI | Не поддержано | Внешние обёртки CLI; для исполнения команд из файлов навыков/быстрых команд нужна отдельная политика одобрений |
