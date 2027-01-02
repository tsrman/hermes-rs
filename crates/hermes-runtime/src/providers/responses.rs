//! Streaming OpenAI Responses API.
//!
//! Like the Anthropic adapter, this translates the OpenAI chat-format request used
//! by the turn loop into a Responses request and normalises the stream back into
//! a [`Completion`].

use std::collections::BTreeMap;
use std::sync::LazyLock;
use std::time::Duration;

use hermes_core::sse::SseDecoder;
use regex::Regex;
use ring::digest::{digest, SHA256};
use serde_json::{json, Map, Value};

use super::openai::{build_client, endpoint_url, open_stream_bytes};
use super::{Completion, ProviderError, ToolCall};

#[derive(Clone)]
pub struct ResponsesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    max_attempts: u32,
    extras: super::Extras,
    is_xai: bool,
    session_id: Option<String>,
    openai_native_web_search: bool,
    sigv4: Option<(String, super::bedrock::AwsAuth)>,
}

impl ResponsesProvider {
    pub fn new(base_url: &str, api_key: &str, timeout: Duration) -> Result<Self, ProviderError> {
        Ok(Self {
            client: build_client(timeout)?,
            endpoint: endpoint_url(base_url, "/responses")?,
            api_key: api_key.to_owned(),
            max_attempts: 3,
            extras: super::Extras::default(),
            is_xai: crate::reasoning::is_xai_responses("", base_url),
            session_id: None,
            openai_native_web_search: false,
            sigv4: None,
        })
    }

