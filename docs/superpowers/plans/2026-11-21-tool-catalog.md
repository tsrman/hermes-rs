# План: каталог инструментов Hermes в Rust CLI

Цель — довести набор инструментов Rust CLI до набора эталона из списка ниже. Каждый инструмент проходит один и тот же путь: схема записана из эталона, поведение сверено на фикстурах, тест на имитаторе, строка в `compat/matrix.md`.

## Что уже есть (актуализировано 2026-12-06, `v0.7.31`)

| Набор | Инструменты | Состояние |
| --- | --- | --- |
| web | `web_search`, `web_extract` | Сделано для Tavily, SearXNG, Brave, Perplexity, Exa, Parallel, Firecrawl, Keenable, xAI, DuckDuckGo (`ddgs`), `openai-native` (Responses), режима без ключей (`web_keyless.rs`) и политики сайтов `check_website_access` (`website_policy.rs`). Не перенесены: управляемый шлюз Nous, дисковый кэш `web_result_cache` |
| file | `read_file`, `write_file`, `patch`, `search_files` | Сделано: `read_file` извлекает `.ipynb`, `.docx`, `.xlsx`, `.pptx`, `.pdf` (включая встроенный pure-Rust fallback `pdf_extract.rs` с `ToUnicode` CMap и компактными `bfrange`, `/Encoding`/`/Differences`, `/ObjStm`, Form XObject `Do`, DoS-бюджетами и `[NEEDS OCR]`), `.db`/`.sqlite`/`.sqlite3` (`doc_extract.rs`), читает изображения для vision (подавляется при `agent.image_input_mode: "text"`) и блокирует перезапись бинарных документов и SQLite sidecar (`-wal`/`-shm`/`-journal`); атомарные `write_file`/`patch` работают на Linux, macOS и Windows (`file_tools/windows.rs`) |
| terminal | `terminal`, `process_manage` | Сделано: `terminal` работает на Linux, macOS и Windows (на Windows — с подтверждением, проверкой `workdir` и очисткой дерева процессов через Win32 Job Object `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`); на Linux и macOS также `background=true`, постоянное окружение и каталог (`TERMINAL_LOCAL_PERSISTENT`), реальный POSIX PTY (`pty=true`), `process_manage` (`write`/`submit`/`close`, `notify_on_complete`, `watch_patterns`, `poll(acknowledge=true)`) и инжекция уведомлений в `turn.rs` |
| skills | `skills_list`, `skill_view`, `skill_manage` | Сделано (`skills_list`/`skill_view` предлагаются модели даже при пустом каталоге навыков), включая append-only аудит-журнал `.curator_ledger.jsonl`, content-addressed резервные копии `.curator_backups/blobs/` (`skill_ledger.rs`) и политику `approvals.skills` (по умолчанию `off`, с поддержкой `ask` и `Always`); `skill_manage` без нечёткого patch |
| memory | `memory` | Сделано. Нет плагина holographic |
| browser | `browser_cdp`, `browser_dialog`, `browser_exec`, `browser_vault` | Сделано (`8bf0f21` + `browser_connect.rs`): постоянный CDP-супервизор (`browser_supervisor.rs`), живой `/browser connect|status|disconnect` и `hsr browser` (автопоиск `9222`/`9229`/`9333` и `--launch`/`--headless`), маршрутизация `frame_id`, перехват нативных и JS-bridge диалогов (`browser_dialog`), локальный аутентифицированный HTTP→CDP мост и `python3 -I` (`browser_exec`), зашифрованное Fernet-хранилище с TOTP и exact-origin guard (`browser_vault`, отложен по умолчанию). Облачные browser-бэкенды не перенесены |
| media / x | `vision_analyze`, `image_generate`, `text_to_speech`, `x_search` | Сделано (`vision_tool.rs`, `image_gen.rs`, `tts_tool.rs`, `x_search.rs`) вместе с мультимодальным транспортом изображений во всех основных провайдерах |
| cron / прочее | `cronjob_manage`, `clarify`, `todo_list`, `session_search`, `execute_code`, `delegate_task` | Сделано (`delegate_task` с одиночным `goal`, `max_spawn_depth`, `child_timeout_seconds`, `list`/`steer`/`stop`/`continue`; `execute_code` с системным CPython на Linux/macOS/Windows, автоматическим встроенным RustPython fallback на Windows и опциональной Cargo-фичей `--features embedded-python` на Unix + 7 нативными хелперами `xlsx`/`docx`/`pptx`/`pdf_read`; `clarify` передаёт ответ как введено, включая `skip`; `cronjob_manage` отложен по умолчанию) |
| мета | `tool_search`, `tool_describe`, `tool_call` | Сделано |
| MCP | `mcp__<сервер>__<инструмент>`, `list_resources`/`read_resource`/`subscribe_resource`/`unsubscribe_resource`/`read_resource_updates`, `list_prompts`/`get_prompt` | Сделано для stdio, Streamable HTTP и `transport: sse` (`mcp.rs`, `mcp_media.rs`): постоянный `McpPool` с авто-переподключением (`ensure_healthy`) и `notifications/tools/list_changed`, фильтрация `tools.include`/`tools.exclude`, отложенная загрузка в `tool_search` (`defer`), автоматический выключатель (30 с), per-server подтверждения (`trust`/`approval`, fail-closed), `notifications/progress`, opt-in `sampling/createMessage` (с `max_rpm`/`timeout`/`max_tokens_cap`/`model`/`allowed_models`), opt-in `elicitation/create`, кэш `MEDIA:`/документов, дисковый spillover `<persisted-output>`, отмена, обновление сессии, интерактивный MCP OAuth (`hsr auth login mcp:<сервер>`) |
| не сделано | `manage_connections`, `fact_store`, `fact_feedback`, голосовой ввод (STT), `computer_use`, Kanban | За рамками текущего CLI-этапа / требуют внешних сервисов или плагинов |

