//! `vision_analyze`: load an image (local file, `data:` URL, or `http(s)` URL) and either attach
//! it natively to the main model via the multimodal tool-result envelope or analyze it via a
//! configured `auxiliary.vision` route.

use crate::paths::PathExt;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::truthy;
use crate::file_tools::detect_image_mime;
use crate::image_fit;
use crate::providers::oauth::{base64_decode_flexible, base64_encode};
use crate::turn::ModelRoute;
use crate::url_safety;
use crate::website_policy::WebsitePolicy;

pub(crate) const VISION_ANALYZE: &str = "vision_analyze";
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for `vision_analyze`.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct VisionSettings {
    /// Attach loaded images natively to the active conversation turn when no dedicated
    /// `auxiliary.vision` route is configured (default `true`, matching `tools/vision_tools.py`).
    pub native: bool,
    /// Allow private/loopback URLs when fetching remote images (`security.allow_private_urls`).
    pub allow_private_urls: bool,
    /// Optional website blocklist (`security.website_blocklist`).
    #[serde(default)]
    pub website_policy: WebsitePolicy,
    /// `vision.max_side`: larger pictures are made smaller before they go to the model; 0 sends
    /// them in full size.
    #[serde(default = "default_max_side")]
    pub max_side: u32,
}

fn default_max_side() -> u32 {
    crate::image_fit::MAX_SIDE
}

impl Default for VisionSettings {
    fn default() -> Self {
        Self {
            native: true,
            allow_private_urls: false,
            website_policy: WebsitePolicy::default(),
            max_side: default_max_side(),
        }
    }
}

impl VisionSettings {
    pub(crate) fn from_config(
        config: &serde_yaml::Value,
        website_policy: WebsitePolicy,
        allow_private_urls: bool,
    ) -> Self {
        let native = config
            .get("vision")
            .and_then(|v| v.get("native"))
            .is_none_or(|v| truthy(v, true));
        let max_side = config
            .get("vision")
            .and_then(|v| v.get("max_side"))
            .and_then(serde_yaml::Value::as_u64)
            .map_or_else(default_max_side, |side| {
                u32::try_from(side).unwrap_or(u32::MAX)
            });
        Self {
            native,
            allow_private_urls,
            website_policy,
            max_side: if max_side == 0 { u32::MAX } else { max_side },
        }
    }
}

pub(crate) fn schema() -> Value {
    json!({
        "type": "function",
        "function": serde_json::from_str::<Value>(include_str!("schemas/vision_analyze.json"))
            .unwrap_or_default()
    })
}

pub(crate) struct LoadedImage {
    pub data_url: String,
    pub mime_type: &'static str,
    pub size_bytes: usize,
    pub raw_bytes: Vec<u8>,
}

