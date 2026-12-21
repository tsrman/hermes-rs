//! MCP media/document caching (`MEDIA:` tags and embedded binary resources) and oversized
//! MCP tool-result disk spillover (`<persisted-output>`).
//!
//! Port of `tools/mcp_tool_content.py`, `gateway/platforms/base_image_sniff.py`,
//! `tools/audio_container.py`, and `tools/tool_result_storage.py`, verified against
//! `crates/hermes-runtime/tests/fixtures/mcp_remainder_cases.json`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

use regex::Regex;
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde_json::{Map, Value};

/// Default per-result spillover threshold for MCP tools (`DEFAULT_MCP_RESULT_SIZE_CHARS`).
pub const DEFAULT_MCP_RESULT_SIZE_CHARS: usize = 50_000;
/// Upper cap on `tool_budget.mcp_result_size_chars` (`DEFAULT_RESULT_SIZE_CHARS`).
pub const DEFAULT_RESULT_SIZE_CHARS: usize = 100_000;
/// Default inline preview budget for persisted spillover messages (`DEFAULT_PREVIEW_SIZE_CHARS`).
pub const DEFAULT_PREVIEW_SIZE_CHARS: usize = 1_500;
/// Cap on decoded audio/resource bytes per block (`_MCP_RESOURCE_MAX_BYTES`, 50 MiB).
pub const MCP_RESOURCE_MAX_BYTES: usize = 50 * 1024 * 1024;
/// Pre-decode base64 ceiling (`_MCP_RESOURCE_MAX_B64_CHARS`).
pub const MCP_RESOURCE_MAX_B64_CHARS: usize = MCP_RESOURCE_MAX_BYTES * 4 / 3 + 4;
/// Inbound image cache cap (`DEFAULT_INBOUND_MEDIA_MAX_BYTES`, 128 MiB).
const IMAGE_MAX_BYTES: usize = 128 * 1024 * 1024;
const MAX_RESULT_FILENAME_STEM: usize = 120;

const PERSISTED_OUTPUT_TAG: &str = "<persisted-output>";
const PERSISTED_OUTPUT_CLOSING_TAG: &str = "</persisted-output>";
const ENVELOPE_METADATA_TAG: &str = "<mcp-result-metadata>";
const ENVELOPE_METADATA_CLOSING_TAG: &str = "</mcp-result-metadata>";

static RAND_FALLBACK: AtomicU64 = AtomicU64::new(1);

/// Parse `tool_budget.mcp_result_size_chars` (default 50,000, capped at 100,000).
pub fn parse_mcp_result_size_chars(config: &serde_yaml::Value) -> usize {
    let raw = config
        .get("tool_budget")
        .and_then(|b| b.get("mcp_result_size_chars"));
    let parsed = match raw {
        Some(serde_yaml::Value::Number(n)) => n.as_i64(),
        Some(serde_yaml::Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    parsed
        .filter(|&v| v > 0)
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(DEFAULT_MCP_RESULT_SIZE_CHARS)
        .min(DEFAULT_RESULT_SIZE_CHARS)
}

/// Python-compatible non-strict base64 decoder (`base64.b64decode(data)`):
/// ignores characters outside the base64 alphabet, rejects `len % 4 == 1`.
pub fn decode_base64_lenient(input: &str) -> Result<Vec<u8>, String> {
    let mut vals: Vec<u8> = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => {
                pad += 1;
                continue;
            }
            _ => continue,
        };
        if pad > 0 {
            // Data after padding is ignored in Python's binascii unless it breaks a quantum;
            // reset padding only if non-pad follows? Python's a2b_base64 stops at first valid pad.
            break;
        }
        vals.push(v);
    }
    if vals.len() % 4 == 1 {
        return Err("Invalid base64-encoded string: length mod 4 == 1".into());
    }
    let mut out = Vec::with_capacity(vals.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= vals.len() {
        let n = ((vals[i] as u32) << 18)
            | ((vals[i + 1] as u32) << 12)
            | ((vals[i + 2] as u32) << 6)
            | (vals[i + 3] as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
        i += 4;
    }
    match vals.len() - i {
        0 => {}
        2 => {
            let n = ((vals[i] as u32) << 18) | ((vals[i + 1] as u32) << 12);
            out.push((n >> 16) as u8);
        }
        3 => {
            let n = ((vals[i] as u32) << 18)
                | ((vals[i + 1] as u32) << 12)
                | ((vals[i + 2] as u32) << 6);
            out.push((n >> 16) as u8);
            out.push((n >> 8) as u8);
        }
        _ => unreachable!(),
    }
    Ok(out)
}

/// Base64 decoder that accepts both standard (`+`/`/`) and URL-safe (`-`/`_`) alphabets while
/// ignoring ASCII whitespace, rejecting `len % 4 == 1`.
pub fn decode_base64_lenient_bytes(input: &str) -> Result<Vec<u8>, String> {
    let mut normalized = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b' ' | b'\t' | b'\r' | b'\n' => {}
            b'-' => normalized.push('+'),
            b'_' => normalized.push('/'),
            _ => normalized.push(b as char),
        }
    }
    decode_base64_lenient(&normalized)
}