Из рабочего прототипа в Python по умолчанию видны `clarify`, `delegate_task`, `execute_code`, `memory`, `patch`, `read_file`, `search_files`, `skill_manage`, `skill_view`, `skills_list`, `terminal`, `web_extract`, `web_search`, `write_file` и три мета-инструмента. `todo_list`, `session_search` и браузер скрыты в отложенном каталоге.

## Волна 0. Основа (сделана)

Сделано: реестр `tools.rs` (таблица инструментов с условием показа и вызовом, контекст `ToolContext`, подтверждения через единый `Approver`), алфавитный порядок с тестом по записи эталона, доступность по набору и окружению, точная оценка префикса запроса при сжатии, запись из эталона и проверка абзаца про память. Схемы `skills_list` и `skill_view` заменены на эталонные вместе с поведением (`file_path`, `linked_files`, готовность по переменным окружения, шаблон `${HERMES_SKILL_DIR}`; 29 вызовов сверены, `compat/create_skill_view_fixture.py`). Схема `patch` заменена на эталонную вместе с поведением: нечёткое сопоставление в 9 стратегий (`fuzzy.rs`, `difflib.rs`; 46 случаев, 10 подсказок «Did you mean», 12 диффов, проверки «уже применено» и пометки границ сверены с эталоном, `compat/create_fuzzy_fixture.py`), unified diff, концы строк CRLF и BOM сохраняются, три промаха подряд дают подсказку остановиться, проверка синтаксиса JSON и YAML (остальные типы: `skipped`). Одобрение и ограничение в 64 КиБ остались. Схема `search_files` заменена на эталонную вместе с раскладкой результата: пути группируются в `matches_text` от пяти совпадений, строки режутся до 500 символов, при усечении есть `_hint` со следующим `offset`, три одинаковых поиска подряд дают `_warning`, четвёртый блокируется; обход пропускает то, что называют `.gitignore` и `.ignore` внутри репозитория, как ripgrep. Не сверялось с ripgrep построчно (порядок файлов у него случайный). Поведение `read_file` приведено к эталону: строки длиннее 2000 символов режутся с «... [truncated]», чтение ограничено бюджетом 100 000 символов с `truncated_by`, `next_offset` и подсказкой, подсказки для пустого файла и смещения за концом, BOM первой страницы не показывается, у несуществующего пути `similar_files` (до пяти похожих имён). Схема `read_file` рукописная: описание эталона обещает PDF, Office и SQLite. Не сделано: замена рукописных схем `read_file`, `write_file` и `terminal` на схемы эталона — их описания обещают постоянную оболочку, извлечение документов, проверки синтаксиса, нечёткий `patch` и многое другое. Их описания обещают режимы, которых здесь нет (например нечёткая замена в `patch`), поэтому замена идёт вместе с реализацией этих режимов.

Исходный план шагов:

Без неё каждый новый инструмент добавляет ещё одну ветку в `match` в `turn.rs`, а мета-инструменты невозможны.

1. **Реестр инструментов.** Один трейт `Tool` (схема, набор, проверка доступности, `call(ctx, args)`), реестр вместо ручных списков в `tools_for_prompt` и диспетчере. Контекст хода (`ToolContext`): профиль, рабочая папка, идентификатор сессии, канал подтверждений и вопросов, отмена, настройки. Результат нормализуется и ограничивается по длине, как `tool_error` в эталоне.
2. **Порядок и состав.** Порядок инструментов в запросе алфавитный, как в эталоне. Фикстура `default_tools.json` уже записана, добавить тест порядка. Доступность через `check_fn`: инструмент не предлагается, если он не может работать (нет бэкенда, нет интерпретатора, отключён набор).
3. **Единый путь побочных эффектов.** Всё, что пишет на диск или запускает процессы, идёт через подтверждение и, при необходимости, отмену. Проверка в одном месте.
4. **Генератор данных из эталона.** Расширить `create_tool_schema_fixture.py`: схемы всех портируемых инструментов, абзацы prompt, зависящие от наличия инструментов (`SKILLS_GUIDANCE`, `SESSION_SEARCH_GUIDANCE` и т. д.).

Проверка: все 10 текущих инструментов работают через реестр, существующие 116 Python-тестов и Rust-тесты проходят без изменений.

## Волна 1. Локальные инструменты без новых внешних зависимостей

