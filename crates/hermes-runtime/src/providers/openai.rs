//! Streaming OpenAI-compatible chat completions.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hermes_core::sse::SseDecoder;
use serde_json::{Map, Value};

pub use super::{Completion, ProviderError, ToolCall};

/// Session-scoped adaptation learned from HTTP 400 `reasoning_effort` rejections (vLLM / llama-server).
#[derive(Clone, Debug, Default)]
enum ReasoningClampState {
    #[default]
    Unconstrained,
    Supported(Vec<&'static str>),
    Dropped,
    /// Only `none` was refused.
    NoneDropped,
}

#[derive(Clone)]
pub struct OpenAiProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    max_attempts: u32,
    extras: super::Extras,
    strip_tool_message_names: bool,
    streaming: bool,
    reasoning_clamp: Arc<Mutex<ReasoningClampState>>,
}

impl OpenAiProvider {
    pub fn new(base_url: &str, api_key: &str, timeout: Duration) -> Result<Self, ProviderError> {
        Ok(Self {
            client: build_client(timeout)?,
            endpoint: endpoint_url(base_url, "/chat/completions")?,
            api_key: api_key.to_owned(),
            max_attempts: 3,
            extras: super::Extras::default(),
            strip_tool_message_names: false,
            streaming: true,
            reasoning_clamp: Arc::new(Mutex::new(ReasoningClampState::Unconstrained)),
        })
    }

    /// Strip `name` and `tool_name` from `role: "tool"` messages (NVIDIA NIM strict schema).
    pub fn with_strip_tool_message_names(mut self, enabled: bool) -> Self {
        self.strip_tool_message_names = enabled;
        self
    }

    /// Use SSE streaming (`true`, default) or non-streaming JSON response (`false`).
    pub fn with_streaming(mut self, enabled: bool) -> Self {
        self.streaming = enabled;
        self
    }

    /// Body fields and headers the configured endpoint adds to every request.
    pub fn with_extras(mut self, extras: super::Extras) -> Self {
        self.extras = extras;
        self
    }

    pub fn with_max_attempts(mut self, max_attempts: u32) -> Self {
        self.max_attempts = max_attempts.max(1);
        self
    }