/// Magic-byte sniffing returning `(extension, mime_type)` for PNG, JPEG, GIF, and WebP images.
pub fn detect_image_format(data: &[u8]) -> Option<(&'static str, &'static str)> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(("png", "image/png"))
    } else if data.starts_with(b"\xff\xd8\xff") {
        Some(("jpg", "image/jpeg"))
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some(("gif", "image/gif"))
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some(("webp", "image/webp"))
    } else {
        None
    }
}

/// Convert a Windows `CF_DIB` / `CF_DIBV5` memory block (BMP without the 14-byte
/// `BITMAPFILEHEADER`) into a standard RGBA PNG image.
///
/// Supports 24-bpp and 32-bpp `BI_RGB` / `BI_BITFIELDS` / `BI_ALPHABITFIELDS` (including V4/V5
/// headers) and normalizes the common Windows GDI quirk where opaque 32-bpp screenshots store
/// `alpha = 0` on every pixel.
pub fn dib_to_png(dib: &[u8]) -> Result<Vec<u8>, String> {
    dib_to_png_with_pixel_offset(dib, None)
}

/// Convert a full BMP file (including its 14-byte `BITMAPFILEHEADER`) into an RGBA PNG image.
pub fn bmp_to_png(bmp: &[u8]) -> Result<Vec<u8>, String> {
    if bmp.len() < 54 || &bmp[..2] != b"BM" {
        return Err("Invalid or truncated BMP header".into());
    }
    let bf_off_bits = u32::from_le_bytes([bmp[10], bmp[11], bmp[12], bmp[13]]) as usize;
    if bf_off_bits < 54 || bf_off_bits > bmp.len() {
        return Err(format!("Invalid BMP pixel offset ({bf_off_bits})"));
    }
    dib_to_png_with_pixel_offset(&bmp[14..], Some(bf_off_bits - 14))
}

