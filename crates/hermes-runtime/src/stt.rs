//! Speech-to-Text (STT) transcription backend for voice messages and audio files.
//!
//! Supports OpenAI Whisper (`/v1/audio/transcriptions`), Groq Whisper, custom OpenAI-compatible
//! endpoints, and local command-based transcribers (`command: [...]` with `{file}` placeholder),
//! using pure-Rust RFC 7578 `multipart/form-data` encoding with zero extra dependencies.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::config::expand_env;

/// OpenAI / Groq Whisper upload hard limit (25 MiB).
pub const STT_MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
const DEFAULT_OPENAI_STT_BASE: &str = "https://api.openai.com/v1";
const DEFAULT_GROQ_STT_BASE: &str = "https://api.groq.com/openai/v1";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SttSettings {
    /// `stt.enabled` (default `true`): set `false` to bypass automatic voice transcription.
    pub enabled: bool,
    /// `stt.provider`: `"auto"`, `"openai"`, `"groq"`, `"custom"`, or `"command"`.
    pub provider: String,
    /// `stt.model`: overrides default model (`whisper-1` for OpenAI, `whisper-large-v3-turbo` for Groq).
    pub model: Option<String>,
    /// `stt.base_url`: custom OpenAI-compatible `/v1` base URL.
    pub base_url: Option<String>,
    /// Resolved API key for HTTP STT providers.
    pub api_key: Option<String>,
    /// Optional Groq key for `provider: auto` fallback.
    groq_api_key: Option<String>,
    /// Optional OpenAI/voice key for `provider: auto` fallback.
    openai_api_key: Option<String>,
    /// Optional ISO-639-1 language hint (`stt.language`, e.g. `"ru"`, `"en"`).
    pub language: Option<String>,
    /// Local command template (`stt.command: ["whisper-cli", "-f", "{file}"]`).
    pub command: Vec<String>,
    /// Timeout in seconds for transcription requests (default `60`).
    pub timeout_secs: u64,
}

impl Default for SttSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "auto".to_owned(),
            model: None,
            base_url: None,
            api_key: None,
            groq_api_key: None,
            openai_api_key: None,
            language: None,
            command: Vec::new(),
            timeout_secs: 60,
        }
    }
}

impl SttSettings {
    pub fn from_config(config: &serde_yaml::Value, secrets: &HashMap<String, String>) -> Self {
        let section = config.get("stt").unwrap_or(&serde_yaml::Value::Null);
        let env_opt = |name: &str| {
            std::env::var(name)
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| secrets.get(name).filter(|s| !s.trim().is_empty()).cloned())
        };
        let str_opt = |key: &str| {
            section
                .get(key)
                .and_then(serde_yaml::Value::as_str)
                .map(|s| expand_env(s, secrets))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };

        let enabled = section
            .get("enabled")
            .and_then(|v| match v {
                serde_yaml::Value::Bool(b) => Some(*b),
                serde_yaml::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "on" => Some(true),
                    "false" | "0" | "no" | "off" => Some(false),
                    _ => None,
                },
                _ => None,
            })
            .unwrap_or(true);

        let provider = str_opt("provider")
            .or_else(|| env_opt("STT_PROVIDER"))
            .unwrap_or_else(|| "auto".to_owned())
            .to_ascii_lowercase();

        let model = str_opt("model").or_else(|| env_opt("STT_MODEL"));
        let base_url = str_opt("base_url")
            .or_else(|| env_opt("STT_BASE_URL"))
            .map(|u| u.trim_end_matches('/').to_owned());

        let groq_api_key = env_opt("GROQ_API_KEY");
        let openai_api_key =
            env_opt("VOICE_TOOLS_OPENAI_KEY").or_else(|| env_opt("OPENAI_API_KEY"));
        let api_key = str_opt("api_key").or_else(|| env_opt("STT_API_KEY"));
        let language = str_opt("language").or_else(|| env_opt("STT_LANGUAGE"));

        let mut command = Vec::new();
        if let Some(items) = section
            .get("command")
            .and_then(serde_yaml::Value::as_sequence)
        {
            for item in items {
                if let Some(s) = item.as_str() {
                    let expanded = expand_env(s, secrets);
                    if !expanded.trim().is_empty() {
                        command.push(expanded);
                    }
                }
            }
        }

        let timeout_secs = section
            .get("timeout_secs")
            .or_else(|| section.get("timeout"))
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .filter(|&n| n > 0)
            .unwrap_or(60)
            .min(300);

        Self {
            enabled,
            provider,
            model,
            base_url,
            api_key,
            groq_api_key,
            openai_api_key,
            language,
            command,
            timeout_secs,
        }
    }

    pub fn is_configured(&self) -> bool {
        if !self.enabled {
            return false;
        }
        match self.provider.as_str() {
            "command" | "local" => !self.command.is_empty(),
            "groq" => self.api_key.is_some() || self.groq_api_key.is_some(),
            "openai" => self.api_key.is_some() || self.openai_api_key.is_some(),
            "custom" => self.base_url.is_some(),
            _ => {
                !self.command.is_empty()
                    || self.base_url.is_some()
                    || self.api_key.is_some()
                    || self.groq_api_key.is_some()
                    || self.openai_api_key.is_some()
            }
        }
    }

    fn resolve_http_target(&self) -> Result<(String, Option<String>, String), String> {
        let provider = match self.provider.as_str() {
            "auto" => {
                if self.base_url.is_some() {
                    "custom"
                } else if self.groq_api_key.is_some() && self.api_key.is_none() {
                    "groq"
                } else if self.api_key.is_some() || self.openai_api_key.is_some() {
                    "openai"
                } else {
                    return Err(
                        "STT is not configured (set GROQ_API_KEY, VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY, stt.base_url, or stt.command)"
                            .to_owned(),
                    );
                }
            }
            other => other,
        };
        match provider {
            "groq" => {
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| self.groq_api_key.clone())
                    .ok_or_else(|| {
                        "STT provider 'groq' requires GROQ_API_KEY or stt.api_key".to_owned()
                    })?;
                let base = self
                    .base_url
                    .clone()
                    .unwrap_or_else(|| DEFAULT_GROQ_STT_BASE.to_owned());
                let model = self
                    .model
                    .clone()
                    .unwrap_or_else(|| "whisper-large-v3-turbo".to_owned());
                Ok((base, Some(key), model))
            }
            "openai" => {
                let key = self
                    .api_key
                    .clone()
                    .or_else(|| self.openai_api_key.clone())
                    .ok_or_else(|| {
                        "STT provider 'openai' requires VOICE_TOOLS_OPENAI_KEY, OPENAI_API_KEY, or stt.api_key"
                            .to_owned()
                    })?;
                let base = self
                    .base_url
                    .clone()
                    .unwrap_or_else(|| DEFAULT_OPENAI_STT_BASE.to_owned());
                let model = self.model.clone().unwrap_or_else(|| "whisper-1".to_owned());
                Ok((base, Some(key), model))
            }
            "custom" => {
                let base = self
                    .base_url
                    .clone()
                    .ok_or_else(|| "STT provider 'custom' requires stt.base_url".to_owned())?;
                // Never forward OPENAI_API_KEY to a third-party custom STT endpoint;
                // only use an explicitly configured `stt.api_key`.
                let key = self.api_key.clone();
                let model = self.model.clone().unwrap_or_else(|| "whisper-1".to_owned());
                Ok((base, key, model))
            }
            other => Err(format!("unsupported STT provider '{other}'")),
        }
    }
}

pub async fn transcribe_file(settings: &SttSettings, path: &Path) -> Result<String, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("failed reading audio file {}: {e}", path.display()))?;
    if meta.len() as usize > STT_MAX_AUDIO_BYTES {
        return Err(format!(
            "audio file exceeds {} byte STT limit",
            STT_MAX_AUDIO_BYTES
        ));
    }
    let bytes = std::fs::read(path)
        .map_err(|e| format!("failed reading audio file {}: {e}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.ogg");
    let mime = guess_audio_mime(filename);
    transcribe_bytes(settings, &bytes, filename, mime).await
}

