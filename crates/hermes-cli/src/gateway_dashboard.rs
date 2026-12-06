//! Built-in Web Dashboard served by `hsr gateway run`:
//! - `GET /` and `GET /dashboard` — static single-file dark-mode SPA (unauthenticated, zero secrets)
//! - `GET /v1/dashboard/status` — authenticated profile, platform, MCP, and cron overview
//! - `GET /v1/dashboard/sessions` — authenticated recent gateway/platform SQLite sessions list
//! - `GET /v1/dashboard/sessions/{id}` — authenticated gateway/platform session transcript viewer

use hermes_runtime::config::load_chat_settings;
use hermes_runtime::storage::{SessionStore as DbSessionStore, TranscriptOptions};
use serde_json::{json, Value};
use tokio::net::TcpStream;

use crate::gateway::{flush_timeout, write_all_timeout, write_json_cors, GatewayState};

/// Session origins visible via the HTTP dashboard API. Local CLI/GUI, ACP, cron, and
/// subagent sessions remain isolated from `API_SERVER_KEY` callers.
const GATEWAY_SESSION_SOURCES: &[&str] = &["api_server", "telegram", "discord", "slack"];

fn is_gateway_session_source(source: &str) -> bool {
    GATEWAY_SESSION_SOURCES.contains(&source)
}