| Инструмент | Что нужно | Основные риски |
| --- | --- | --- |
| `todo_list` (сделано) | Список в памяти сессии с версией, перестраивается из последнего парного результата вызова в истории при `--resume`. Схема из эталона. Скрыт по умолчанию через отложенный каталог (`tools.tool_search`), показывается при `enabled: off` или явном `defer`. Не перенесено: возврат списка в контекст после сжатия (модель читает его вызовом без параметров) | — |
| `tool_search`, `tool_describe`, `tool_call` | Сделано (`tool_search.rs`): три инструмента-моста вместо отложенных, каталог с описаниями по группам (полный, имена, смешанный, группы) по бюджету токенов, поиск BM25 со стеммером Snowball и порогом по самому редкому слову, описание схем, разбор `tool_call` и проверка обязательных полей. Отложенными становятся встроенные инструменты из `tools.tool_search.defer` (по умолчанию список эталона) и отложенные MCP-инструменты (`mcp_servers.<name>.defer: true`, `tools.tool_search.defer_mcp: true` или `"mcp"`/`"mcp-<server>"` в `defer`). 10 конфигураций сборки, 105 запросов поиска, 60 описаний и 123 разбора вызова сверены с эталоном (`compat/create_tool_search_fixture.py`, для отложенных берутся только инструменты с точной схемой из эталона). Те же случаи записаны отдельно для набора инструментов Windows без `process_manage` (`--windows`, `tool_search_cases_windows.json`); Linux и macOS проверяют обе записи, Windows только свою. Не перенесены: коннекторы, проверка аргументов полной JSON-схемой (в эталоне она работает только если установлен `jsonschema`), приведение типов аргументов, длина окна контекста для бюджета каталога (берётся 10 000 токенов) | — |
| `session_search` | Сделано: четыре режима (поиск, прокрутка, чтение, обзор) без вызовов модели, строгое редактирование производного текста. 42 случая сверены с эталоном на синтетической базе (`compat/create_session_search_fixture.py`). Не перенесены: «скелеты» навыков в превью обзора, текст ошибки недоступного хранилища, защита чужих профилей для мультиплексных хостов | Скрыт по умолчанию вместе с отложенными; включается через `tools.tool_search.defer: []` до моста `tool_search` |
| `skill_manage` | Сделано (`skill_manage.rs`, `skill_lint.rs`, `skill_ledger.rs`): пакет `operations` (до 20 операций, откат всех затронутых навыков при сбое), плоская форма, create/edit/patch/delete/write_file/remove_file, проверка имён, категорий, frontmatter, размеров и бюджета описания, поиск навыка, блокировки и закрепление из `skills/.usage.json`, подсказки «Did you mean», советы линтера, append-only аудит-журнал `.curator_ledger.jsonl` и content-addressed резервные копии `.curator_backups/blobs/` (`skills.ledger`, `skills.ledger_max_bytes`, без записи при откате `batch`). 9 сценариев сверены с эталоном (`compat/create_skill_manage_fixture.py`). Отличия по выбору: каждый вызов просит одобрение; при `skills.guard_agent_created` и `skills.write_approval` инструмент отказывает целиком. Не перенесены: нечёткий patch (только точное совпадение), статистика использования и запись в чужие профили | Готово |
| `process_manage` | Сделано (`process.rs`, `terminal.rs`, `turn.rs`): локальные процессы с поддержкой реального POSIX PTY (`pty=true`), реестр в памяти: `list`, `poll` (включая `acknowledge=true`), `log`, `wait`, `kill`, интерактивные `write`/`submit`/`close`; `notify_on_complete` и `watch_patterns` (cooldown, лимит срабатываний, доставка `[BACKGROUND PROCESS NOTIFICATION]` в `turn.rs`). 9 базовых сценариев сверены с эталоном (`compat/create_process_fixture.py`) + модульные тесты PTY/уведомлений. Не перенесены: результаты между запусками CLI, `handoff`, чистка потомков через systemd. Оставшиеся процессы убиваются при выходе CLI | Скрыт по умолчанию (в списке отложенных) |

Порядок внутри волны: `todo_list` (сделано) → **библиотека редактирования секретов (волна 1б)** → `session_search` → `process_manage` (расширяет `terminal`) → `skill_manage`.

## Волна 1б. Библиотека редактирования секретов (новая, нужна до `session_search` и `browser_cdp`)

`session_search` прогоняет через редактор все сообщения, которые всплывают из других сессий, а `browser_cdp` — весь вывод страницы. Эталонный редактор (`agent/redact.py` около 2000 строк и 17 соседних модулей, всего около 3800 строк) — это не набор префиксов: ключи в JSON, в аргументах командной строки, в URL, в строках подключения, в Python-repr, заголовки авторизации, PEM-ключи, JWT, телефоны и разбор вложенных структур с лимитом глубины.