fn mime_from_data_url_header(meta: &str) -> Option<&'static str> {
    match meta.trim().to_ascii_lowercase().as_str() {
        "image/png" => Some("image/png"),
        "image/jpeg" | "image/jpg" => Some("image/jpeg"),
        "image/gif" => Some("image/gif"),
        "image/webp" => Some("image/webp"),
        "image/bmp" | "image/x-ms-bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// A BMP file as PNG, since no provider takes BMP; other files as they are.
fn without_bmp(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.starts_with(b"BM") {
        crate::mcp_media::bmp_to_png(&bytes).unwrap_or(bytes)
    } else {
        bytes
    }
}

fn load_local_image(
    raw_path: &str,
    root: &Path,
    profile: Option<&Path>,
) -> Result<LoadedImage, String> {
    let trimmed = raw_path.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("~/") {
        let home =
            crate::paths::home_dir().ok_or("Cannot expand '~': the home directory is not set")?;
        home.join(rest)
    } else {
        let p = Path::new(trimmed);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        }
    };
    let canonical = candidate
        .canonical()
        .map_err(|e| format!("Image file not found ({trimmed}): {e}"))?;
    let canon_root = root.canonical().unwrap_or_else(|_| root.to_path_buf());
    let allowed_in_root = canonical.starts_with(&canon_root);
    let allowed_in_cache = profile.and_then(|p| p.canonical().ok()).is_some_and(|p| {
        canonical.starts_with(p.join("cache").join("images"))
            || canonical.starts_with(p.join("cache").join("documents"))
            || canonical.starts_with(p.join("cache").join("spillover"))
            || canonical.starts_with(p.join("cache").join("scratch"))
    });
    if !allowed_in_root && !allowed_in_cache {
        return Err(format!(
            "Refusing to read image outside working directory or profile cache: {trimmed}"
        ));
    }
    let meta = fs::metadata(&canonical).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err(format!("Image path is not a regular file: {trimmed}"));
    }
    if meta.len() as usize > MAX_IMAGE_BYTES {
        return Err(format!(
            "Image exceeds maximum supported size ({MAX_IMAGE_BYTES} bytes)"
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    fs::File::open(&canonical)
        .map_err(|e| e.to_string())?
        .take((MAX_IMAGE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Image exceeds maximum supported size ({MAX_IMAGE_BYTES} bytes)"
        ));
    }
    if bytes.starts_with(b"%PDF-") {
        return Err(format!(
            "PDF files cannot be passed directly to vision_analyze ({trimmed}). Use execute_code with `from hermes_tools import pdf_extract_images, vision_analyze` to extract page images first."
        ));
    }
    let bytes = without_bmp(bytes);
    let mime_type = detect_image_mime(&bytes)
        .ok_or_else(|| format!("Unsupported or unrecognized image format in {trimmed}"))?;
    let b64 = base64_encode(&bytes);
    let size_bytes = bytes.len();
    Ok(LoadedImage {
        data_url: format!("data:{mime_type};base64,{b64}"),
        mime_type,
        size_bytes,
        raw_bytes: bytes,
    })
}

async fn load_remote_image(url: &str, settings: &VisionSettings) -> Result<LoadedImage, String> {
    if let Some(block) = settings.website_policy.check_access(url) {
        return Err(format!("Blocked by website policy: {}", block.message));
    }
    let parsed = reqwest::Url::parse(url).map_err(|e| format!("Invalid image URL: {e}"))?;
    if !url_safety::is_safe_url(url, settings.allow_private_urls).await {
        return Err("Blocked image URL by SSRF safety policy".into());
    }

    let client = reqwest::Client::builder()
        .timeout(HTTP_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let mut current_url = parsed;
    let response = {
        let mut hops = 0;
        loop {
            let resp = client
                .get(current_url.clone())
                .send()
                .await
                .map_err(|e| format!("Failed to fetch image URL: {e}"))?;
            if resp.status().is_redirection() {
                if hops >= 5 {
                    return Err("Too many redirects while fetching image".into());
                }
                let loc = resp
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|v| v.to_str().ok())
                    .ok_or("Redirect missing Location header")?;
                let next = current_url
                    .join(loc)
                    .map_err(|e| format!("Invalid redirect URL: {e}"))?;
                if let Some(block) = settings.website_policy.check_access(next.as_str()) {
                    return Err(format!(
                        "Redirect blocked by website policy: {}",
                        block.message
                    ));
                }
                if !url_safety::is_safe_url(next.as_str(), settings.allow_private_urls).await {
                    return Err("Redirect blocked by SSRF safety policy".into());
                }
                current_url = next;
                hops += 1;
                continue;
            }
            break resp;
        }
    };
    if !response.status().is_success() {
        return Err(format!(
            "HTTP {} while fetching image from {url}",
            response.status().as_u16()
        ));
    }
    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Failed to read image response body: {e}"))?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Remote image exceeds maximum supported size ({MAX_IMAGE_BYTES} bytes)"
        ));
    }
    let bytes = without_bmp(bytes.to_vec());
    let mime_type = detect_image_mime(&bytes).ok_or_else(|| {
        "Remote response is not a supported image (PNG, JPEG, GIF, WebP, or BMP)".to_owned()
    })?;
    let b64 = base64_encode(&bytes);
    let size_bytes = bytes.len();
    Ok(LoadedImage {
        data_url: format!("data:{mime_type};base64,{b64}"),
        mime_type,
        size_bytes,
        raw_bytes: bytes,
    })
}