    pub(crate) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    async fn open_stream(
        &self,
        request: &mut Map<String, Value>,
    ) -> Result<reqwest::Response, ProviderError> {
        // Apply any session-learned reasoning clamp/drop before sending.
        {
            let state = self
                .reasoning_clamp
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            match state {
                ReasoningClampState::Unconstrained => {}
                ReasoningClampState::Dropped => {
                    strip_request_reasoning_effort(request);
                }
                ReasoningClampState::NoneDropped => {
                    if get_request_reasoning_effort(request).as_deref() == Some("none") {
                        strip_request_reasoning_effort(request);
                    }
                }
                ReasoningClampState::Supported(levels) => {
                    if let Some(current) = get_request_reasoning_effort(request) {
                        if !levels.contains(&current.as_str()) {
                            if let Some(clamped) =
                                crate::reasoning::nearest_supported_effort(&current, &levels)
                            {
                                set_request_reasoning_effort(request, clamped);
                            } else {
                                strip_request_reasoning_effort(request);
                            }
                        }
                    }
                }
            }
        }

        let mut retried_clamp = false;
        let mut retried_drop = false;
        loop {
            let body = serde_json::to_vec(request).map_err(|_| ProviderError::InvalidRequest)?;
            let err_body = open_stream_bytes_or_400_body(
                &self.client,
                &self.endpoint,
                &body,
                self.max_attempts,
                |builder, _| {
                    let builder = self.extras.apply_headers(builder);
                    if self.api_key.is_empty() {
                        builder
                    } else {
                        builder.bearer_auth(&self.api_key)
                    }
                },
            )
            .await;
            match err_body {
                Ok(response) => return Ok(response),
                Err(StreamOpenFailure::Provider(err)) => return Err(err),
                Err(StreamOpenFailure::BadRequestBody(status, body_bytes)) => {
                    if let Some(overflow) = context_overflow(&body_bytes).filter(|_| status == 400)
                    {
                        return Err(overflow);
                    }
                    if super::image_input_unsupported_body(&body_bytes) {
                        return Err(ProviderError::ImageInputUnsupported {
                            message: super::extract_error_message(&body_bytes),
                        });
                    }
                    if status != 400 {
                        return Err(super::status_error(status, &body_bytes));
                    }
                    let Some(current) = get_request_reasoning_effort(request) else {
                        return Err(super::status_error(400, &body_bytes));
                    };
                    let Some(supported) =
                        crate::reasoning::parse_reasoning_rejection_supported_levels(&body_bytes)
                    else {
                        return Err(super::status_error(400, &body_bytes));
                    };
                    if !retried_clamp {
                        if let Some(clamped) =
                            crate::reasoning::nearest_supported_effort(&current, &supported)
                        {
                            *self
                                .reasoning_clamp
                                .lock()
                                .unwrap_or_else(|p| p.into_inner()) =
                                ReasoningClampState::Supported(supported);
                            set_request_reasoning_effort(request, clamped);
                            retried_clamp = true;
                            continue;
                        }
                    }
                    if !retried_drop {
                        *self
                            .reasoning_clamp
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()) = if current == "none" {
                            // Quick picture questions send "none"; the session keeps its level.
                            ReasoningClampState::NoneDropped
                        } else {
                            ReasoningClampState::Dropped
                        };
                        strip_request_reasoning_effort(request);
                        retried_drop = true;
                        continue;
                    }
                    return Err(super::status_error(400, &body_bytes));
                }
            }
        }
    }

    pub async fn complete<F>(
        &self,
        request: &Value,
        mut on_text: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(&str),
    {
        self.complete_with(
            request,
            |delta| {
                if let super::StreamDelta::Text(text) = delta {
                    on_text(text);
                }
            },
            true,
        )
        .await
    }

    pub async fn complete_stream<F>(
        &self,
        request: &Value,
        on_delta: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(super::StreamDelta<'_>),
    {
        self.complete_with(request, on_delta, true).await
    }

    /// A side request such as the compression summary: the configured `extra_body` belongs to
    /// the main conversation and is not sent.
    pub async fn complete_plain<F>(
        &self,
        request: &Value,
        mut on_text: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(&str),
    {
        self.complete_with(
            request,
            |delta| {
                if let super::StreamDelta::Text(text) = delta {
                    on_text(text);
                }
            },
            false,
        )
        .await
    }

    async fn complete_with<F>(
        &self,
        request: &Value,
        mut on_delta: F,
        with_extra_body: bool,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(super::StreamDelta<'_>),
    {
        let mut request = request
            .as_object()
            .cloned()
            .ok_or(ProviderError::InvalidRequest)?;
        if self.strip_tool_message_names {
            super::nvidia::rewrite_request_messages(&mut request);
        }
        if with_extra_body {
            self.extras.merge_body(&mut request);
        }
        if !self.streaming {
            request.insert("stream".into(), Value::Bool(false));
            request.remove("stream_options");
            let response = self.open_stream(&mut request).await?;
            let bytes = response.bytes().await.map_err(ProviderError::Http)?;
            let payload: Value =
                serde_json::from_slice(&bytes).map_err(|_| ProviderError::InvalidEvent)?;
            return parse_non_streaming_completion(&payload, on_delta);
        }
        request.insert("stream".into(), Value::Bool(true));
        request
            .entry("stream_options")
            .or_insert_with(|| serde_json::json!({"include_usage": true}));
        let mut response = self.open_stream(&mut request).await?;

        let mut decoder = SseDecoder::new();
        let mut completion = Completion::default();
        let mut calls = BTreeMap::<u64, ToolCall>::new();
        let mut reported_arg_bytes = BTreeMap::<u64, usize>::new();
        let mut done = false;
        while let Some(bytes) = response.chunk().await.map_err(ProviderError::Http)? {
            for data in decoder.push(&bytes).map_err(ProviderError::InvalidSse)? {
                if data == "[DONE]" {
                    done = true;
                    break;
                }
                let event: Value =
                    serde_json::from_str(&data).map_err(|_| ProviderError::InvalidEvent)?;
                if let Some(error) = ProviderError::from_payload(&event) {
                    return Err(error);
                }
                if let Some(usage) = event.get("usage").filter(|usage| usage.is_object()) {
                    let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
                    completion.usage = Some(super::Usage {
                        input_tokens: count("prompt_tokens"),
                        output_tokens: count("completion_tokens"),
                    });
                }
                // A usage-only chunk may carry no choices at all.
                let none = Vec::new();
                let choices = match event.get("choices") {
                    Some(choices) => choices.as_array().ok_or(ProviderError::InvalidEvent)?,
                    None if event.get("usage").is_some() => &none,
                    None => return Err(ProviderError::InvalidEvent),
                };
                for choice in choices
                    .iter()
                    .filter(|choice| choice.get("index").and_then(Value::as_u64) == Some(0))
                {
                    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                        completion.finish_reason = Some(reason.to_owned());
                    }
                    let Some(delta) = choice.get("delta") else {
                        continue;
                    };
                    emit_reasoning_deltas(delta, &mut on_delta);
                    if let Some(text) = delta.get("content").and_then(Value::as_str) {
                        on_delta(super::StreamDelta::Text(text));
                        completion.content.push_str(text);
                    }
                    if let Some(tool_calls) = delta.get("tool_calls").and_then(Value::as_array) {
                        for tool in tool_calls {
                            let index = tool
                                .get("index")
                                .and_then(Value::as_u64)
                                .ok_or(ProviderError::InvalidEvent)?;
                            let call = calls.entry(index).or_default();
                            let mut name_arrived = false;
                            if let Some(id) = tool.get("id").and_then(Value::as_str) {
                                call.id.push_str(id);
                            }
                            if let Some(name) =
                                tool.pointer("/function/name").and_then(Value::as_str)
                            {
                                if call.name.is_empty() && !name.is_empty() {
                                    name_arrived = true;
                                }
                                call.name.push_str(name);
                            }
                            if let Some(args) =
                                tool.pointer("/function/arguments").and_then(Value::as_str)
                            {
                                call.arguments.push_str(args);
                            }
                            if !call.name.is_empty() {
                                let last_reported = reported_arg_bytes.entry(index).or_insert(0);
                                let current = call.arguments.len();
                                if name_arrived || current.saturating_sub(*last_reported) >= 256 {
                                    *last_reported = current;
                                    on_delta(super::StreamDelta::ToolCallProgress {
                                        name: &call.name,
                                        args_bytes: current,
                                    });
                                }
                            }
                        }
                    }
                }
            }
            if done {
                break;
            }
        }
        if !done {
            decoder.finish().map_err(ProviderError::InvalidSse)?;
            return Err(ProviderError::IncompleteStream);
        }
        if completion.finish_reason.is_none() {
            return Err(ProviderError::IncompleteStream);
        }
        if completion.finish_reason.as_deref() == Some("length") {
            // The output limit may cut a call before its name.
            calls.retain(|_, call| !call.id.is_empty() && !call.name.is_empty());
        }
        if calls
            .values()
            .any(|call| call.id.is_empty() || call.name.is_empty())
        {
            return Err(ProviderError::InvalidEvent);
        }
        completion.tool_calls = calls.into_values().collect();
        Ok(completion)
    }
}

fn parse_non_streaming_completion<F>(
    payload: &Value,
    mut on_delta: F,
) -> Result<Completion, ProviderError>
where
    F: FnMut(super::StreamDelta<'_>),
{
    if let Some(error) = ProviderError::from_payload(payload) {
        return Err(error);
    }
    let mut completion = Completion::default();
    if let Some(usage) = payload.get("usage").filter(|u| u.is_object()) {
        let count = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        completion.usage = Some(super::Usage {
            input_tokens: count("prompt_tokens"),
            output_tokens: count("completion_tokens"),
        });
    }
    let choices = payload
        .get("choices")
        .and_then(Value::as_array)
        .ok_or(ProviderError::InvalidEvent)?;
    let choice = choices
        .iter()
        .find(|c| c.get("index").and_then(Value::as_u64).unwrap_or(0) == 0)
        .or_else(|| choices.first())
        .ok_or(ProviderError::InvalidEvent)?;
    completion.finish_reason = Some(
        choice
            .get("finish_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned(),
    );
    let message_val = choice.get("message").ok_or(ProviderError::InvalidEvent)?;
    let message = message_val.as_object().ok_or(ProviderError::InvalidEvent)?;
    emit_reasoning_deltas(message_val, &mut on_delta);
    if let Some(text) = message.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            on_delta(super::StreamDelta::Text(text));
            completion.content.push_str(text);
        }
    }
    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
        for tool in tool_calls {
            let id = tool
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or(ProviderError::InvalidEvent)?
                .to_owned();
            let name = tool
                .pointer("/function/name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or(ProviderError::InvalidEvent)?
                .to_owned();
            let arguments = tool
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("{}")
                .to_owned();
            completion.tool_calls.push(ToolCall {
                id,
                name,
                arguments,
            });
        }
    }
    Ok(completion)
}

enum StreamOpenFailure {
    Provider(ProviderError),
    BadRequestBody(u16, Vec<u8>),
}

fn get_request_reasoning_effort(request: &Map<String, Value>) -> Option<String> {
    request
        .get("reasoning_effort")
        .and_then(Value::as_str)
        .or_else(|| {
            request
                .get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
        })
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
}

fn set_request_reasoning_effort(request: &mut Map<String, Value>, level: &str) {
    if request.contains_key("reasoning_effort") {
        request.insert("reasoning_effort".into(), Value::String(level.to_owned()));
    }
    if let Some(Value::Object(reasoning)) = request.get_mut("reasoning") {
        if reasoning.contains_key("effort") {
            reasoning.insert("effort".into(), Value::String(level.to_owned()));
        }
    }
}

fn strip_request_reasoning_effort(request: &mut Map<String, Value>) {
    request.remove("reasoning_effort");
    let remove_reasoning = if let Some(Value::Object(reasoning)) = request.get_mut("reasoning") {
        reasoning.remove("effort");
        reasoning.is_empty()
    } else {
        false
    };
    if remove_reasoning {
        request.remove("reasoning");
    }
}

async fn read_error_body(mut response: reqwest::Response) -> Option<Vec<u8>> {
    const MAX_ERROR_BYTES: usize = 65_536;
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len().saturating_add(chunk.len()) > MAX_ERROR_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

async fn open_stream_bytes_or_400_body(
    client: &reqwest::Client,
    endpoint: &str,
    body: &[u8],
    max_attempts: u32,
    authorize: impl Fn(reqwest::RequestBuilder, &[u8]) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, StreamOpenFailure> {
    let mut attempt = 1;
    loop {
        let last_attempt = attempt == max_attempts;
        let backoff = (2_u64 << (attempt - 1).min(5)).min(60);
        let builder = authorize(
            client
                .post(endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_vec()),
            body,
        );
        let delay = match builder.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let delay = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map_or(backoff, |seconds| seconds.min(600));
                if response.status().is_success() {
                    return Ok(response);
                }
                match status {
                    429 if !last_attempt => wait_out_rate_limit(response)
                        .await
                        .map_err(StreamOpenFailure::Provider)?,
                    400 | 422 => {
                        let Some(bytes) = read_error_body(response).await else {
                            return Err(StreamOpenFailure::Provider(super::status_error(
                                status, b"",
                            )));
                        };
                        return Err(StreamOpenFailure::BadRequestBody(status, bytes));
                    }
                    413 => {
                        let bytes = read_error_body(response).await.unwrap_or_default();
                        return Err(StreamOpenFailure::Provider(
                            context_overflow(&bytes)
                                .unwrap_or_else(|| super::status_error(413, &bytes)),
                        ));
                    }
                    500 | 502 | 503 | 504 | 529 if !last_attempt => {}
                    _ => {
                        let bytes = read_error_body(response).await.unwrap_or_default();
                        return Err(StreamOpenFailure::Provider(super::status_error(
                            status, &bytes,
                        )));
                    }
                }
                delay
            }
            Err(error)
                if !last_attempt
                    && (error.is_connect() || error.is_timeout() || error.is_request()) =>
            {
                backoff
            }
            Err(error) => {
                return Err(StreamOpenFailure::Provider(ProviderError::Http(
                    error.without_url(),
                )));
            }
        };
        attempt += 1;
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

/// POST a streaming request with retry on transient failures.
pub(super) async fn open_stream(
    client: &reqwest::Client,
    endpoint: &str,
    request: &Map<String, Value>,
    max_attempts: u32,
    authorize: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    let body = serde_json::to_vec(request).map_err(|_| ProviderError::InvalidRequest)?;
    open_stream_bytes(client, endpoint, &body, max_attempts, |builder, _| {
        authorize(builder)
    })
    .await
}

/// POST a pre-serialized JSON streaming request with retry on transient failures,
/// giving `authorize` access to the exact wire payload bytes (used for AWS SigV4).
pub(super) async fn open_stream_bytes(
    client: &reqwest::Client,
    endpoint: &str,
    body: &[u8],
    max_attempts: u32,
    authorize: impl Fn(reqwest::RequestBuilder, &[u8]) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response, ProviderError> {
    let mut attempt = 1;
    loop {
        let last_attempt = attempt == max_attempts;
        let backoff = (2_u64 << (attempt - 1).min(5)).min(60);
        let builder = authorize(
            client
                .post(endpoint)
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.to_vec()),
            body,
        );
        let delay = match builder.send().await {
            Ok(response) => {
                let status = response.status().as_u16();
                let delay = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.trim().parse::<u64>().ok())
                    .map_or(backoff, |seconds| seconds.min(600));
                if response.status().is_success() {
                    return Ok(response);
                }
                match status {
                    429 if !last_attempt => wait_out_rate_limit(response).await?,
                    400 | 413 | 422 => {
                        let bytes = read_error_body(response).await.unwrap_or_default();
                        if let Some(overflow) =
                            context_overflow(&bytes).filter(|_| matches!(status, 400 | 413))
                        {
                            return Err(overflow);
                        }
                        if matches!(status, 400 | 422)
                            && super::image_input_unsupported_body(&bytes)
                        {
                            return Err(ProviderError::ImageInputUnsupported {
                                message: super::extract_error_message(&bytes),
                            });
                        }
                        return Err(super::status_error(status, &bytes));
                    }
                    500 | 502 | 503 | 504 | 529 if !last_attempt => {}
                    _ => {
                        let bytes = read_error_body(response).await.unwrap_or_default();
                        return Err(super::status_error(status, &bytes));
                    }
                }
                delay
            }
            Err(error)
                if !last_attempt
                    && (error.is_connect() || error.is_timeout() || error.is_request()) =>
            {
                backoff
            }
            Err(error) => return Err(ProviderError::Http(error.without_url())),
        };
        attempt += 1;
        tokio::time::sleep(Duration::from_secs(delay)).await;
    }
}

fn emit_reasoning_deltas<F>(container: &Value, on_delta: &mut F)
where
    F: FnMut(super::StreamDelta<'_>),
{
    if let Some(thought) = container
        .get("reasoning_content")
        .or_else(|| container.get("reasoning"))
        .or_else(|| container.get("thinking"))
        .and_then(Value::as_str)
    {
        if !thought.is_empty() {
            on_delta(super::StreamDelta::Reasoning(thought));
            return;
        }
    }
    if let Some(details) = container.get("reasoning_details").and_then(Value::as_array) {
        for item in details {
            if let Some(text) = item
                .get("text")
                .or_else(|| item.get("summary"))
                .and_then(Value::as_str)
            {
                if !text.is_empty() {
                    on_delta(super::StreamDelta::Reasoning(text));
                }
            }
        }
    }
}

pub(super) fn build_client(timeout: Duration) -> Result<reqwest::Client, ProviderError> {
    // Use per-read idle timeout rather than a total request lifetime timeout so long, actively
    // streaming responses do not fail mid-body with `Decode { Body { TimedOut } }`, while stalled
    // streams and unresponsive upstreams still abort after `timeout` seconds of silence.
    let connect_timeout = timeout.min(Duration::from_secs(30));
    reqwest::Client::builder()
        .use_rustls_tls()
        // Keep OS trust as the only source even if another dependency enables bundled roots.
        .tls_built_in_root_certs(false)
        .tls_built_in_native_certs(true)
        .connect_timeout(connect_timeout)
        .read_timeout(timeout)
        .tcp_keepalive(Some(Duration::from_secs(30)))
        .build()
        .map_err(ProviderError::Http)
}

pub(super) fn endpoint_url(base_url: &str, suffix: &str) -> Result<String, ProviderError> {
    let mut endpoint = reqwest::Url::parse(base_url).map_err(|_| ProviderError::InvalidRequest)?;
    if !matches!(endpoint.scheme(), "http" | "https")
        || endpoint.query().is_some()
        || endpoint.fragment().is_some()
    {
        return Err(ProviderError::InvalidRequest);
    }
    endpoint.set_path(&format!(
        "{}{suffix}",
        endpoint.path().trim_end_matches('/')
    ));
    Ok(endpoint.to_string())
}

/// The most messages a request may have, when `message` (in lower case) says that it has more:
/// "257 messages > 256 maximum", "at most 256 messages", "'messages': array too long. Expected an
/// array with maximum length 2048".
fn max_messages(message: &str) -> Option<usize> {
    static LIMITS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let limits = LIMITS.get_or_init(|| {
        [
            r"\d+ messages? (?:>|exceeds?|is more than)[^\d.]{0,40}(\d+)",
            r"(?:at most|maximum(?: of)?|max|up to|more than|limit of) (\d+) messages\b",
            r"messages\W{1,4}array too long.{0,60}maximum length (\d+)",
        ]
        .iter()
        .map(|pattern| regex::Regex::new(pattern).expect("a valid pattern"))
        .collect()
    });
    let found = limits.iter().find_map(|limit| limit.captures(message))?;
    found[1].parse().ok().filter(|&limit| limit > 0)
}

/// The refusal of a request that is too long, `None` when `body` is about something else.
pub(super) fn context_overflow(body: &[u8]) -> Option<ProviderError> {
    let error = serde_json::from_slice::<Value>(body).ok()?;
    let code = error
        .pointer("/error/code")
        .or_else(|| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let message = error
        .pointer("/error/message")
        .or_else(|| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let max_messages = max_messages(&message);
    let overflow = max_messages.is_some()
        || code == "context_length_exceeded"
        || [
            "maximum context length",
            "context length",
            "context window",
            "prompt is too long",
            "too many tokens",
            "request_too_large",
        ]
        .iter()
        .any(|signal| message.contains(signal))
        || error.pointer("/error/type").and_then(Value::as_str) == Some("request_too_large");
    overflow.then_some(ProviderError::ContextOverflow { max_messages })
}

/// `Ok` when a 429 may pass by itself, otherwise the error to end with.
async fn wait_out_rate_limit(response: reqwest::Response) -> Result<(), ProviderError> {
    let has_reset_header = ["retry-after", "x-ratelimit-reset"].iter().any(|name| {
        response
            .headers()
            .get(*name)
            .is_some_and(|value| !value.is_empty())
    });
    match read_error_body(response).await {
        Some(body) if is_transient_rate_limit(&body, has_reset_header) => Ok(()),
        body => Err(super::status_error(429, &body.unwrap_or_default())),
    }
}

/// Whether a 429 may pass by itself. Gateways word it in many ways, so only an answer that says
/// the money or a long quota has run out is final.
fn is_transient_rate_limit(body: &[u8], has_reset_header: bool) -> bool {
    let error = serde_json::from_slice::<Value>(body)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(body).into_owned()));
    let code = error
        .pointer("/error/code")
        .or_else(|| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let billing_codes = [
        "insufficient_quota",
        "billing_not_active",
        "payment_required",
        "insufficient_credits",
        "no_usable_credits",
        "balance_depleted",
        "model_not_supported_on_free_tier",
        "member_spend_cap_exceeded",
        "terminal_quota_exhausted",
        "personal-team-blocked:spending-limit",
        "credit_balance_exhausted",
        "organization_spend_limit_exceeded",
        "organization_usage_limit_exceeded",
        "project_spend_limit_exceeded",
        "insufficient_credits_for_paid_model",
    ];
    if billing_codes.contains(&code.as_str()) {
        return false;
    }
    let message = error
        .pointer("/error/message")
        .or_else(|| error.get("message"))
        .or_else(|| error.get("error"))
        .unwrap_or(&error)
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let billing_signals = [
        "insufficient credits",
        "insufficient_quota",
        "insufficient balance",
        "payment required",
        "billing hard limit",
        "exceeded your current quota",
        "daily limit",
        "daily quota",
        "tokens per day",
        "weekly usage limit",
        "weekly limit",
        "reached your session usage limit",
    ];
    let reset_words = [
        "try again",
        "retry",
        "resets at",
        "reset in",
        "resets in",
        "reset after",
        "available in",
        "wait",
        "requests remaining",
        "periodic",
        "window",
        "per minute",
        "per second",
    ];
    let reset_fields = ["resets_in_seconds", "resets_at", "reset_at", "retry_after"];
    let has_reset_field = [Some(&error), error.get("error")]
        .into_iter()
        .flatten()
        .any(|item| {
            reset_fields.iter().any(|name| {
                item.get(*name)
                    .is_some_and(|value| !value.is_null() && value.as_str() != Some(""))
            })
        });
    let has_reset = has_reset_header
        || has_reset_field
        || reset_words.iter().any(|word| message.contains(word));
    has_reset
        || !billing_signals
            .iter()
            .any(|signal| message.contains(signal))
}

#[cfg(test)]
mod tests {
    use super::context_overflow;
    use crate::providers::ProviderError;

    #[test]
    fn a_limit_on_the_number_of_messages_is_read_from_the_refusal() {
        let limit = |body: &str| match context_overflow(body.as_bytes()) {
            Some(ProviderError::ContextOverflow { max_messages }) => max_messages,
            _ => panic!("not an overflow: {body}"),
        };
        for body in [
            r#"{"message":"prompt is too long: 257 messages > 256 maximum. Compact the conversation and retry.","type":"invalid_request_error","param":null,"code":"context_length_exceeded"}"#,
            r#"{"error":{"message":"257 messages exceeds the limit of 256"}}"#,
            r#"{"error":{"message":"A request may have at most 256 messages."}}"#,
            r#"{"error":{"message":"Invalid 'messages': array too long. Expected an array with maximum length 256, but got an array with length 257 instead."}}"#,
        ] {
            assert_eq!(limit(body), Some(256), "{body}");
        }
        let tokens = r#"{"error":{"message":"This model's maximum context length is 8192 tokens. However, your messages resulted in 9000 tokens."}}"#;
        assert_eq!(limit(tokens), None);
        assert_eq!(limit(r#"{"code":"context_length_exceeded"}"#), None);
        let other = br#"{"error":{"message":"messages 3 and 4 have the same role"}}"#;
        assert!(context_overflow(other).is_none());
    }

    #[test]
    fn recognises_context_overflow_errors_from_each_api() {
        let openai = br#"{"error":{"code":"context_length_exceeded","message":"x"}}"#;
        let anthropic = br#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 250000 tokens > 200000 maximum"}}"#;
        let too_large = br#"{"error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#;
        let other = br#"{"error":{"code":"invalid_api_key","message":"bad key"}}"#;
        assert!(context_overflow(openai).is_some());
        assert!(context_overflow(anthropic).is_some());
        assert!(context_overflow(too_large).is_some());
        assert!(context_overflow(other).is_none());
        assert!(context_overflow(b"not json").is_none());
    }
}
