pub mod anthropic;
pub mod bedrock;
pub mod nvidia;
pub mod oauth;
pub mod oauth_login;
pub mod openai;
pub mod profiles;
pub mod responses;
pub mod vertex;

use hermes_core::sse::SseError;

#[derive(Debug)]
pub enum ProviderError {
    InvalidRequest,
    Http(reqwest::Error),
    /// The status and what the server said about it, masked and bounded; empty when nothing useful.
    HttpStatus(u16, String),
    InvalidEvent,
    InvalidSse(SseError),
    IncompleteStream,
    /// The request exceeds the model's context window, or the number of messages the provider takes.
    ContextOverflow {
        /// That number, when this is what the request exceeds.
        max_messages: Option<usize>,
    },
    /// The model itself rejected image inputs as unsupported (not a transient size/format error).
    ImageInputUnsupported {
        message: String,
    },
    /// The provider answered with an error object instead of a completion.
    Upstream {
        /// What it said, with credential shapes masked and the length bounded.
        message: String,
        /// The fault is the provider's or the account's: another route may answer.
        fallback: bool,
        /// The request itself was refused, and would be again.
        rejected: bool,
    },
}

const MAX_UPSTREAM_MESSAGE: usize = 500;

fn shorten_first_line(message: &str) -> String {
    let first_line = message.lines().next().unwrap_or(message).trim();
    let mut shortened: String = first_line.chars().take(120).collect();
    if first_line.chars().count() > 120 {
        shortened.push('…');
    }
    shortened
}

/// The error of a refused request, with the server's own words. A web page says nothing useful.
pub(super) fn status_error(status: u16, body: &[u8]) -> ProviderError {
    let message = extract_error_message(body);
    let page = message.starts_with('<');
    ProviderError::HttpStatus(status, if page { String::new() } else { message })
}

/// Extract a bounded, redacted error message string from an HTTP error body (JSON or plain text).
pub(super) fn extract_error_message(body: &[u8]) -> String {
    let raw = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|v| {
            v.pointer("/error/message")
                .or_else(|| v.get("message"))
                .or_else(|| v.get("detail"))
                .or_else(|| v.get("error").filter(|e| e.is_string()))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned());
    let redacted = crate::redact::redact_sensitive_text(raw.trim());
    redacted.chars().take(MAX_UPSTREAM_MESSAGE).collect()
}

/// The number in a refusal such as "Too many images: at most 120 per request", "At most 1 image(s)
/// may be provided" or "too many images and documents: 106 + 0 > 100".
fn max_images(message: &str) -> Option<usize> {
    static LIMITS: std::sync::OnceLock<Vec<regex::Regex>> = std::sync::OnceLock::new();
    let limits = LIMITS.get_or_init(|| {
        [
            r"(?:at most|maximum(?: of)?|max|up to|more than|limit of) (\d+) images?\b",
            r"too many images.{0,80}?(?:at most|maximum(?: of| is)?|max(?: is)?|up to|limit(?: of| is)?|>)\W{0,3}(\d+)\b",
        ]
        .iter()
        .map(|pattern| regex::Regex::new(pattern).expect("a valid pattern"))
        .collect()
    });
    let message = message.to_ascii_lowercase();
    let found = limits.iter().find_map(|limit| limit.captures(&message))?;
    found[1].parse().ok().filter(|&limit| limit > 0)
}

