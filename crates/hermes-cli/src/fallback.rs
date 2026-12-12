//! `hsr fallback check [--live] [--json]`: inspect configured primary and fallback model routes.

use std::path::Path;
use std::time::Duration;

use clap::{Args, Subcommand};
use hermes_runtime::config::{load_chat_settings, probe_models_endpoint, ChatSettings};
use serde::Serialize;

const LIVE_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Subcommand)]
pub enum Command {
    /// Validate primary and configured `fallback_providers` routes (optionally with a live HTTP probe).
    Check(CheckArgs),
}

#[derive(Args, Default)]
pub struct CheckArgs {
    /// Send a lightweight HTTP probe (`GET /models`) to each configured endpoint.
    #[arg(long)]
    pub live: bool,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    pub json: bool,
}

#[derive(Debug, Serialize)]
pub struct RouteCheck {
    pub role: String,
    pub provider: String,
    pub model: Option<String>,
    pub base_url: Option<String>,
    pub api_mode: &'static str,
    pub key_configured: bool,
    pub timeout_secs: u64,
    pub config_ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_latency_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub live_error: Option<String>,
}

fn default_endpoint_for_provider(provider: &str) -> Option<&'static str> {
    match provider {
        "openai" => Some("https://api.openai.com/v1"),
        "anthropic" => Some("https://api.anthropic.com"),
        "openrouter" => Some("https://openrouter.ai/api/v1"),
        "deepseek" => Some("https://api.deepseek.com/v1"),
        "groq" => Some("https://api.groq.com/openai/v1"),
        "xai" => Some("https://api.x.ai/v1"),
        "nous" => Some("https://inference-api.nousresearch.com/v1"),
        _ => None,
    }
}

fn is_local_base_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("http://127.0.0.1")
        || lower.starts_with("http://localhost")
        || lower.starts_with("http://[::1]")
        || lower.starts_with("http://0.0.0.0")
}

fn build_route_checks(settings: &ChatSettings) -> Vec<(RouteCheck, Option<String>)> {
    let mut routes = Vec::new();
    let default_timeout = hermes_runtime::config::DEFAULT_MODEL_TIMEOUT_SECS;

    let primary_base = settings
        .base_url
        .clone()
        .or_else(|| default_endpoint_for_provider(settings.provider).map(str::to_owned));
    let primary_key = settings
        .api_key
        .clone()
        .or_else(|| settings.config_api_key.clone());
    let primary_key_ok = primary_key.as_deref().is_some_and(|k| !k.trim().is_empty());
    let primary_local = primary_base.as_deref().is_some_and(is_local_base_url);
    let primary_issue = if settings
        .model
        .as_deref()
        .is_none_or(|m| m.trim().is_empty())
    {
        Some("model.default is not set".to_owned())
    } else if primary_base.is_none() {
        Some("base_url is not configured for provider".to_owned())
    } else if !primary_key_ok && !primary_local {
        Some("API key is not configured".to_owned())
    } else {
        None
    };
    let primary_mode = if settings.provider == "anthropic" {
        "anthropic_messages"
    } else if settings.responses {
        "codex_responses"
    } else {
        "chat_completions"
    };
    routes.push((
        RouteCheck {
            role: "primary".to_owned(),
            provider: settings.provider.to_owned(),
            model: settings.model.clone(),
            base_url: primary_base,
            api_mode: primary_mode,
            key_configured: primary_key_ok,
            timeout_secs: settings.model_timeout_secs.unwrap_or(default_timeout),
            config_ok: primary_issue.is_none(),
            issue: primary_issue,
            live_ok: None,
            live_status: None,
            live_latency_ms: None,
            live_error: None,
        },
        primary_key,
    ));

    for (idx, fb) in settings.fallbacks.iter().enumerate() {
        let key_ok = fb.api_key.as_deref().is_some_and(|k| !k.trim().is_empty());
        let local = is_local_base_url(&fb.base_url);
        let issue = if fb.model.trim().is_empty() {
            Some("fallback model is empty".to_owned())
        } else if !key_ok && !local {
            Some("API key is not configured".to_owned())
        } else {
            None
        };
        let mode = if fb.provider == "anthropic" {
            "anthropic_messages"
        } else if fb.responses {
            "codex_responses"
        } else {
            "chat_completions"
        };
        routes.push((
            RouteCheck {
                role: format!("fallback #{}", idx + 1),
                provider: fb.provider.to_owned(),
                model: Some(fb.model.clone()),
                base_url: Some(fb.base_url.clone()),
                api_mode: mode,
                key_configured: key_ok,
                timeout_secs: fb
                    .timeout_secs
                    .or(settings.model_timeout_secs)
                    .unwrap_or(default_timeout),
                config_ok: issue.is_none(),
                issue,
                live_ok: None,
                live_status: None,
                live_latency_ms: None,
                live_error: None,
            },
            fb.api_key.clone(),
        ));
    }

    routes
}

