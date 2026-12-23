# Docker и системные сервисы (`hsr`)

Руководство по запуску `hsr` в Docker / Docker Compose и в виде фоновых системных сервисов на Linux (`systemd`), macOS (`launchd`) и Windows (`Scheduled Tasks`).

---

## 1. Docker и Docker Compose

Корневой [Dockerfile](../Dockerfile) собирает минимальный multi-stage образ (`rust:1.100.0-bookworm` → `debian:trixie-slim`) с:
- непривилегированным пользователем `hsr` (`uid 10001`, `gid 10001`);
- профилем в `/data/profile` (`HSR_HOME=/data/profile`, права `0700`) и рабочей папкой `/workspace`;
- обработкой `STOPSIGNAL SIGTERM` (чистое завершение без ожидания `SIGKILL`);
- встроенным `HEALTHCHECK` по `GET http://127.0.0.1:8642/health`.

### Сборка образа

```bash
# Стандартная компактная сборка (без встроенного RustPython)
docker build -t hermes-rs:local .

# Опционально: включить встроенный RustPython fallback внутрь образа
docker build --build-arg HSR_FEATURES=embedded-python -t hermes-rs:embedded .
```

Начиная с релизов по тегам `v*`, workflow [docker.yml](../.github/workflows/docker.yml) также публикует мультиархитектурные образы (`linux/amd64`, `linux/arm64`) в `ghcr.io/tsrman/hermes-rs`:

| Вариант | Теги | Python для `execute_code` |
|---|---|---|
| Стандартный | `latest`, `X.Y`, `X.Y.Z`, `vX.Y.Z` | нет (в образе нет системного `python3`) |
| Со встроенным RustPython (релизы после `v0.7.59`) | `latest-embedded`, `X.Y-embedded`, `X.Y.Z-embedded`, `vX.Y.Z-embedded` | встроенный RustPython |
| Брокер для [Open WebUI](../deploy/openwebui/README.md) (релизы после `v0.7.61`) | `latest-broker`, `X.Y-broker`, `X.Y.Z-broker`, `vX.Y.Z-broker` | — |

```bash
HSR_IMAGE=ghcr.io/tsrman/hermes-rs:latest-embedded docker compose up -d --no-build
```

RustPython ограничивает запись рабочей папкой, но не изолирует пользователей друг от друга: у сессий HTTP API чтение тоже ограничено рабочей папкой, но папка, память и ключи шлюза у всех общие. Для нескольких пользователей запускайте отдельный контейнер на каждого.

### Запуск через Docker Compose

Файл [compose.yaml](../compose.yaml) запускает `hsr gateway run` с `read_only: true`, `cap_drop: [ALL]`, `no-new-privileges:true`, `init: true` и публикацией порта только на loopback хоста (`127.0.0.1:8642`).

```bash
# 1. Подготовьте рабочий каталог и ключ API gateway (>= 16 случайных символов)
mkdir -p ./workspace
export API_SERVER_KEY="$(openssl rand -hex 32)"
export HERMES_API_KEY="sk-..."

# 2. Запустите HTTP/SSE gateway
docker compose up -d --build

# 3. Проверьте готовность
curl -fsS http://127.0.0.1:8642/health

# 4. (Опционально) включите фоновый планировщик `hsr cron tick` поверх того же тома профиля
docker compose --profile cron up -d
```

Инициализация профиля внутри тома (единоразово, если не монтируете готовый `config.yaml`):

```bash
docker compose run --rm hsr-gateway setup --non-interactive
docker compose run --rm hsr-gateway doctor
```

Одноразовый CLI-запрос в том же образе:

```bash
docker run --rm \
  -e HERMES_API_KEY="$HERMES_API_KEY" \
  -v "$PWD/workspace:/workspace" \
  hermes-rs:local chat --oneshot -q "Summarize README.md"
```

### Работа за обратным прокси (TLS / домен)

Не открывайте порт `8642` напрямую в интернет без TLS. Проксируйте запросы через nginx/Caddy к `127.0.0.1:8642` и явно укажите разрешённые `Host` и (при браузерных клиентах) `Origin`:

```bash
API_SERVER_ALLOWED_HOSTS=hermes.internal.example
API_SERVER_CORS_ORIGINS=https://app.example
# Опционально: имя модели на GET /v1/models (по умолчанию hermes-agent)
API_SERVER_MODEL_NAME=hermes-agent
```

API server поддерживает OpenAI-совместимые клиенты (`GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/responses` с заголовком `X-Hermes-Session-Key` и `previous_response_id`), Runs API (`/v1/runs`, `/events`, `/stop`, `/clarify`, `/approval`) и встроенный **Web Dashboard** на `http://127.0.0.1:8642/` (чат, просмотр сессий SQLite, статус платформ, MCP и cron).

События `/v1/runs/{id}/events` содержат вызовы инструментов и текст ответа по частям (`message.delta`, поле `delta`); полный ответ приходит в `run.completed`. В `chat/completions` и `responses` можно передавать картинки (`image_url`, `input_image`): до 20 на запрос, `data:`-ссылки PNG, JPEG, WebP и GIF или адреса http(s), которые загружает сам провайдер модели. На другие типы вложений сервер отвечает 400. В сохранённой сессии от картинки остаётся только пометка, поэтому в следующих запросах передавайте её снова.

### Open WebUI с отдельной песочницей на пользователя

Pipe и брокер для Open WebUI, которые запускают отдельный контейнер `hsr` на каждого пользователя, описаны в [deploy/openwebui](../deploy/openwebui/README.md).

### Подключение Telegram, Discord, Slack и голосового ввода (STT)

`hsr gateway run` может запускать HTTP API, Web Dashboard, Telegram, Discord и Slack одновременно (или выборочно через `--only api|telegram|discord|slack`). По умолчанию доступ во всех мессенджерах **fail-closed** (узнать свой ID можно командой `/whoami` или `!whoami`):

```bash
# Telegram (+ автоматическая расшифровка голосовых сообщений через STT)
export TELEGRAM_BOT_TOKEN="123456:AA..."
export TELEGRAM_ALLOWED_USERS="123456789"
export TELEGRAM_HOME_CHANNEL="-1001234567890"
# Опционально для STT (голосовые сообщения): GROQ_API_KEY, VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY или stt.command в config.yaml

# Discord (Gateway WebSocket v10)
export DISCORD_BOT_TOKEN="..."
export DISCORD_ALLOWED_USERS="123456789012345678"
export DISCORD_HOME_CHANNEL="123456789012345678"

# Slack (Socket Mode)
export SLACK_BOT_TOKEN="xoxb-..."
export SLACK_APP_TOKEN="xapp-..."
export SLACK_ALLOWED_USERS="U01234567"
export SLACK_HOME_CHANNEL="C01234567"

hsr gateway run
```

Доставка результатов cron поддерживается для `--deliver local`, `telegram[:<chat_id>[:<thread_id>]]`, `discord[:<channel_id>]` и `slack[:<channel_id>]` (плюс `--failure-deliver`).

### Подключение к IDE по ACP (`hsr acp`)

Редакторы с поддержкой Agent Client Protocol (Zed, JetBrains, VS Code, Neovim) могут запускать `hsr acp` напрямую как локального агента по JSON-RPC 2.0 stdio (`hsr acp [--cwd <path>] [--yolo]`).

---

## 2. Linux (`systemd`)

### Пользовательские сервисы (`deploy/systemd/user/`)

Подходят для личного профиля `~/.hsr` и бинарника `~/.local/bin/hsr`:

- [hsr-gateway.service](../deploy/systemd/user/hsr-gateway.service) — HTTP/SSE Runs API (`hsr gateway run`)
- [hsr-owner.service](../deploy/systemd/user/hsr-owner.service) — локальный владелец сессий (`hsr owner`, для `hsr` и `hsr-gui`)
- [hsr-cron.service](../deploy/systemd/user/hsr-cron.service) + [hsr-cron.timer](../deploy/systemd/user/hsr-cron.timer) — минутный тик планировщика (`hsr cron tick`)

Установка:

```bash
mkdir -p ~/.config/systemd/user
cp deploy/systemd/user/hsr-* ~/.config/systemd/user/
systemctl --user daemon-reload

# Включите нужные сервисы:
systemctl --user enable --now hsr-gateway.service
systemctl --user enable --now hsr-owner.service
systemctl --user enable --now hsr-cron.timer

# Чтобы сервисы работали без активного входа пользователя в систему:
sudo loginctl enable-linger "$USER"

# Проверка статуса и логов:
systemctl --user status hsr-gateway.service
journalctl --user -u hsr-gateway.service -f
```

Для именованного профиля (`-p work`) переопределите `ExecStart` через `systemctl --user edit hsr-gateway.service` (drop-in override).

### Системный сервис (`deploy/systemd/system/`)

Для выделенного сервера с отдельным системным пользователем `hsr`, строгой изоляцией ФС (`ProtectSystem=strict`, `ProtectHome=yes`, `CapabilityBoundingSet=`) и профилем в `/var/lib/hsr/profile`:

```bash
# 1. Создайте системного пользователя и установите бинарник
sudo useradd --system --home-dir /var/lib/hsr --shell /usr/sbin/nologin hsr
sudo install -m 0755 hsr /usr/local/bin/hsr

# 2. Подготовьте файл окружения с правами 0600
sudo install -d -m 0750 -o root -g hsr /etc/hsr
sudo install -m 0640 -o root -g hsr deploy/systemd/system/gateway.env.example /etc/hsr/gateway.env
sudo "$EDITOR" /etc/hsr/gateway.env   # задайте API_SERVER_KEY и ключ провайдера

# 3. Установите и запустите юнит
sudo install -m 0644 deploy/systemd/system/hsr-gateway.service /etc/systemd/system/hsr-gateway.service
sudo systemctl daemon-reload
sudo systemctl enable --now hsr-gateway.service
sudo systemctl status hsr-gateway.service
```

---

## 3. macOS (`launchd`)

Готовые агенты в [deploy/launchd/](../deploy/launchd/):
- [com.hermes-rs.gateway.plist](../deploy/launchd/com.hermes-rs.gateway.plist) — `hsr gateway run`
- [com.hermes-rs.owner.plist](../deploy/launchd/com.hermes-rs.owner.plist) — `hsr owner`
- [com.hermes-rs.cron.plist](../deploy/launchd/com.hermes-rs.cron.plist) — `hsr cron tick` каждые 60 с

> По умолчанию в `.plist` указан путь `/usr/local/bin/hsr`. Если бинарник установлен в `~/.local/bin/hsr` или `/opt/homebrew/bin/hsr`, замените путь в `ProgramArguments` на **абсолютный** (`launchd` не раскрывает `~`).

Установка и запуск (пользовательский агент):

```bash
mkdir -p ~/Library/LaunchAgents
cp deploy/launchd/com.hermes-rs.gateway.plist ~/Library/LaunchAgents/
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.hermes-rs.gateway.plist

# Проверка и остановка:
launchctl print "gui/$(id -u)/com.hermes-rs.gateway"
launchctl bootout "gui/$(id -u)" ~/Library/LaunchAgents/com.hermes-rs.gateway.plist
```

Секреты (`API_SERVER_KEY`, ключи провайдеров) храните в `~/.hsr/.env` (права `0600`), а не внутри `.plist`.

---

## 4. Windows (`Scheduled Tasks`)

Скрипты [install-services.ps1](../deploy/windows/install-services.ps1) и [uninstall-services.ps1](../deploy/windows/uninstall-services.ps1) регистрируют штатные задачи Планировщика Windows без сторонних обёрток. По умолчанию `hsr.exe` запускается скрыто через `conhost.exe --headless` (без открытого или мигающего окна консоли на `cron tick`; для отладки с видимым окном передайте `-Visible`):

- `HermesRs-Gateway` — `hsr.exe gateway run` при входе пользователя (автоперезапуск при сбое)
- `HermesRs-Owner` — `hsr.exe owner` при входе пользователя
- `HermesRs-Cron` — `hsr.exe cron tick` каждую минуту (без наложения параллельных запусков)