/// True when an HTTP 400/422 error body indicates that the *model itself* does not support image
/// inputs (as opposed to per-image payload, MIME-type, or delivery-format errors such as size
/// limits, unsupported image subtypes like `image/tiff`, invalid base64, or "send base64 instead").
pub(super) fn image_input_unsupported_body(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    const PER_IMAGE_PAYLOAD_ERRORS: &[&str] = &[
        "exceeds",
        "too large",
        "maximum size",
        "max size",
        "file size",
        "image size",
        "image dimensions",
        "too many images",
        "corrupt",
        "invalid base64",
        "malformed image",
        "failed to decode image",
        "could not decode image",
        "unsupported image format",
        "invalid image format",
        "image url could not be fetched",
        "send base64",
        "use base64",
        "base64 instead",
        "base64 data",
        "only supports base64",
        "allowed: image/",
        "supported formats",
        "supported image formats",
    ];
    if PER_IMAGE_PAYLOAD_ERRORS.iter().any(|p| lower.contains(p)) {
        return false;
    }
    // Generic phrases like "does not support image" must not match delivery/format/MIME errors
    // such as "does not support image URLs" or "unsupported content type: image/tiff".
    const NON_MODALITY_SUFFIXES: &[&str] = &[
        " url",
        " urls",
        " link",
        " links",
        " format",
        " formats",
        " type",
        " types",
        " subtype",
        " mime",
        " size",
        " dimension",
        " dimensions",
        " resolution",
        " base64",
        " data uri",
        " data url",
        " encoding",
        "/",
    ];
    let matches_with_modality_check = |prefix: &str| {
        lower.match_indices(prefix).any(|(pos, _)| {
            let after = &lower[pos + prefix.len()..];
            !NON_MODALITY_SUFFIXES
                .iter()
                .any(|suf| after.starts_with(suf))
        })
    };
    const IMAGE_VERB_PATTERNS: &[&str] = &[
        "does not support image",
        "doesn't support image",
        "do not support image",
        "not support image",
        "does not accept image",
        "cannot accept image",
        "unsupported content type: image",
        "unsupported content type 'image",
        "unsupported content type \"image",
        "unknown content type: image",
    ];
    if IMAGE_VERB_PATTERNS
        .iter()
        .any(|p| matches_with_modality_check(p))
    {
        return true;
    }
    const UNSUPPORTED_MODALITY_PATTERNS: &[&str] = &[
        "does not support vision",
        "doesn't support vision",
        "not support vision",
        "vision is not supported",
        "does not support multimodal",
        "doesn't support multimodal",
        "not a multimodal",
        "non-multimodal",
        "multimodal input is not supported",
        "multimodal is not supported",
        "image_url is not supported",
        "images are not supported",
        "image input is not supported",
        "image inputs are not supported",
        "image content is not supported",
        "unknown variant `image_url`",
        "unknown variant \"image_url\"",
        "invalid type: 'image_url'",
        "invalid type: \"image_url\"",
        "input_image is not supported",
        "only supports text",
        "text-only model",
        "text only model",
    ];
    UNSUPPORTED_MODALITY_PATTERNS
        .iter()
        .any(|p| lower.contains(p))
}

impl ProviderError {
    /// `Some` when the request was refused because it has too many images, with the number that the
    /// provider takes if it names one.
    pub(crate) fn too_many_images(&self) -> Option<Option<usize>> {
        let (Self::HttpStatus(400 | 413 | 422, message)
        | Self::Upstream {
            rejected: true,
            message,
            ..
        }) = self
        else {
            return None;
        };
        let limit = max_images(message);
        let named = message.to_ascii_lowercase().contains("too many images");
        (named || limit.is_some()).then_some(limit)
    }

    /// The error an event or a response body carries in `error`, if it carries one.
    pub(super) fn from_payload(payload: &serde_json::Value) -> Option<Self> {
        use serde_json::Value;
        let error = payload.get("error")?;
        match error {
            Value::String(text) if !text.is_empty() => Some(Self::upstream(error)),
            Value::Object(fields) if !fields.is_empty() => Some(Self::upstream(error)),
            _ => None,
        }
    }

