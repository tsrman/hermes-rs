# hermes-rs

A fast, standalone Rust implementation of [Hermes Agent](https://github.com/NousResearch/hermes-agent) — a single native CLI binary (`hsr`) with no Python runtime dependency, designed to live cleanly side-by-side with Python `hermes` using `~/.hsr` by default (override with `HSR_HOME` or `HERMES_HOME`) while staying drop-in compatible with existing `~/.hermes` profiles, `config.yaml`, `.env`, `auth.json`, skills, cron jobs, and SQLite `state.db` history.

> Current releases: CLI **`v0.7.87`** (Linux x86_64/arm64 GNU & musl, macOS Apple Silicon & Intel, Windows x64) · Desktop GUI **`gui-v0.7.87`** (standalone `hsr-gui` for Linux GNU/musl & Windows x64; GUI versioning was synchronized with CLI starting at `0.7.14`, up from `gui-v0.4.11`)

## Highlights

- **Zero-dependency native binary**: Fast startup, low memory footprint, and static musl builds for Linux containers without Python.
- **Interactive terminal UX**:
  - **Full-screen TUI mode** (default on TTY, or `--ui tui` / `/ui tui`): header status bar (profile, model, context usage), scrollable Markdown feed, tool cards, command palette, multiline composer that also takes messages for the model while a turn runs, with persisted Up/Down history, and interactive approval, clarify, and `/sessions` picker modals.
  - **Inline mode** (`--ui inline` or `/ui inline`): streaming Markdown with syntax highlighting, live tool badges and spinners, `/` slash-command autocompletion, and native terminal scrollback.
  - **Plain & JSON modes**: automatic plain fallback for pipes/`NO_COLOR`, plus versioned NDJSON streaming via `--events-json` for programmatic integrations.
- **Drop-in profile & database compatibility**:
  - Uses `~/.hsr` by default (or `HSR_HOME` / `HERMES_HOME`) and reads existing `~/.hermes` profile layouts (`config.yaml`, `.env`, `SOUL.md`, `memories/{MEMORY,USER}.md`, `skills/`, `auth.json`, `cron/jobs.json`, `state.db`).
  - Safe copy-based migration for early SQLite schemas (`v1..v32 → v33`, covering Hermes v0.15+ and legacy FTS layouts `v0/v1/v2 → v3`) with byte-for-byte history verification.
- **Broad provider & multimodal support**:
  - OpenAI-compatible Chat Completions (streaming & non-streaming), OpenAI Responses API, Anthropic Messages (API key & OAuth), AWS Bedrock (Converse REST + SigV4/Bearer + Guardrails + Mantle Responses), Google Vertex AI (Service Account RS256 JWT & ADC), NVIDIA NIM, 32 named key-based providers, and OAuth refresh (`openai-codex`, `nous`, `xai-oauth`, `qwen-oauth`, `minimax-oauth`).
  - Multimodal image input across OpenAI Chat Completions, OpenAI Responses, Anthropic Messages, and AWS Bedrock Converse.
- **Built-in tools & MCP**:
  - Workspace-scoped file tools (`read_file` with image detection, document extraction including a bounded pure-Rust PDF fallback, and symlink/reparse checks, `search_files`, atomic `write_file` & `patch` on Linux, macOS, and Windows), local `terminal` (Linux/macOS with persistent shell state & `process_manage`/PTY; Windows foreground `cmd.exe` with Win32 Job Object process-tree cleanup, without `background`/`process_manage` or persistent shell env between calls), persistent `execute_code` kernel (system CPython on Linux/macOS/Windows; automatic embedded RustPython fallback on Windows and optional `--features embedded-python` on Unix) with native pure-Rust document & OCR helpers (`xlsx_read`/`xlsx_write`, `docx_read`/`docx_write` with embedded pictures, `docx_edit` for changing the text of an existing document in place, `pptx_read`/`pptx_write`, `pdf_read`, `pdf_extract_images` (also draws pages whose text is outlines, parts of pages, and each chart or photo separately), `image_edit` (crop, turn, shrink), `pdf_write` for new PDF files (with a built-in font for Latin, Cyrillic and Greek; also joins PDF files), `pdf_labels`/`pdf_translate` for translating a drawing or page in place, also when it is a scan (upright or lying on its side) or its letters are drawn as outlines, `pdf_tables` for taking the tables of a PDF to Excel, `pdf_compare` for finding and framing the differences between two versions of a PDF, `pdf_texts`/`pdf_edit` for writing over the pages of an existing PDF, `mail_read` for Outlook `.msg` and `.eml` letters with their attachments, `dwg_read` for the texts, dimensions, tables and block attributes of AutoCAD DWG/DXF drawings, `dwg_edit` for replacing them, for example with a translation, and `vision_analyze` — no MS Office or Poppler required), `delegate_task` subagents (with nested depth, `list`/`steer`/`stop`/`continue`), `memory`, `todo_list`, `session_search`, `clarify`, `skills_list`/`skill_view`/`skill_manage`, `cronjob_manage`, `web_search`/`web_extract` (10 backends + keyless failover + website blocklist), `browser_cdp`, `vision_analyze`, `image_generate` (FAL.ai), `text_to_speech` (HTTP & local command), and `x_search` (xAI Responses).
  - Full MCP client (`stdio`, Streamable HTTP, and legacy `sse`) with cancellation (`notifications/cancelled`), session recovery, resources, prompts, media caching, disk spillover, OAuth bearer tokens, and sanitized `initialize.instructions` injection into the system prompt for trusted servers (excluded when `trust: untrusted`).
- **Security & approvals**:
  - Dangerous-command detector, allow/deny policies, hardline safety floor, secret redaction before persistence, SSRF protection (`url_safety`), and configurable `security.website_blocklist`.
  - Note: command hardline checks are heuristic guards rather than an OS sandbox; `--yolo` (or `approvals.mode: off`) grants the model the permissions of the current OS user. In embedded RustPython (`execute_code`), file deletions and `shutil.move`/`copy` overwrites are restricted to model-created files inside the active workspace (this prevents deleting pre-existing user files, though normal file editing via `open("w")` inside the workspace remains available).

## Installation

### Prebuilt Binaries (GitHub Releases)

Download the archive and `.sha256` checksum for your platform from [Releases](https://github.com/tsrman/hermes-rs/releases):

| Platform | Target |
| --- | --- |
| Linux x86_64 | `x86_64-unknown-linux-gnu` (glibc), `x86_64-unknown-linux-musl` (Alpine / static), `x86_64-unknown-linux-musl-embedded` (static + embedded RustPython, no system `python3` required) |
| Linux arm64 | `aarch64-unknown-linux-gnu` (glibc), `aarch64-unknown-linux-musl` (Alpine / static), `aarch64-unknown-linux-musl-embedded` (static + embedded RustPython, no system `python3` required) |
| macOS Apple Silicon | `aarch64-apple-darwin` |
| macOS Intel | `x86_64-apple-darwin` |
| Windows x64 | `x86_64-pc-windows-msvc` |

**Linux / macOS:**

```bash
tag=v0.7.87
target=x86_64-unknown-linux-gnu
archive="hsr-${tag#v}-$target.tar.gz"
url="https://github.com/tsrman/hermes-rs/releases/download/$tag"
(
  set -e
  tmp="$(mktemp -d)"
  cd "$tmp"
  curl -fsSLO "$url/$archive"
  curl -fsSLO "$url/$archive.sha256"
  if command -v sha256sum >/dev/null; then
    sha256sum --check "$archive.sha256"
  else
    shasum -a 256 -c "$archive.sha256"
  fi
  tar -xzf "$archive" hsr
  mkdir -p "$HOME/.local/bin"
  install -m 755 hsr "$HOME/.local/bin/hsr"
) && hsr --help
```

**Windows (PowerShell):**

```powershell
$Tag = 'v0.7.87'
$Archive = "hsr-$($Tag.Substring(1))-x86_64-pc-windows-msvc.zip"
$Url = "https://github.com/tsrman/hermes-rs/releases/download/$Tag"
Invoke-WebRequest "$Url/$Archive" -OutFile $Archive
Invoke-WebRequest "$Url/$Archive.sha256" -OutFile "$Archive.sha256"
$Expected = (Get-Content "$Archive.sha256").Split(' ')[0]
if ((Get-FileHash $Archive -Algorithm SHA256).Hash -ne $Expected) { throw 'SHA-256 mismatch' }
$InstallDir = Join-Path $env:LOCALAPPDATA "hermes-rs\$Tag"
Expand-Archive -LiteralPath $Archive -DestinationPath $InstallDir
& (Join-Path $InstallDir 'hsr.exe') --help
```

### Build from Source

Requires Rust `1.100+` (workspace MSRV `1.100`):

```bash
cargo build --release --locked -p hermes-cli
./target/release/hsr --help

# Optional on Linux/macOS: bundle the embedded RustPython fallback into `hsr`
# (enabled automatically on Windows; default Linux/macOS builds use system `python3`)
cargo build --release --locked -p hermes-cli --features embedded-python
```

## Quick Start

```bash
# Run the interactive setup wizard (creates all profile directories, starter files, config.yaml, .env, state.db)
hsr setup

# Or quick-setup via Nous Portal OAuth / download official bundled skills / switch models / diagnose
hsr setup --portal
hsr skills sync
hsr model
hsr doctor

# Start an interactive conversation in full-screen TUI mode (uses ~/.hsr by default; `hsr chat` is equivalent)
hsr

# Start in inline streaming mode
hsr --ui inline

# Run a single non-interactive query and save the session
hsr chat --oneshot -q "Summarize the files in this directory" --save-session

# Resume the last CLI session or a specific session ID
hsr --continue
hsr --resume <session-id>

# Use a separate profile directory (under ~/.hsr/profiles/work)
hsr -p work

# Stream machine-readable NDJSON events (version: 1)
hsr chat --events-json -q "Read README.md"
```

### Migrating an Existing Python Hermes Profile

Before switching an existing `~/.hermes` profile (including older `state.db` schemas from v0.15+), inspect and migrate a verified copy:

```bash
# Check profile inventory and schema version (Linux)
hsr profile check

# Migrate a copy of an older state.db (v1..v32 -> v33 with FTS5 v3)
hsr sessions migrate --output /path/to/migrated-state.db
```

### Custom Endpoints and `extra_body`

Extra request fields for a `custom` endpoint (for example `chat_template_kwargs`) are read from the matching `providers.<name>.extra_body` (or `custom_providers[].extra_body`) entry, not from `model:` or the top level:

```yaml
model:
  provider: custom
  default: qwenflash
  base_url: https://example.invalid/v1
providers:
  myendpoint:
    base_url: https://example.invalid/v1
    extra_body:
      chat_template_kwargs: {enable_thinking: true}
```

An entry applies only when its `base_url` equals the active base URL (a trailing `/` is ignored), so overriding the URL with `--base-url`, `HERMES_BASE_URL` or a different `model.base_url` (for example a logging proxy) disables it. If the entry has a `model`, it must match the active model. Reasoning effort is set with `agent.reasoning_effort`. `hsr` warns at startup, and `hsr doctor` reports, when an `extra_body` is misplaced or not applied; `hsr --version` prints the build.

### Crash Safety and Backups of Sessions

While a turn runs, the question, every model reply and every tool result go to `<profile>/unfinished/` at once. After a crash or a power cut the next start of `hsr` adds that turn to its session, marked as interrupted. Once a day, before a turn, `hsr` also puts a checked copy of `state.db` into `<profile>/backups/` and keeps the last seven; `hsr sessions backup` makes one at any time.

```yaml
sessions:
  backup_hours: 24  # 0 turns the copies off
  backup_keep: 7
```

To go back to a copy, close every `hsr`, rename `state.db`, `state.db-wal` and `state.db-shm`, and put the copy in place of `state.db`.

### Picture Size

Large PNG and JPEG pictures, from tools and from your messages, are made smaller before they go to the model: at most 2000 pixels on the longer side and 4.5 MB. The model is told the factor for coordinates, and `vision_analyze` with a `region` still cuts from the original file. If drawings or scans need more detail, raise the limit:

```yaml
vision:
  max_side: 4000  # 2000 by default; 0 does not limit the sides, only the 4.5 MB
```

or run `hsr config set vision.max_side 4000`. Many providers shrink large pictures themselves, so a higher limit does not always help. GIF, WebP and very large PNG files (over 64 MB unpacked, about 4700x4700 pixels) are sent as they are.

### Background Work

The model can leave commands (`background=true`, Linux and macOS) and subagents (`delegate_task` with `background=true`, all systems) running after its turn. When they end, the full-screen interface starts a turn with the result; the line interface and the desktop app give it to the model with your next message. The frame of the composer shows how much is running, `/background` lists it and `/background stop` stops it. Everything stops when `hsr` exits. Nobody can approve actions for a background subagent, so what the rules do not allow is refused. `-q` runs, cron jobs and the gateway have no background subagents.

### Python Engine Selection (`execute_code` & `browser_exec`)

By default (`auto`), `execute_code` and `browser_exec` prefer a runnable system Python (`VIRTUAL_ENV`, `CONDA_PREFIX`, or `PATH`; Microsoft Store `WindowsApps` stubs are skipped) and fall back to the built-in RustPython engine only on Windows or Unix builds compiled with `--features embedded-python`.

To disable the embedded RustPython fallback completely (strict fail-closed mode — returns an explicit error if no runnable system Python is found), set `system` (or `cpython`) via any of the following (precedence: process environment > profile `.env` > `config.yaml` > `auto`):

- Process environment: `HERMES_PYTHON_ENGINE=system`
- Profile `.env`: `HERMES_PYTHON_ENGINE=system`
- `config.yaml` (or `hsr config set code_execution.python_engine system`):

```yaml
code_execution:
  python_engine: system # auto | system | cpython | embedded | rustpython
```

Use `embedded` (or `rustpython`) to force the built-in RustPython engine (fails closed on builds without `--features embedded-python`).

The embedded engine has two limits of its own:

```yaml
code_execution:
  read_scope: workspace # workspace | system
  max_memory_mb: 2048   # 0 removes the limit
```

- `read_scope: workspace` lets the code read only the workspace, its temporary directory, and the profile's `skills/`, `cache/documents/` and `cache/spillover/`. It is the default for the HTTP API (`platforms.api_server`); elsewhere the default is `system`, which allows every file that is not protected. `/proc`, `/sys`, `/dev` and `/run` are closed in both.
- `max_memory_mb` limits the worker process on Linux and Windows. Code that exceeds it ends its kernel, and the next cell starts a new one. macOS has no such limit.

Neither setting applies to system Python or `terminal`, which can read whatever the `hsr` user can.

## CLI Commands

| Command | Description |
| --- | --- |
| `hsr setup [OPTIONS]` | Interactive setup wizard (`--portal`, `--non-interactive`): initializes profile directories, starter files, `config.yaml`, `.env`, `state.db`, provider, and skills. |
| `hsr model` | Show or switch the default LLM provider and model. |
| `hsr doctor [--json] [--fix]` | Diagnose profile directories, `config.yaml`, credentials, database, local owner, and `extra_body` matching. |
| `hsr skills [sync\|list]` | Download, sync, or inspect bundled Markdown skills in the selected profile. |
| `hsr mcp [list\|enable\|disable]` | List, enable, or disable MCP servers configured in `config.yaml`. |
| `hsr auth <subcommand>` | Authenticate with OAuth providers (`login`, `status`, `refresh`, `logout`) via PKCE / device code and inspect stored credentials. |
| `hsr browser <subcommand>` | Connect to, inspect, or disconnect a live local CDP browser session (`connect`, `status`, `disconnect`). |
| `hsr chat [OPTIONS]` | Interactive REPL/TUI or single-turn `-q` chat (`--ui`, `--model`, `--provider`, `--base-url`, `--save-session`, `--resume`, `--continue`, `--yolo`, `--oneshot`, `--events-json`, `--max-turns`). |
| `hsr sessions <subcommand>` | Inspect, full-text search, back up, or migrate SQLite `state.db` sessions (`list [--all\|--cwd]`, `show`, `search`, `backup`, `migrate`; `v1..v32 → v33`). |
| `hsr profile <check\|migrate>` | Inspect a profile directory and prepare a verified migration copy (Linux). |
| `hsr cron <subcommand>` | Manage and execute local scheduled jobs (`list`, `add`, `edit`, `pause`, `resume`, `run`, `cancel`, `remove`, `status`, `runs`, `incidents`, `notepad`, `doctor`, `tick`, `preview`) in the shared `cron/jobs.json` / `executions.db` / `notepad.db` format. |
| `hsr config set <key> <value>` | Update nested keys in the selected profile's `config.yaml`. |
| `hsr gateway run [OPTIONS]` | Run the unified gateway (`--host`, `--port`, `--key`, `--only api\|telegram\|discord\|slack`): HTTP/SSE Runs API, OpenAI-compatible `/v1/{models,chat/completions,responses}`, built-in Web Dashboard (`/` / `/dashboard`), and Telegram/Discord/Slack bots with STT voice support. |
| `hsr acp [--cwd] [--yolo]` | Run the JSON-RPC 2.0 stdio Agent Client Protocol (ACP) server for editors (Zed, JetBrains, VS Code, Neovim). |
| `hsr owner` | Run the local session authority daemon for the selected profile (Unix socket / Windows loopback TCP). |

Inside interactive `hsr chat`, available slash commands include `/help`, `/new`, `/sessions`, `/resume`, `/model`, `/compress` (`/compact`), `/usage` (tokens of the session), `/yolo`, `/retry`, `/ui [inline|tui|plain]`, `/browser`, `/skills`, `/<skill>`, `/clear`, `/reset`, `/undo`, `/copy`, `/paste`, `/detach`, and `/exit`, alongside `@` context refs (`@file`, `@folder`, `@diff`, `@staged`, `@git`, `@url`) and local `!<cmd>`. Local clipboard image paste works directly via `Ctrl+V` / `Shift+Insert` (Wayland, X11/`ssh -X`, macOS, Windows, WSL); for Windows Terminal over SSH, convert clipboard screenshots to `data:image/...;base64,...` using [examples/windows-clipboard-image-to-datauri.ps1](examples/windows-clipboard-image-to-datauri.ps1) (supports `-InstallShortcut` to create a `Ctrl+Alt+V` Desktop shortcut) or the ready-made archive [examples/windows-clipboard-image-shortcut.zip](examples/windows-clipboard-image-shortcut.zip), then press `Ctrl+V` in `hsr`.

`hsr` asks the model for short news during long work and reminds it after 10 silent steps (`agent.stall_guards: false` turns the reminder off). The model's reasoning stays off the screen by default: in the full-screen mode `Ctrl+T` shows or hides it, and `display.show_reasoning: true` shows it from the start in every interface. A model that sends its reasoning over the chat completions API gets it back with each step, unless the server refuses it. Claude gets its signed thinking back, and the Responses API its encrypted reasoning: only the model and the endpoint that wrote them, and Claude only while the conversation before them is unchanged. AWS Bedrock Converse does not get it back.

## Workspace Architecture

```text
hermes-rs/
├── crates/
│   ├── hermes-core/     # Protocol primitives (UTF-8 chunk-safe SSE decoder)
│   ├── hermes-runtime/  # Config, providers, OAuth, SQLite storage, compaction, tools, MCP, cron, turn loop
│   ├── hermes-cli/      # `hsr` executable, REPL/TUI, approvals, session owner, subcommands
│   └── hermes-gui/      # Standalone GPUI desktop app (`hsr-gui`) with embedded owner (and Python worker on Windows / `--features embedded-python`)
├── compat/              # Local fixture model server, Python end-to-end compat suite, release packaging
├── docs/                # Extension interface docs and migration plans
└── examples/            # Annotated `config.yaml`, Python SDK wrapper (`--events-json`), MCP plugin, and Windows SSH clipboard image helpers (`.ps1` + `.zip` shortcut)
```

## Development & Testing

```bash
# Check formatting across all workspace crates (including hermes-gui)
cargo fmt --all -- --check

# Lint and test CLI crates (default workspace members; requires loopback networking)
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked

# Lint and test the desktop GUI crate (requires GPUI system libs on Linux)
cargo clippy -p hermes-gui --all-targets --locked -- -D warnings
cargo test -p hermes-gui --locked

# Build CLI and run Python compatibility suite (requires loopback networking)
cargo build --locked -p hermes-cli
python3 -m unittest discover -s compat -p 'test_*.py' -v
```

For quick local experiments without an external API key:

```bash
python3 compat/model_server.py --scenario tool
# Use the printed address:
HERMES_API_KEY=test target/debug/hsr chat --oneshot \
  -q 'Read fixture.txt' --base-url http://127.0.0.1:<port>/v1 --model fixture
```

## Documentation

- **Compatibility Matrix**: [compat/matrix.md](compat/matrix.md) — detailed feature parity status against upstream `NousResearch/hermes-agent`.
- **Compatibility & Release Guide**: [compat/README.md](compat/README.md) — reference fixtures, installation, profile migration, and rollback procedures.
- **Extensions & Python Integration**: [docs/extensions.md](docs/extensions.md) — Markdown skills, MCP servers, `execute_code`, and `--events-json` SDK usage.
- **Docker & System Services**: [docs/deployment.md](docs/deployment.md) — multi-stage `Dockerfile`, `compose.yaml`, Linux `systemd` (user/system), macOS `launchd`, and Windows Scheduled Tasks.
- **Open WebUI with a private sandbox per user**: [English](deploy/openwebui/README.en.md), [Russian](deploy/openwebui/README.md) — installation, updating, settings, chat commands and troubleshooting.
- **Windows Code Signing**: [docs/windows-code-signing.md](docs/windows-code-signing.md) — generating a self-signed Authenticode certificate on Linux, configuring GitHub Actions secrets, and installing the public `.cer` on Windows.
- **Repository Guidelines**: [AGENTS.md](AGENTS.md) — build, style, testing, and security conventions.

## License

MIT, see [LICENSE](LICENSE). hermes-rs is a rewrite of [Hermes Agent](https://github.com/NousResearch/hermes-agent), © 2025 Nous Research, also under the MIT license.
