//! Incremental decoding of the data fields in a server-sent event stream.

/// Default maximum length (in bytes) of a single SSE line.
/// Sized to accommodate large JSON-RPC MCP payloads (including base64 images) while bounding memory.
pub const DEFAULT_MAX_LINE_BYTES: usize = 32 * 1024 * 1024;

/// Default maximum accumulated `data` payload size (in bytes) for a single SSE event.
pub const DEFAULT_MAX_EVENT_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum SseError {
    InvalidUtf8,
    IncompleteEvent,
    EventTooLarge,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

pub struct SseDecoder {
    line: Vec<u8>,
    data: String,
    has_data: bool,
    pending_event: Option<String>,
    skip_lf: bool,
    seen_first_line: bool,
    max_line_bytes: usize,
    max_event_bytes: usize,
    /// The `id` field of the event being read; it takes effect when the event ends.
    pending_id: Option<String>,
    pending_retry: Option<u64>,
    last_event_id: Option<String>,
    retry_ms: Option<u64>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::with_limits(DEFAULT_MAX_LINE_BYTES, DEFAULT_MAX_EVENT_BYTES)
    }
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(max_line_bytes: usize, max_event_bytes: usize) -> Self {
        Self {
            line: Vec::new(),
            data: String::new(),
            has_data: false,
            pending_event: None,
            skip_lf: false,
            seen_first_line: false,
            max_line_bytes,
            max_event_bytes,
            pending_id: None,
            pending_retry: None,
            last_event_id: None,
            retry_ms: None,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<String>, SseError> {
        Ok(self
            .push_events(bytes)?
            .into_iter()
            .map(|ev| ev.data)
            .collect())
    }

    pub fn push_events(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, SseError> {
        let mut events = Vec::new();
        for &byte in bytes {
            if self.skip_lf {
                self.skip_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }
            match byte {
                b'\r' => {
                    self.consume_line(&mut events)?;
                    self.skip_lf = true;
                }
                b'\n' => self.consume_line(&mut events)?,
                _ => {
                    if self.line.len() >= self.max_line_bytes {
                        return Err(SseError::EventTooLarge);
                    }
                    self.line.push(byte);
                }
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<String>, SseError> {
        if !self.line.is_empty() || self.has_data {
            return Err(SseError::IncompleteEvent);
        }
        Ok(Vec::new())
    }

    /// The last non-empty `id` of an event that has ended, even one without data (a priming
    /// event). A client that loses the stream resumes after it with `Last-Event-ID`.
    pub fn last_event_id(&self) -> Option<&str> {
        self.last_event_id.as_deref()
    }

    /// The last `retry` field: how long a client should wait before it reconnects.
    pub fn retry_ms(&self) -> Option<u64> {
        self.retry_ms
    }

    fn consume_line(&mut self, events: &mut Vec<SseEvent>) -> Result<(), SseError> {
        let raw_line = std::str::from_utf8(&self.line).map_err(|_| SseError::InvalidUtf8)?;
        let line = if !self.seen_first_line {
            self.seen_first_line = true;
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        if line.is_empty() {
            if let Some(id) = self.pending_id.take().filter(|id| !id.is_empty()) {
                self.last_event_id = Some(id);
            }
            if let Some(retry) = self.pending_retry.take() {
                self.retry_ms = Some(retry);
            }
            let event = self.pending_event.take();
            if self.has_data {
                events.push(SseEvent {
                    event,
                    data: std::mem::take(&mut self.data),
                });
                self.has_data = false;
            }
        } else if !line.starts_with(':') {
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "data" => {
                    let add = value.len() + usize::from(self.has_data);
                    if self.data.len().saturating_add(add) > self.max_event_bytes {
                        return Err(SseError::EventTooLarge);
                    }
                    if self.has_data {
                        self.data.push('\n');
                    } else {
                        self.has_data = true;
                    }
                    self.data.push_str(value);
                }
                "event" => self.pending_event = Some(value.to_owned()),
                "id" if !value.contains('\0') => self.pending_id = Some(value.to_owned()),
                "retry" if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) => {
                    self.pending_retry = value.parse().ok();
                }
                _ => {}
            }
        }
        self.line.clear();
        if self.line.capacity() > 64 * 1024 {
            self.line.shrink_to(64 * 1024);
        }
        Ok(())
    }
}
