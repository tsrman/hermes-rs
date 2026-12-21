//! Pasted image persistence and `data:image/...;base64,...` extraction for CLI/TUI.
//!
//! Supports both:
//! - Direct local clipboard images (Wayland, X11, macOS, Windows, WSL)
//! - Base64 `data:image/...;base64,...` URIs pasted over SSH (e.g. from a Windows Terminal helper)

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_runtime::mcp_media::{bmp_to_png, decode_base64_lenient_bytes, detect_image_format};

use crate::ui::clipboard::ClipboardImage;

pub const MAX_PASTED_IMAGE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_PASTED_IMAGES_PER_MESSAGE: usize = 10;
const MAX_DATA_URI_BASE64_CHARS: usize = MAX_PASTED_IMAGE_BYTES * 4 / 3 + 1024;
const ATTACHMENTS_DIR: &str = ".hermes-attachments";

static PASTE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PastedImage {
    pub path: PathBuf,
    pub display_name: String,
    pub mime_type: &'static str,
    pub size_bytes: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DataImageExtraction {
    pub remaining_text: String,
    pub images: Vec<PastedImage>,
    pub warnings: Vec<String>,
}

pub fn format_human_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

/// Validate and persist raw clipboard image bytes under `<profile>/cache/scratch/` (or
/// `<root>/.hermes-attachments/` when no profile directory is active).
pub fn persist_image_bytes(
    img: &ClipboardImage,
    home: Option<&Path>,
    root: &Path,
) -> Result<PastedImage, String> {
    persist_raw_bytes(&img.bytes, home, root)
}

fn persist_raw_bytes(
    bytes: &[u8],
    home: Option<&Path>,
    root: &Path,
) -> Result<PastedImage, String> {
    if bytes.is_empty() {
        return Err("Pasted image is empty.".into());
    }
    if bytes.len() > MAX_PASTED_IMAGE_BYTES {
        return Err(format!(
            "Pasted image exceeds {} MiB limit ({}).",
            MAX_PASTED_IMAGE_BYTES / (1024 * 1024),
            format_human_size(bytes.len())
        ));
    }
    let (ext, mime_type) = detect_image_format(bytes)
        .ok_or_else(|| "Unsupported or invalid image data.".to_owned())?;

    let dir = match home.and_then(hermes_runtime::scratch::directory) {
        Some(scratch) => scratch,
        None => {
            let fallback = root.join(ATTACHMENTS_DIR);
            std::fs::create_dir_all(&fallback)
                .map_err(|e| format!("Cannot create {ATTACHMENTS_DIR} directory: {e}"))?;
            fallback
        }
    };

    let epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = PASTE_SEQ.fetch_add(1, Ordering::Relaxed);
    let display_name = format!("paste_{epoch_ms}_{seq}.{ext}");
    let path = dir.join(&display_name);

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("Failed saving pasted image: {e}"))?;
        file.write_all(bytes)
            .map_err(|e| format!("Failed writing pasted image: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, bytes).map_err(|e| format!("Failed writing pasted image: {e}"))?;
    }

    Ok(PastedImage {
        path,
        display_name,
        mime_type,
        size_bytes: bytes.len(),
    })
}

fn find_ascii_ci(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || from + n.len() > h.len() {
        return None;
    }
    for i in from..=h.len() - n.len() {
        if h[i..i + n.len()].eq_ignore_ascii_case(n) {
            return Some(i);
        }
    }
    None
}

fn is_b64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn is_supported_subtype(subtype: &str) -> bool {
    matches!(
        subtype.to_ascii_lowercase().as_str(),
        "png" | "jpeg" | "jpg" | "webp" | "gif" | "bmp" | "x-ms-bmp"
    )
}

fn unwrap_matching_delimiters(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 {
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"')
            || (first == b'\'' && last == b'\'')
            || (first == b'<' && last == b'>')
        {
            return &s[1..s.len() - 1];
        }
    }
    s
}

/// Parse a `data:image/<subtype>;base64,` prefix starting at byte 0 of `s`.
/// Returns `(subtype, payload_start_offset)`.
fn parse_data_image_header(s: &str) -> Option<(&str, usize)> {
    const PREFIX: &str = "data:image/";
    const MARKER: &str = ";base64,";
    if s.len() < PREFIX.len() + MARKER.len()
        || !s.as_bytes()[..PREFIX.len()].eq_ignore_ascii_case(PREFIX.as_bytes())
    {
        return None;
    }
    let after_prefix = &s[PREFIX.len()..];
    // MIME subtype must appear promptly (no whitespace before `;base64,`).
    let scan_limit = after_prefix.len().min(64);
    let head = &after_prefix[..scan_limit];
    let marker_rel = find_ascii_ci(head, MARKER, 0)?;
    let subtype_raw = &head[..marker_rel];
    // Allow optional extra parameters before `;base64,`? Split at first `;`.
    let subtype = subtype_raw.split(';').next().unwrap_or("").trim();
    if subtype.is_empty()
        || !subtype
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'+' | b'.'))
    {
        return None;
    }
    Some((subtype, PREFIX.len() + marker_rel + MARKER.len()))
}