    /// `error` is the error object itself, or its text.
    pub(super) fn upstream(error: &serde_json::Value) -> Self {
        use serde_json::Value;
        let body = serde_json::json!({"error": error}).to_string();
        if let Some(overflow) = openai::context_overflow(body.as_bytes()) {
            return overflow;
        }
        let text = error
            .as_str()
            .or_else(|| error.get("message").and_then(Value::as_str))
            .map(str::trim)
            .filter(|text| !text.is_empty());
        let field = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or("");
        let status = ["code", "status"]
            .iter()
            .find_map(|key| match error.get(*key) {
                Some(Value::Number(code)) => code.as_u64(),
                Some(Value::String(code)) => code.parse().ok(),
                _ => None,
            });
        let labels = format!("{} {}", field("type"), field("code")).to_ascii_lowercase();
        let labelled = |names: &[&str]| names.iter().any(|name| labels.contains(name));
        let rejected = match status {
            Some(code) => matches!(code, 400 | 413 | 422),
            None => labelled(&["invalid_request"]) && !labelled(&["quota", "rate_limit"]),
        };
        let fallback = !rejected
            && (status.is_some_and(|code| matches!(code, 401..=404 | 429 | 500..=599))
                || labelled(&[
                    "api_error",
                    "overloaded",
                    "quota",
                    "rate_limit",
                    "server_error",
                    "upstream_error",
                ]));
        // Masked before it is cut: a key cut in half would no longer look like one.
        let message = crate::redact::redact_sensitive_text(match text {
            Some(text) => text,
            None if labels.trim().is_empty() => "unspecified error",
            None => labels.trim(),
        });
        let message: String = message.chars().take(MAX_UPSTREAM_MESSAGE).collect();
        if rejected && image_input_unsupported_body(body.as_bytes()) {
            return Self::ImageInputUnsupported { message };
        }
        Self::Upstream {
            message,
            fallback,
            rejected,
        }
    }

    pub(crate) fn allows_fallback(&self) -> bool {
        if self.is_interrupted() {
            return true;
        }
        match self {
            Self::Http(error) => {
                error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
            }
            Self::HttpStatus(status, _) => matches!(status, 401..=404 | 429 | 500..=599),
            Self::Upstream { fallback, .. } => *fallback,
            _ => false,
        }
    }

    /// The connection broke while the answer was arriving: the same request may well succeed.
    /// Silence until the time limit is not meant, asking again would only double the wait.
    pub(crate) fn is_interrupted(&self) -> bool {
        match self {
            Self::Http(error) => !error.is_timeout() && (error.is_body() || error.is_decode()),
            Self::IncompleteStream | Self::InvalidSse(SseError::IncompleteEvent) => true,
            _ => false,
        }
    }

    /// Concise, redacted explanation suitable for fallback notices (upstream `#156848`).
    pub fn short_reason(&self) -> String {
        match self {
            Self::Http(error) if error.is_timeout() => "request timed out".to_owned(),
            Self::Http(error) if error.is_connect() => "connection failed".to_owned(),
            Self::Http(_) => "network error".to_owned(),
            Self::HttpStatus(status, message) if message.is_empty() => format!("HTTP {status}"),
            Self::HttpStatus(status, message) => {
                format!("HTTP {status}: {}", shorten_first_line(message))
            }
            Self::InvalidSse(SseError::EventTooLarge) => "SSE event exceeded size limit".to_owned(),
            Self::IncompleteStream | Self::InvalidSse(_) => "stream interrupted".to_owned(),
            Self::ContextOverflow {
                max_messages: Some(limit),
            } => format!("more than {limit} messages"),
            Self::ContextOverflow { .. } => "context window exceeded".to_owned(),
            Self::ImageInputUnsupported { .. } => "model does not support image inputs".to_owned(),
            Self::Upstream { message, .. } => {
                let shortened = shorten_first_line(message);
                if shortened.is_empty() {
                    "upstream error".to_owned()
                } else {
                    shortened
                }
            }
            Self::InvalidEvent => "invalid provider event".to_owned(),
            Self::InvalidRequest => "invalid request".to_owned(),
        }
    }
}

#[derive(Debug, Default)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

/// What a provider says a request cost, when it says.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    /// All tokens of the request, also those read from the cache.
    pub input_tokens: u64,
    pub output_tokens: u64,
    /// How many of `input_tokens` the provider read from its cache.
    pub cached_tokens: u64,
}

impl Usage {
    /// From the `usage` of a chat completion. DeepSeek names the cached tokens in its own way.
    pub(super) fn of_chat(usage: &serde_json::Value) -> Self {
        let count = |path: &str| usage.pointer(path).and_then(serde_json::Value::as_u64);
        let input_tokens = count("/prompt_tokens").unwrap_or(0);
        Self {
            input_tokens,
            output_tokens: count("/completion_tokens").unwrap_or(0),
            cached_tokens: count("/prompt_tokens_details/cached_tokens")
                .or_else(|| count("/prompt_cache_hit_tokens"))
                .unwrap_or(0)
                .min(input_tokens),
        }
    }
}