    /// Sign requests with AWS SigV4 (for Bedrock Mantle OpenAI Responses endpoints).
    pub fn with_sigv4(mut self, region: String, auth: super::bedrock::AwsAuth) -> Self {
        self.sigv4 = Some((region, auth));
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

    /// Mark whether this route targets xAI Responses (`provider: xai` or `api.x.ai`).
    pub fn with_xai(mut self, is_xai: bool) -> Self {
        self.is_xai = is_xai;
        self
    }

    /// Session identifier used to scope `prompt_cache_key` (and `x-grok-conv-id` on xAI).
    pub fn with_session_id(mut self, session_id: Option<String>) -> Self {
        self.session_id = session_id.filter(|s| !s.is_empty());
        self
    }

    /// Swap a client-side `web_search` function 1:1 for the server-executed `{"type": "web_search"}`
    /// built-in tool when `web.search_backend: openai-native` is configured.
    pub fn with_openai_native_web_search(mut self, enabled: bool) -> Self {
        self.openai_native_web_search = enabled;
        self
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

    /// A side request such as the compression summary: the configured body fields are not sent.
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

    /// Build the final wire body and optional `x-grok-conv-id` header for a Responses request.
    pub fn build_request_body(
        &self,
        request: &Value,
        with_extra_body: bool,
    ) -> Result<(Map<String, Value>, Option<String>), ProviderError> {
        let mut body = translate_request(request)?;
        if self.openai_native_web_search {
            if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
                let had_client_web_search = tools
                    .iter()
                    .any(|t| t.get("name").and_then(Value::as_str) == Some("web_search"));
                if had_client_web_search {
                    tools.retain(|t| t.get("name").and_then(Value::as_str) != Some("web_search"));
                    tools.push(json!({"type": "web_search"}));
                }
            }
        }
        let mut grok_conv_id = None;
        if with_extra_body {
            let scope = cache_scope_from_session_id(self.session_id.as_deref());
            let instructions = body
                .get("instructions")
                .and_then(Value::as_str)
                .unwrap_or("");
            let response_tools = body
                .get("tools")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let derived = content_cache_key(instructions, response_tools, &scope)
                .or_else(|| (!scope.is_empty()).then(|| scope.clone()));
            if !self.is_xai {
                if let Some(key) = derived.as_ref() {
                    body.insert("prompt_cache_key".into(), Value::String(key.clone()));
                }
            }
            self.extras.merge_body(&mut body);
            if self.is_xai && self.session_id.is_some() {
                if !scope.is_empty() {
                    grok_conv_id = Some(scope);
                }
                if !body.contains_key("prompt_cache_key") {
                    if let Some(key) = derived {
                        body.insert("prompt_cache_key".into(), Value::String(key));
                    }
                }
            }
            bound_prompt_cache_key_field(&mut body);
        }
        Ok((body, grok_conv_id))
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
        let (request, grok_conv_id) = self.build_request_body(request, with_extra_body)?;
        let body_bytes = serde_json::to_vec(&request).map_err(|_| ProviderError::InvalidRequest)?;
        let endpoint_url =
            reqwest::Url::parse(&self.endpoint).map_err(|_| ProviderError::InvalidRequest)?;
        let mut response = open_stream_bytes(
            &self.client,
            &self.endpoint,
            &body_bytes,
            self.max_attempts,
            |builder, payload| {
                let mut builder = self.extras.apply_headers(builder);
                if let Some(conv_id) = grok_conv_id.as_deref() {
                    builder = builder.header("x-grok-conv-id", conv_id);
                }
                match &self.sigv4 {
                    Some((
                        region,
                        super::bedrock::AwsAuth::SigV4 {
                            access_key_id,
                            secret_access_key,
                            session_token,
                        },
                    )) => {
                        let secs = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs() as i64;
                        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0)
                            .unwrap_or_default();
                        let signed = super::bedrock::sign_sigv4(
                            "POST",
                            &endpoint_url,
                            payload,
                            "bedrock-mantle",
                            region,
                            access_key_id,
                            secret_access_key,
                            session_token.as_deref(),
                            now,
                        );
                        for (k, v) in signed {
                            builder = builder.header(k, v);
                        }
                        builder
                    }
                    Some((_, super::bedrock::AwsAuth::Bearer(token))) => builder.bearer_auth(token),
                    None if self.api_key.is_empty() => builder,
                    None => builder.bearer_auth(&self.api_key),
                }
            },
        )
        .await?;

        let mut decoder = SseDecoder::new();
        let mut completion = Completion::default();
        // Finished function calls keyed by output index, so order follows the model output.
        let mut calls = BTreeMap::<u64, ToolCall>::new();
        let mut pending_call_names = BTreeMap::<u64, (String, usize, usize)>::new();
        let mut thoughts = BTreeMap::<u64, Value>::new();
        let mut text_at = None;
        let mut done = false;
        while let Some(bytes) = response.chunk().await.map_err(ProviderError::Http)? {
            for data in decoder.push(&bytes).map_err(ProviderError::InvalidSse)? {
                let event: Value =
                    serde_json::from_str(&data).map_err(|_| ProviderError::InvalidEvent)?;
                match event.get("type").and_then(Value::as_str) {
                    Some("response.output_text.delta") => {
                        let text = event
                            .get("delta")
                            .and_then(Value::as_str)
                            .ok_or(ProviderError::InvalidEvent)?;
                        if !text.is_empty() {
                            text_at = text_at.or(event.get("output_index").and_then(Value::as_u64));
                        }
                        on_delta(super::StreamDelta::Text(text));
                        completion.content.push_str(text);
                    }
                    Some(
                        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta",
                    ) => {
                        if let Some(thought) = event.get("delta").and_then(Value::as_str) {
                            if !thought.is_empty() {
                                on_delta(super::StreamDelta::Reasoning(thought));
                            }
                        }
                    }
                    Some("response.output_item.added") => {
                        if let (Some(idx), Some(item)) = (
                            event.get("output_index").and_then(Value::as_u64),
                            event.get("item"),
                        ) {
                            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                                if let Some(name) = item
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .filter(|n| !n.is_empty())
                                {
                                    pending_call_names.insert(idx, (name.to_owned(), 0, 0));
                                    on_delta(super::StreamDelta::ToolCallProgress {
                                        name,
                                        args_bytes: 0,
                                    });
                                }
                            }
                        }
                    }
                    Some("response.function_call_arguments.delta") => {
                        if let (Some(idx), Some(chunk)) = (
                            event.get("output_index").and_then(Value::as_u64),
                            event.get("delta").and_then(Value::as_str),
                        ) {
                            if let Some((name, total, reported)) = pending_call_names.get_mut(&idx)
                            {
                                *total += chunk.len();
                                if total.saturating_sub(*reported) >= 256 {
                                    *reported = *total;
                                    on_delta(super::StreamDelta::ToolCallProgress {
                                        name,
                                        args_bytes: *total,
                                    });
                                }
                            }
                        }
                    }
                    Some("response.output_item.done") => {
                        let item = event.get("item").ok_or(ProviderError::InvalidEvent)?;
                        let sealed = item.get("encrypted_content").and_then(Value::as_str);
                        if let (Some("reasoning"), Some(at), true) = (
                            item.get("type").and_then(Value::as_str),
                            event.get("output_index").and_then(Value::as_u64),
                            sealed.is_some_and(|sealed| !sealed.is_empty()),
                        ) {
                            // Nothing is stored at the provider, so an identifier finds nothing.
                            let mut item = item.clone();
                            if let Some(fields) = item.as_object_mut() {
                                fields.remove("id");
                                fields.remove("status");
                                fields.entry("summary").or_insert_with(|| json!([]));
                            }
                            thoughts.insert(at, item);
                        }
                        if item.get("type").and_then(Value::as_str) == Some("function_call") {
                            let index = event
                                .get("output_index")
                                .and_then(Value::as_u64)
                                .ok_or(ProviderError::InvalidEvent)?;
                            let field = |name| {
                                item.get(name)
                                    .and_then(Value::as_str)
                                    .filter(|value| !value.is_empty())
                                    .map(str::to_owned)
                                    .ok_or(ProviderError::InvalidEvent)
                            };
                            calls.insert(
                                index,
                                ToolCall {
                                    id: field("call_id")?,
                                    name: field("name")?,
                                    arguments: item
                                        .get("arguments")
                                        .and_then(Value::as_str)
                                        .filter(|value| !value.is_empty())
                                        .unwrap_or("{}")
                                        .to_owned(),
                                },
                            );
                        }
                    }
                    Some("response.completed") => {
                        completion.usage = usage(&event);
                        completion.finish_reason = Some(
                            if calls.is_empty() {
                                "stop"
                            } else {
                                "tool_calls"
                            }
                            .to_owned(),
                        );
                        done = true;
                    }
                    Some("response.incomplete") => {
                        completion.usage = usage(&event);
                        let reason = event
                            .pointer("/response/incomplete_details/reason")
                            .and_then(Value::as_str);
                        completion.finish_reason = Some(
                            match reason {
                                Some("max_output_tokens") => "length",
                                _ => "incomplete",
                            }
                            .to_owned(),
                        );
                        done = true;
                    }
                    Some("response.failed" | "error") => {
                        // `response.failed` nests the error, `error` may carry it flat.
                        let nested = event.get("response").unwrap_or(&event);
                        return Err(match ProviderError::from_payload(nested) {
                            Some(error) => error,
                            None => ProviderError::upstream(&serde_json::json!({
                                "message": event.get("message"),
                                "code": event.get("code"),
                            })),
                        });
                    }
                    _ => {}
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
        completion.reasoning_blocks = thoughts
            .into_iter()
            .map(|(at, item)| {
                let text = usize::from(text_at.is_some_and(|text| text < at));
                (text + calls.range(..at).count(), item)
            })
            .collect();
        completion.tool_calls = calls.into_values().collect();
        Ok(completion)
    }
}

fn usage(event: &Value) -> Option<super::Usage> {
    let usage = event.pointer("/response/usage")?;
    let count = |at: &str| usage.pointer(at).and_then(Value::as_u64);
    Some(super::Usage {
        input_tokens: count("/input_tokens")?,
        output_tokens: count("/output_tokens").unwrap_or(0),
        cached_tokens: count("/input_tokens_details/cached_tokens").unwrap_or(0),
    })
}

/// Convert an OpenAI chat-format request into a streaming Responses request.
pub(super) fn translate_request(request: &Value) -> Result<Map<String, Value>, ProviderError> {
    let request = request.as_object().ok_or(ProviderError::InvalidRequest)?;
    let messages = request
        .get("messages")
        .and_then(Value::as_array)
        .ok_or(ProviderError::InvalidRequest)?;
    let mut instructions = Vec::new();
    let mut input = Vec::new();
    for message in messages {
        let content = message.get("content").and_then(Value::as_str);
        match message.get("role").and_then(Value::as_str) {
            Some("system") => instructions.push(content.ok_or(ProviderError::InvalidRequest)?),
            Some("user") => {
                let raw = message.get("content").ok_or(ProviderError::InvalidRequest)?;
                let user_content = match raw {
                    Value::String(text) => Value::String(text.clone()),
                    Value::Array(parts) => {
                        let mut blocks = Vec::new();
                        for part in parts {
                            match part.get("type").and_then(Value::as_str) {
                                Some("text") | Some("input_text") => {
                                    if let Some(t) = part.get("text").and_then(Value::as_str) {
                                        blocks.push(json!({"type": "input_text", "text": t}));
                                    }
                                }
                                Some("image_url") => {
                                    let url = part
                                        .pointer("/image_url/url")
                                        .or_else(|| part.get("image_url"))
                                        .and_then(Value::as_str);
                                    if let Some(u) = url.filter(|u| !u.is_empty()) {
                                        let mut img = json!({"type": "input_image", "image_url": u});
                                        if let Some(detail) = part
                                            .pointer("/image_url/detail")
                                            .and_then(Value::as_str)
                                            .filter(|d| !d.is_empty())
                                        {
                                            img["detail"] = json!(detail);
                                        }
                                        blocks.push(img);
                                    }
                                }
                                Some("input_image") => {
                                    blocks.push(part.clone());
                                }
                                _ => {}
                            }
                        }
                        if blocks.is_empty() {
                            return Err(ProviderError::InvalidRequest);
                        }
                        Value::Array(blocks)
                    }
                    _ => return Err(ProviderError::InvalidRequest),
                };
                input.push(json!({
                    "role": "user",
                    "content": user_content
                }));
            }
            Some("assistant") => {
                let mut parts = Vec::new();
                if let Some(text) = content.filter(|text| !text.is_empty()) {
                    parts.push(json!({
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": text}]
                    }));
                }
                for call in message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let text = |pointer: &str| {
                        call.pointer(pointer)
                            .and_then(Value::as_str)
                            .ok_or(ProviderError::InvalidRequest)
                    };
                    parts.push(json!({
                        "type": "function_call",
                        "call_id": text("/id")?,
                        "name": text("/function/name")?,
                        "arguments": text("/function/arguments")?
                    }));
                }
                if let Some(message) = message.as_object() {
                    crate::reasoning_blocks::weave(message, &mut parts);
                }
                input.append(&mut parts);
            }
            Some("tool") => input.push(json!({
                "type": "function_call_output",
                "call_id": message.get("tool_call_id").and_then(Value::as_str).ok_or(ProviderError::InvalidRequest)?,
                "output": content.ok_or(ProviderError::InvalidRequest)?
            })),
            _ => return Err(ProviderError::InvalidRequest),
        }
    }
    let mut out = Map::new();
    out.insert(
        "model".into(),
        request
            .get("model")
            .cloned()
            .ok_or(ProviderError::InvalidRequest)?,
    );
    out.insert("stream".into(), Value::Bool(true));
    // History lives in the profile database, not at the provider.
    out.insert("store".into(), Value::Bool(false));
    if !instructions.is_empty() {
        out.insert(
            "instructions".into(),
            Value::String(instructions.join("\n\n")),
        );
    }
    out.insert("input".into(), Value::Array(input));
    if let Some(tools) = request.get("tools").and_then(Value::as_array) {
        let tools: Vec<Value> = tools
            .iter()
            .filter_map(|tool| tool.get("function"))
            .filter(|function| {
                function
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| !name.trim().is_empty())
            })
            .map(|function| {
                let strict = function
                    .get("strict")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                json!({
                    "type": "function",
                    "name": function["name"],
                    "description": function.get("description").cloned().unwrap_or(json!("")),
                    "strict": strict,
                    "parameters": function.get("parameters").cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}}))
                })
            })
            .collect();
        if !tools.is_empty() {
            out.insert("tools".into(), Value::Array(tools));
        }
    }
    Ok(out)
}