fn load_data_url(url: &str) -> Result<LoadedImage, String> {
    let rest = url.strip_prefix("data:").ok_or("Not a data: URL")?;
    let (meta, b64) = rest
        .split_once(";base64,")
        .ok_or("data: image URL must be base64-encoded (data:image/...;base64,...)")?;
    let declared = mime_from_data_url_header(meta)
        .ok_or_else(|| format!("Unsupported image MIME type in data URL: {meta}"))?;
    let bytes = base64_decode_flexible(b64).ok_or("Invalid base64 in image data URL")?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Image exceeds maximum supported size ({MAX_IMAGE_BYTES} bytes)"
        ));
    }
    let bytes = without_bmp(bytes);
    let mime_type = detect_image_mime(&bytes).unwrap_or(declared);
    if mime_type == "image/bmp" {
        return Err("The BMP picture in the data URL cannot be read".to_owned());
    }
    let size_bytes = bytes.len();
    Ok(LoadedImage {
        data_url: format!("data:{mime_type};base64,{}", base64_encode(&bytes)),
        mime_type,
        size_bytes,
        raw_bytes: bytes,
    })
}

pub(crate) async fn load_image(
    source: &str,
    root: &Path,
    profile: Option<&Path>,
    settings: &VisionSettings,
) -> Result<LoadedImage, String> {
    let trimmed = source.trim();
    if trimmed.is_empty() {
        return Err("image_url is required".into());
    }
    if trimmed.starts_with("data:") {
        load_data_url(trimmed)
    } else if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        load_remote_image(trimmed, settings).await
    } else {
        load_local_image(trimmed, root, profile)
    }
}

pub(crate) fn decode_image_to_rgb(
    bytes: &[u8],
    mime_type: &str,
) -> Result<(u32, u32, Vec<u8>), String> {
    match mime_type {
        "image/jpeg" => crate::pdf_extract::decode_jpeg_to_rgb_pixels(bytes)
            .map(|image| crate::image_fit::upright(bytes, image))
            .ok_or_else(|| "Failed to decode JPEG for region crop".to_owned()),
        "image/png" => {
            let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
            decoder
                .set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
            let mut reader = decoder
                .read_info()
                .map_err(|e| format!("Failed to read PNG header for region crop: {e}"))?;
            let buf_size = reader
                .output_buffer_size()
                .ok_or_else(|| "PNG image too large for region crop".to_owned())?;
            if buf_size > 64 * 1024 * 1024 {
                return Err("PNG image exceeds pixel buffer limit for region crop".to_owned());
            }
            let mut buf = vec![0u8; buf_size];
            let info = reader
                .next_frame(&mut buf)
                .map_err(|e| format!("Failed to decode PNG frame for region crop: {e}"))?;
            let data = &buf[..info.buffer_size()];
            let px_count = (info.width as usize)
                .checked_mul(info.height as usize)
                .ok_or_else(|| "PNG dimensions overflow".to_owned())?;
            let rgb = match info.color_type {
                png::ColorType::Rgb => data.to_vec(),
                png::ColorType::Rgba => {
                    let mut out = Vec::with_capacity(px_count * 3);
                    for px in data.as_chunks::<4>().0 {
                        let a = u16::from(px[3]);
                        let inv = 255 - a;
                        out.push(((u16::from(px[0]) * a + 255 * inv) / 255) as u8);
                        out.push(((u16::from(px[1]) * a + 255 * inv) / 255) as u8);
                        out.push(((u16::from(px[2]) * a + 255 * inv) / 255) as u8);
                    }
                    out
                }
                png::ColorType::Grayscale => {
                    let mut out = Vec::with_capacity(px_count * 3);
                    for &g in data {
                        out.push(g);
                        out.push(g);
                        out.push(g);
                    }
                    out
                }
                png::ColorType::GrayscaleAlpha => {
                    let mut out = Vec::with_capacity(px_count * 3);
                    for px in data.as_chunks::<2>().0 {
                        let a = u16::from(px[1]);
                        let inv = 255 - a;
                        let v = ((u16::from(px[0]) * a + 255 * inv) / 255) as u8;
                        out.push(v);
                        out.push(v);
                        out.push(v);
                    }
                    out
                }
                other => {
                    return Err(format!("Unsupported PNG color type for crop: {other:?}"));
                }
            };
            Ok((info.width, info.height, rgb))
        }
        other => Err(format!(
            "Pixel crop is only supported for PNG and JPEG images (got {other})"
        )),
    }
}