async fn probe_route(check: &mut RouteCheck, api_key: Option<&str>) {
    let Some(base_url) = check.base_url.as_deref() else {
        check.live_ok = Some(false);
        check.live_error = Some("missing base_url".to_owned());
        return;
    };
    match probe_models_endpoint(base_url, &check.provider, api_key, LIVE_PROBE_TIMEOUT).await {
        Ok((status, latency_ms)) => {
            check.live_ok = Some(true);
            check.live_status = Some(status);
            check.live_latency_ms = Some(latency_ms);
        }
        Err((status, latency_ms, err)) => {
            check.live_ok = Some(false);
            check.live_status = status;
            check.live_latency_ms = Some(latency_ms);
            check.live_error = Some(err);
        }
    }
}

pub async fn run(home: Option<&Path>, command: Command) -> Result<u8, String> {
    let Command::Check(args) = command;
    let settings = load_chat_settings(home)?;
    let mut routes = build_route_checks(&settings);

    if args.live {
        for (check, key) in &mut routes {
            if check.config_ok {
                probe_route(check, key.as_deref()).await;
            } else {
                check.live_ok = Some(false);
                check.live_error = check.issue.clone();
            }
        }
    }

    let checks: Vec<RouteCheck> = routes.into_iter().map(|(c, _)| c).collect();
    let all_ok = checks
        .iter()
        .all(|c| c.config_ok && c.live_ok.unwrap_or(true));

    if args.json {
        let out = serde_json::json!({
            "ok": all_ok,
            "live": args.live,
            "fallback_count": checks.len().saturating_sub(1),
            "routes": checks,
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&out).unwrap_or_else(|_| out.to_string())
        );
    } else {
        println!(
            "Model route check ({} fallback(s) configured{}):",
            checks.len().saturating_sub(1),
            if args.live { ", live probe" } else { "" }
        );
        for c in &checks {
            let model = c.model.as_deref().unwrap_or("(unset)");
            let url = c.base_url.as_deref().unwrap_or("(unset)");
            let key_label = if c.key_configured {
                "key=set"
            } else {
                "key=none"
            };
            let status = if !c.config_ok {
                format!("FAIL ({})", c.issue.as_deref().unwrap_or("invalid"))
            } else if let Some(ok) = c.live_ok {
                let ms = c.live_latency_ms.unwrap_or(0);
                if ok {
                    format!("OK (HTTP {} · {}ms)", c.live_status.unwrap_or(200), ms)
                } else {
                    format!(
                        "FAIL ({} · {}ms)",
                        c.live_error.as_deref().unwrap_or("probe failed"),
                        ms
                    )
                }
            } else {
                "OK (config)".to_owned()
            };
            println!(
                "  {:<12} {:<11} {:<28} [{} · {} · {}s] -> {}",
                c.role, c.provider, model, c.api_mode, key_label, c.timeout_secs, status
            );
            println!("               base_url={url}");
        }
        if checks.len() <= 1 {
            println!("  (no fallback_providers configured in config.yaml)");
        }
    }

    Ok(if all_ok { 0 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_runtime::config::FallbackSettings;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn build_route_checks_flags_missing_keys_and_allows_local_urls() {
        let mut settings = ChatSettings::default();
        settings.provider = "openai";
        settings.model = Some("gpt-5".to_owned());
        settings.api_key = Some("sk-test".to_owned());
        settings.fallbacks.push(FallbackSettings {
            model: "local-llama".to_owned(),
            provider: "custom",
            responses: false,
            base_url: "http://127.0.0.1:8080/v1".to_owned(),
            api_key: None,
            timeout_secs: Some(90),
        });
        settings.fallbacks.push(FallbackSettings {
            model: "claude-sonnet".to_owned(),
            provider: "anthropic",
            responses: false,
            base_url: "https://api.anthropic.com".to_owned(),
            api_key: None,
            timeout_secs: None,
        });

        let checks = build_route_checks(&settings);
        assert_eq!(checks.len(), 3);
        assert!(checks[0].0.config_ok);
        assert!(
            checks[1].0.config_ok,
            "localhost fallback should not require key"
        );
        assert!(
            !checks[2].0.config_ok,
            "remote anthropic fallback without key should fail"
        );
    }

    #[tokio::test]
    async fn live_probe_succeeds_against_loopback_models_endpoint() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"data\":[]}";
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let mut check = RouteCheck {
            role: "fallback #1".to_owned(),
            provider: "custom".to_owned(),
            model: Some("test-model".to_owned()),
            base_url: Some(format!("http://{addr}/v1")),
            api_mode: "chat_completions",
            key_configured: true,
            timeout_secs: 30,
            config_ok: true,
            issue: None,
            live_ok: None,
            live_status: None,
            live_latency_ms: None,
            live_error: None,
        };
        probe_route(&mut check, Some("sk-demo")).await;
        assert_eq!(check.live_ok, Some(true));
        assert_eq!(check.live_status, Some(200));
    }
}