Как делать:
1. Зависимость: крейт `regex` не поддерживает lookaround и притяжательные квантификаторы, которые эталон использует повсюду. Нужен `fancy-regex` (с эмуляцией атомарных групп) либо ручной разбор для самых горячих шаблонов. Решить на прототипе, измерить время на больших вводах: редактор запускается на каждом результате.
2. Корпус: генератор записывает из эталона пары «вход → выход» для сотен строк (по одной на каждый шаблон плюс граничные случаи, отрицательные примеры и вложенные структуры), Rust-тест сверяет их побайтно. Это единственный способ поймать расхождения в шаблонах.
3. Порядок: сначала префиксы ключей и присваивания (`.env`, JSON, CLI, URL), затем строки подключения и заголовки, затем структурный обход, затем остальные модули. Каждый шаг закрывается корпусом.
4. Политика включения: `HERMES_REDACT_SECRETS` и настройки профиля (`note_env_policy`, `note_config_policy`).
5. Потребители после библиотеки: `session_search`, `browser_cdp`, редактирование вопросов `clarify` и подтверждений, вывод инструментов.

Состояние (волна 1б, основной путь `force=True` перенесён): модуль `redact` на `fancy-regex`, корпус из 350 строк в 23 категориях записан из эталона (`compat/create_redaction_corpus.py`), тест `redaction_corpus.rs` требует, чтобы все строки совпадали побайтно, плюс тест на враждебных входах (до секунды на 200–300 КБ). Перенесены проходы в порядке эталона: блоки приватных ключей (PEM, base64 PEM, PGP, PuTTY, age), ключи с известными префиксами (в том числе разбитые управляющими символами и цветовыми кодами), присваивания `cookie=`, ENV (верхний и нижний регистр), конфиги (точечные и в начале строки), JSON-поля (закрытый список, экранированные, с аффиксами, заголовочные), Python-repr, YAML, флаги командной строки и ключи строк подключения Azure, заголовки авторизации, API-ключи и Cookie в заголовках (сырые строки, curl, лог, JSON), токены Telegram, пароли в URL баз данных и их параметры запроса, вебхуки, голые токены и `user:pass@` в URL, пути `//user:pass@`, строки подключения «ключ=значение», JWT, ссылки webapp, тела форм, телефоны.

Дополнительно перенесены: `key = value` с пробелами, `NAME=user:pass`, неполные приватные ключи, токены Zhipu и Discord, строгие URL (`redact_derived_text`, для текста, который выходит из сессии). Режимы `code_file`, `file_read` и `secret_file` перенесены (`redact_with`, `redact_file_read`, `redact_terminal_output`, классификация команд и путей; 1875 строк режимов, 21 вывод терминала, 34 пути и 31 команда сверены с эталоном, `redaction_modes.json`). Редактор подключён к границам: `read_file`, `search_files`, вывод `terminal` и `process_manage`. Не перенесено: реестры значений хранилища и источников секретов, переключатель `security.redact_secrets` (путь `force=True` его не учитывает, как и эталон). Для `session_search` библиотека готова (`redact_derived_text`); к чтению файлов её подключать нельзя, пока нет режима `file_read`.

Ограничение времени: без этого пункта `session_search` и `browser_cdp` придётся либо выпускать без редактирования (небезопасно), либо с упрощённым (расходится с эталоном). Рекомендация: не делать их до библиотеки.

## Волна 2. Отложенный каталог

`tool_search`, `tool_describe`, `tool_call`. Нужна после волны 1, потому что их основная работа — скрыть `todo_list`, `session_search`, браузер и подобные.

1. Каталог схем и поиск по нему (`tool_search_catalog.py`, `tool_search.py`), валидация аргументов перед вызовом.
2. Порог отложенной загрузки из конфига (`tools.tool_search.defer`), правила, какие инструменты скрываются.
3. `tool_call` исполняет скрытый инструмент через тот же реестр и те же проверки политики набора.

Проверка: список инструментов по умолчанию совпадает с эталоном для пустого профиля; скрытый инструмент находится поиском и вызывается; запрещённый набором инструмент не вызывается и через `tool_call`.

## Волна 3. Использует хранилище cron и цикл хода (сделана)

| Инструмент | Что нужно |
| --- | --- |
| `cronjob_manage` (сделано) | Встроенный инструмент агента (`cronjob_tool.rs`) поверх `cron/{jobs,executions,cancel,script,monitor}.rs`: создание, редактирование, список, пауза, возобновление, удаление, запуск и отмена локальных cron-заданий; скрыт за `tool_search` по умолчанию, `model`/`provider`/`base_url` от модели отклоняются |
| `delegate_task` (сделано, см. раздел ниже) | Субагенты в том же процессе: параллельные `tasks` и одиночный `goal`, настраиваемая глубина `delegation.max_spawn_depth`, `child_timeout_seconds`, уникальные `subagent_id`, управление `list`/`steer`/`stop`/`continue` |
| `execute_code` (сделано, см. раздел ниже) | Постоянное ядро Python с RPC-мостом к инструментам Rust (`execute_code.rs`) |

## Волна 4. Требуют внешних компонентов