/// Normalize a physical session_id into a stable logical cache scope (`_cache_scope_from_session_id`):
/// strips the per-fire `_YYYYMMDD_HHMMSS` timestamp from `cron_<job_id>_<ts>`.
pub fn cache_scope_from_session_id(session_id: Option<&str>) -> String {
    static CRON_RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(cron_.+)_\d{8}_\d{6}$").unwrap());
    let sid = session_id.unwrap_or("");
    if let Some(caps) = CRON_RE.captures(sid) {
        if let Some(prefix) = caps.get(1) {
            return prefix.as_str().to_owned();
        }
    }
    sid.to_owned()
}

/// Content-addressed prompt cache key (`_content_cache_key`):
/// `pck_<sha256[:24]>` over `"{scope_id}\0{instructions}\0{sorted_compact_tools_json}"`.
pub fn content_cache_key(instructions: &str, tools: &[Value], scope_id: &str) -> Option<String> {
    if instructions.is_empty() && tools.is_empty() {
        return None;
    }
    let tools_part = if tools.is_empty() {
        String::new()
    } else {
        let mut sorted: Vec<&Value> = tools.iter().filter(|t| t.is_object()).collect();
        sorted.sort_by(|a, b| tool_sort_key(a).cmp(tool_sort_key(b)));
        let canonical_list = Value::Array(sorted.into_iter().map(sort_json_value).collect());
        serde_json::to_string(&canonical_list).unwrap_or_default()
    };
    let content = format!("{scope_id}\0{instructions}\0{tools_part}");
    Some(format!("pck_{}", &sha256_hex(&content)[..24]))
}