#[derive(Debug, Default)]
pub struct Completion {
    pub usage: Option<Usage>,
    pub content: String,
    pub finish_reason: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    /// The message field in which the model's reasoning came, when the same field takes it back.
    pub reasoning_field: Option<&'static str>,
    /// Signed or encrypted reasoning, to be sent back unchanged.
    pub(crate) reasoning_blocks: crate::reasoning_blocks::Blocks,
}

pub use anthropic::AnthropicProvider;
pub use bedrock::BedrockProvider;
pub use openai::OpenAiProvider;
pub use responses::ResponsesProvider;

/// A configured model API backend. Requests use OpenAI chat format for every variant.
#[derive(Clone)]
pub enum Provider {
    OpenAi(OpenAiProvider),
    Anthropic(AnthropicProvider),
    Responses(ResponsesProvider),
    Bedrock(BedrockProvider),
}

/// What the configured endpoint adds to every request: body fields and headers. Header values
/// may carry credentials, so they are never logged or journaled.
#[derive(Clone, Default, serde::Deserialize, serde::Serialize)]
pub struct Extras {
    #[serde(default)]
    pub body: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
}

impl Extras {
    /// Merge the body fields into `request` (nested objects merge, other values replace).
    pub(crate) fn merge_body(&self, request: &mut serde_json::Map<String, serde_json::Value>) {
        merge(request, &self.body);
    }

    pub(crate) fn apply_headers(
        &self,
        mut builder: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        for (name, value) in &self.headers {
            builder = builder.header(name, value);
        }
        builder
    }
}

/// Merge `extra` into `target`: nested objects merge, any other value replaces.
pub fn merge_body_maps(
    target: &mut serde_json::Map<String, serde_json::Value>,
    extra: &serde_json::Map<String, serde_json::Value>,
) {
    merge(target, extra);
}