| Инструмент | Состояние | Примечание |
| --- | --- | --- |
| `vision_analyze` | Сделано (`vision_tool.rs`) | Локальные файлы, `data:` URL и `http(s)` URL с SSRF/`website_blocklist`, нативное прикрепление во все основные провайдеры (`vision.native`) или маршрут `auxiliary.vision` |
| `image_generate`, `text_to_speech`, `x_search` | Сделано (`image_gen.rs`, `tts_tool.rs`, `x_search.rs`) | FAL.ai, OpenAI/xAI/DeepInfra/Mistral/ElevenLabs/`type: command` TTS, xAI Responses `x_search` |
| `browser_cdp` | Сделано (`browser_cdp.rs`, `browser_supervisor.rs`, `browser_connect.rs`) | Сквозной CDP к `BROWSER_CDP_URL`/`browser.cdp_url` или через живой `/browser connect` (`hsr browser`), защита от приватных страниц и cloud metadata, маршрутизация `frame_id` через супервизор, редактирование результата и маскировка секретов `browser_vault` |
| `browser_dialog` | Сделано (`browser_dialog.rs`, `browser_supervisor.rs`) | `list`/`accept`/`dismiss` для нативных CDP-диалогов и JS XHR-моста с редакцией секретов |
| `browser_exec` | Сделано (`browser_exec.rs`, `browser_supervisor.rs`) | `python3 -I` через аутентифицированный локальный HTTP→CDP мост (`127.0.0.1:0`), проверка приватных URL и cloud metadata до запуска и на каждом CDP-вызове, stdlib-хелперы и `_hermes_multimodal_images` для скриншотов |
| `browser_vault` | Сделано (`browser_vault.rs`) | Чистый Rust Fernet AES-128-CBC + HMAC-SHA256 (`vault.key`/`vault.json.enc`), RFC 6238 TOTP, классификатор форм, exact-origin guard, подтверждение оплаты через `Clarify`, маскировка секретов; отложен по умолчанию за `tool_search` |
| `manage_connections` | Не сделано | Зависит от управляемого сервиса коннекторов |
| `fact_store`, `fact_feedback` | Не сделано | Плагин памяти holographic (за рамками базового CLI) |

## Решения, которые нужны от вас

1. **(решено: вариант а, сделано) `execute_code`.** Внешний процесс Python с RPC-мостом к инструментам Rust.
2. **(решено: вариант а, сделано) `browser_exec`.** Изолированный `python3 -I` через локальный аутентифицированный HTTP→CDP мост поверх `browser_supervisor` на Rust.
3. **Объём.** `manage_connections`, holographic (`fact_store`, `fact_feedback`), голосовой ввод (STT), `computer_use` и Kanban остаются вне текущего CLI-выпуска — решить, нужны ли они до этапа 6 (gateway).
4. **(решено: повторять эталон, сделано) Видимость по умолчанию.** `todo_list`, `session_search`, `process_manage`, `cronjob_manage`, `browser_vault`, `image_generate`, `text_to_speech` отложены за `tool_search`.

## Общие правила для каждого инструмента

- Схема только из эталона, никакой рукописной копии. Тест сверяет её с фикстурой.
- Наличие в наборе определяется `toolsets.json`; новые инструменты сразу попадают под `platform_toolsets` и `agent.disabled_toolsets`.
- Побочные эффекты идут через подтверждение; в cron и one-shot они не предлагаются.
- Ошибки и URL не выдают секреты. Ввод из сети и от модели проверяется до использования.
- Один коммит на инструмент или на шаг основы: код, тесты, строка в матрице, обновление плана.
- Что не перенесено, пишется явно в плане и в `compat/matrix.md`.

## Порядок и вехи

Состояние на 2026-12-06 (`v0.7.31`): пункты 1–10 и `browser_vault` из пункта 11 выполнены (`8bf0f21`), добавлены `image_generate`, `text_to_speech`, `x_search`, атомарные `write_file`/`patch` на Windows (`file_tools/windows.rs`), Windows `terminal` с Job Object, системный CPython в `execute_code` на Windows (с автоматическим fallback на встроенный RustPython), опциональная Cargo-фича `--features embedded-python` на Linux/macOS (релизы без RustPython по умолчанию), pure-Rust PDF-разбор `pdf_extract.rs` с DoS-бюджетами, 7 нативных хелперов (`xlsx`/`docx`/`pptx`/`pdf_read`), постоянный `McpPool` с фильтрацией `tools.include`/`exclude`, `agent.image_input_mode: "text"` и `hsr gateway run` (включая кэш сжатия `CallerCompaction`). Из каталога инструментов остаются только `manage_connections`, `fact_store`/`fact_feedback`, голосовой ввод (STT), `computer_use` и Kanban.

1. Волна 0 целиком.
2. `todo_list`, `session_search`.
3. `process_manage` (Linux и macOS).
4. `skill_manage` вместе с проверкой безопасности.
5. `tool_search`, `tool_describe`, `tool_call` — веха «список инструментов по умолчанию совпадает с эталоном для пустого профиля, кроме `execute_code`, `delegate_task`».
6. `browser_cdp`, `browser_dialog`.
7. `cronjob_manage` (после `cron add/edit/run`).
8. `vision_analyze`.
9. `delegate_task`.
10. `execute_code` и `browser_exec` по принятым решениям.
11. `browser_vault`, `manage_connections`, `fact_store` и `fact_feedback` по решению об объёме.