const DASHBOARD_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Hermes Agent (hsr) Dashboard</title>
<style>
  :root { color-scheme: dark; --bg:#0d1117; --card:#161b22; --border:#30363d; --fg:#e6edf3; --muted:#8b949e; --accent:#58a6ff; --ok:#3fb950; --err:#f85149; }
  * { box-sizing: border-box; }
  body { margin:0; font-family: system-ui, -apple-system, sans-serif; background:var(--bg); color:var(--fg); display:flex; flex-direction:column; height:100vh; }
  header { display:flex; gap:12px; align-items:center; padding:10px 16px; border-bottom:1px solid var(--border); background:var(--card); flex-wrap:wrap; }
  header h1 { font-size:15px; margin:0; font-weight:600; }
  .tabs { display:flex; gap:6px; margin-left:12px; }
  button { background:#21262d; color:var(--fg); border:1px solid var(--border); border-radius:6px; padding:6px 12px; cursor:pointer; font-size:13px; }
  button.active, button.primary { background:var(--accent); color:#0d1117; border-color:var(--accent); font-weight:600; }
  .auth { margin-left:auto; display:flex; gap:6px; align-items:center; }
  input, textarea { background:#0d1117; color:var(--fg); border:1px solid var(--border); border-radius:6px; padding:6px 10px; font:inherit; }
  main { flex:1; overflow:hidden; display:flex; flex-direction:column; padding:14px 16px; gap:12px; }
  .panel { display:none; flex:1; min-height:0; flex-direction:column; gap:10px; }
  .panel.active { display:flex; }
  #chat-log { flex:1; overflow-y:auto; display:flex; flex-direction:column; gap:10px; padding:8px; border:1px solid var(--border); border-radius:8px; background:var(--card); }
  .msg { padding:10px 12px; border-radius:8px; white-space:pre-wrap; word-break:break-word; max-width:92%; line-height:1.45; }
  .msg.user { align-self:flex-end; background:#1f6feb33; border:1px solid #1f6feb66; }
  .msg.assistant { align-self:flex-start; background:#0d1117; border:1px solid var(--border); }
  .composer { display:flex; gap:8px; }
  .composer textarea { flex:1; min-height:44px; max-height:140px; resize:vertical; }
  .grid { display:grid; grid-template-columns:repeat(auto-fit,minmax(260px,1fr)); gap:12px; overflow-y:auto; }
  .card { background:var(--card); border:1px solid var(--border); border-radius:8px; padding:12px; }
  .card h2 { font-size:14px; margin:0 0 8px 0; color:var(--accent); }
  .row { display:flex; justify-content:space-between; padding:4px 0; border-bottom:1px solid #21262d; font-size:13px; }
  .badge { padding:2px 8px; border-radius:12px; font-size:11px; font-weight:600; }
  .badge.on { background:#23863633; color:var(--ok); }
  .badge.off { background:#30363d66; color:var(--muted); }
  .split { display:grid; grid-template-columns:300px 1fr; gap:12px; flex:1; min-height:0; }
  .list { overflow-y:auto; border:1px solid var(--border); border-radius:8px; background:var(--card); }
  .item { padding:10px 12px; border-bottom:1px solid var(--border); cursor:pointer; font-size:13px; }
  .item:hover { background:#21262d; }
  .muted { color:var(--muted); font-size:12px; }
  pre { margin:0; white-space:pre-wrap; font-size:12px; }
</style>
</head>
<body>
<header>
  <h1>Hermes Agent (hsr)</h1>
  <div class="tabs">
    <button class="tab active" data-tab="chat">Chat</button>
    <button class="tab" data-tab="sessions">Sessions</button>
    <button class="tab" data-tab="status">Status &amp; Cron</button>
  </div>
  <div class="auth">
    <input id="api-key" type="password" placeholder="API_SERVER_KEY" size="22" />
    <button id="save-key">Connect</button>
  </div>
</header>
<main>
  <section id="panel-chat" class="panel active">
    <div style="display:flex;gap:8px;align-items:center;">
      <span class="muted" id="session-label">Session: web-1</span>
      <button id="new-chat">New Chat</button>
    </div>
    <div id="chat-log"></div>
    <form class="composer" id="chat-form">
      <textarea id="prompt" placeholder="Ask Hermes anything... (Ctrl+Enter to send)"></textarea>
      <button type="submit" class="primary">Send</button>
    </form>
  </section>
  <section id="panel-sessions" class="panel">
    <div style="display:flex;gap:8px;">
      <button id="reload-sessions">Refresh Sessions</button>
    </div>
    <div class="split">
      <div class="list" id="sessions-list"></div>
      <div class="card" style="overflow-y:auto;" id="session-view"><span class="muted">Select a session to view transcript.</span></div>
    </div>
  </section>
  <section id="panel-status" class="panel">
    <div><button id="reload-status">Refresh Status</button></div>
    <div class="grid" id="status-grid"></div>
  </section>
</main>
<script>
(() => {
  const keyInput = document.getElementById('api-key');
  const saved = sessionStorage.getItem('hsr_api_key') || '';
  keyInput.value = saved;
  let sessionKey = 'web-' + Date.now().toString(36);
  const updateLabel = () => document.getElementById('session-label').textContent = 'Session: ' + sessionKey;
  updateLabel();

  const authHeaders = () => ({ 'Authorization': 'Bearer ' + (sessionStorage.getItem('hsr_api_key') || ''), 'Content-Type': 'application/json' });
  const esc = (s) => String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));

  document.getElementById('save-key').onclick = () => {
    sessionStorage.setItem('hsr_api_key', keyInput.value.trim());
    loadStatus();
  };
  document.querySelectorAll('.tab').forEach(btn => {
    btn.onclick = () => {
      document.querySelectorAll('.tab').forEach(b => b.classList.remove('active'));
      document.querySelectorAll('.panel').forEach(p => p.classList.remove('active'));
      btn.classList.add('active');
      document.getElementById('panel-' + btn.dataset.tab).classList.add('active');
      if (btn.dataset.tab === 'sessions') loadSessions();
      if (btn.dataset.tab === 'status') loadStatus();
    };
  });
  document.getElementById('new-chat').onclick = () => {
    sessionKey = 'web-' + Date.now().toString(36);
    updateLabel();
    document.getElementById('chat-log').innerHTML = '';
  };

  const logEl = document.getElementById('chat-log');
  const appendMsg = (role, text) => {
    const div = document.createElement('div');
    div.className = 'msg ' + role;
    div.textContent = text;
    logEl.appendChild(div);
    logEl.scrollTop = logEl.scrollHeight;
    return div;
  };

  document.getElementById('prompt').addEventListener('keydown', e => {
    if (e.key === 'Enter' && (e.ctrlKey || e.metaKey)) {
      e.preventDefault();
      document.getElementById('chat-form').requestSubmit();
    }
  });

  document.getElementById('chat-form').onsubmit = async (e) => {
    e.preventDefault();
    const ta = document.getElementById('prompt');
    const text = ta.value.trim();
    if (!text) return;
    ta.value = '';
    appendMsg('user', text);
    const out = appendMsg('assistant', '...');
    try {
      const resp = await fetch('/v1/chat/completions', {
        method: 'POST',
        headers: { ...authHeaders(), 'X-Hermes-Session-Key': sessionKey },
        body: JSON.stringify({ model: 'hermes-agent', stream: true, messages: [{ role: 'user', content: text }] }),
      });
      if (!resp.ok) {
        out.textContent = 'HTTP ' + resp.status + ': ' + await resp.text();
        return;
      }
      out.textContent = '';
      const reader = resp.body.getReader();
      const dec = new TextDecoder();
      let buf = '';
      while (true) {
        const { done, value } = await reader.read();
        if (done) break;
        buf += dec.decode(value, { stream: true });
        const lines = buf.split('\n');
        buf = lines.pop() || '';
        for (const line of lines) {
          if (!line.startsWith('data: ')) continue;
          const raw = line.slice(6).trim();
          if (!raw || raw === '[DONE]') continue;
          try {
            const ev = JSON.parse(raw);
            const delta = ev.choices?.[0]?.delta?.content;
            if (delta) { out.textContent += delta; logEl.scrollTop = logEl.scrollHeight; }
          } catch {}
        }
      }
    } catch (err) {
      out.textContent = 'Error: ' + err;
    }
  };

  async function loadSessions() {
    const list = document.getElementById('sessions-list');
    list.innerHTML = '<div class="item muted">Loading...</div>';
    const r = await fetch('/v1/dashboard/sessions', { headers: authHeaders() });
    if (!r.ok) { list.innerHTML = '<div class="item muted">HTTP ' + r.status + ' (enter API key)</div>'; return; }
    const data = await r.json();
    list.innerHTML = '';
    for (const s of (data.sessions || [])) {
      const div = document.createElement('div');
      div.className = 'item';
      div.innerHTML = '<div><b>' + esc(s.id) + '</b></div><div class="muted">' + esc(s.source || '') + ' · ' + esc(s.model || '') + ' · ' + esc(s.message_count) + ' msgs</div><div>' + esc(s.title || s.preview || '') + '</div>';
      div.onclick = () => loadTranscript(s.id);
      list.appendChild(div);
    }
  }

  async function loadTranscript(id) {
    const view = document.getElementById('session-view');
    view.innerHTML = '<span class="muted">Loading transcript...</span>';
    const r = await fetch('/v1/dashboard/sessions/' + encodeURIComponent(id), { headers: authHeaders() });
    if (!r.ok) { view.innerHTML = '<span class="muted">HTTP ' + r.status + '</span>'; return; }
    const data = await r.json();
    view.innerHTML = '<h2>' + esc(id) + '</h2>' + (data.messages || []).map(m =>
      '<div class="msg ' + (m.role === 'user' ? 'user' : 'assistant') + '" style="margin-bottom:8px;"><b>' + esc(m.role) + ':</b>\n' + esc(m.content || '') + '</div>'
    ).join('');
  }

  async function loadStatus() {
    const grid = document.getElementById('status-grid');
    grid.innerHTML = '<div class="card muted">Loading...</div>';
    const r = await fetch('/v1/dashboard/status', { headers: authHeaders() });
    if (!r.ok) { grid.innerHTML = '<div class="card muted">HTTP ' + r.status + ' — enter API_SERVER_KEY and click Connect.</div>'; return; }
    const d = await r.json();
    const badge = (on) => '<span class="badge ' + (on ? 'on' : 'off') + '">' + (on ? 'enabled' : 'off') + '</span>';
    grid.innerHTML = `
      <div class="card"><h2>Runtime</h2>
        <div class="row"><span>Version</span><span>${esc(d.version)}</span></div>
        <div class="row"><span>Model</span><span>${esc(d.model_name)}</span></div>
        <div class="row"><span>MCP Servers</span><span>${esc((d.mcp_servers || []).join(', ') || 'none')}</span></div>
      </div>
      <div class="card"><h2>Platforms &amp; Voice</h2>
        <div class="row"><span>API Server</span>${badge(d.platforms?.api_server)}</div>
        <div class="row"><span>Telegram</span>${badge(d.platforms?.telegram)}</div>
        <div class="row"><span>Discord</span>${badge(d.platforms?.discord)}</div>
        <div class="row"><span>Slack</span>${badge(d.platforms?.slack)}</div>
        <div class="row"><span>STT (Voice)</span>${badge(d.platforms?.stt)}</div>
      </div>
      <div class="card"><h2>Scheduled Cron Jobs (${(d.cron_jobs || []).length})</h2>
        ${(d.cron_jobs || []).map(j => '<div class="row"><span>' + esc(j.name || j.id) + ' (' + esc(j.deliver) + ')</span><span class="muted">' + esc(j.last_status || j.state) + '</span></div>').join('') || '<span class="muted">No cron jobs</span>'}
      </div>`;
  }

  document.getElementById('reload-sessions').onclick = loadSessions;
  document.getElementById('reload-status').onclick = loadStatus;
  if (saved) loadStatus();
})();
</script>
</body>
</html>
"#;

pub(crate) async fn handle_dashboard_html(stream: &mut TcpStream) -> std::io::Result<()> {
    let body = DASHBOARD_HTML.as_bytes();
    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Content-Security-Policy: default-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\n\
         X-Frame-Options: DENY\r\n\
         X-Content-Type-Options: nosniff\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    write_all_timeout(stream, head.as_bytes()).await?;
    write_all_timeout(stream, body).await?;
    flush_timeout(stream).await
}

pub(crate) async fn handle_dashboard_status(
    stream: &mut TcpStream,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let home = state.home.clone();
    let model_name = state.model_name.clone();
    let payload = tokio::task::spawn_blocking(move || {
        let settings = load_chat_settings(home.as_deref()).unwrap_or_default();
        let mcp_servers: Vec<String> = settings
            .mcp_servers
            .iter()
            .map(|s| s.name.clone())
            .collect();
        let cron_jobs = home
            .as_deref()
            .and_then(|h| std::fs::read_to_string(h.join("cron").join("jobs.json")).ok())
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .map(|doc| {
                let items = doc
                    .get("jobs")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                items
                    .into_iter()
                    .map(|j| {
                        json!({
                            "id": j["id"],
                            "name": j["name"],
                            "enabled": j["enabled"],
                            "state": j["state"],
                            "deliver": j["deliver"],
                            "next_run_at": j["next_run_at"],
                            "last_status": j["last_status"],
                        })
                    })
                    .collect::<Vec<Value>>()
            })
            .unwrap_or_default();
        json!({
            "version": env!("CARGO_PKG_VERSION"),
            "model_name": model_name,
            "platforms": {
                "api_server": true,
                "telegram": settings.telegram.enabled && settings.telegram.bot_token.is_some(),
                "discord": settings.discord.enabled && settings.discord.bot_token.is_some(),
                "slack": settings.slack.enabled && settings.slack.bot_token.is_some() && settings.slack.app_token.is_some(),
                "stt": settings.stt.is_configured(),
            },
            "mcp_servers": mcp_servers,
            "cron_jobs": cron_jobs,
        })
    })
    .await
    .unwrap_or_else(|_| json!({"version": env!("CARGO_PKG_VERSION")}));

    write_json_cors(stream, 200, "OK", &payload, cors).await
}

pub(crate) async fn handle_dashboard_sessions(
    stream: &mut TcpStream,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let Some(home) = state.home.clone() else {
        return write_json_cors(stream, 200, "OK", &json!({"sessions": []}), cors).await;
    };
    let payload = tokio::task::spawn_blocking(move || {
        let Ok(store) = DbSessionStore::open_read_only(&home) else {
            return json!({"sessions": []});
        };
        let Ok(rows) = store.recent_for_sources(50, GATEWAY_SESSION_SOURCES) else {
            return json!({"sessions": []});
        };
        let items: Vec<Value> = rows
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "source": s.source,
                    "title": s.title,
                    "preview": s.preview,
                    "model": s.model,
                    "message_count": s.message_count,
                })
            })
            .collect();
        json!({"sessions": items})
    })
    .await
    .unwrap_or_else(|_| json!({"sessions": []}));
    write_json_cors(stream, 200, "OK", &payload, cors).await
}

pub(crate) async fn handle_dashboard_session_show(
    stream: &mut TcpStream,
    session_id: &str,
    cors: Option<&str>,
    state: &GatewayState,
) -> std::io::Result<()> {
    let Some(home) = state.home.clone() else {
        return write_json_cors(
            stream,
            404,
            "Not Found",
            &json!({"error": "session not found"}),
            cors,
        )
        .await;
    };
    let sid = session_id.to_owned();
    let loaded = tokio::task::spawn_blocking(move || {
        let store = DbSessionStore::open_read_only(&home).ok()?;
        let transcript = store
            .transcript(
                &sid,
                TranscriptOptions {
                    include_inactive: false,
                    follow_compression: true,
                },
            )
            .ok()?;
        if !is_gateway_session_source(&transcript.session.source) {
            return None;
        }
        serde_json::to_value(transcript).ok()
    })
    .await
    .ok()
    .flatten();
    match loaded {
        Some(val) => write_json_cors(stream, 200, "OK", &val, cors).await,
        None => {
            write_json_cors(
                stream,
                404,
                "Not Found",
                &json!({"error": "session not found"}),
                cors,
            )
            .await
        }
    }
}