fn read_u16_le(bytes: &[u8], off: usize) -> Option<u16> {
    let s = bytes.get(off..off + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn read_u32_le(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn read_i32_le(bytes: &[u8], off: usize) -> Option<i32> {
    let s = bytes.get(off..off + 4)?;
    Some(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn extract_channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let max_val = mask >> shift;
    let val = (pixel & mask) >> shift;
    if max_val == 255 {
        val as u8
    } else {
        ((val as u64 * 255 + (max_val as u64 / 2)) / max_val as u64) as u8
    }
}

fn dib_to_png_with_pixel_offset(
    dib: &[u8],
    explicit_offset: Option<usize>,
) -> Result<Vec<u8>, String> {
    const MAX_DIM: u32 = 16_384;
    const MAX_RGBA_BYTES: usize = 64 * 1024 * 1024;
    const BI_RGB: u32 = 0;
    const BI_BITFIELDS: u32 = 3;
    const BI_ALPHABITFIELDS: u32 = 6;

    if dib.len() < 40 {
        return Err("Clipboard bitmap header is too small".into());
    }
    let header_size = read_u32_le(dib, 0).ok_or("Truncated DIB header")? as usize;
    if header_size < 40 || header_size > dib.len() {
        return Err(format!("Unsupported DIB header size ({header_size})"));
    }
    let raw_w = read_i32_le(dib, 4).ok_or("Truncated DIB width")?;
    let raw_h = read_i32_le(dib, 8).ok_or("Truncated DIB height")?;
    if raw_w <= 0 || raw_h == 0 || raw_h == i32::MIN {
        return Err(format!("Invalid DIB dimensions ({raw_w}x{raw_h})"));
    }
    let width = raw_w as u32;
    let top_down = raw_h < 0;
    let height = raw_h.unsigned_abs();
    if width > MAX_DIM || height > MAX_DIM {
        return Err(format!("DIB dimensions exceed limit ({width}x{height})"));
    }
    let rgba_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or("DIB pixel buffer overflow")?;
    if rgba_len > MAX_RGBA_BYTES {
        return Err(format!("DIB image exceeds 64 MiB limit ({rgba_len} bytes)"));
    }

    let bit_count = read_u16_le(dib, 14).ok_or("Truncated DIB bit count")?;
    let compression = read_u32_le(dib, 16).ok_or("Truncated DIB compression")?;
    let clr_used = read_u32_le(dib, 32).ok_or("Truncated DIB palette count")?;
    if !matches!(bit_count, 24 | 32) {
        return Err(format!("Unsupported DIB bit depth ({bit_count}-bpp)"));
    }
    if !matches!(compression, BI_RGB | BI_BITFIELDS | BI_ALPHABITFIELDS) {
        return Err(format!("Unsupported DIB compression ({compression})"));
    }

    let palette_bytes = (clr_used as usize)
        .checked_mul(4)
        .ok_or("DIB palette overflow")?;
    let extra_masks_bytes = if header_size == 40 {
        match compression {
            BI_BITFIELDS => 12usize,
            BI_ALPHABITFIELDS => 16usize,
            _ => 0usize,
        }
    } else {
        0usize
    };
    let pixel_offset = explicit_offset.unwrap_or_else(|| {
        header_size
            .saturating_add(extra_masks_bytes)
            .saturating_add(palette_bytes)
    });
    if pixel_offset > dib.len() {
        return Err("DIB pixel data offset is past end of buffer".into());
    }

    let (r_mask, g_mask, b_mask, a_mask) =
        if matches!(compression, BI_BITFIELDS | BI_ALPHABITFIELDS) {
            let mask_base = if header_size >= 52 { 40 } else { header_size };
            let rm = read_u32_le(dib, mask_base).ok_or("Truncated DIB red mask")?;
            let gm = read_u32_le(dib, mask_base + 4).ok_or("Truncated DIB green mask")?;
            let bm = read_u32_le(dib, mask_base + 8).ok_or("Truncated DIB blue mask")?;
            let am = if compression == BI_ALPHABITFIELDS || header_size >= 56 {
                read_u32_le(dib, mask_base + 12).unwrap_or(0)
            } else {
                0
            };
            (rm, gm, bm, am)
        } else {
            (0x00FF_0000, 0x0000_FF00, 0x0000_00FF, 0xFF00_0000)
        };

    let bytes_per_pixel = (bit_count / 8) as usize;
    let row_bytes = (width as usize)
        .checked_mul(bytes_per_pixel)
        .ok_or("DIB row overflow")?;
    let stride = row_bytes
        .checked_add(3)
        .map(|v| v & !3)
        .ok_or("DIB stride overflow")?;
    let needed = stride
        .checked_mul(height as usize)
        .ok_or("DIB data size overflow")?;
    let pixels = &dib[pixel_offset..];
    if pixels.len() < needed {
        return Err("DIB pixel buffer is truncated".into());
    }

    let mut rgba = vec![0u8; rgba_len];
    let mut all_zero_alpha = bit_count == 32;
    for y in 0..height as usize {
        let src_y = if top_down { y } else { height as usize - 1 - y };
        let src_row = &pixels[src_y * stride..src_y * stride + row_bytes];
        let dst_row = &mut rgba[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        if bit_count == 24 {
            for x in 0..width as usize {
                let s = x * 3;
                let d = x * 4;
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = 255;
            }
        } else if compression == BI_RGB {
            for x in 0..width as usize {
                let s = x * 4;
                let d = x * 4;
                let a = src_row[s + 3];
                if a != 0 {
                    all_zero_alpha = false;
                }
                dst_row[d] = src_row[s + 2];
                dst_row[d + 1] = src_row[s + 1];
                dst_row[d + 2] = src_row[s];
                dst_row[d + 3] = a;
            }
        } else {
            for x in 0..width as usize {
                let s = x * 4;
                let d = x * 4;
                let px = u32::from_le_bytes([
                    src_row[s],
                    src_row[s + 1],
                    src_row[s + 2],
                    src_row[s + 3],
                ]);
                let a = if a_mask != 0 {
                    extract_channel(px, a_mask)
                } else {
                    255
                };
                if a != 0 {
                    all_zero_alpha = false;
                }
                dst_row[d] = extract_channel(px, r_mask);
                dst_row[d + 1] = extract_channel(px, g_mask);
                dst_row[d + 2] = extract_channel(px, b_mask);
                dst_row[d + 3] = a;
            }
        }
    }
    if all_zero_alpha {
        for px in rgba.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
    }

    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| format!("Failed writing PNG header: {e}"))?;
        writer
            .write_image_data(&rgba)
            .map_err(|e| format!("Failed encoding PNG data: {e}"))?;
    }
    Ok(out)
}

/// Magic-byte sniffing for inbound images (`gateway/platforms/base_image_sniff.py::_looks_like_image`).
pub fn looks_like_image(data: &[u8]) -> bool {
    if data.len() >= 4
        && (data.starts_with(b"\x89PNG\r\n\x1a\n")
            || data.starts_with(b"\xff\xd8\xff")
            || data.starts_with(b"GIF87a")
            || data.starts_with(b"GIF89a")
            || data.starts_with(b"BM")
            || (data.starts_with(b"RIFF") && data.len() >= 12 && &data[8..12] == b"WEBP"))
    {
        return true;
    }
    if data.len() < 16 || &data[4..8] != b"ftyp" {
        return false;
    }
    let box_size = u32::from_be_bytes([data[0], data[1], data[2], data[3]]) as usize;
    if box_size < 16 || data.len() < box_size {
        return false;
    }
    let brand = [
        data[8].to_ascii_lowercase(),
        data[9].to_ascii_lowercase(),
        data[10].to_ascii_lowercase(),
        data[11].to_ascii_lowercase(),
    ];
    matches!(
        &brand,
        b"heic" | b"heix" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"avif" | b"avis"
    )
}

/// Magic-byte audio container sniffer (`tools/audio_container.py::sniff_audio_ext`).
pub fn sniff_audio_ext(data: &[u8], fallback_ext: &str) -> String {
    let fallback = if fallback_ext.starts_with('.') {
        fallback_ext.to_owned()
    } else {
        format!(".{fallback_ext}")
    };
    if data.len() >= 8 && &data[4..8] == b"ftyp" {
        return ".m4a".to_owned();
    }
    if data.starts_with(b"OggS") {
        return ".ogg".to_owned();
    }
    if data.starts_with(b"fLaC") {
        return ".flac".to_owned();
    }
    if data.starts_with(b"ID3") {
        return ".mp3".to_owned();
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WAVE" {
        return ".wav".to_owned();
    }
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xE0) == 0xE0 {
        return if (data[1] & 0xF6) == 0xF0 {
            ".aac".to_owned()
        } else {
            ".mp3".to_owned()
        };
    }
    if data.starts_with(b"\x1a\x45\xdf\xa3") {
        return ".webm".to_owned();
    }
    fallback
}

fn base_mime(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn image_ext_for_mime(mime: &str) -> &'static str {
    match base_mime(mime).as_str() {
        "image/jpeg" | "image/jpg" => ".jpg",
        "image/png" => ".png",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" | "image/x-ms-bmp" => ".bmp",
        "image/svg+xml" => ".svg",
        "image/tiff" => ".tiff",
        "image/avif" => ".avif",
        "image/heic" => ".heic",
        _ => ".png",
    }
}

fn audio_ext_for_mime(mime: &str) -> &'static str {
    match base_mime(mime).as_str() {
        "audio/wav" | "audio/x-wav" | "audio/wave" => ".wav",
        "audio/mpeg" | "audio/mp3" => ".mp3",
        "audio/ogg" => ".ogg",
        "audio/flac" | "audio/x-flac" => ".flac",
        "audio/aac" => ".aac",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => ".m4a",
        "audio/webm" => ".webm",
        _ => ".ogg",
    }
}

fn doc_ext_for_mime(mime: &str) -> &'static str {
    match base_mime(mime).as_str() {
        "application/pdf" => ".pdf",
        "text/plain" => ".txt",
        "application/json" => ".json",
        "text/html" => ".html",
        "text/csv" => ".csv",
        "application/xml" | "text/xml" => ".xml",
        "application/zip" => ".zip",
        "application/octet-stream" => ".bin",
        _ => ".bin",
    }
}