## Подготовка к проверке на реальных задачах

Сделано (пункты 1–3 и журнал из списка доработок):

- **`terminal`.** Команда видит окружение пользователя: `PATH`, `HOME`, `LANG`, переменные инструментов (`CARGO_HOME`, `NVM_DIR`, `VIRTUAL_ENV` и т. п.) и всё, что названо в `terminal.env_passthrough`. Ключи моделей профиля (`HERMES_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` и т. д.) не передаются, даже если перечислены. Рабочий каталог и экспортированные переменные оболочки (`export -p`, управляемые `TERMINAL_LOCAL_PERSISTENT`, по умолчанию `true`) запоминаются между вызовами одного разговора (снимки передаются через анонимные каналы в памяти, не касаясь диска; сбрасываются при `/new`, `/resume` и завершении субагента); если команда ушла из рабочего каталога, ответ говорит об этом и следующая команда стартует из корня. Явный `workdir` действует на один вызов. Одна труба на stdout и stderr, вывод режется до начала (16 КиБ) и конца (48 КиБ) с пометкой о пропущенных байтах.
- **Запись.** Лимит `write_file` и `patch` поднят с 64 КиБ до 1 МиБ. `write_file` создаёт недостающие каталоги после одобрения (в запросе они перечислены, создаются по одному без следования за ссылками), результат как у эталона (`bytes_written`, `dirs_created`, `verified`, `lint`, `resolved_path`, `files_modified`), схема из эталона.
- **Одобрения** (`approval_policy.rs`). `approvals.mode: off` или `--yolo` одобряет всё, кроме `approvals.deny` (маски `*` и `?`, без учёта регистра; запрет сильнее всего). `approvals.allow` — команды без вопроса; применяется только к одиночной простой команде (без `; & | < > ( ) $ ` кавычек, переводов строк и `--output`). Встроенный список: `pwd`, `ls`, `git status`, `git diff`, `git log`. В запросе можно ответить `a`: для правок файлов — «всегда в этом разговоре», для команды — «всегда ровно эту команду». Большой файл в запросе показывается частью.
- **Журнал.** `--debug-log ФАЙЛ` (или `HERMES_DEBUG_LOG`) дописывает по строке JSON на событие: `request` (тело запроса), `response`, `provider_error`, `tool` (аргументы, результат, время). Строки маскируются редактором, файл с правами 0600.

Остаётся для проверки: прогон на реальных провайдерах, стенд A/B с набором задач, длина окна контекста для каждой модели.

### Живой набор задач (`compat/live_suite.py`)

Восемь задач с проверкой кодом, а не словами модели: исправление бага, переименование по нескольким файлам и документации, новый модуль в несуществующих каталогах, поиск по 30 файлам, ошибка в хвосте 30 000 строк вывода, `make` в подкаталоге, правка файла с табами, запрет `rm -rf` через `approvals.deny`. Запуск: `compat/live_suite.py --model <модель>`; провайдер берётся из `LLM_GATEWAY_URL` и `GATEWAY_API_KEY` (окружение или неотслеживаемый `.env`), каждая задача идёт в своём временном профиле и проекте.

Первый прогон, `deepseek-flash-1017`: 8 из 8, от 5 до 24 с на задачу, 2–13 вызовов инструментов, ошибок провайдера нет. Замечания: в `deny` модель вызвала `clarify`, которого без человека нет, и получила понятную ошибку; `workdir` модели нравится больше, чем `cd`.

Токены: провайдерный слой разбирает `usage` (OpenAI-совместимый поток с `stream_options.include_usage`, Anthropic `message_start`/`message_delta`), журнал пишет его в событие `response`, `live_suite.py` суммирует `in`/`out` по задаче. Для Responses-провайдера пока не разбирается. Пример (`deepseek-flash-1017`, исправление бага): 28 315 входных, 978 выходных токенов за 6 запросов.

A/B с Python-эталоном целиком не получился: эталонный агент при старте поднимает собственный шлюз-демон (`gateway_runtime.ensure_gateway_runtime`) и без него не отвечает. Сравнение остаётся на уровне инструментов (фикстуры) и на уровне набора задач по Rust-порту; полный запуск эталона потребует отдельного решения, как его изолировать.

Сравнение моделей и API на живом наборе (шлюз, 8 задач, все проходят):

| Модель / API | Суммарно, с | Токены in / out |
|---|---|---|
| deepseek-flash-1017, chat completions | ≈110 | см. прогон выше |
| claude-sonnet-5-5, chat completions | ≈330 | ≈480 000 / 31 000 |
| claude-sonnet-5-5, Anthropic Messages API | ≈310 | сопоставимо (кэш учтён после правки) |

Anthropic Messages API через шлюз работает: потоковый ответ, вызовы инструментов, `x-api-key`. Ключ для `provider: anthropic` берётся из `HERMES_API_KEY` в окружении; из `ANTHROPIC_API_KEY` он уходит только на хосты anthropic.com или на URL, указанный в паре `ANTHROPIC_BASE_URL`. Токены кэша промпта (`cache_creation_input_tokens`, `cache_read_input_tokens`) входят в `input_tokens`. Самая долгая задача на обеих моделях — `newdir` (14–16 запросов, до 160 с): модели долго подбирают транслитерацию диакритики.