fn decode_and_persist_payload(
    subtype: &str,
    raw_payload: &str,
    home: Option<&Path>,
    root: &Path,
) -> Result<PastedImage, String> {
    let subtype_lower = subtype.to_ascii_lowercase();
    if !is_supported_subtype(&subtype_lower) {
        return Err(format!(
            "Unsupported pasted image type 'image/{subtype_lower}' (supported: png, jpeg, webp, gif, bmp)."
        ));
    }
    let mut compact = String::with_capacity(raw_payload.len().min(MAX_DATA_URI_BASE64_CHARS + 1));
    for b in raw_payload.bytes() {
        if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
            continue;
        }
        if compact.len() >= MAX_DATA_URI_BASE64_CHARS {
            return Err(format!(
                "Pasted image data URI exceeds {} MiB limit.",
                MAX_PASTED_IMAGE_BYTES / (1024 * 1024)
            ));
        }
        compact.push(b as char);
    }
    if compact.is_empty() {
        return Err("Pasted image data URI has an empty payload.".into());
    }
    let decoded = decode_base64_lenient_bytes(&compact)
        .map_err(|e| format!("Invalid base64 image data: {e}"))?;
    if decoded.len() > MAX_PASTED_IMAGE_BYTES {
        return Err(format!(
            "Pasted image exceeds {} MiB limit ({}).",
            MAX_PASTED_IMAGE_BYTES / (1024 * 1024),
            format_human_size(decoded.len())
        ));
    }
    let bytes =
        if matches!(subtype_lower.as_str(), "bmp" | "x-ms-bmp") || decoded.starts_with(b"BM") {
            bmp_to_png(&decoded)?
        } else {
            decoded
        };
    persist_raw_bytes(&bytes, home, root)
}

/// Find the end byte offset of a base64 payload starting at `start` inside `text`.
/// Consumes contiguous base64 characters plus continuation lines that consist solely of base64
/// characters (for 76-col wrapped base64 pasted over SSH) without swallowing prose lines.
fn scan_base64_end(text: &str, start: usize) -> usize {
    let bytes = text.as_bytes();
    let mut end = start;
    while end < bytes.len() && is_b64_byte(bytes[end]) {
        end += 1;
    }
    // Check for line-wrapped continuation lines consisting purely of base64 characters.
    loop {
        let mut nl = end;
        while nl < bytes.len() && matches!(bytes[nl], b' ' | b'\t') {
            nl += 1;
        }
        let line_start = if nl < bytes.len() && bytes[nl] == b'\r' {
            if nl + 1 < bytes.len() && bytes[nl + 1] == b'\n' {
                nl + 2
            } else {
                nl + 1
            }
        } else if nl < bytes.len() && bytes[nl] == b'\n' {
            nl + 1
        } else {
            break;
        };
        let mut line_end = line_start;
        while line_end < bytes.len() && is_b64_byte(bytes[line_end]) {
            line_end += 1;
        }
        if line_end == line_start {
            break;
        }
        let mut after_line = line_end;
        while after_line < bytes.len() && matches!(bytes[after_line], b' ' | b'\t') {
            after_line += 1;
        }
        let line_ends_cleanly = after_line == bytes.len()
            || matches!(bytes[after_line], b'\r' | b'\n' | b'"' | b'\'' | b'>');
        // A continuation line of wrapped base64 must end cleanly at EOL/EOF/closing delimiter.
        // Also guard against a single short prose word on the next line after `=` padding.
        let prev_chunk_padded = end > start && bytes[end - 1] == b'=';
        if !line_ends_cleanly || prev_chunk_padded {
            break;
        }
        end = line_end;
    }
    end
}