/// Safe display filename from an MCP resource URI (`tools/mcp_tool_content.py::_mcp_resource_filename`).
pub fn mcp_resource_filename(uri: &str, mime_type: &str) -> String {
    let mut name = String::new();
    if !uri.is_empty() {
        let path_part = extract_uri_path(uri);
        let decoded = percent_decode(path_part);
        if let Some(last) = decoded.rsplit('/').find(|seg| !seg.is_empty()) {
            name = last.to_owned();
        }
    }
    name = name
        .chars()
        .filter(|&c| !((c as u32) <= 0x1F || (c as u32) == 0x7F))
        .collect::<String>()
        .trim()
        .to_owned();
    if name.chars().count() > 150 {
        if let Some((stem, ext)) = name.rsplit_once('.') {
            let ext_len = ext.chars().count();
            if ext_len > 0 && ext_len <= 12 {
                let keep: String = stem.chars().take(150 - ext_len - 1).collect();
                name = format!("{keep}.{ext}");
            } else {
                name = name.chars().take(150).collect();
            }
        } else {
            name = name.chars().take(150).collect();
        }
    }
    if name.is_empty() || name == "." || name == ".." {
        format!("resource{}", doc_ext_for_mime(mime_type))
    } else {
        name
    }
}

fn extract_uri_path(uri: &str) -> &str {
    let without_frag = uri.split('#').next().unwrap_or(uri);
    let without_query = without_frag.split('?').next().unwrap_or(without_frag);
    if let Some((_, rest)) = without_query.split_once("://") {
        // After `scheme://`, authority extends until the first `/` (if any).
        match rest.find('/') {
            Some(idx) => &rest[idx..],
            None => "",
        }
    } else if let Some((scheme, rest)) = without_query.split_once(':') {
        if !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            rest
        } else {
            without_query
        }
    } else {
        without_query
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn random_hex12() -> String {
    let mut buf = [0u8; 6];
    let rng = SystemRandom::new();
    if rng.fill(&mut buf).is_err() {
        let seq = RAND_FALLBACK.fetch_add(1, Ordering::Relaxed);
        buf.copy_from_slice(&seq.to_be_bytes()[2..8]);
    }
    let mut out = String::with_capacity(12);
    for b in buf {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

fn write_private_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(data)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

/// Cache an MCP `image` content block into `<profile>/cache/images/img_<hex12><ext>`
/// and return `MEDIA:<path>` (empty string on non-image/invalid/no-profile).
pub fn cache_mcp_image_block(block: &Value, profile: Option<&Path>) -> String {
    let Some(data) = block["data"].as_str() else {
        return String::new();
    };
    let mime = base_mime(block["mimeType"].as_str().unwrap_or(""));
    if !mime.starts_with("image/") {
        return String::new();
    }
    let Ok(raw) = decode_base64_lenient(data) else {
        return String::new();
    };
    if raw.len() > IMAGE_MAX_BYTES || !looks_like_image(&raw) {
        return String::new();
    }
    let Some(profile) = profile else {
        return String::new();
    };
    let dir = profile.join("cache").join("images");
    if ensure_private_dir(&dir).is_err() {
        return String::new();
    }
    let ext = image_ext_for_mime(&mime);
    let path = dir.join(format!("img_{}{ext}", random_hex12()));
    if write_private_bytes(&path, &raw).is_err() {
        return String::new();
    }
    format!("MEDIA:{}", path.display())
}

/// Cache an MCP `audio` content block into `<profile>/cache/audio/audio_<hex12><ext>`
/// and return `MEDIA:<path>` (or size-cap notice when over 50 MiB, empty on decode/cache failure).
pub fn cache_mcp_audio_block(block: &Value, profile: Option<&Path>) -> String {
    let Some(data) = block["data"].as_str() else {
        return String::new();
    };
    let mime = base_mime(block["mimeType"].as_str().unwrap_or(""));
    if !mime.starts_with("audio/") {
        return String::new();
    }
    if data.len() > MCP_RESOURCE_MAX_B64_CHARS {
        return format!(
            "[MCP audio resource too large to cache: ~{} bytes]",
            data.len() * 3 / 4
        );
    }
    let Ok(raw) = decode_base64_lenient(data) else {
        return String::new();
    };
    if raw.len() > MCP_RESOURCE_MAX_BYTES {
        return format!(
            "[MCP audio resource too large to cache: {} bytes]",
            raw.len()
        );
    }
    let Some(profile) = profile else {
        return String::new();
    };
    let dir = profile.join("cache").join("audio");
    if ensure_private_dir(&dir).is_err() {
        return String::new();
    }
    let ext = sniff_audio_ext(&raw, audio_ext_for_mime(&mime));
    let path = dir.join(format!("audio_{}{ext}", random_hex12()));
    if write_private_bytes(&path, &raw).is_err() {
        return String::new();
    }
    format!("MEDIA:{}", path.display())
}

/// Cache an MCP embedded binary resource (`resource.blob`) into `<profile>/cache/documents/`.
/// When `profile` is `None`, returns the upstream unavailable marker.
pub fn cache_mcp_resource_blob(
    blob: &str,
    uri: &str,
    mime: &str,
    profile: Option<&Path>,
) -> String {
    let label = if mime.is_empty() { uri } else { mime };
    if blob.len() > MCP_RESOURCE_MAX_B64_CHARS {
        return format!(
            "[MCP embedded resource too large to cache: ~{} bytes, uri={uri}]",
            blob.len() * 3 / 4
        );
    }
    let Ok(raw) = decode_base64_lenient(blob) else {
        return format!("[MCP embedded resource could not be decoded: {label}]");
    };
    if raw.len() > MCP_RESOURCE_MAX_BYTES {
        return format!(
            "[MCP embedded resource too large to cache: {} bytes, uri={uri}]",
            raw.len()
        );
    }
    let kind = if mime.is_empty() {
        "unknown type"
    } else {
        mime
    };
    let Some(profile) = profile else {
        return format!(
            "[MCP embedded resource received ({} bytes, {kind}) but document cache unavailable in this process]",
            raw.len()
        );
    };
    let dir = profile.join("cache").join("documents");
    if ensure_private_dir(&dir).is_err() {
        return format!("[MCP embedded resource could not be cached: {label}]");
    }
    let safe_name = sanitize_document_name(&mcp_resource_filename(uri, mime));
    let path = dir.join(format!("doc_{}_{safe_name}", random_hex12()));
    if write_private_bytes(&path, &raw).is_err() {
        return format!("[MCP embedded resource could not be cached: {label}]");
    }
    format!(
        "[MCP resource saved to {} ({kind}, {} bytes) — read it with read_file or terminal tools]",
        path.display(),
        raw.len()
    )
}

fn sanitize_document_name(name: &str) -> String {
    let leaf = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("document")
        .replace('\0', "")
        .trim()
        .to_owned();
    if leaf.is_empty() || leaf == "." || leaf == ".." {
        "document".to_owned()
    } else {
        leaf
    }
}

/// Unwrap an MCP JSON envelope (`{"result", "structuredContent", "_meta"}`) into pageable text
/// for disk spillover (`tools/tool_result_storage.py::_pageable_text`).
pub fn pageable_text(content: &str) -> String {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(content) else {
        return content.to_owned();
    };
    if map.is_empty() {
        return content.to_owned();
    }
    let is_mcp_envelope = map.contains_key("result")
        && map
            .keys()
            .all(|k| matches!(k.as_str(), "result" | "structuredContent" | "_meta"));
    if !is_mcp_envelope {
        return content.to_owned();
    }
    let Some(text) = map
        .get("result")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return content.to_owned();
    };
    let extras: BTreeMap<String, Value> = map
        .iter()
        .filter(|(k, _)| k.as_str() != "result")
        .map(|(k, v)| (k.clone(), sort_json(v)))
        .collect();
    if extras.is_empty() {
        return text.to_owned();
    }
    let metadata = format_py_indented_json(&Value::Object(extras.into_iter().collect()), 1, 0);
    format!("{text}\n\n{ENVELOPE_METADATA_TAG}\n{metadata}\n{ENVELOPE_METADATA_CLOSING_TAG}\n")
}

/// Truncate at the last newline within `max_chars` (when past halfway) (`generate_preview`).
pub fn generate_preview(content: &str, max_chars: usize) -> (String, bool) {
    let chars: Vec<char> = content.chars().collect();
    if chars.len() <= max_chars {
        return (content.to_owned(), false);
    }
    let head = &chars[..max_chars];
    if let Some(pos) = head.iter().rposition(|&c| c == '\n') {
        if pos > max_chars / 2 {
            return (chars[..=pos].iter().collect(), true);
        }
    }
    (head.iter().collect(), true)
}

/// Single safe filename for a tool-result spillover file (`_safe_result_filename`).
pub fn safe_result_filename(tool_use_id: &str) -> String {
    static UNSAFE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^A-Za-z0-9_.-]+").unwrap());
    let raw_id = if tool_use_id.is_empty() {
        "tool_result"
    } else {
        tool_use_id
    };
    let replaced = UNSAFE.replace_all(raw_id, "_");
    let trimmed = replaced.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    let changed = trimmed != raw_id;
    let stem = if trimmed.is_empty() {
        "tool_result"
    } else {
        trimmed
    };
    let final_stem = if changed || stem.chars().count() > MAX_RESULT_FILENAME_STEM {
        let digest = sha256_hex(raw_id);
        let prefix: String = stem.chars().take(MAX_RESULT_FILENAME_STEM).collect();
        let prefix = prefix.trim_matches(|c| matches!(c, '.' | '_' | '-'));
        let prefix = if prefix.is_empty() {
            "tool_result"
        } else {
            prefix
        };
        format!("{prefix}_{}", &digest[..12])
    } else {
        stem.to_owned()
    };
    format!("{final_stem}.txt")
}

/// Persist an oversized MCP tool result to `<profile>/cache/spillover/<id>.txt` and return the
/// `<persisted-output>` preview message, or inline-truncate if persistence fails.
pub fn maybe_persist_mcp_result(
    content: &str,
    tool_call_id: &str,
    profile: Option<&Path>,
    threshold_chars: usize,
    preview_size: usize,
) -> String {
    if content.chars().count() <= threshold_chars {
        return content.to_owned();
    }
    let persisted_content = pageable_text(content);
    let filename = safe_result_filename(tool_call_id);
    let (preview, has_more) = generate_preview(&persisted_content, preview_size);
    if let Some(path) =
        profile.and_then(|home| write_to_spillover(home, &persisted_content, &filename))
    {
        return build_persisted_message(
            &preview,
            has_more,
            persisted_content.chars().count(),
            &path.display().to_string(),
        );
    }
    inline_truncated(&preview, content.chars().count())
}

fn write_to_spillover(profile: &Path, content: &str, filename: &str) -> Option<PathBuf> {
    let dir = profile.join("cache").join("spillover");
    ensure_private_dir(&dir).ok()?;
    let path = dir.join(filename);
    let data = content.as_bytes();
    write_private_bytes(&path, data).ok()?;
    // Read-back verification: discard archive if truncated/corrupted on disk.
    let verified = std::fs::metadata(&path)
        .ok()
        .is_some_and(|m| m.len() as usize == data.len())
        && std::fs::read(&path).ok().is_some_and(|read| read == data);
    if !verified {
        let _ = std::fs::remove_file(&path);
        return None;
    }
    Some(path)
}

pub fn build_persisted_message(
    preview: &str,
    has_more: bool,
    original_size: usize,
    file_path: &str,
) -> String {
    let size_kb = original_size as f64 / 1024.0;
    let size_str = if size_kb >= 1024.0 {
        format!("{:.1} MB", size_kb / 1024.0)
    } else {
        format!("{size_kb:.1} KB")
    };
    let ellipsis = if has_more { "\n..." } else { "" };
    format!(
        "{PERSISTED_OUTPUT_TAG}\n\
This tool result was too large ({} characters, {size_str}).\n\
Full output saved to: {file_path}\n\
Use the read_file tool with offset and limit to access specific sections of this output.\n\
Recovery: page through the saved file with read_file (offset/limit) or \
process it with execute_code — do NOT re-request the same data from the \
remote API; the archive is kept while this session's transcript references \
it. If it is missing, inspect the current state before retrying — the call \
that produced it may already have taken effect.\n\n\
Preview (first {} chars):\n\
{preview}{ellipsis}\n\
{PERSISTED_OUTPUT_CLOSING_TAG}",
        grouped(original_size),
        preview.chars().count(),
    )
}

pub fn inline_truncated(preview: &str, total_chars: usize) -> String {
    format!(
        "{preview}\n\n[Truncated: tool response was {} chars. Full output could not be saved to sandbox.]",
        grouped(total_chars)
    )
}

fn grouped(number: usize) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

fn sort_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> =
                map.iter().map(|(k, v)| (k.clone(), sort_json(v))).collect();
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sort_json).collect()),
        other => other.clone(),
    }
}