pub async fn transcribe_bytes(
    settings: &SttSettings,
    bytes: &[u8],
    filename: &str,
    mime_type: &str,
) -> Result<String, String> {
    if !settings.enabled {
        return Err("STT is disabled (`stt.enabled: false`)".to_owned());
    }
    if bytes.is_empty() {
        return Err("audio payload is empty".to_owned());
    }
    if bytes.len() > STT_MAX_AUDIO_BYTES {
        return Err(format!(
            "audio payload exceeds {} byte STT limit ({} bytes)",
            STT_MAX_AUDIO_BYTES,
            bytes.len()
        ));
    }

    let use_command = matches!(settings.provider.as_str(), "command" | "local")
        || (settings.provider == "auto" && !settings.command.is_empty());
    if use_command {
        return transcribe_via_command(settings, bytes, filename).await;
    }

    let (base_url, api_key, model) = settings.resolve_http_target()?;
    validate_stt_url(&base_url)?;
    let url = format!("{}/audio/transcriptions", base_url.trim_end_matches('/'));

    let (boundary, body) = build_multipart_body(
        bytes,
        sanitize_filename(filename),
        mime_type,
        &model,
        settings.language.as_deref(),
    );

    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(settings.timeout_secs))
        .build()
        .map_err(|e| format!("failed building STT HTTP client: {e}"))?;

    let mut req = client
        .post(&url)
        .header(
            reqwest::header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body);
    if let Some(ref key) = api_key {
        req = req.bearer_auth(key);
    }

    let redact = |text: String| match api_key.as_deref() {
        Some(k) if !k.is_empty() => text.replace(k, "<redacted>"),
        _ => text,
    };

    let resp = req
        .send()
        .await
        .map_err(|e| format!("STT request failed: {}", redact(e.to_string())))?;
    let status = resp.status();
    let resp_bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("STT response read failed: {}", redact(e.to_string())))?;
    if !status.is_success() {
        let preview = String::from_utf8_lossy(&resp_bytes);
        let snippet: String = preview.chars().take(300).collect();
        return Err(format!(
            "STT endpoint returned HTTP {}: {}",
            status.as_u16(),
            redact(snippet)
        ));
    }

    if let Ok(json) = serde_json::from_slice::<Value>(&resp_bytes) {
        if let Some(text) = json.get("text").and_then(Value::as_str) {
            return Ok(text.trim().to_owned());
        }
    }
    let plain = String::from_utf8_lossy(&resp_bytes).trim().to_owned();
    if plain.is_empty() {
        return Err("STT returned an empty transcript".to_owned());
    }
    Ok(plain)
}