fn crop_loaded_image(
    loaded: &LoadedImage,
    region: [u32; 4],
) -> Result<(LoadedImage, [u32; 4]), String> {
    let (img_w, img_h, rgb) = decode_image_to_rgb(&loaded.raw_bytes, loaded.mime_type)?;
    let x1 = region[0].min(img_w);
    let y1 = region[1].min(img_h);
    let x2 = region[2].min(img_w);
    let y2 = region[3].min(img_h);
    if x2 <= x1 || y2 <= y1 {
        return Err(format!(
            "Crop region [{}, {}, {}, {}] is outside image dimensions ({img_w}x{img_h})",
            region[0], region[1], region[2], region[3]
        ));
    }
    let crop_w = x2 - x1;
    let crop_h = y2 - y1;
    let src_stride = (img_w as usize) * 3;
    let dst_stride = (crop_w as usize) * 3;
    let mut cropped = Vec::with_capacity(dst_stride * (crop_h as usize));
    for y in y1..y2 {
        let row_start = (y as usize) * src_stride + (x1 as usize) * 3;
        cropped.extend_from_slice(&rgb[row_start..row_start + dst_stride]);
    }
    let png = crate::pdf_extract::encode_png_compressed(
        crop_w,
        crop_h,
        8,
        2,
        &cropped,
        dst_stride,
        MAX_IMAGE_BYTES,
    )
    .ok_or_else(|| "Failed to encode cropped PNG region".to_owned())?;
    let size_bytes = png.len();
    let data_url = format!("data:image/png;base64,{}", base64_encode(&png));
    Ok((
        LoadedImage {
            data_url,
            mime_type: "image/png",
            size_bytes,
            raw_bytes: png,
        },
        [x1, y1, x2, y2],
    ))
}

/// `image_edit`: crop, turn and shrink a PNG or JPEG picture; the result is a PNG file.
pub(crate) fn image_edit(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    crate::excel_tools::with_status(
        edit_image(root, profile, args).unwrap_or_else(|error| json!({"error": error})),
    )
}

fn edit_image(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let path = args["path"].as_str().ok_or("path is required")?;
    let out = args["out_path"].as_str().ok_or("out_path is required")?;
    if !out.to_ascii_lowercase().ends_with(".png") {
        return Err("out_path must end with .png".to_owned());
    }
    let target = crate::excel_tools::resolve_workspace_path(root, profile, out, false)?;
    let loaded = load_local_image(path, root, profile)?;
    let (mut width, mut height, mut rgb) = decode_image_to_rgb(&loaded.raw_bytes, loaded.mime_type)
        .map_err(|e| e.replace(" for region crop", ""))?;
    if !args["crop"].is_null() {
        let sides: Option<Vec<u32>> = args["crop"].as_array().and_then(|a| {
            a.iter()
                .map(|v| v.as_f64().filter(|v| *v >= 0.0).map(|v| v.round() as u32))
                .collect()
        });
        let Some(&[x0, y0, x1, y1]) = sides.as_deref() else {
            return Err("crop must be [left, top, right, bottom] in pixels".to_owned());
        };
        let (x1, y1) = (x1.min(width), y1.min(height));
        if x0 >= x1 || y0 >= y1 {
            return Err(format!(
                "nothing is left: the picture is {width}x{height} pixels"
            ));
        }
        let row = width as usize * 3;
        let mut part = Vec::with_capacity((x1 - x0) as usize * (y1 - y0) as usize * 3);
        for line in rgb.chunks_exact(row).take(y1 as usize).skip(y0 as usize) {
            part.extend_from_slice(&line[x0 as usize * 3..x1 as usize * 3]);
        }
        (width, height, rgb) = (x1 - x0, y1 - y0, part);
    }
    let turn = args["rotate"].as_f64().unwrap_or(0.0);
    if turn % 90.0 != 0.0 {
        return Err("rotate must be 90, 180 or 270 degrees clockwise".to_owned());
    }
    let turn = turn.rem_euclid(360.0) as i32;
    if turn != 0 {
        (width, height, rgb) = crate::pdf_extract::rotate_rgb_buffer(&rgb, width, height, turn);
    }
    if let Some(side) = args["max_side"].as_f64().filter(|side| *side >= 1.0) {
        (width, height, rgb) = shrink(&rgb, width, height, side);
    }
    let png = crate::pdf_extract::encode_png_compressed(
        width,
        height,
        8,
        2,
        &rgb,
        width as usize * 3,
        MAX_IMAGE_BYTES,
    )
    .ok_or("the result is too large")?;
    crate::excel_tools::write_file_atomically(&target, |file| {
        std::io::Write::write_all(file, &png).map_err(|e| e.to_string())
    })?;
    Ok(json!({"path": out, "width": width, "height": height, "bytes": png.len()}))
}