pub(crate) fn merge(
    target: &mut serde_json::Map<String, serde_json::Value>,
    extra: &serde_json::Map<String, serde_json::Value>,
) {
    use serde_json::Value;
    for (key, value) in extra {
        match (target.get_mut(key), value) {
            (Some(Value::Object(existing)), Value::Object(more)) => merge(existing, more),
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum StreamDelta<'a> {
    Text(&'a str),
    Reasoning(&'a str),
    /// Progress while the model is actively streaming a tool call's arguments.
    ToolCallProgress {
        name: &'a str,
        args_bytes: usize,
    },
}

impl Provider {
    pub(crate) fn endpoint_key(&self) -> &str {
        match self {
            Self::OpenAi(provider) => provider.endpoint(),
            Self::Anthropic(provider) => provider.endpoint(),
            Self::Responses(provider) => provider.endpoint(),
            Self::Bedrock(provider) => provider.endpoint_key(),
        }
    }

    pub async fn complete<F>(
        &self,
        request: &serde_json::Value,
        mut on_text: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(&str),
    {
        self.complete_stream(request, |delta| {
            if let StreamDelta::Text(text) = delta {
                on_text(text);
            }
        })
        .await
    }

    pub async fn complete_stream<F>(
        &self,
        request: &serde_json::Value,
        mut on_delta: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(StreamDelta<'_>),
    {
        match self {
            Self::OpenAi(provider) => provider.complete_stream(request, on_delta).await,
            Self::Anthropic(provider) => provider.complete_stream(request, on_delta).await,
            Self::Responses(provider) => provider.complete_stream(request, on_delta).await,
            Self::Bedrock(provider) => {
                provider
                    .complete(request, |text| on_delta(StreamDelta::Text(text)))
                    .await
            }
        }
    }
}

impl Provider {
    /// Like `complete`, for side requests that must not carry the conversation's `extra_body`.
    pub async fn complete_plain<F>(
        &self,
        request: &serde_json::Value,
        on_text: F,
    ) -> Result<Completion, ProviderError>
    where
        F: FnMut(&str),
    {
        match self {
            Self::OpenAi(provider) => provider.complete_plain(request, on_text).await,
            Self::Anthropic(provider) => provider.complete_plain(request, on_text).await,
            Self::Responses(provider) => provider.complete_plain(request, on_text).await,
            Self::Bedrock(provider) => provider.complete_plain(request, on_text).await,
        }
    }
}

impl From<OpenAiProvider> for Provider {
    fn from(provider: OpenAiProvider) -> Self {
        Self::OpenAi(provider)
    }
}

impl From<AnthropicProvider> for Provider {
    fn from(provider: AnthropicProvider) -> Self {
        Self::Anthropic(provider)
    }
}

impl From<ResponsesProvider> for Provider {
    fn from(provider: ResponsesProvider) -> Self {
        Self::Responses(provider)
    }
}

impl From<BedrockProvider> for Provider {
    fn from(provider: BedrockProvider) -> Self {
        Self::Bedrock(provider)
    }
}

#[cfg(test)]
mod upstream_tests {
    use super::ProviderError;
    use serde_json::json;

    #[test]
    fn recognises_refusals_of_too_many_images() {
        let limit = |message: &str| {
            let body = serde_json::json!({"message": message}).to_string();
            super::status_error(400, body.as_bytes()).too_many_images()
        };
        for (message, most) in [
            (
                "Provider returned error: Too many images: at most 120 per request.",
                120,
            ),
            ("At most 1 image(s) may be provided in one prompt.", 1),
            (
                "messages: too many images and documents: 106 + 0 > 100",
                100,
            ),
            ("Too many images in request. Max is 50.", 50),
            ("This model takes up to 10 images", 10),
        ] {
            assert_eq!(limit(message), Some(Some(most)), "{message}");
        }
        assert_eq!(limit("Too many images"), Some(None));
        for message in [
            "image exceeds 5 MB maximum",
            "image dimensions exceed 2000 pixels for many-image requests",
            "257 messages > 256 maximum",
            "",
        ] {
            assert_eq!(limit(message), None, "{message}");
        }
    }

    #[test]
    fn error_objects_are_sorted_by_who_is_at_fault() {
        // (error, whether another route may answer, whether the request itself was refused)
        for (error, fallback, rejected) in [
            (
                json!({"type": "upstream_error", "message": "m"}),
                true,
                false,
            ),
            (json!({"code": 402, "message": "m"}), true, false),
            (json!({"code": "429", "message": "m"}), true, false),
            (
                json!({"code": 400, "type": "upstream_error", "message": "m"}),
                false,
                true,
            ),
            (
                json!({"type": "invalid_request_error", "message": "m"}),
                false,
                true,
            ),
            (
                json!({"type": "invalid_request_error", "code": "insufficient_quota"}),
                true,
                false,
            ),
            (
                json!({"type": "overloaded_error", "message": "m"}),
                true,
                false,
            ),
            (json!("plain text"), false, false),
        ] {
            let parsed = ProviderError::from_payload(&json!({"error": error.clone()}));
            let Some(parsed @ ProviderError::Upstream { rejected: got, .. }) = parsed else {
                panic!("{error}: {parsed:?}");
            };
            assert_eq!(
                (parsed.allows_fallback(), got),
                (fallback, rejected),
                "{error}"
            );
        }
        for nothing in [json!(null), json!({}), json!(""), json!(false)] {
            assert!(ProviderError::from_payload(&json!({"error": nothing})).is_none());
        }
        assert!(matches!(
            ProviderError::from_payload(&json!({"error": {"code": "context_length_exceeded"}})),
            Some(ProviderError::ContextOverflow { max_messages: None })
        ));
    }

    #[test]
    fn image_input_unsupported_classifier_ignores_mime_and_delivery_errors() {
        use super::image_input_unsupported_body;
        for msg in [
            "Unsupported content type: image/tiff. Allowed: image/png, image/jpeg",
            "This model does not support image URLs. Send base64 data instead.",
            "image exceeds 5 MB maximum",
            "invalid image format: webp",
            "failed to decode image bytes",
            "",
        ] {
            assert!(
                !image_input_unsupported_body(msg.as_bytes()),
                "must NOT classify as unsupported modality: {msg}"
            );
        }
        for msg in [
            "This model does not support image inputs",
            "This model does not support image_url inputs",
            "Images are not supported by this model",
            "Provider does not support vision",
            "text-only model cannot process multimodal input",
        ] {
            assert!(
                image_input_unsupported_body(msg.as_bytes()),
                "MUST classify as unsupported modality: {msg}"
            );
        }
    }
}