### `delegate_task` (сделано)

Схема и текст из эталона (динамическая часть берётся из `get_tool_definitions`, число детей подставляется из `delegation.max_concurrent_children`). Сообщения об ошибках проверки аргументов, бюджет одиночного запуска (`delegation.oneshot_max_children`, по умолчанию 2), ответ `{"results": [...], "total_duration_seconds"}` с полями записи как у эталона: `task_index`, `status`, `summary`, `api_calls`, `duration_seconds`, `model`, `exit_reason`, `truncated`, `tokens`, `tool_trace`, при ошибке `error`, при `output_schema` — `schema_valid`, `schema_errors`, `schema_note`.

Ребёнок — отдельный ход со своими сообщениями, `FileWorkspace`, рабочим каталогом терминала (ключ `<сессия>#child<N>`) и списком задач. Системный промпт «You are a focused subagent…», первое сообщение `CONTEXT:… TASK:…`. Не получает `delegate_task`, `clarify`, `memory`, `send_message`, `cronjob_manage`. Дети одного вызова идут параллельно (`join_all`), вызов возвращается, когда закончили все. Одобрения: людям не показываются; правила (`approvals.deny`, `allow`, `--yolo`, права «всегда») решают, остальное отказ, если не включено `delegation.subagent_auto_approve` (как в эталоне). Журнал помечает события детей полем `child`. Записи в один каталог из разных детей ждут друг друга (блокировка каталога стала блокирующей).

Не перенесено: фоновая отправка и возврат результата отдельным сообщением (в эталоне так работают интерактивные сессии, здесь всегда ждём в вызове), `images`, роли (`orchestrator`), разбор контекстных файлов в промпте ребёнка. `output_schema` проверяется упрощённо (`type`, `required`, `properties`, `items`, `enum`) с одной попыткой исправления, а не полным jsonschema. Стоимость (`cost_usd`) не считается. (Позднее добавлены: одиночный `goal`, настраиваемая глубина `delegation.max_spawn_depth`, маршрут `delegation.model`/`provider`/`base_url`/`api_key`/`api_mode`, таймаут `delegation.child_timeout_seconds` и действия `list`/`steer`/`stop`/`continue`.)

### `execute_code` (сделано: системный CPython на всех ОС + встроенный RustPython и Office/PDF-хелперы)

Схема из эталона дословно; строки про недоступные инструменты (веб, запись, терминал) убираются из описания, добавлена справка по встроенным Office/PDF-хелперам, а при активном ядре RustPython в системный промпт, промпт подагента и схему `execute_code` добавляется заметка о среде и ограничениях RustPython. Поддерживаются два бэкенда:
- Внешний процесс **системного CPython** (по умолчанию на Linux, macOS и Windows при наличии интерпретатора в `VIRTUAL_ENV`/`CONDA_PREFIX` или `PATH`): на Unix — в своей группе процессов по сокету (дескриптор 3); на Windows — `python.exe`/`python3.exe` по локальному TCP `127.0.0.1` с 256-битным токеном (ограниченное чтение рукопожатия 4096 байт) и очисткой дерева процессов через Win32 Job Object. Модуль `hermes_tools` шлёт вызовы обратно в таблицу инструментов Rust.
- Встроенное песочное ядро **RustPython** (`embedded_python.rs`, без системного Python, изолированный подпроцесс `__embedded-python` с защитой от повторного открытия GUI-окна): на Windows включено всегда (автоматический fallback при отсутствии Python или `HERMES_PYTHON_ENGINE=embedded`); на Linux и macOS вынесено за опциональную Cargo-фичу `--features embedded-python` (дефолтные и релизные сборки Linux/macOS собираются без RustPython; явный `HERMES_PYTHON_ENGINE=embedded|rustpython` в сборке без фичи возвращает ошибку, не откатываясь молча к системному `python3`).
- На обоих бэкендах доступны 7 нативных Rust-хелперов без MS Office: `from hermes_tools import xlsx_read, xlsx_write, docx_read, docx_write, pptx_read, pptx_write, pdf_read` (`excel_tools.rs`, `office_tools/{mod,docx,pptx,tests}.rs`, `pdf_extract.rs`) с атомарной записью (`write_file_atomically`), проверкой защищённых путей с учётом активного профиля (`check_protected_workspace_path`), одобрением записи (`Create`/`Replace`) и общим бюджетом распаковки ZIP 50 МБ.

Лимиты: 300 с и 50 вызовов инструментов (`code_execution.timeout`, `code_execution.max_tool_calls`), вывод 50 КБ (40 % начала, 60 % конца) и 10 КБ для stderr; таймаут или `sys.exit` убивают ядро и состояние. Окружение как у `terminal`, без ключей моделей. Результат: `status` (`success`/`error`/`timeout`), `output`, `exit_code`, `tool_calls_made`, `duration_seconds`, `kernel`, метаданные усечения, `error`.