/// Make the longer side at most `side` pixels; each new pixel is the mean of those it covers.
pub(crate) fn shrink(rgb: &[u8], width: u32, height: u32, side: f64) -> (u32, u32, Vec<u8>) {
    let factor = side / f64::from(width.max(height));
    if factor >= 1.0 {
        return (width, height, rgb.to_vec());
    }
    let new = |length: u32| ((f64::from(length) * factor).round() as usize).max(1);
    let (old_w, old_h) = (width as usize, height as usize);
    let (new_w, new_h) = (new(width), new(height));
    let mut out = Vec::with_capacity(new_w * new_h * 3);
    for y in 0..new_h {
        let rows = y * old_h / new_h..((y + 1) * old_h).div_ceil(new_h);
        for x in 0..new_w {
            let columns = x * old_w / new_w..((x + 1) * old_w).div_ceil(new_w);
            let (mut sum, count) = ([0usize; 3], rows.len() * columns.len());
            for row in rows.clone() {
                let line = &rgb[(row * old_w + columns.start) * 3..(row * old_w + columns.end) * 3];
                for pixel in line.as_chunks::<3>().0 {
                    for (sum, value) in sum.iter_mut().zip(pixel) {
                        *sum += usize::from(*value);
                    }
                }
            }
            out.extend(sum.map(|sum| (sum / count) as u8));
        }
    }
    (new_w as u32, new_h as u32, out)
}