/// Bound a prompt cache key to provider-safe length (`<= 64` chars) or drop blank values
/// (`_bounded_prompt_cache_key`).
pub fn bounded_prompt_cache_key(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= 64 {
        Some(trimmed.to_owned())
    } else {
        Some(format!("pck_{}", &sha256_hex(trimmed)[..24]))
    }
}

fn bound_prompt_cache_key_field(body: &mut Map<String, Value>) {
    let Some(raw) = body.get("prompt_cache_key") else {
        return;
    };
    let as_text = match raw {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    };
    match as_text.as_deref().and_then(bounded_prompt_cache_key) {
        Some(bounded) => {
            body.insert("prompt_cache_key".into(), Value::String(bounded));
        }
        None => {
            body.remove("prompt_cache_key");
        }
    }
}

fn sort_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), sort_json_value(v)))
                .collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json_value).collect()),
        other => other.clone(),
    }
}

fn tool_sort_key(v: &Value) -> &str {
    v.get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            v.get("type")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
}

fn sha256_hex(text: &str) -> String {
    let hash = digest(&SHA256, text.as_bytes());
    let mut out = String::with_capacity(64);
    for byte in hash.as_ref() {
        use std::fmt::Write;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_history_to_response_items() {
        let request = json!({
            "model": "m",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hi"},
                {"role": "assistant", "content": "calling", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "read_file", "arguments": "{}"}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": "out"}
            ],
            "tools": [{"type": "function", "function": {"name": "read_file", "parameters": {"type": "object"}}}]
        });
        let out = translate_request(&request).unwrap();
        assert_eq!(out["instructions"], "sys");
        assert_eq!(out["store"], false);
        let input = out["input"].as_array().unwrap();
        assert_eq!(input.len(), 4);
        assert_eq!(input[1]["content"][0]["type"], "output_text");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(
            input[3],
            json!({"type": "function_call_output", "call_id": "c1", "output": "out"})
        );
        assert_eq!(out["tools"][0]["name"], "read_file");
        assert!(out.get("messages").is_none());
    }
}