```powershell
# Регистрация и немедленный запуск gateway:
.\deploy\windows\install-services.ps1 -BinaryPath C:\Tools\hsr\hsr.exe -Service gateway -StartNow

# Все три сервиса для профиля `work`:
.\deploy\windows\install-services.ps1 -Service all -Profile work -WorkDir C:\Projects\work -StartNow

# Проверка:
Get-ScheduledTask -TaskName 'HermesRs-*' | Format-Table TaskName, State

# Удаление:
.\deploy\windows\uninstall-services.ps1 -Service all
```

Секреты (`API_SERVER_KEY`, ключи провайдеров) размещайте в `%USERPROFILE%\.hsr\.env` (или в `config.yaml` профиля). Если требуется именно системная служба Windows SCM (до входа пользователя), используйте `nssm install HermesRsGateway C:\Tools\hsr\hsr.exe gateway run` с явным `HSR_HOME`.

---

## 5. Офлайн-установка Hermes GUI и скиллов (Windows, без интернета)

Релизный архив `hsr-gui-<версия>-x86_64-pc-windows-msvc.zip` из GitHub Releases полностью автономен и включает:
- `hsr-gui.exe` (встраивает `owner`, `skills` и встроенный Python);
- `bundled-skills.zip` (предзагруженный снапшот официальных скиллов);
- [install-gui.cmd](../deploy/windows/install-gui.cmd) / [install-gui.ps1](../deploy/windows/install-gui.ps1) и [uninstall-gui.ps1](../deploy/windows/uninstall-gui.ps1).

### Стандартная установка на машине без интернета

Распакуйте архив и запустите `install-gui.cmd` двойным кликом либо из PowerShell:

```powershell
.\install-gui.ps1 -DesktopShortcut
```

Установщик скопирует `hsr-gui.exe` и `bundled-skills.zip` в `%LOCALAPPDATA%\hermes-rs`, выполнит `hsr-gui.exe skills sync --offline` (развернув скиллы в `%USERPROFILE%\.hsr\skills` без сети) и создаст ярлык **Hermes GUI** в меню «Пуск».

### Корпоративные скиллы поверх или вместо официальных

- **Поверх официальных:** положите папку `custom-skills\` или архив `custom-skills.zip` рядом с `install-gui.ps1` (либо передайте `-CustomSkillsPath`):
  ```powershell
  .\install-gui.ps1 -CustomSkillsPath C:\Corp\hermes-skills
  ```
  Скиллы с совпадающими путями из `custom-skills` переопределяют официальные; остальные официальные скиллы ставятся рядом.
- **Вместо официальных:**
  ```powershell
  .\install-gui.ps1 -SkipOfficialSkills -CustomSkillsPath C:\Corp\hermes-skills.zip
  ```
- **Переупаковка единого корпоративного ZIP для раскатки на рабочие станции** ([prepare-offline-gui-bundle.ps1](../deploy/windows/prepare-offline-gui-bundle.ps1), работает офлайн):
  ```powershell
  .\deploy\windows\prepare-offline-gui-bundle.ps1 `
    -ReleaseZip .\hsr-gui-0.7.43-x86_64-pc-windows-msvc.zip `
    -CustomSkillsPath C:\Corp\hermes-skills `
    -OutputZip .\hsr-gui-corp-offline.zip
  ```
  Добавьте `-ReplaceOfficialSkills`, чтобы исключить официальный `bundled-skills.zip`.

### Импорт и синхронизация скиллов в интерфейсе GUI и CLI

- В `hsr-gui` (окно **⚙ Setup**) при наличии локального `bundled-skills.zip` / `custom-skills` рядом с `hsr-gui.exe` кнопка автоматически работает офлайн (`📦 Install Offline Skills`), а кнопки `📂 Import .zip` и `📁 Import Folder` позволяют в любой момент подгрузить корпоративный `.zip` или папку со скиллами (включая папку одного скилла с `SKILL.md`).
- В CLI (`hsr` или встроенно через `hsr-gui.exe`):
  ```powershell
  .\hsr-gui.exe skills sync --offline
  .\hsr-gui.exe skills sync --offline --from-zip C:\Corp\skills.zip
  .\hsr-gui.exe skills sync --offline --from-zip .\bundled-skills.zip --custom-from C:\Corp\custom-skills
  ```