fn is_preceded_by_css_url(input: &str, token_start: usize) -> bool {
    let mut end = token_start;
    let bytes = input.as_bytes();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    end >= 4 && bytes[end - 4..end].eq_ignore_ascii_case(b"url(")
}

/// Extract a single standalone `data:image/...;base64,...` URI (optionally wrapped in matching
/// quotes or `<...>` and line-wrapped). Any mixed prose, CSS, or code is returned verbatim
/// without creating files or reformatting whitespace.
pub fn extract_standalone_data_image(
    input: &str,
    home: Option<&Path>,
    root: &Path,
) -> DataImageExtraction {
    let trimmed = input.trim();
    let unwrapped = unwrap_matching_delimiters(trimmed);
    if let Some((subtype, payload_start)) = parse_data_image_header(unwrapped) {
        let payload = &unwrapped[payload_start..];
        let looks_like_whole_uri = payload
            .bytes()
            .all(|b| is_b64_byte(b) || matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        if looks_like_whole_uri {
            return match decode_and_persist_payload(subtype, payload, home, root) {
                Ok(img) => DataImageExtraction {
                    remaining_text: String::new(),
                    images: vec![img],
                    warnings: Vec::new(),
                },
                Err(err) => DataImageExtraction {
                    remaining_text: input.to_owned(),
                    images: Vec::new(),
                    warnings: vec![err],
                },
            };
        }
    }
    DataImageExtraction {
        remaining_text: input.to_owned(),
        images: Vec::new(),
        warnings: Vec::new(),
    }
}

/// Extract and persist one or more `data:image/...;base64,...` URIs from interactively pasted
/// text (TUI/inline REPL). Preserves CSS `url(...)` snippets, unsupported/invalid inline URIs,
/// and all indentation / blank lines outside the spliced URI token itself.
pub fn extract_and_persist_data_images(
    input: &str,
    home: Option<&Path>,
    root: &Path,
) -> DataImageExtraction {
    if find_ascii_ci(input, "data:image/", 0).is_none() {
        return DataImageExtraction {
            remaining_text: input.to_owned(),
            images: Vec::new(),
            warnings: Vec::new(),
        };
    }

    // 1. Fast path: whole input is a single data URI (optionally wrapped in quotes or `<...>` and
    //    possibly line-wrapped with `\r\n` / `\n` / spaces).
    let trimmed = input.trim();
    let unwrapped = unwrap_matching_delimiters(trimmed);
    if let Some((subtype, payload_start)) = parse_data_image_header(unwrapped) {
        let payload = &unwrapped[payload_start..];
        let looks_like_whole_uri = payload
            .bytes()
            .all(|b| is_b64_byte(b) || matches!(b, b' ' | b'\t' | b'\r' | b'\n'));
        if looks_like_whole_uri {
            return match decode_and_persist_payload(subtype, payload, home, root) {
                Ok(img) => DataImageExtraction {
                    remaining_text: String::new(),
                    images: vec![img],
                    warnings: Vec::new(),
                },
                Err(err) => DataImageExtraction {
                    remaining_text: String::new(),
                    images: Vec::new(),
                    warnings: vec![err],
                },
            };
        }
    }

    // 2. General path: splice out valid inline/mixed `data:image/...;base64,...` tokens while
    //    leaving CSS `url(...)`, invalid/unsupported URIs, and surrounding formatting untouched.
    let mut remaining = String::with_capacity(input.len());
    let mut images = Vec::new();
    let mut warnings = Vec::new();
    let mut cursor = 0usize;

    while let Some(found) = find_ascii_ci(input, "data:image/", cursor) {
        let Some((subtype, payload_rel)) = parse_data_image_header(&input[found..]) else {
            remaining.push_str(&input[cursor..found + "data:image/".len()]);
            cursor = found + "data:image/".len();
            continue;
        };
        let payload_start = found + payload_rel;
        let payload_end = scan_base64_end(input, payload_start);

        // Strip matching surrounding quote / angle-bracket delimiter if present.
        let mut token_start = found;
        let mut token_end = payload_end;
        if found > cursor && token_end < input.len() {
            let open = input.as_bytes()[found - 1];
            let close = input.as_bytes()[token_end];
            if (open == b'"' && close == b'"')
                || (open == b'\'' && close == b'\'')
                || (open == b'<' && close == b'>')
            {
                token_start = found - 1;
                token_end += 1;
            }
        }

        // Leave CSS `url(data:image/...)` literals completely untouched.
        if is_preceded_by_css_url(input, token_start) {
            remaining.push_str(&input[cursor..token_end]);
            cursor = token_end;
            continue;
        }

        // Enforce per-message image count cap; leave remaining text verbatim.
        if images.len() >= MAX_PASTED_IMAGES_PER_MESSAGE {
            warnings.push(format!(
                "Reached limit of {MAX_PASTED_IMAGES_PER_MESSAGE} pasted images per message; remaining data URIs left as text."
            ));
            remaining.push_str(&input[cursor..]);
            cursor = input.len();
            break;
        }

        let payload = &input[payload_start..payload_end];
        match decode_and_persist_payload(subtype, payload, home, root) {
            Ok(img) => {
                images.push(img);
                remaining.push_str(&input[cursor..token_start]);
                let after = &input[token_end..];
                let at_line_start = remaining.is_empty() || remaining.ends_with('\n');
                let at_line_end =
                    after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n");
                if at_line_start && at_line_end {
                    if after.starts_with("\r\n") {
                        cursor = token_end + 2;
                    } else if after.starts_with('\n') {
                        cursor = token_end + 1;
                    } else {
                        if remaining.ends_with("\r\n") {
                            remaining.truncate(remaining.len() - 2);
                        } else if remaining.ends_with('\n') {
                            remaining.pop();
                        }
                        cursor = token_end;
                    }
                } else if (remaining.is_empty() || remaining.ends_with(' '))
                    && after.starts_with(' ')
                {
                    cursor = token_end + 1;
                } else if remaining.ends_with(' ')
                    && (after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n"))
                {
                    remaining.pop();
                    cursor = token_end;
                } else {
                    cursor = token_end;
                }
            }
            Err(err) => {
                // Keep unsupported/invalid inline URIs verbatim in the user's message.
                warnings.push(err);
                remaining.push_str(&input[cursor..token_end]);
                cursor = token_end;
            }
        }
    }
    remaining.push_str(&input[cursor..]);

    DataImageExtraction {
        remaining_text: remaining,
        images,
        warnings,
    }
}

/// Format a user prompt with persisted pasted image attachments for the model turn.
pub fn format_prompt_with_pasted_images(user_text: &str, images: &[PastedImage]) -> String {
    if images.is_empty() {
        return user_text.to_owned();
    }
    let body = if user_text.trim().is_empty() {
        "Inspect the attached image(s)."
    } else {
        user_text.trim()
    };
    let mut notes = Vec::with_capacity(images.len());
    for img in images {
        notes.push(format!(
            "- `{}` ({}, {})",
            img.path.display(),
            format_human_size(img.size_bytes),
            img.mime_type
        ));
    }
    format!(
        "{body}\n\nAttached pasted image(s) (inspect with read_file or vision_analyze):\n{}",
        notes.join("\n")
    )
}

/// Short, history-safe summary of a submitted prompt (never stores raw base64 data URIs).
pub fn format_history_summary(user_text: &str, images: &[PastedImage]) -> String {
    let trimmed = user_text.trim();
    if images.is_empty() {
        return trimmed.to_owned();
    }
    if trimmed.is_empty() {
        if images.len() == 1 {
            format!("[image: {}]", images[0].display_name)
        } else {
            format!("[{} pasted images]", images.len())
        }
    } else if images.len() == 1 {
        format!("{trimmed} [+1 image]")
    } else {
        format!("{trimmed} [+{} images]", images.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_png() -> Vec<u8> {
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        dib.extend_from_slice(&[0, 0, 255, 0]);
        hermes_runtime::mcp_media::dib_to_png(&dib).expect("png")
    }

    fn b64_encode(input: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
        for chunk in input.chunks(3) {
            let b0 = chunk[0] as u32;
            let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
            let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
            let n = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
            out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((n >> 6) & 0x3f) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(n & 0x3f) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    fn wrap_76(s: &str, sep: &str) -> String {
        s.as_bytes()
            .chunks(76)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect::<Vec<_>>()
            .join(sep)
    }

    struct TestDir(PathBuf);
    impl TestDir {
        fn new(tag: &str) -> Self {
            static N: AtomicU64 = AtomicU64::new(1);
            let dir = std::env::temp_dir().join(format!(
                "hsr-pasted-media-{tag}-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn extracts_whole_wrapped_quoted_png_data_uri_to_profile_scratch() {
        let profile = TestDir::new("whole-prof");
        let root = TestDir::new("whole-root");
        let png = sample_png();
        let b64 = wrap_76(&b64_encode(&png), "\r\n");
        let pasted = format!("\"data:image/png;base64,{b64}\"");

        let ext = extract_and_persist_data_images(&pasted, Some(profile.path()), root.path());
        assert!(ext.warnings.is_empty(), "{:?}", ext.warnings);
        assert!(ext.remaining_text.is_empty(), "{:?}", ext.remaining_text);
        assert_eq!(ext.images.len(), 1);
        assert!(ext.images[0]
            .path
            .starts_with(profile.path().join("cache").join("scratch")));
        assert_eq!(ext.images[0].mime_type, "image/png");
        assert_eq!(std::fs::read(&ext.images[0].path).unwrap(), png);
    }

    #[test]
    fn extracts_inline_data_uri_and_preserves_surrounding_text() {
        let profile = TestDir::new("inline-prof");
        let root = TestDir::new("inline-root");
        let png = sample_png();
        let b64 = b64_encode(&png);
        let pasted = format!("Что на ошибке? data:image/png;base64,{b64} ответь кратко");

        let ext = extract_and_persist_data_images(&pasted, Some(profile.path()), root.path());
        assert!(ext.warnings.is_empty(), "{:?}", ext.warnings);
        assert_eq!(ext.images.len(), 1);
        assert_eq!(ext.remaining_text, "Что на ошибке? ответь кратко");
    }

    #[test]
    fn stops_multiline_wrapped_base64_before_prose_line() {
        let profile = TestDir::new("wrap-prof");
        let root = TestDir::new("wrap-root");
        let png = sample_png();
        let b64 = wrap_76(&b64_encode(&png), "\n");
        let pasted = format!("Look:\ndata:image/png;base64,{b64}\nDescribe this error please");

        let ext = extract_and_persist_data_images(&pasted, Some(profile.path()), root.path());
        assert!(ext.warnings.is_empty(), "{:?}", ext.warnings);
        assert_eq!(ext.images.len(), 1);
        assert_eq!(ext.remaining_text, "Look:\nDescribe this error please");
    }

    #[test]
    fn rejects_svg_and_invalid_payloads_without_writing_files() {
        let profile = TestDir::new("rej-prof");
        let root = TestDir::new("rej-root");

        let svg = format!("data:image/svg+xml;base64,{}", b64_encode(b"<svg/>"));
        let ext_svg = extract_and_persist_data_images(&svg, Some(profile.path()), root.path());
        assert!(ext_svg.images.is_empty());
        assert_eq!(ext_svg.warnings.len(), 1);

        let junk = format!("data:image/png;base64,{}", b64_encode(b"not a real png"));
        let ext_junk = extract_and_persist_data_images(&junk, Some(profile.path()), root.path());
        assert!(ext_junk.images.is_empty());
        assert_eq!(ext_junk.warnings.len(), 1);
        assert!(!profile.path().join("cache").join("scratch").exists());
    }

    #[test]
    fn transcodes_bmp_data_uri_and_falls_back_to_workspace_attachments() {
        let root = TestDir::new("bmp-root");
        let mut dib = Vec::new();
        dib.extend_from_slice(&40u32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1i32.to_le_bytes());
        dib.extend_from_slice(&1u16.to_le_bytes());
        dib.extend_from_slice(&24u16.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&0u32.to_le_bytes());
        dib.extend_from_slice(&[0u8; 16]);
        dib.extend_from_slice(&[0, 255, 0, 0]);
        let mut bmp = Vec::with_capacity(14 + dib.len());
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&((14 + dib.len()) as u32).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&dib);

        let pasted = format!("data:image/bmp;base64,{}", b64_encode(&bmp));
        let ext = extract_and_persist_data_images(&pasted, None, root.path());
        assert!(ext.warnings.is_empty(), "{:?}", ext.warnings);
        assert_eq!(ext.images.len(), 1);
        assert_eq!(ext.images[0].mime_type, "image/png");
        assert!(ext.images[0]
            .path
            .starts_with(root.path().join(".hermes-attachments")));
        assert!(std::fs::read(&ext.images[0].path)
            .unwrap()
            .starts_with(b"\x89PNG\r\n\x1a\n"));
    }

    #[test]
    fn preserves_css_svg_and_python_indentation_untouched() {
        let profile = TestDir::new("css-prof");
        let root = TestDir::new("css-root");
        let png_b64 = b64_encode(&sample_png());
        let svg_b64 = b64_encode(b"<svg/>");
        let css_repro = format!(
            "Why is this CSS broken?\n.logo {{\n  background: url(data:image/png;base64,{png_b64});\n}}\n.icon {{\n  background: url(\"data:image/svg+xml;base64,{svg_b64}\");\n}}\n\ndef f():\n    return 1\n"
        );

        let standalone =
            extract_standalone_data_image(&css_repro, Some(profile.path()), root.path());
        assert_eq!(standalone.remaining_text, css_repro);
        assert!(standalone.images.is_empty());
        assert!(standalone.warnings.is_empty());

        let interactive =
            extract_and_persist_data_images(&css_repro, Some(profile.path()), root.path());
        assert_eq!(interactive.remaining_text, css_repro);
        assert!(interactive.images.is_empty());
        assert!(interactive.warnings.is_empty());

        // Unsupported inline SVG URI stays verbatim with a warning.
        let inline_svg = format!("check data:image/svg+xml;base64,{svg_b64} ok");
        let ext_svg =
            extract_and_persist_data_images(&inline_svg, Some(profile.path()), root.path());
        assert_eq!(ext_svg.remaining_text, inline_svg);
        assert!(ext_svg.images.is_empty());
        assert_eq!(ext_svg.warnings.len(), 1);

        // Valid inline PNG preserves surrounding Python indentation verbatim.
        let mixed_code =
            format!("Look:\n    return 1\ndata:image/png;base64,{png_b64}\n    return 2");
        let ext_code =
            extract_and_persist_data_images(&mixed_code, Some(profile.path()), root.path());
        assert!(ext_code.warnings.is_empty(), "{:?}", ext_code.warnings);
        assert_eq!(ext_code.images.len(), 1);
        assert_eq!(ext_code.remaining_text, "Look:\n    return 1\n    return 2");
    }

    #[test]
    fn enforces_max_pasted_images_per_message() {
        let profile = TestDir::new("cap-prof");
        let root = TestDir::new("cap-root");
        let uri = format!("data:image/png;base64,{}", b64_encode(&sample_png()));
        let input = std::iter::repeat_n(uri.as_str(), 12)
            .collect::<Vec<_>>()
            .join("\n");

        let ext = extract_and_persist_data_images(&input, Some(profile.path()), root.path());
        assert_eq!(ext.images.len(), MAX_PASTED_IMAGES_PER_MESSAGE);
        assert_eq!(ext.warnings.len(), 1);
        assert!(ext.remaining_text.contains("data:image/png;base64,"));
        assert_eq!(
            ext.remaining_text.matches("data:image/png;base64,").count(),
            2
        );
    }
}