/// Format JSON like Python `json.dumps(v, ensure_ascii=False, indent=indent, sort_keys=True)`.
fn format_py_indented_json(value: &Value, indent: usize, level: usize) -> String {
    match value {
        Value::Object(map) => {
            if map.is_empty() {
                return "{}".to_owned();
            }
            let pad = " ".repeat(indent * (level + 1));
            let close_pad = " ".repeat(indent * level);
            let mut out = String::from("{\n");
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            for (i, (k, v)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                let key = serde_json::to_string(k).unwrap_or_default();
                let val = format_py_indented_json(v, indent, level + 1);
                out.push_str(&format!("{pad}{key}: {val}"));
            }
            out.push_str(&format!("\n{close_pad}}}"));
            out
        }
        Value::Array(items) => {
            if items.is_empty() {
                return "[]".to_owned();
            }
            let pad = " ".repeat(indent * (level + 1));
            let close_pad = " ".repeat(indent * level);
            let mut out = String::from("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                let val = format_py_indented_json(item, indent, level + 1);
                out.push_str(&format!("{pad}{val}"));
            }
            out.push_str(&format!("\n{close_pad}]"));
            out
        }
        other => crate::session_search::py_json_dumps(other),
    }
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

    fn decode_png_rgba(png_bytes: &[u8]) -> (u32, u32, Vec<u8>) {
        let decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
        let mut reader = decoder.read_info().expect("valid png");
        let mut buf = vec![0u8; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut buf).expect("png frame");
        buf.truncate(info.buffer_size());
        (info.width, info.height, buf)
    }

    #[test]
    fn detects_supported_image_formats_by_magic() {
        assert_eq!(
            detect_image_format(b"\x89PNG\r\n\x1a\nxxxx"),
            Some(("png", "image/png"))
        );
        assert_eq!(
            detect_image_format(b"\xff\xd8\xff\xe0xxxx"),
            Some(("jpg", "image/jpeg"))
        );
        assert_eq!(
            detect_image_format(b"GIF89a\x01\x00"),
            Some(("gif", "image/gif"))
        );
        assert_eq!(
            detect_image_format(b"RIFF\x00\x00\x00\x00WEBP"),
            Some(("webp", "image/webp"))
        );
        assert_eq!(detect_image_format(b"<svg></svg>"), None);
    }

    #[test]
    fn converts_32bpp_bottom_up_and_24bpp_top_down_dib_and_bmp_to_png() {
        // 2x2 32-bpp bottom-up DIB with all-zero alpha (Windows GDI quirk).
        let mut dib32 = Vec::new();
        dib32.extend_from_slice(&40u32.to_le_bytes()); // biSize
        dib32.extend_from_slice(&2i32.to_le_bytes()); // width
        dib32.extend_from_slice(&2i32.to_le_bytes()); // height (bottom-up)
        dib32.extend_from_slice(&1u16.to_le_bytes()); // planes
        dib32.extend_from_slice(&32u16.to_le_bytes()); // bpp
        dib32.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
        dib32.extend_from_slice(&0u32.to_le_bytes()); // biSizeImage
        dib32.extend_from_slice(&[0u8; 16]);
        // Bottom row (y=1): blue, green; Top row (y=0): red, white (all alpha=0)
        dib32.extend_from_slice(&[255, 0, 0, 0, 0, 255, 0, 0]);
        dib32.extend_from_slice(&[0, 0, 255, 0, 255, 255, 255, 0]);

        let png32 = dib_to_png(&dib32).expect("dib32 -> png");
        let (w, h, rgba) = decode_png_rgba(&png32);
        assert_eq!((w, h), (2, 2));
        assert_eq!(
            rgba,
            vec![255, 0, 0, 255, 255, 255, 255, 255, 0, 0, 255, 255, 0, 255, 0, 255]
        );

        // Full BMP wrapper for the same 32-bpp image.
        let mut bmp = Vec::with_capacity(14 + dib32.len());
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&((14 + dib32.len()) as u32).to_le_bytes());
        bmp.extend_from_slice(&0u32.to_le_bytes());
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&dib32);
        let png_from_bmp = bmp_to_png(&bmp).expect("bmp -> png");
        assert_eq!(decode_png_rgba(&png_from_bmp), (2, 2, rgba));

        // 2x1 24-bpp top-down DIB (row padded from 6 bytes to 8 bytes).
        let mut dib24 = Vec::new();
        dib24.extend_from_slice(&40u32.to_le_bytes());
        dib24.extend_from_slice(&2i32.to_le_bytes());
        dib24.extend_from_slice(&(-1i32).to_le_bytes()); // top-down
        dib24.extend_from_slice(&1u16.to_le_bytes());
        dib24.extend_from_slice(&24u16.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&0u32.to_le_bytes());
        dib24.extend_from_slice(&[0u8; 16]);
        // BGR=(10, 20, 30), BGR=(40, 50, 60), padding=[0, 0]
        dib24.extend_from_slice(&[10, 20, 30, 40, 50, 60, 0, 0]);
        let png24 = dib_to_png(&dib24).expect("dib24 -> png");
        assert_eq!(
            decode_png_rgba(&png24),
            (2, 1, vec![30, 20, 10, 255, 60, 50, 40, 255])
        );

        // Reject truncated / oversized headers.
        assert!(dib_to_png(&[0u8; 12]).is_err());
        assert!(bmp_to_png(b"not a bmp").is_err());
        let mut huge = dib32.clone();
        huge[4..8].copy_from_slice(&20_000i32.to_le_bytes());
        assert!(dib_to_png(&huge).is_err());
    }
}