pub(crate) async fn execute(
    arguments: &str,
    root: &Path,
    profile: Option<&Path>,
    settings: &VisionSettings,
    auxiliary_route: Option<&ModelRoute>,
) -> Value {
    let args: Value = match serde_json::from_str(arguments) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => return json!({"success": false, "error": "vision_analyze expects a JSON object"}),
    };
    let image_url = args
        .get("image_url")
        .or_else(|| args.get("path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if image_url.is_empty() {
        return json!({"success": false, "error": "image_url is required"});
    }
    let question = args
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if question.is_empty() {
        return json!({"success": false, "error": "question is required"});
    }
    let region_box: Option<[u32; 4]> = match args.get("region") {
        None | Some(Value::Null) => None,
        Some(Value::Array(arr)) if arr.len() == 4 => {
            let coords: Option<Vec<i64>> = arr.iter().map(Value::as_i64).collect();
            match coords {
                Some(c) if c[2] > c[0] && c[3] > c[1] && c[0] >= 0 && c[1] >= 0 => Some([
                    u32::try_from(c[0]).unwrap_or(u32::MAX),
                    u32::try_from(c[1]).unwrap_or(u32::MAX),
                    u32::try_from(c[2]).unwrap_or(u32::MAX),
                    u32::try_from(c[3]).unwrap_or(u32::MAX),
                ]),
                _ => {
                    return json!({
                        "success": false,
                        "error": "region must be [x1, y1, x2, y2] with 0 <= x1 < x2 and 0 <= y1 < y2"
                    });
                }
            }
        }
        Some(_) => {
            return json!({
                "success": false,
                "error": "region must be a 4-integer array [x1, y1, x2, y2]"
            });
        }
    };

    let mut loaded = match load_image(image_url, root, profile, settings).await {
        Ok(img) => img,
        Err(err) => return json!({"success": false, "error": err, "analysis": err}),
    };

    let mut corner = None;
    let region_note = if let Some(region) = region_box {
        match crop_loaded_image(&loaded, region) {
            Ok((cropped, applied)) => {
                loaded = cropped;
                corner = Some((applied[0], applied[1]));
                Some(format!(
                    "Cropped to pixel region [{}, {}, {}, {}] ({}x{} px).",
                    applied[0],
                    applied[1],
                    applied[2],
                    applied[3],
                    applied[2] - applied[0],
                    applied[3] - applied[1]
                ))
            }
            Err(_) => Some(format!(
                "Focus specifically on region [{}, {}, {}, {}] in pixel coordinates.",
                region[0], region[1], region[2], region[3]
            )),
        }
    } else {
        None
    };

    let mut prompt = match &region_note {
        Some(note) => format!("{question}\n\n{note}"),
        None => question.to_owned(),
    };
    if let Some(fitted) = image_fit::fit(&loaded.raw_bytes, loaded.mime_type, settings.max_side) {
        if let Some(note) = fitted.note(corner) {
            prompt = format!("{prompt}\n\n{note}");
        }
        loaded = LoadedImage {
            data_url: format!(
                "data:{};base64,{}",
                fitted.mime_type,
                base64_encode(&fitted.bytes)
            ),
            mime_type: fitted.mime_type,
            size_bytes: fitted.bytes.len(),
            raw_bytes: fitted.bytes,
        };
    }

    // Route through `auxiliary.vision` when configured; otherwise attach natively to the active
    // conversation turn so the main model sees the pixels directly.
    if let Some(route) = auxiliary_route {
        let mut request = json!({
            "model": route.model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": prompt},
                    {"type": "image_url", "image_url": {"url": loaded.data_url, "detail": "high"}}
                ]
            }]
        });
        // Reading takes a model that reasons about every letter minutes instead of seconds.
        let quick = args["quick"] == true;
        if quick {
            request["reasoning_effort"] = json!("none");
        }
        let mut answer = route.provider.complete(&request, |_| {}).await;
        if let (true, Err(crate::providers::ProviderError::HttpStatus(400 | 422, _))) =
            (quick, &answer)
        {
            request
                .as_object_mut()
                .map(|fields| fields.remove("reasoning_effort"));
            answer = route.provider.complete(&request, |_| {}).await;
        }
        return match answer {
            Ok(completion) => {
                let analysis =
                    crate::unicode_sanitize::strip_tags_and_bidi_overrides(&completion.content)
                        .into_owned();
                json!({
                    "success": true,
                    "analysis": analysis,
                    "model_used": route.model,
                    "mime_type": loaded.mime_type,
                    "image_size_bytes": loaded.size_bytes
                })
            }
            Err(err) => {
                let msg = format!("Vision model call failed: {err:?}");
                json!({"success": false, "error": msg, "analysis": msg})
            }
        };
    }

    if !settings.native {
        return json!({
            "success": false,
            "error": "Native vision is disabled and no auxiliary.vision route is configured."
        });
    }

    let preview_url: String = image_url.chars().take(200).collect();
    // Several pictures may come with one request: each is named.
    let label = if image_url.starts_with("data:") {
        prompt.clone()
    } else {
        format!("{preview_url}: {prompt}")
    };
    json!({
        "success": true,
        "native_vision": true,
        "image_url": preview_url,
        "mime_type": loaded.mime_type,
        "size_bytes": loaded.size_bytes,
        "note": format!("Image loaded ({}, {} bytes). Inspect the attached image to answer: {}", loaded.mime_type, loaded.size_bytes, prompt),
        "_hermes_multimodal_images": [{
            "data_url": loaded.data_url,
            "media_type": loaded.mime_type,
            "detail": "high",
            "label": label
        }]
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn direct_pdf_path_returns_actionable_pdf_extract_images_hint() {
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("scan.pdf");
        std::fs::write(&pdf, b"%PDF-1.6\n%%EOF\n").unwrap();
        let out = execute(
            &json!({"image_url": "scan.pdf", "question": "OCR"}).to_string(),
            dir.path(),
            None,
            &VisionSettings::default(),
            None,
        )
        .await;
        assert_eq!(out["success"], json!(false));
        let err = out["error"].as_str().unwrap_or("");
        assert!(
            err.contains("pdf_extract_images"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn image_edit_crops_turns_and_shrinks() {
        let dir = tempfile::tempdir().unwrap();
        // 4x2: the left half is red, the right half blue.
        let row = [[255u8, 0, 0], [255, 0, 0], [0, 0, 255], [0, 0, 255]].concat();
        let png = crate::pdf_extract::encode_png_compressed(4, 2, 8, 2, &row.repeat(2), 12, 10_000);
        std::fs::write(dir.path().join("a.png"), png.unwrap()).unwrap();
        let run = |args: Value| {
            let mut args = args;
            args["path"] = json!("a.png");
            args["out_path"] = json!("out/b.png");
            let result = image_edit(dir.path(), None, &args);
            let file = std::fs::read(dir.path().join("out/b.png")).unwrap_or_default();
            (result, decode_image_to_rgb(&file, "image/png").ok())
        };
        let (bad, _) = run(json!({"crop": [4, 0, 9, 9]}));
        assert_eq!(bad["status"], "error");
        assert!(bad["error"].as_str().unwrap().contains("4x2"), "{bad}");
        let (_, image) = run(json!({"crop": [1, 0, 3, 1], "rotate": 90}));
        assert_eq!(image.unwrap(), (1, 2, vec![255, 0, 0, 0, 0, 255]));
        let (done, image) = run(json!({"max_side": 2}));
        assert_eq!(done["status"], "ok");
        assert_eq!(image.unwrap(), (2, 1, vec![255, 0, 0, 0, 0, 255]));
        assert_eq!(run(json!({"rotate": 45})).0["status"], "error");
    }

    #[tokio::test]
    async fn region_parameter_actually_crops_png_pixels_for_zoomed_ocr() {
        let dir = tempfile::tempdir().unwrap();
        let mut pixels = vec![255u8; 32 * 32 * 3];
        for y in 16..32 {
            for x in 16..32 {
                let idx = (y * 32 + x) * 3;
                pixels[idx] = 220;
                pixels[idx + 1] = 10;
                pixels[idx + 2] = 10;
            }
        }
        let png =
            crate::pdf_extract::encode_png_compressed(32, 32, 8, 2, &pixels, 32 * 3, 1_000_000)
                .unwrap();
        let img_path = dir.path().join("quad.png");
        std::fs::write(&img_path, &png).unwrap();

        let out = execute(
            &json!({
                "image_url": "quad.png",
                "question": "Read corner",
                "region": [16, 16, 32, 32]
            })
            .to_string(),
            dir.path(),
            None,
            &VisionSettings::default(),
            None,
        )
        .await;
        assert_eq!(out["success"], json!(true));
        let data_url = out["_hermes_multimodal_images"][0]["data_url"]
            .as_str()
            .unwrap();
        let b64 = data_url.strip_prefix("data:image/png;base64,").unwrap();
        let cropped_bytes = base64_decode_flexible(b64).unwrap();
        let (cw, ch, cropped_rgb) = decode_image_to_rgb(&cropped_bytes, "image/png").unwrap();
        assert_eq!((cw, ch), (16, 16));
        assert_eq!(&cropped_rgb[0..3], &[220, 10, 10]);
        assert_eq!(out["_hermes_multimodal_images"][0]["detail"], json!("high"));
    }

    #[test]
    fn load_local_image_accepts_profile_scratch_cache() {
        let work = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        let scratch = profile.path().join("cache").join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let pixels = vec![10u8, 200, 30];
        let png =
            crate::pdf_extract::encode_png_compressed(1, 1, 8, 2, &pixels, 3, 100_000).unwrap();
        let img_path = scratch.join("paste_test.png");
        std::fs::write(&img_path, &png).unwrap();

        let loaded = load_local_image(
            img_path.to_str().unwrap(),
            work.path(),
            Some(profile.path()),
        )
        .expect("scratch image should be readable by vision_analyze");
        assert_eq!(loaded.mime_type, "image/png");
        assert_eq!(loaded.size_bytes, png.len());
    }
}