async fn transcribe_via_command(
    settings: &SttSettings,
    bytes: &[u8],
    filename: &str,
) -> Result<String, String> {
    if settings.command.is_empty() {
        return Err("STT provider 'command' requires a non-empty `stt.command` array".to_owned());
    }
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .filter(|e| e.len() <= 8 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or("ogg");
    let tmp = tempfile::Builder::new()
        .prefix("hermes-stt-")
        .suffix(&format!(".{ext}"))
        .tempfile()
        .map_err(|e| format!("failed creating STT temp file: {e}"))?;
    std::fs::write(tmp.path(), bytes).map_err(|e| format!("failed writing STT temp file: {e}"))?;
    let file_str = tmp.path().to_string_lossy().into_owned();

    let program = &settings.command[0];
    let mut replaced_placeholder = false;
    let mut args: Vec<String> = settings.command[1..]
        .iter()
        .map(|arg| {
            if arg.contains("{file}") {
                replaced_placeholder = true;
                arg.replace("{file}", &file_str)
            } else {
                arg.clone()
            }
        })
        .collect();
    if !replaced_placeholder {
        args.push(file_str);
    }

    let fut = tokio::process::Command::new(program)
        .args(&args)
        .stdin(std::process::Stdio::null())
        .output();
    let out = tokio::time::timeout(Duration::from_secs(settings.timeout_secs), fut)
        .await
        .map_err(|_| format!("STT command timed out after {}s", settings.timeout_secs))?
        .map_err(|e| format!("failed executing STT command '{program}': {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let snippet: String = stderr.trim().chars().take(300).collect();
        return Err(format!(
            "STT command exited with {:?}: {snippet}",
            out.status.code()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if text.is_empty() {
        return Err("STT command produced empty transcript".to_owned());
    }
    Ok(text)
}

fn validate_stt_url(raw: &str) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(raw).map_err(|e| format!("invalid STT base_url {raw:?}: {e}"))?;
    match parsed.scheme() {
        "https" => Ok(()),
        "http" => {
            let host = parsed.host_str().unwrap_or("");
            if matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") {
                Ok(())
            } else {
                Err(format!(
                    "STT base_url must use https:// (http:// only allowed on loopback, got {raw:?})"
                ))
            }
        }
        other => Err(format!("unsupported scheme {other:?} in STT base_url")),
    }
}

fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("audio.ogg");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "audio.ogg".to_owned()
    } else {
        cleaned
    }
}

pub fn guess_audio_mime(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "webm" => "audio/webm",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}

fn build_multipart_body(
    audio_bytes: &[u8],
    filename: String,
    mime_type: &str,
    model: &str,
    language: Option<&str>,
) -> (String, Vec<u8>) {
    let boundary = format!(
        "----HermesSttBoundary{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let mut body = Vec::with_capacity(audio_bytes.len() + 512);
    let mut push_field = |name: &str, val: &str| {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n{val}\r\n").as_bytes(),
        );
    };
    push_field("model", model);
    push_field("response_format", "json");
    if let Some(lang) = language.filter(|l| !l.trim().is_empty()) {
        push_field("language", lang.trim());
    }
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        format!(
            "Content-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\n\
             Content-Type: {mime_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    #[test]
    fn stt_validates_https_and_sanitizes_filenames() {
        assert!(validate_stt_url("https://api.openai.com/v1").is_ok());
        assert!(validate_stt_url("http://127.0.0.1:8080/v1").is_ok());
        assert!(validate_stt_url("http://remote.example.com/v1").is_err());
        assert_eq!(sanitize_filename("../voice note\".ogg"), "voice_note_.ogg");
    }

    #[tokio::test]
    async fn stt_http_multipart_and_command_backends_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut req_line = String::new();
            reader.read_line(&mut req_line).await.unwrap();
            assert!(
                req_line.starts_with("POST /v1/audio/transcriptions "),
                "{req_line}"
            );
            let mut cl = 0usize;
            let mut auth_ok = false;
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).await.unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
                if let Some((k, v)) = h.split_once(':') {
                    if k.trim().eq_ignore_ascii_case("content-length") {
                        cl = v.trim().parse().unwrap_or(0);
                    }
                    if k.trim().eq_ignore_ascii_case("authorization")
                        && v.trim() == "Bearer test-stt-key"
                    {
                        auth_ok = true;
                    }
                }
            }
            assert!(auth_ok, "expected Bearer token");
            let mut body = vec![0u8; cl];
            reader.read_exact(&mut body).await.unwrap();
            let body_str = String::from_utf8_lossy(&body);
            assert!(body_str.contains("name=\"model\"\r\n\r\nwhisper-test"));
            assert!(body_str.contains("name=\"language\"\r\n\r\nru"));
            assert!(body_str.contains("filename=\"voice.ogg\""));
            assert!(body_str.contains("FAKE_OGG_BYTES"));

            let reply = r#"{"text":"Привет из голосового!"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            );
            stream.write_all(resp.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        });

        let settings = SttSettings {
            enabled: true,
            provider: "custom".to_owned(),
            model: Some("whisper-test".to_owned()),
            base_url: Some(format!("http://{addr}/v1")),
            api_key: Some("test-stt-key".to_owned()),
            groq_api_key: None,
            openai_api_key: None,
            language: Some("ru".to_owned()),
            command: Vec::new(),
            timeout_secs: 15,
        };
        let transcript = transcribe_bytes(&settings, b"FAKE_OGG_BYTES", "voice.ogg", "audio/ogg")
            .await
            .unwrap();
        assert_eq!(transcript, "Привет из голосового!");
        srv.await.unwrap();

        // Command backend test (cross-platform echo / printf via sh on unix, skipped on windows).
        #[cfg(unix)]
        {
            let cmd_settings = SttSettings {
                enabled: true,
                provider: "command".to_owned(),
                command: vec![
                    "/bin/sh".to_owned(),
                    "-c".to_owned(),
                    "cat \"$1\"".to_owned(),
                    "_".to_owned(),
                    "{file}".to_owned(),
                ],
                ..SttSettings::default()
            };
            let out = transcribe_bytes(
                &cmd_settings,
                b"hello from local cmd",
                "clip.wav",
                "audio/wav",
            )
            .await
            .unwrap();
            assert_eq!(out, "hello from local cmd");
        }
    }

    #[tokio::test]
    async fn stt_custom_provider_does_not_leak_openai_api_key() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut req_line = String::new();
                reader.read_line(&mut req_line).await.unwrap();
                let mut cl = 0usize;
                let mut saw_auth = false;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).await.unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = h.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                        if k.trim().eq_ignore_ascii_case("authorization") {
                            saw_auth = true;
                        }
                    }
                }
                assert!(
                    !saw_auth,
                    "custom STT endpoint must not receive OPENAI_API_KEY when stt.api_key is unset"
                );
                let mut body = vec![0u8; cl];
                reader.read_exact(&mut body).await.unwrap();
                let reply = r#"{"text":"ok"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            }
        });

        for provider in ["custom", "auto"] {
            let settings = SttSettings {
                enabled: true,
                provider: provider.to_owned(),
                model: Some("whisper-1".to_owned()),
                base_url: Some(format!("http://{addr}/v1")),
                api_key: None,
                groq_api_key: Some("gsk-secret".to_owned()),
                openai_api_key: Some("sk-openai-secret".to_owned()),
                language: None,
                command: Vec::new(),
                timeout_secs: 15,
            };
            let transcript = transcribe_bytes(&settings, b"OGG", "voice.ogg", "audio/ogg")
                .await
                .unwrap();
            assert_eq!(transcript, "ok");
        }
        srv.await.unwrap();
    }
}