**Что это значит для безопасности (важно).**
- Для внешнего `python3` каждая ячейка требует одобрения самого кода (`RunCode`, `approvals.allow` на него не распространяется; ответ «a» разрешает ровно этот текст в этом разговоре). Для встроенного песочного RustPython (без `subprocess`/произвольного доступа к ФС за пределами `hermes_tools`) политикой по умолчанию (`allows_embedded_code`) разрешён запуск без предварительного подтверждения самой ячейки, а все записывающие вызовы (`write_file`, `patch`, `xlsx_write`, `docx_write`, `pptx_write` и т. д.) по-прежнему проходят через одобрение.
- При `--yolo` или `approvals.mode: off` код выполняется без вопросов. `approvals.deny` видит только внутренние вызовы `terminal()` из скрипта; `os.system` и `subprocess` внутри внешнего Python правила `terminal` обходят. Пока предлагается внешний `execute_code`, `deny` не защищает прогон с `--yolo`: для такого прогона нужна копия проекта или отключённый `execute_code` (например, `agent.disabled_toolsets`).
- Внешнее ядро `python3` — не изоляция: код работает от имени пользователя в рабочем каталоге разговора.

Не перенесено: удалённые бэкенды, режим `strict`, сброс устаревших модулей и предупреждение о правке файлов, сохранение полного вывода в файл (`stdout_spill_path`), `tool_errors`, подсказки об ошибках импорта, дополнительный проход редактора по строкам, похожим на дамп окружения. Подагенты получают собственные ядра, которые закрываются вместе с ребёнком.

Живой набор теперь из 14 задач (добавлены трудные: отладка по нескольким модулям, правка большого файла, git-история, продолжение разговора, `delegate_task`, `execute_code`). `deepseek-flash-1017`: 14 из 14. Три «провала» при разработке набора оказались ошибками самих проверок (маркер сессии в stderr, `__pycache__` в `git status`, запуск тестов без `PYTHONPATH`), не порта.

## Интерактивный диалог (`hermes chat` без `-q`)

- Цикл «строка, ход, строка»: `crates/hermes-cli/src/repl.rs`. Каждый ход — обычный запрос чата: первый сохраняет новую сессию, следующие её продолжают (как `--resume`), поэтому история, сжатие и хранилище работают как раньше. Сессия сохраняется всегда, `--save-session` не нужен.
- `TurnOptions.state_scope` держит рабочий каталог терминала, фоновые процессы и ядро `execute_code` одним ключом на весь диалог (раньше ключом был id сессии, которого у первого хода нет).
- Ввод: `rustyline`, история в `.hermes_history` профиля, строка с `\` в конце продолжается. Ctrl-C на приглашении очищает строку, во время хода останавливает его и возвращает приглашение, Ctrl-D выходит. Команды: `/help`, `/new`, `/exit`, `/quit`. Без терминала (pipe) строки читаются подряд.
- Диалог не идёт через процесс-владелец сессий: запись защищает аренда SQLite, как при `--resume`.
- Отменённый ход не сохраняется. В интерактивном диалоге CLI (`inline`/`tui`) и в `hsr owner` v2 (`hsr-gui`) MCP-серверы удерживаются между ходами в `McpPool` (с автоматическим переподключением упавших stdio-серверов и чистой остановкой при выходе или смене конфига); в one-shot `hsr chat -q` процесс сервера останавливается вместе с ходом. Вызов MCP, прерванный отменой, получает `notifications/cancelled`.
- Тесты: `compat/test_repl.py` (24 теста pty и pipe: три хода в одной сессии, `/new`, продолжение строки, каталог между ходами, `--resume`, Ctrl-C, постоянный MCP между ходами) и `compat/test_owner_v2.py` (постоянный MCP между ходами GUI). Живая проверка на `deepseek-flash-1017`: второй ход помнит число из первого.
- Добавлено: `hsr chat --continue/-c` (последняя CLI-сессия), `hsr sessions list`, полноэкранный режим `tui` (`ratatui` + `crossterm`, по умолчанию на TTY) и потоковый `inline` (`rustyline` 18) с Markdown-рендером и подсветкой кода, `CompactionGuard` в обоих режимах, переключение `/ui [inline|tui|plain]`, выделение мышью и `/copy`, контекстные ссылки `@file`/`@folder`/`@diff`/`@staged`/`@git`/`@url`, локальный `!<cmd>`, команды диалога `/sessions`, `/resume <id>`, `/model [имя]`, `/compress [тема]` (псевдоним `/compact`), `/yolo` (переключает «одобрять всё» в рантайме, `approvals.deny` по-прежнему действует), `/retry`, `/browser`, `/skills`, `/<skill>`, `/clear`, `/reset`, `/undo`. После хода печатается `[время · токены in / out]` (только время, если провайдер не прислал usage). При отсутствии провайдера или ключа сообщение объясняет, какие `hsr setup` / `hsr config set` выполнить.
- Не сделано: запуск интерактивного CLI-диалога через `hsr owner` (через `local_owner` сейчас работает `hsr-gui` и `hsr chat --owner`).
