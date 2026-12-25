//! Pure-Rust PDF text extractor with full `ToUnicode` CMap, CID/Identity-H, `/Encoding`
//! `/Differences`, PDF 1.5+ `/ObjStm` (compressed object streams), `/Pages` tree traversal,
//! and Form XObject (`Do`) support.
//!
//! Used by `doc_extract` whenever external `pdftotext` is unavailable (e.g. Windows) so PDFs with
//! subsetted TrueType/Type0 CID fonts, shifted glyph encodings, or Cyrillic/Unicode mappings
//! extract cleanly without third-party dependencies.

use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet};
use std::io::Write;
use std::ops::Range;
use std::rc::Rc;
use std::time::Instant;

use flate2::write::ZlibEncoder;
use flate2::Compression;

use crate::doc_extract::{inflate_raw, inflate_zlib, PDF_EXTRACT_TIMEOUT};

const MAX_SINGLE_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
const MAX_COMBINED_PAGE_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOTAL_INTERPRETED_STREAM_BYTES: usize = 64 * 1024 * 1024;
const MAX_TOTAL_DO_CALLS: usize = 10_000;
const MAX_TOTAL_TEXT_BYTES: usize = 10 * 1024 * 1024;
const MAX_TOTAL_CMAP_ENTRIES: usize = 250_000;
const MAX_CMAP_VALUE_BYTES: usize = 512;
const MAX_TOTAL_OBJSTM_OBJECTS: usize = 200_000;
const MAX_PAGES: usize = 20_000;
const MAX_PAGE_TREE_DEPTH: usize = 32;
const MAX_XOBJECT_DEPTH: usize = 8;
const MAX_BFRANGE_SPAN: u32 = 65_536;
const MAX_PARSE_DEPTH: usize = 64;
const MAX_EXTRACTED_IMAGE_BYTES: usize = 15 * 1024 * 1024;
const MAX_TOTAL_EXTRACTED_IMAGE_BYTES: usize = 64 * 1024 * 1024;
const MAX_IMAGE_DIMENSION: u32 = 10_000;
const MIN_SIGNIFICANT_IMAGE_DIM: u32 = 16;
const MAX_COMPOSITE_DIM: u32 = 2000;
const MAX_DRAWN_IMAGES_PER_PAGE: usize = 256;

/// One raster image extracted from a PDF page (JPEG directly from `/DCTDecode`, or PNG encoded
/// from `/FlateDecode`/raw `/DeviceRGB`, `/DeviceGray`, or `/DeviceCMYK` streams).
pub(crate) struct ExtractedPdfImage {
    pub page: usize,
    pub index: usize,
    pub mime_type: &'static str,
    pub ext: &'static str,
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

/// Result of pure-Rust PDF image extraction.
pub(crate) struct PureRustPdfImagesResult {
    pub page_count: usize,
    pub images: Vec<ExtractedPdfImage>,
    pub skipped_unsupported: usize,
    pub truncated: bool,
}

/// Result of pure-Rust PDF text extraction, including whether resource safety limits caused
/// extraction to stop early.
pub(crate) struct PureRustPdfResult {
    pub pages: Vec<String>,
    pub truncated: bool,
}

struct PdfBudget {
    decompressed_bytes: usize,
    interpreted_bytes: usize,
    text_bytes: usize,
    do_calls: usize,
    cmap_entries: usize,
    deadline: Instant,
    truncated: bool,
    stream_cache: HashMap<u32, Option<Rc<Vec<u8>>>>,
}

impl PdfBudget {
    fn new() -> Self {
        Self {
            decompressed_bytes: 0,
            interpreted_bytes: 0,
            text_bytes: 0,
            do_calls: 0,
            cmap_entries: 0,
            deadline: Instant::now() + PDF_EXTRACT_TIMEOUT,
            truncated: false,
            stream_cache: HashMap::new(),
        }
    }

    fn check_deadline(&mut self) -> bool {
        if Instant::now() >= self.deadline {
            self.truncated = true;
            return false;
        }
        true
    }

    fn remaining_decompressed_bytes(&self) -> usize {
        MAX_TOTAL_DECOMPRESSED_BYTES.saturating_sub(self.decompressed_bytes)
    }

    fn charge_decompressed(&mut self, bytes: usize) -> bool {
        if self.decompressed_bytes.saturating_add(bytes) > MAX_TOTAL_DECOMPRESSED_BYTES {
            self.truncated = true;
            return false;
        }
        self.decompressed_bytes += bytes;
        true
    }

    fn charge_interpreted(&mut self, bytes: usize) -> bool {
        if !self.check_deadline() {
            return false;
        }
        if self.interpreted_bytes.saturating_add(bytes) > MAX_TOTAL_INTERPRETED_STREAM_BYTES {
            self.truncated = true;
            return false;
        }
        self.interpreted_bytes += bytes;
        true
    }

    fn charge_do_call(&mut self) -> bool {
        if !self.check_deadline() {
            return false;
        }
        if self.do_calls >= MAX_TOTAL_DO_CALLS {
            self.truncated = true;
            return false;
        }
        self.do_calls += 1;
        true
    }

    fn charge_cmap_entry(&mut self) -> bool {
        if self.cmap_entries >= MAX_TOTAL_CMAP_ENTRIES {
            self.truncated = true;
            return false;
        }
        self.cmap_entries += 1;
        true
    }

    fn text_exhausted(&self) -> bool {
        self.text_bytes >= MAX_TOTAL_TEXT_BYTES
    }

    fn is_exhausted(&mut self) -> bool {
        if self.text_exhausted() {
            self.truncated = true;
            return true;
        }
        !self.check_deadline()
    }

    fn push_text(&mut self, out: &mut String, s: &str) -> bool {
        if s.is_empty() {
            return true;
        }
        let avail = MAX_TOTAL_TEXT_BYTES.saturating_sub(self.text_bytes);
        if avail == 0 {
            self.truncated = true;
            return false;
        }
        if s.len() <= avail {
            out.push_str(s);
            self.text_bytes += s.len();
            true
        } else {
            let mut cut = avail;
            while cut > 0 && !s.is_char_boundary(cut) {
                cut -= 1;
            }
            if cut > 0 {
                out.push_str(&s[..cut]);
                self.text_bytes += cut;
            }
            self.truncated = true;
            false
        }
    }

    fn push_char(&mut self, out: &mut String, c: char) -> bool {
        let len = c.len_utf8();
        if self.text_bytes.saturating_add(len) > MAX_TOTAL_TEXT_BYTES {
            self.truncated = true;
            return false;
        }
        out.push(c);
        self.text_bytes += len;
        true
    }
}

/// Extract text per page from raw PDF bytes in pure Rust.
/// Returns one entry per page when a `/Pages` tree is present, or a single entry for minimal
/// header-only/stream-only PDFs.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn extract_pdf_pages_pure_rust(data: &[u8]) -> Vec<String> {
    extract_pdf_pure_rust_full(data).pages
}

/// Extract embedded raster images from PDF pages in pure Rust for OCR via `vision_analyze`.
///
/// Handles:
/// - Standard single-image scanned pages (`/DCTDecode` JPEG, `/FlateDecode`/raw Gray/RGB/CMYK,
///   `/CCITTFaxDecode` Group 3 & Group 4 1-bit scans)
/// - MRC (Mixed Raster Content) scanned pages where a low-res JPEG background is overlaid with
///   high-res 1-bit `/ImageMask true` (`/CCITTFaxDecode` or `/FlateDecode`) foreground text/stamp
///   layers positioned by `cm` and colored by `g`/`rg`/`k`
/// - Page `/Rotate` (90/180/270 degrees clockwise) so rotated scans are always upright for OCR
/// - Zlib-compressed PNG output so dense pages stay compact and fast to upload.
pub(crate) fn extract_pdf_images_pure_rust(
    data: &[u8],
    pages_filter: Option<&[usize]>,
    max_images: usize,
) -> PureRustPdfImagesResult {
    let cap = max_images.clamp(1, 50);
    let mut budget = PdfBudget::new();
    // Image extraction + MRC compositing on 26-50 scanned pages gets a wider time budget than
    // plain text extraction so multi-page contracts do not truncate prematurely.
    budget.deadline = Instant::now() + std::time::Duration::from_secs(60);
    let doc = PdfDoc::parse(data, &mut budget);
    let pages = doc.collect_pages(&mut budget);
    let page_count = pages.len();
    let mut images = Vec::new();
    let mut skipped_unsupported = 0usize;
    let mut total_bytes = 0usize;
    let mut truncated = budget.truncated;

    for (page_idx, page) in pages.iter().enumerate() {
        let page_num = page_idx + 1;
        if let Some(filter) = pages_filter {
            if !filter.contains(&page_num) {
                continue;
            }
        }
        if !budget.check_deadline() || images.len() >= cap {
            if images.len() >= cap {
                truncated = true;
            }
            break;
        }
        let mut page_img_idx = 0usize;
        let mut ctx = ImageExtractCtx {
            doc: &doc,
            budget: &mut budget,
            cap,
            total_bytes: &mut total_bytes,
            images: &mut images,
            skipped_unsupported: &mut skipped_unsupported,
            truncated: &mut truncated,
        };
        if !ctx.extract_page_composited_if_needed(page_num, page, &mut page_img_idx) {
            let mut visited_ids: HashSet<u32> = HashSet::new();
            ctx.collect_from_resources(
                page_num,
                &page.resources,
                page.rotate,
                0,
                &mut visited_ids,
                &mut page_img_idx,
            );
        }
    }

    if budget.truncated {
        truncated = true;
    }

    PureRustPdfImagesResult {
        page_count,
        images,
        skipped_unsupported,
        truncated,
    }
}

struct DrawnImage {
    obj: PdfObj,
    ctm: [f64; 6],
    fill_rgb: [u8; 3],
    is_mask: bool,
    width: u32,
    height: u32,
}

enum DecodedRaster {
    Rgb {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// 1 byte per pixel: 255 = painted with fill color, 0 = transparent.
    Mask {
        width: u32,
        height: u32,
        alpha: Vec<u8>,
    },
}

struct ImageExtractCtx<'a> {
    doc: &'a PdfDoc<'a>,
    budget: &'a mut PdfBudget,
    cap: usize,
    total_bytes: &'a mut usize,
    images: &'a mut Vec<ExtractedPdfImage>,
    skipped_unsupported: &'a mut usize,
    truncated: &'a mut bool,
}

impl<'a> ImageExtractCtx<'a> {
    /// Inspect the page content stream for positioned image placements (`Do`). When the page uses
    /// MRC `/ImageMask` overlays, multiple positioned layers, or non-zero `/Rotate`, composite the
    /// entire page onto one upright RGB canvas and emit a single compressed PNG for crisp OCR.
    /// Returns `true` if the page was handled via compositing.
    fn extract_page_composited_if_needed(
        &mut self,
        page_num: usize,
        page: &PageInfo,
        page_img_idx: &mut usize,
    ) -> bool {
        if page.content_streams.is_empty() {
            return false;
        }
        let Some(stream_bytes) = self.combine_page_streams(page) else {
            return false;
        };
        let mut drawn: Vec<DrawnImage> = Vec::new();
        let mut form_stack: Vec<u32> = Vec::new();
        self.collect_drawn_images(
            &stream_bytes,
            &page.resources,
            [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
            [0, 0, 0],
            0,
            &mut form_stack,
            &mut drawn,
        );
        if drawn.is_empty() {
            return false;
        }
        let has_mask = drawn.iter().any(|d| d.is_mask);
        let multi_layer = drawn.len() > 1;
        let rotated = page.rotate != 0;
        let has_rotated_ctm = drawn.iter().any(|d| {
            d.ctm[1].abs() > 1e-3 || d.ctm[2].abs() > 1e-3 || d.ctm[0] < 0.0 || d.ctm[3] < 0.0
        });
        if !has_mask && !multi_layer && !rotated && !has_rotated_ctm {
            // Simple upright single-image page: let the fast zero-reencode resource path handle it.
            return false;
        }

        let remaining = MAX_TOTAL_EXTRACTED_IMAGE_BYTES.saturating_sub(*self.total_bytes);
        if remaining == 0 {
            *self.truncated = true;
            return true;
        }
        let img_limit = MAX_EXTRACTED_IMAGE_BYTES.min(remaining);

        let page_box = page.crop_box.unwrap_or(page.media_box);
        let box_w = (page_box[2] - page_box[0]).max(1.0);
        let box_h = (page_box[3] - page_box[1]).max(1.0);

        // Choose canvas resolution from the highest effective DPI across all drawn layers on the
        // page (typically 300 DPI for MRC text masks), capped at MAX_COMPOSITE_DIM px on the long
        // edge so small Cyrillic text stays sharp while PNG size remains compact.
        let mut max_scale = 0.0f64;
        for d in &drawn {
            let mapped_w = d.ctm[0].hypot(d.ctm[1]).max(1.0);
            let mapped_h = d.ctm[2].hypot(d.ctm[3]).max(1.0);
            let sx = d.width as f64 / mapped_w;
            let sy = d.height as f64 / mapped_h;
            max_scale = max_scale.max(sx.max(sy));
        }
        if !max_scale.is_finite() || max_scale <= 0.0 {
            max_scale = 200.0 / 72.0;
        }
        let max_dim_scale = (MAX_COMPOSITE_DIM as f64) / box_w.max(box_h);
        let scale = max_scale.min(max_dim_scale).max(1.0);
        let cw = ((box_w * scale).round() as u32).clamp(1, MAX_COMPOSITE_DIM);
        let ch = ((box_h * scale).round() as u32).clamp(1, MAX_COMPOSITE_DIM);
        let canvas_bytes = (cw as usize)
            .checked_mul(ch as usize)
            .and_then(|px| px.checked_mul(3));
        let Some(canvas_bytes) = canvas_bytes else {
            return false;
        };
        let mut canvas = vec![255u8; canvas_bytes];
        let mut painted_any = false;

        for layer in &drawn {
            if !self.budget.check_deadline() {
                *self.truncated = true;
                break;
            }
            let Some(mut raster) = self.decode_image_to_raster(&layer.obj, layer.is_mask) else {
                *self.skipped_unsupported += 1;
                continue;
            };
            if has_mask {
                if let DecodedRaster::Rgb { pixels, .. } = &mut raster {
                    // Clean near-white scanner paper grain on MRC background layers so lossless
                    // PNG compression shrinks dense pages 3-5x without touching text, stamps,
                    // handwriting, or colored graphics.
                    denoise_near_white_paper(pixels);
                }
            }
            composite_layer(
                &mut canvas,
                cw,
                ch,
                page_box,
                layer.ctm,
                layer.fill_rgb,
                &raster,
            );
            painted_any = true;
        }
        if !painted_any {
            return false;
        }

        let (final_w, final_h, final_rgb) = rotate_rgb_buffer(&canvas, cw, ch, page.rotate);
        let png = if is_effectively_grayscale(&final_rgb) {
            let gray: Vec<u8> = final_rgb
                .as_chunks::<3>()
                .0
                .iter()
                .map(|px| {
                    ((u16::from(px[0]) * 77 + u16::from(px[1]) * 150 + u16::from(px[2]) * 29) >> 8)
                        as u8
                })
                .collect();
            encode_png_compressed(final_w, final_h, 8, 0, &gray, final_w as usize, img_limit)
        } else {
            let row_bytes = (final_w as usize) * 3;
            encode_png_compressed(final_w, final_h, 8, 2, &final_rgb, row_bytes, img_limit)
        };
        if let Some(png) = png {
            *self.total_bytes = self.total_bytes.saturating_add(png.len());
            *page_img_idx += 1;
            self.images.push(ExtractedPdfImage {
                page: page_num,
                index: *page_img_idx,
                mime_type: "image/png",
                ext: "png",
                width: final_w,
                height: final_h,
                bytes: png,
            });
            return true;
        }
        *self.skipped_unsupported += 1;
        true
    }

    fn combine_page_streams(&mut self, page: &PageInfo) -> Option<Rc<Vec<u8>>> {
        if page.content_streams.len() == 1 {
            return self
                .doc
                .decode_object_stream(&page.content_streams[0], self.budget);
        }
        let mut combined = Vec::new();
        for content_ref in &page.content_streams {
            if !self.budget.check_deadline() {
                return None;
            }
            if let Some(bytes) = self.doc.decode_object_stream(content_ref, self.budget) {
                let sep = usize::from(!combined.is_empty());
                if combined
                    .len()
                    .saturating_add(sep)
                    .saturating_add(bytes.len())
                    > MAX_COMBINED_PAGE_STREAM_BYTES
                {
                    self.budget.truncated = true;
                    break;
                }
                if sep == 1 {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&bytes);
            }
        }
        (!combined.is_empty()).then(|| Rc::new(combined))
    }

    #[allow(clippy::too_many_arguments)]
    fn collect_drawn_images(
        &mut self,
        stream: &[u8],
        resources: &BTreeMap<String, PdfObj>,
        initial_ctm: [f64; 6],
        initial_rgb: [u8; 3],
        depth: usize,
        form_stack: &mut Vec<u32>,
        out: &mut Vec<DrawnImage>,
    ) {
        if depth > MAX_XOBJECT_DEPTH
            || !self.budget.check_deadline()
            || out.len() >= MAX_DRAWN_IMAGES_PER_PAGE
        {
            return;
        }
        let xobjects = self.doc.resolve_xobjects(resources);
        let mut idx = 0usize;
        let mut operands: Vec<OpOperand> = Vec::new();
        let mut stack: Vec<([f64; 6], [u8; 3])> = Vec::new();
        let mut ctm = initial_ctm;
        let mut fill_rgb = initial_rgb;

        while idx < stream.len() {
            if out.len() >= MAX_DRAWN_IMAGES_PER_PAGE || !self.budget.check_deadline() {
                break;
            }
            idx = skip_ws_and_comments(stream, idx);
            if idx >= stream.len() {
                break;
            }
            match stream[idx] {
                b'(' => {
                    if let Some((_, next)) = parse_literal_bytes(stream, idx) {
                        idx = next;
                        continue;
                    }
                    idx += 1;
                }
                b'<' if stream.get(idx + 1) == Some(&b'<') => {
                    if let Some((_, next)) = parse_obj(stream, idx, 0) {
                        idx = next;
                    } else {
                        idx += 2;
                    }
                }
                b'<' => {
                    if let Some((_, next)) = parse_hex_bytes(stream, idx) {
                        idx = next;
                        continue;
                    }
                    idx += 1;
                }
                b'[' => {
                    let (_, next) = parse_tj_array(stream, idx);
                    idx = next;
                }
                b'/' => {
                    let (name, next) = parse_name(stream, idx);
                    operands.push(OpOperand::Name(name));
                    idx = next;
                }
                b'0'..=b'9' | b'-' | b'+' | b'.' => {
                    let start = idx;
                    idx += 1;
                    while idx < stream.len()
                        && !is_pdf_ws(stream[idx])
                        && !is_pdf_delim(stream[idx])
                    {
                        idx += 1;
                    }
                    if let Ok(num) = std::str::from_utf8(&stream[start..idx])
                        .unwrap_or("")
                        .parse::<f64>()
                    {
                        operands.push(OpOperand::Num(num));
                    }
                }
                _ => {
                    let start = idx;
                    while idx < stream.len()
                        && !is_pdf_ws(stream[idx])
                        && !is_pdf_delim(stream[idx])
                    {
                        idx += 1;
                    }
                    if idx == start {
                        idx += 1;
                        continue;
                    }
                    let op = &stream[start..idx];
                    match op {
                        b"q" => {
                            if stack.len() < 64 {
                                stack.push((ctm, fill_rgb));
                            }
                        }
                        b"Q" => {
                            if let Some((saved_ctm, saved_rgb)) = stack.pop() {
                                ctm = saved_ctm;
                                fill_rgb = saved_rgb;
                            }
                        }
                        b"cm" => {
                            let nums: Vec<f64> = operands
                                .iter()
                                .filter_map(|o| match o {
                                    OpOperand::Num(n) => Some(*n),
                                    _ => None,
                                })
                                .collect();
                            if nums.len() >= 6 {
                                let n = nums.len();
                                let m = [
                                    nums[n - 6],
                                    nums[n - 5],
                                    nums[n - 4],
                                    nums[n - 3],
                                    nums[n - 2],
                                    nums[n - 1],
                                ];
                                ctm = mul_ctm(m, ctm);
                            }
                        }
                        b"g" => {
                            if let Some(OpOperand::Num(v)) = operands.last() {
                                let g = float_to_u8(*v);
                                fill_rgb = [g, g, g];
                            }
                        }
                        b"rg" => {
                            let nums: Vec<f64> = operands
                                .iter()
                                .filter_map(|o| match o {
                                    OpOperand::Num(n) => Some(*n),
                                    _ => None,
                                })
                                .collect();
                            if nums.len() >= 3 {
                                let n = nums.len();
                                fill_rgb = [
                                    float_to_u8(nums[n - 3]),
                                    float_to_u8(nums[n - 2]),
                                    float_to_u8(nums[n - 1]),
                                ];
                            }
                        }
                        b"k" => {
                            let nums: Vec<f64> = operands
                                .iter()
                                .filter_map(|o| match o {
                                    OpOperand::Num(n) => Some(*n),
                                    _ => None,
                                })
                                .collect();
                            if nums.len() >= 4 {
                                let n = nums.len();
                                fill_rgb = cmyk_f64_to_rgb(
                                    nums[n - 4],
                                    nums[n - 3],
                                    nums[n - 2],
                                    nums[n - 1],
                                );
                            }
                        }
                        b"sc" | b"scn" => {
                            let nums: Vec<f64> = operands
                                .iter()
                                .filter_map(|o| match o {
                                    OpOperand::Num(n) => Some(*n),
                                    _ => None,
                                })
                                .collect();
                            match nums.len() {
                                1 => {
                                    let g = float_to_u8(nums[0]);
                                    fill_rgb = [g, g, g];
                                }
                                3 => {
                                    fill_rgb = [
                                        float_to_u8(nums[0]),
                                        float_to_u8(nums[1]),
                                        float_to_u8(nums[2]),
                                    ];
                                }
                                4 => {
                                    fill_rgb = cmyk_f64_to_rgb(nums[0], nums[1], nums[2], nums[3]);
                                }
                                _ => {}
                            }
                        }
                        b"Do" => {
                            if let Some(OpOperand::Name(name)) = operands.last() {
                                if let Some(xobj_ref) = xobjects.get(name) {
                                    if let Some((target_id, resolved)) =
                                        self.doc.resolve_with_id(xobj_ref)
                                    {
                                        if let PdfObj::Stream { dict, .. } = resolved {
                                            let subtype = dict
                                                .get("Subtype")
                                                .and_then(|s| self.doc.resolve(s))
                                                .and_then(PdfObj::as_name)
                                                .unwrap_or("");
                                            if subtype == "Form" {
                                                let cycle = target_id
                                                    .is_some_and(|id| form_stack.contains(&id));
                                                if !cycle {
                                                    if let Some(id) = target_id {
                                                        form_stack.push(id);
                                                    }
                                                    let form_ctm = dict
                                                        .get("Matrix")
                                                        .and_then(|m| self.doc.resolve(m))
                                                        .and_then(PdfObj::as_array)
                                                        .and_then(|arr| {
                                                            if arr.len() == 6 {
                                                                Some([
                                                                    self.doc
                                                                        .resolve(&arr[0])?
                                                                        .as_f64()?,
                                                                    self.doc
                                                                        .resolve(&arr[1])?
                                                                        .as_f64()?,
                                                                    self.doc
                                                                        .resolve(&arr[2])?
                                                                        .as_f64()?,
                                                                    self.doc
                                                                        .resolve(&arr[3])?
                                                                        .as_f64()?,
                                                                    self.doc
                                                                        .resolve(&arr[4])?
                                                                        .as_f64()?,
                                                                    self.doc
                                                                        .resolve(&arr[5])?
                                                                        .as_f64()?,
                                                                ])
                                                            } else {
                                                                None
                                                            }
                                                        })
                                                        .map_or(ctm, |m| mul_ctm(m, ctm));
                                                    let form_res = dict
                                                        .get("Resources")
                                                        .and_then(|r| self.doc.resolve(r))
                                                        .and_then(PdfObj::as_dict)
                                                        .cloned()
                                                        .unwrap_or_else(|| resources.clone());
                                                    if let Some(form_bytes) = self
                                                        .doc
                                                        .decode_stream_obj(resolved, self.budget)
                                                    {
                                                        self.collect_drawn_images(
                                                            &form_bytes,
                                                            &form_res,
                                                            form_ctm,
                                                            fill_rgb,
                                                            depth + 1,
                                                            form_stack,
                                                            out,
                                                        );
                                                    }
                                                    if target_id.is_some() {
                                                        form_stack.pop();
                                                    }
                                                }
                                            } else if subtype == "Image" {
                                                let width = dict
                                                    .get("Width")
                                                    .and_then(|v| self.doc.resolve(v))
                                                    .and_then(PdfObj::as_int)
                                                    .and_then(|n| u32::try_from(n).ok())
                                                    .unwrap_or(0);
                                                let height = dict
                                                    .get("Height")
                                                    .and_then(|v| self.doc.resolve(v))
                                                    .and_then(PdfObj::as_int)
                                                    .and_then(|n| u32::try_from(n).ok())
                                                    .unwrap_or(0);
                                                let is_mask = dict
                                                    .get("ImageMask")
                                                    .and_then(|v| self.doc.resolve(v))
                                                    .and_then(PdfObj::as_bool)
                                                    == Some(true);
                                                if width > 0
                                                    && height > 0
                                                    && width <= MAX_IMAGE_DIMENSION
                                                    && height <= MAX_IMAGE_DIMENSION
                                                    && (is_mask
                                                        || width >= MIN_SIGNIFICANT_IMAGE_DIM
                                                        || height >= MIN_SIGNIFICANT_IMAGE_DIM)
                                                {
                                                    out.push(DrawnImage {
                                                        obj: xobj_ref.clone(),
                                                        ctm,
                                                        fill_rgb,
                                                        is_mask,
                                                        width,
                                                        height,
                                                    });
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
            }
        }
    }

    fn collect_from_resources(
        &mut self,
        page_num: usize,
        resources: &BTreeMap<String, PdfObj>,
        page_rotate: i32,
        depth: usize,
        visited_ids: &mut HashSet<u32>,
        page_img_idx: &mut usize,
    ) {
        if depth > MAX_XOBJECT_DEPTH || !self.budget.check_deadline() {
            return;
        }
        let Some(xobj_dict) = resources
            .get("XObject")
            .and_then(|x| self.doc.resolve(x))
            .and_then(PdfObj::as_dict)
        else {
            return;
        };
        for xobj_ref in xobj_dict.values() {
            if !self.budget.check_deadline() {
                *self.truncated = true;
                return;
            }
            if self.images.len() >= self.cap {
                *self.truncated = true;
                return;
            }
            let Some((target_id, resolved)) = self.doc.resolve_with_id(xobj_ref) else {
                continue;
            };
            if let Some(id) = target_id {
                if !visited_ids.insert(id) {
                    continue;
                }
            }
            let PdfObj::Stream { dict, data } = resolved else {
                continue;
            };
            let subtype = dict
                .get("Subtype")
                .and_then(|s| self.doc.resolve(s))
                .and_then(PdfObj::as_name)
                .unwrap_or("");
            if subtype == "Form" {
                if let Some(form_res) = dict
                    .get("Resources")
                    .and_then(|r| self.doc.resolve(r))
                    .and_then(PdfObj::as_dict)
                {
                    self.collect_from_resources(
                        page_num,
                        form_res,
                        page_rotate,
                        depth + 1,
                        visited_ids,
                        page_img_idx,
                    );
                }
                continue;
            }
            if subtype != "Image" {
                continue;
            }
            // Skip 1-bit stencil / alpha masks in fallback resource scan (MRC compositing handles
            // positioned masks above).
            if dict
                .get("ImageMask")
                .and_then(|v| self.doc.resolve(v))
                .and_then(PdfObj::as_bool)
                == Some(true)
            {
                continue;
            }
            let width = dict
                .get("Width")
                .and_then(|v| self.doc.resolve(v))
                .and_then(PdfObj::as_int)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            let height = dict
                .get("Height")
                .and_then(|v| self.doc.resolve(v))
                .and_then(PdfObj::as_int)
                .and_then(|n| u32::try_from(n).ok())
                .unwrap_or(0);
            if width == 0
                || height == 0
                || (width < MIN_SIGNIFICANT_IMAGE_DIM && height < MIN_SIGNIFICANT_IMAGE_DIM)
            {
                continue;
            }
            if width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
                *self.skipped_unsupported += 1;
                continue;
            }
            let remaining = MAX_TOTAL_EXTRACTED_IMAGE_BYTES.saturating_sub(*self.total_bytes);
            if remaining == 0 {
                *self.truncated = true;
                return;
            }
            let img_limit = MAX_EXTRACTED_IMAGE_BYTES.min(remaining);
            match self.decode_image_stream(
                dict,
                data.clone(),
                resolved,
                width,
                height,
                page_rotate,
                img_limit,
            ) {
                Some((mime_type, ext, out_w, out_h, bytes)) => {
                    *self.total_bytes = self.total_bytes.saturating_add(bytes.len());
                    *page_img_idx += 1;
                    self.images.push(ExtractedPdfImage {
                        page: page_num,
                        index: *page_img_idx,
                        mime_type,
                        ext,
                        width: out_w,
                        height: out_h,
                        bytes,
                    });
                }
                None => {
                    *self.skipped_unsupported += 1;
                }
            }
        }
    }

    fn decode_prefilters(
        &mut self,
        raw: &[u8],
        filters: &[String],
        parms: &[Option<BTreeMap<String, PdfObj>>],
        limit: usize,
    ) -> Option<Vec<u8>> {
        if raw.len() > limit {
            return None;
        }
        let mut buf = raw.to_vec();
        for (idx, filter) in filters.iter().enumerate() {
            if !self.budget.check_deadline() {
                return None;
            }
            match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let inflated = inflate_zlib(&buf, limit)
                        .or_else(|_| inflate_raw(&buf, limit))
                        .ok()?;
                    let parm = parms.get(idx).and_then(|p| p.as_ref());
                    buf = if let Some(p) = parm {
                        apply_predictor(&inflated, p).unwrap_or(inflated)
                    } else {
                        inflated
                    };
                }
                "ASCIIHexDecode" | "AHx" => {
                    buf = decode_ascii_hex(&buf, limit)?;
                }
                "ASCII85Decode" | "A85" => {
                    buf = decode_ascii85(&buf, limit)?;
                }
                _ => return None,
            }
            if buf.len() > limit {
                return None;
            }
        }
        Some(buf)
    }

    fn is_decode_inverted(&self, dict: &BTreeMap<String, PdfObj>) -> bool {
        let Some(arr) = dict
            .get("Decode")
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_array)
        else {
            return false;
        };
        if arr.len() >= 2 {
            let d0 = self.doc.resolve(&arr[0]).and_then(PdfObj::as_f64);
            let d1 = self.doc.resolve(&arr[1]).and_then(PdfObj::as_f64);
            if let (Some(a), Some(b)) = (d0, d1) {
                return a > b;
            }
        }
        false
    }

    fn decode_ccitt_bitmap(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        data_range: Range<usize>,
        filters: &[String],
        parms: &[Option<BTreeMap<String, PdfObj>>],
        width: u32,
        height: u32,
    ) -> Option<Vec<u8>> {
        let raw = self.doc.data.get(data_range)?;
        let ccitt_bytes = self.decode_prefilters(
            raw,
            &filters[..filters.len() - 1],
            parms,
            MAX_SINGLE_STREAM_BYTES,
        )?;
        let ccitt_parm = parms.last().and_then(|p| p.as_ref());
        let k = ccitt_parm
            .and_then(|p| p.get("K"))
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .unwrap_or(0);
        let columns = ccitt_parm
            .and_then(|p| p.get("Columns"))
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .and_then(|n| u16::try_from(n).ok())
            .filter(|&c| c > 0)
            .unwrap_or_else(|| u16::try_from(width).unwrap_or(1728));
        let black_is_1 = ccitt_parm
            .and_then(|p| p.get("BlackIs1"))
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_bool)
            .unwrap_or(false);
        let invert = self.is_decode_inverted(dict);

        let w = width as usize;
        let h = height as usize;
        let total = w.checked_mul(h)?;
        if total == 0 || total > MAX_EXTRACTED_IMAGE_BYTES {
            return None;
        }
        // Store 1 byte per pixel: 255 = sample 0 (painted / black ink), 0 = sample 1 (transparent / white).
        let mut out = vec![0u8; total];
        let mut row_idx = 0usize;
        let mut write_row = |transitions: &[u16]| {
            if row_idx >= h {
                return;
            }
            let row_slice = &mut out[row_idx * w..(row_idx + 1) * w];
            for (x, color) in fax::decoder::pels(transitions, columns).take(w).enumerate() {
                let sample_is_one = (color == fax::Color::White) ^ black_is_1;
                let ink = if invert {
                    sample_is_one
                } else {
                    !sample_is_one
                };
                row_slice[x] = if ink { 255 } else { 0 };
            }
            row_idx += 1;
        };

        let height_u16 = u16::try_from(height).ok();
        if k < 0 {
            let _ = fax::decoder::decode_g4(
                ccitt_bytes.iter().copied(),
                columns,
                height_u16,
                &mut write_row,
            );
        } else {
            let _ = fax::decoder::decode_g3(ccitt_bytes.iter().copied(), &mut write_row);
        }
        if row_idx == 0 {
            return None;
        }
        Some(out)
    }

    fn decode_image_to_raster(&mut self, obj_ref: &PdfObj, is_mask: bool) -> Option<DecodedRaster> {
        let resolved = self.doc.resolve(obj_ref)?;
        let PdfObj::Stream { dict, data } = resolved else {
            return None;
        };
        let width = dict
            .get("Width")
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&w| w > 0 && w <= MAX_IMAGE_DIMENSION)?;
        let height = dict
            .get("Height")
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .and_then(|n| u32::try_from(n).ok())
            .filter(|&h| h > 0 && h <= MAX_IMAGE_DIMENSION)?;

        let filters = self.doc.extract_filters(dict);
        let parms = self.doc.extract_decode_parms(dict);

        // Case 1: CCITTFaxDecode (1-bit ImageMask or B&W scan)
        if filters
            .last()
            .is_some_and(|f| f == "CCITTFaxDecode" || f == "CCF")
        {
            let ink_map =
                self.decode_ccitt_bitmap(dict, data.clone(), &filters, &parms, width, height)?;
            if is_mask {
                return Some(DecodedRaster::Mask {
                    width,
                    height,
                    alpha: ink_map,
                });
            }
            let mut rgb = Vec::with_capacity(ink_map.len().checked_mul(3)?);
            for ink in ink_map {
                let v = 255u8 - ink;
                rgb.push(v);
                rgb.push(v);
                rgb.push(v);
            }
            return Some(DecodedRaster::Rgb {
                width,
                height,
                pixels: rgb,
            });
        }

        // Case 2: Embedded JPEG (`/DCTDecode`)
        if filters
            .last()
            .is_some_and(|f| f == "DCTDecode" || f == "DCT")
        {
            let raw = self.doc.data.get(data.clone())?;
            let jpg = self.decode_prefilters(
                raw,
                &filters[..filters.len() - 1],
                &parms,
                MAX_EXTRACTED_IMAGE_BYTES,
            )?;
            return decode_jpeg_to_rgb(&jpg);
        }

        // Case 3: FlateDecode / raw / ASCII85 / ASCIIHex
        let bpc = dict
            .get("BitsPerComponent")
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .unwrap_or(if is_mask { 1 } else { 8 });
        if is_mask {
            if bpc != 1 {
                return None;
            }
            let row_bytes = (width as usize).div_ceil(8);
            let expected = row_bytes.checked_mul(height as usize)?;
            let decoded = self.doc.decode_stream_obj(resolved, self.budget)?;
            if decoded.len() < expected {
                return None;
            }
            let invert = self.is_decode_inverted(dict);
            let w = width as usize;
            let h = height as usize;
            let mut alpha = vec![0u8; w.checked_mul(h)?];
            for y in 0..h {
                let row = &decoded[y * row_bytes..(y + 1) * row_bytes];
                for x in 0..w {
                    let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                    let painted = if invert { bit == 1 } else { bit == 0 };
                    alpha[y * w + x] = if painted { 255 } else { 0 };
                }
            }
            return Some(DecodedRaster::Mask {
                width,
                height,
                alpha,
            });
        }

        let color_kind = self.resolve_image_colorspace(dict)?;
        let src_channels = match (color_kind, bpc) {
            (ImageColorSpace::Gray, 8 | 1) => 1usize,
            (ImageColorSpace::Rgb, 8) => 3usize,
            (ImageColorSpace::Cmyk, 8) => 4usize,
            _ => return None,
        };
        let row_bits = (width as usize)
            .checked_mul(src_channels)?
            .checked_mul(bpc as usize)?;
        let src_row_bytes = row_bits.div_ceil(8);
        let expected_raw = src_row_bytes.checked_mul(height as usize)?;
        if expected_raw == 0 || expected_raw > MAX_EXTRACTED_IMAGE_BYTES {
            return None;
        }
        let decoded = self.doc.decode_stream_obj(resolved, self.budget)?;
        if decoded.len() < expected_raw {
            return None;
        }
        let w = width as usize;
        let h = height as usize;
        let rgb_total = w.checked_mul(h)?.checked_mul(3)?;
        let mut pixels = Vec::with_capacity(rgb_total);
        match (color_kind, bpc) {
            (ImageColorSpace::Rgb, 8) => {
                pixels.extend_from_slice(&decoded[..rgb_total]);
            }
            (ImageColorSpace::Gray, 8) => {
                for &g in &decoded[..w * h] {
                    pixels.push(g);
                    pixels.push(g);
                    pixels.push(g);
                }
            }
            (ImageColorSpace::Gray, 1) => {
                let invert = self.is_decode_inverted(dict);
                for y in 0..h {
                    let row = &decoded[y * src_row_bytes..(y + 1) * src_row_bytes];
                    for x in 0..w {
                        let bit = (row[x / 8] >> (7 - (x % 8))) & 1;
                        let white = if invert { bit == 0 } else { bit == 1 };
                        let v = if white { 255 } else { 0 };
                        pixels.push(v);
                        pixels.push(v);
                        pixels.push(v);
                    }
                }
            }
            (ImageColorSpace::Cmyk, 8) => {
                for y in 0..h {
                    let row = &decoded[y * src_row_bytes..(y + 1) * src_row_bytes];
                    let (chunks, _) = row.as_chunks::<4>();
                    for px in chunks {
                        let c = 255u16 - u16::from(px[0]);
                        let m = 255u16 - u16::from(px[1]);
                        let yv = 255u16 - u16::from(px[2]);
                        let k = 255u16 - u16::from(px[3]);
                        pixels.push(((c * k) / 255) as u8);
                        pixels.push(((m * k) / 255) as u8);
                        pixels.push(((yv * k) / 255) as u8);
                    }
                }
            }
            _ => return None,
        }
        Some(DecodedRaster::Rgb {
            width,
            height,
            pixels,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn decode_image_stream(
        &mut self,
        dict: &BTreeMap<String, PdfObj>,
        data_range: Range<usize>,
        stream_obj: &PdfObj,
        width: u32,
        height: u32,
        page_rotate: i32,
        img_limit: usize,
    ) -> Option<(&'static str, &'static str, u32, u32, Vec<u8>)> {
        let filters = self.doc.extract_filters(dict);
        let parms = self.doc.extract_decode_parms(dict);

        // Case 1: Embedded JPEG (`/DCTDecode` or `/DCT` as the final filter).
        if filters
            .last()
            .is_some_and(|f| f == "DCTDecode" || f == "DCT")
        {
            let raw = self.doc.data.get(data_range)?;
            let buf =
                self.decode_prefilters(raw, &filters[..filters.len() - 1], &parms, img_limit)?;
            if crate::file_tools::detect_image_mime(&buf) != Some("image/jpeg") {
                return None;
            }
            if page_rotate == 0 {
                return Some(("image/jpeg", "jpg", width, height, buf));
            }
            let DecodedRaster::Rgb {
                width: jw,
                height: jh,
                pixels,
            } = decode_jpeg_to_rgb(&buf)?
            else {
                return None;
            };
            let (rw, rh, rotated) = rotate_rgb_buffer(&pixels, jw, jh, page_rotate);
            let png = encode_png_compressed(rw, rh, 8, 2, &rotated, (rw as usize) * 3, img_limit)?;
            return Some(("image/png", "png", rw, rh, png));
        }

        // Case 2: CCITTFaxDecode standalone 1-bit scanned image -> compressed PNG.
        if filters
            .last()
            .is_some_and(|f| f == "CCITTFaxDecode" || f == "CCF")
        {
            let ink_map =
                self.decode_ccitt_bitmap(dict, data_range, &filters, &parms, width, height)?;
            let mut gray: Vec<u8> = ink_map.into_iter().map(|ink| 255u8 - ink).collect();
            let (out_w, out_h) = if page_rotate != 0 {
                let (rw, rh, rot) = rotate_gray_buffer(&gray, width, height, page_rotate);
                gray = rot;
                (rw, rh)
            } else {
                (width, height)
            };
            let png = encode_png_compressed(out_w, out_h, 8, 0, &gray, out_w as usize, img_limit)?;
            return Some(("image/png", "png", out_w, out_h, png));
        }

        // Case 3: Raw / FlateDecode / ASCII85 / ASCIIHex raster image -> compressed PNG.
        let bpc = dict
            .get("BitsPerComponent")
            .and_then(|v| self.doc.resolve(v))
            .and_then(PdfObj::as_int)
            .unwrap_or(8);
        if bpc != 8 && bpc != 1 {
            return None;
        }
        let color_kind = self.resolve_image_colorspace(dict)?;
        let (src_channels, png_color_type, out_bpc) = match (color_kind, bpc) {
            (ImageColorSpace::Gray, 8) => (1usize, 0u8, 8u8),
            (ImageColorSpace::Gray, 1) => (1usize, 0u8, 1u8),
            (ImageColorSpace::Rgb, 8) => (3usize, 2u8, 8u8),
            (ImageColorSpace::Cmyk, 8) => (4usize, 2u8, 8u8),
            _ => return None,
        };
        let row_bits = (width as usize)
            .checked_mul(src_channels)?
            .checked_mul(bpc as usize)?;
        let src_row_bytes = row_bits.div_ceil(8);
        let expected_raw = src_row_bytes.checked_mul(height as usize)?;
        if expected_raw == 0 || expected_raw > MAX_EXTRACTED_IMAGE_BYTES {
            return None;
        }
        let decoded = self.doc.decode_stream_obj(stream_obj, self.budget)?;
        if decoded.len() < expected_raw {
            return None;
        }
        let (png_rows, png_row_bytes, eff_color_type, eff_bpc, out_w, out_h) =
            if matches!(color_kind, ImageColorSpace::Cmyk) {
                let rgb_row_bytes = (width as usize).checked_mul(3)?;
                let rgb_total = rgb_row_bytes.checked_mul(height as usize)?;
                if rgb_total > MAX_EXTRACTED_IMAGE_BYTES {
                    return None;
                }
                let mut rgb = Vec::with_capacity(rgb_total);
                for y in 0..(height as usize) {
                    let row = &decoded[y * src_row_bytes..(y + 1) * src_row_bytes];
                    let (chunks, _) = row.as_chunks::<4>();
                    for px in chunks {
                        let c = 255u16 - u16::from(px[0]);
                        let m = 255u16 - u16::from(px[1]);
                        let yv = 255u16 - u16::from(px[2]);
                        let k = 255u16 - u16::from(px[3]);
                        rgb.push(((c * k) / 255) as u8);
                        rgb.push(((m * k) / 255) as u8);
                        rgb.push(((yv * k) / 255) as u8);
                    }
                }
                if page_rotate != 0 {
                    let (rw, rh, rot) = rotate_rgb_buffer(&rgb, width, height, page_rotate);
                    (rot, (rw as usize) * 3, 2u8, 8u8, rw, rh)
                } else {
                    (rgb, rgb_row_bytes, 2u8, 8u8, width, height)
                }
            } else if page_rotate != 0 && png_color_type == 2 && out_bpc == 8 {
                let (rw, rh, rot) =
                    rotate_rgb_buffer(&decoded[..expected_raw], width, height, page_rotate);
                (rot, (rw as usize) * 3, 2u8, 8u8, rw, rh)
            } else if page_rotate != 0 && png_color_type == 0 && out_bpc == 8 {
                let (rw, rh, rot) =
                    rotate_gray_buffer(&decoded[..expected_raw], width, height, page_rotate);
                (rot, rw as usize, 0u8, 8u8, rw, rh)
            } else {
                (
                    decoded[..expected_raw].to_vec(),
                    src_row_bytes,
                    png_color_type,
                    out_bpc,
                    width,
                    height,
                )
            };
        let png = encode_png_compressed(
            out_w,
            out_h,
            eff_bpc,
            eff_color_type,
            &png_rows,
            png_row_bytes,
            img_limit,
        )?;
        if crate::file_tools::detect_image_mime(&png) != Some("image/png") {
            return None;
        }
        Some(("image/png", "png", out_w, out_h, png))
    }

    fn resolve_image_colorspace(&self, dict: &BTreeMap<String, PdfObj>) -> Option<ImageColorSpace> {
        let cs = dict.get("ColorSpace").and_then(|v| self.doc.resolve(v))?;
        match cs {
            PdfObj::Name(name) => match name.as_str() {
                "DeviceGray" | "G" | "CalGray" => Some(ImageColorSpace::Gray),
                "DeviceRGB" | "RGB" | "CalRGB" => Some(ImageColorSpace::Rgb),
                "DeviceCMYK" | "CMYK" => Some(ImageColorSpace::Cmyk),
                _ => None,
            },
            PdfObj::Array(arr) => {
                let head = arr.first().and_then(|v| self.doc.resolve(v))?.as_name()?;
                match head {
                    "CalGray" => Some(ImageColorSpace::Gray),
                    "CalRGB" => Some(ImageColorSpace::Rgb),
                    "ICCBased" => {
                        let icc_dict = arr
                            .get(1)
                            .and_then(|v| self.doc.resolve(v))
                            .and_then(PdfObj::as_dict)?;
                        match icc_dict
                            .get("N")
                            .and_then(|v| self.doc.resolve(v))
                            .and_then(PdfObj::as_int)
                        {
                            Some(1) => Some(ImageColorSpace::Gray),
                            Some(3) => Some(ImageColorSpace::Rgb),
                            Some(4) => Some(ImageColorSpace::Cmyk),
                            _ => None,
                        }
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum ImageColorSpace {
    Gray,
    Rgb,
    Cmyk,
}

fn mul_ctm(m: [f64; 6], c: [f64; 6]) -> [f64; 6] {
    [
        m[0] * c[0] + m[1] * c[2],
        m[0] * c[1] + m[1] * c[3],
        m[2] * c[0] + m[3] * c[2],
        m[2] * c[1] + m[3] * c[3],
        m[4] * c[0] + m[5] * c[2] + c[4],
        m[4] * c[1] + m[5] * c[3] + c[5],
    ]
}

fn float_to_u8(v: f64) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn cmyk_f64_to_rgb(c: f64, m: f64, y: f64, k: f64) -> [u8; 3] {
    let k1 = 1.0 - k.clamp(0.0, 1.0);
    [
        float_to_u8((1.0 - c.clamp(0.0, 1.0)) * k1),
        float_to_u8((1.0 - m.clamp(0.0, 1.0)) * k1),
        float_to_u8((1.0 - y.clamp(0.0, 1.0)) * k1),
    ]
}

fn denoise_near_white_paper(rgb: &mut [u8]) {
    for px in rgb.as_chunks_mut::<3>().0 {
        let r = px[0];
        let g = px[1];
        let b = px[2];
        let min = r.min(g).min(b);
        let max = r.max(g).max(b);
        if min >= 236 && max.saturating_sub(min) <= 18 {
            px[0] = 255;
            px[1] = 255;
            px[2] = 255;
        }
    }
}

fn is_effectively_grayscale(rgb: &[u8]) -> bool {
    // Sample every 16th pixel; if >0.2% of sampled pixels carry noticeable chroma, keep RGB
    // (preserves colored stamps, logos, highlights, and blue ink signatures).
    let mut sampled = 0usize;
    let mut colored = 0usize;
    for px in rgb.as_chunks::<3>().0.iter().step_by(16) {
        sampled += 1;
        let min = px[0].min(px[1]).min(px[2]);
        let max = px[0].max(px[1]).max(px[2]);
        if max.saturating_sub(min) > 24 {
            colored += 1;
        }
    }
    sampled > 0 && colored * 500 <= sampled
}

fn decode_jpeg_to_rgb(bytes: &[u8]) -> Option<DecodedRaster> {
    let mut decoder = zune_jpeg::JpegDecoder::new(std::io::Cursor::new(bytes));
    decoder.decode_headers().ok()?;
    let info = decoder.info()?;
    let width = u32::from(info.width);
    let height = u32::from(info.height);
    if width == 0 || height == 0 || width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION {
        return None;
    }
    let decoded = decoder.decode().ok()?;
    let cs = decoder.output_colorspace()?;
    let px_count = (width as usize).checked_mul(height as usize)?;
    let rgb = match cs {
        zune_jpeg::zune_core::colorspace::ColorSpace::RGB => {
            if decoded.len() < px_count * 3 {
                return None;
            }
            decoded[..px_count * 3].to_vec()
        }
        zune_jpeg::zune_core::colorspace::ColorSpace::RGBA => {
            if decoded.len() < px_count * 4 {
                return None;
            }
            let mut out = Vec::with_capacity(px_count * 3);
            for chunk in decoded[..px_count * 4].as_chunks::<4>().0 {
                out.extend_from_slice(&chunk[..3]);
            }
            out
        }
        zune_jpeg::zune_core::colorspace::ColorSpace::Luma => {
            if decoded.len() < px_count {
                return None;
            }
            let mut out = Vec::with_capacity(px_count * 3);
            for &g in &decoded[..px_count] {
                out.push(g);
                out.push(g);
                out.push(g);
            }
            out
        }
        zune_jpeg::zune_core::colorspace::ColorSpace::YCCK
        | zune_jpeg::zune_core::colorspace::ColorSpace::CMYK => {
            if decoded.len() < px_count * 4 {
                return None;
            }
            let mut out = Vec::with_capacity(px_count * 3);
            for px in decoded[..px_count * 4].as_chunks::<4>().0 {
                let c = 255u16 - u16::from(px[0]);
                let m = 255u16 - u16::from(px[1]);
                let yv = 255u16 - u16::from(px[2]);
                let k = 255u16 - u16::from(px[3]);
                out.push(((c * k) / 255) as u8);
                out.push(((m * k) / 255) as u8);
                out.push(((yv * k) / 255) as u8);
            }
            out
        }
        _ => return None,
    };
    Some(DecodedRaster::Rgb {
        width,
        height,
        pixels: rgb,
    })
}

fn composite_layer(
    canvas: &mut [u8],
    cw: u32,
    ch: u32,
    page_box: [f64; 4],
    ctm: [f64; 6],
    fill_rgb: [u8; 3],
    raster: &DecodedRaster,
) {
    let det = ctm[0] * ctm[3] - ctm[1] * ctm[2];
    if !det.is_finite() || det.abs() < 1e-9 {
        return;
    }
    let bx0 = page_box[0];
    let by0 = page_box[1];
    let by1 = page_box[3];
    let box_w = (page_box[2] - bx0).max(1.0);
    let box_h = (by1 - by0).max(1.0);

    // Project the 4 corners of the image's unit square [0,1]x[0,1] into canvas pixels to bound the
    // rasterization loop tightly.
    let corners = [(0.0, 0.0), (1.0, 0.0), (0.0, 1.0), (1.0, 1.0)];
    let mut min_cx = f64::INFINITY;
    let mut max_cx = f64::NEG_INFINITY;
    let mut min_cy = f64::INFINITY;
    let mut max_cy = f64::NEG_INFINITY;
    for (u, v) in corners {
        let px = ctm[0] * u + ctm[2] * v + ctm[4];
        let py = ctm[1] * u + ctm[3] * v + ctm[5];
        let cx = ((px - bx0) / box_w) * (cw as f64);
        let cy = ((by1 - py) / box_h) * (ch as f64);
        min_cx = min_cx.min(cx);
        max_cx = max_cx.max(cx);
        min_cy = min_cy.min(cy);
        max_cy = max_cy.max(cy);
    }
    let x_start = (min_cx.floor() as i64).clamp(0, cw as i64) as usize;
    let x_end = (max_cx.ceil() as i64).clamp(0, cw as i64) as usize;
    let y_start = (min_cy.floor() as i64).clamp(0, ch as i64) as usize;
    let y_end = (max_cy.ceil() as i64).clamp(0, ch as i64) as usize;
    if x_start >= x_end || y_start >= y_end {
        return;
    }

    let cw_usize = cw as usize;
    let axis_aligned = ctm[1].abs() < 1e-6 && ctm[2].abs() < 1e-6 && ctm[0] > 0.0 && ctm[3] > 0.0;

    match raster {
        DecodedRaster::Rgb {
            width,
            height,
            pixels,
        } => {
            let iw = *width as usize;
            let ih = *height as usize;
            let iw_f = *width as f64;
            let ih_f = *height as f64;
            for cy in y_start..y_end {
                let py = by1 - ((cy as f64 + 0.5) / ch as f64) * box_h;
                let row_off = cy * cw_usize * 3;
                for cx in x_start..x_end {
                    let px = bx0 + ((cx as f64 + 0.5) / cw as f64) * box_w;
                    let dx = px - ctm[4];
                    let dy = py - ctm[5];
                    let u = (dx * ctm[3] - dy * ctm[2]) / det;
                    let v = (ctm[0] * dy - ctm[1] * dx) / det;
                    if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
                        continue;
                    }
                    let sx = (u * iw_f - 0.5).clamp(0.0, (iw - 1) as f64);
                    let sy = ((1.0 - v) * ih_f - 0.5).clamp(0.0, (ih - 1) as f64);
                    let x0 = sx.floor() as usize;
                    let y0 = sy.floor() as usize;
                    let x1 = (x0 + 1).min(iw - 1);
                    let y1 = (y0 + 1).min(ih - 1);
                    let fx = sx - x0 as f64;
                    let fy = sy - y0 as f64;
                    let i00 = (y0 * iw + x0) * 3;
                    let i10 = (y0 * iw + x1) * 3;
                    let i01 = (y1 * iw + x0) * 3;
                    let i11 = (y1 * iw + x1) * 3;
                    let dst = row_off + cx * 3;
                    for c in 0..3 {
                        let top = pixels[i00 + c] as f64 * (1.0 - fx) + pixels[i10 + c] as f64 * fx;
                        let bot = pixels[i01 + c] as f64 * (1.0 - fx) + pixels[i11 + c] as f64 * fx;
                        canvas[dst + c] = (top * (1.0 - fy) + bot * fy).round() as u8;
                    }
                }
            }
        }
        DecodedRaster::Mask {
            width,
            height,
            alpha,
        } => {
            let iw = *width as usize;
            let ih = *height as usize;
            let iw_f = *width as f64;
            let ih_f = *height as f64;
            if axis_aligned {
                // Area-averaged box sampling for axis-aligned 1-bit text masks so thin 300 DPI
                // strokes remain crisp and anti-aliased when composited to ~205 DPI.
                let px_per_cx = box_w / cw as f64;
                let py_per_cy = box_h / ch as f64;
                for cy in y_start..y_end {
                    let py_top = by1 - (cy as f64) * py_per_cy;
                    let py_bot = by1 - (cy as f64 + 1.0) * py_per_cy;
                    let v_top = (py_top - ctm[5]) / ctm[3];
                    let v_bot = (py_bot - ctm[5]) / ctm[3];
                    let sy0_f = ((1.0 - v_top) * ih_f).max(0.0);
                    let sy1_f = ((1.0 - v_bot) * ih_f).min(ih_f);
                    if sy1_f <= 0.0 || sy0_f >= ih_f {
                        continue;
                    }
                    let sy0 = (sy0_f.floor() as usize).min(ih - 1);
                    let sy1 = (sy1_f.ceil() as usize).clamp(sy0 + 1, ih);
                    let row_off = cy * cw_usize * 3;
                    for cx in x_start..x_end {
                        let px_l = bx0 + (cx as f64) * px_per_cx;
                        let px_r = bx0 + (cx as f64 + 1.0) * px_per_cx;
                        let u_l = (px_l - ctm[4]) / ctm[0];
                        let u_r = (px_r - ctm[4]) / ctm[0];
                        let sx0_f = (u_l * iw_f).max(0.0);
                        let sx1_f = (u_r * iw_f).min(iw_f);
                        if sx1_f <= 0.0 || sx0_f >= iw_f {
                            continue;
                        }
                        let sx0 = (sx0_f.floor() as usize).min(iw - 1);
                        let sx1 = (sx1_f.ceil() as usize).clamp(sx0 + 1, iw);
                        let mut sum = 0u32;
                        let mut count = 0u32;
                        for sy in sy0..sy1 {
                            let m_row = &alpha[sy * iw..sy * iw + iw];
                            for &val in &m_row[sx0..sx1] {
                                sum += u32::from(val);
                                count += 1;
                            }
                        }
                        if sum == 0 || count == 0 {
                            continue;
                        }
                        let cov = sum / count; // 0..=255
                        let inv = 255 - cov;
                        let dst = row_off + cx * 3;
                        for c in 0..3 {
                            canvas[dst + c] = ((u32::from(canvas[dst + c]) * inv
                                + u32::from(fill_rgb[c]) * cov)
                                / 255) as u8;
                        }
                    }
                }
            } else {
                // General affine transform (rotated/flipped mask): 2x2 supersampling.
                let offsets = [0.25f64, 0.75f64];
                for cy in y_start..y_end {
                    let row_off = cy * cw_usize * 3;
                    for cx in x_start..x_end {
                        let mut sum = 0u32;
                        for &oy in &offsets {
                            let py = by1 - ((cy as f64 + oy) / ch as f64) * box_h;
                            for &ox in &offsets {
                                let px = bx0 + ((cx as f64 + ox) / cw as f64) * box_w;
                                let dx = px - ctm[4];
                                let dy = py - ctm[5];
                                let u = (dx * ctm[3] - dy * ctm[2]) / det;
                                let v = (ctm[0] * dy - ctm[1] * dx) / det;
                                if (0.0..1.0).contains(&u) && (0.0..1.0).contains(&v) {
                                    let sx = ((u * iw_f) as usize).min(iw - 1);
                                    let sy = (((1.0 - v) * ih_f) as usize).min(ih - 1);
                                    sum += u32::from(alpha[sy * iw + sx]);
                                }
                            }
                        }
                        if sum == 0 {
                            continue;
                        }
                        let cov = sum / 4;
                        let inv = 255 - cov;
                        let dst = row_off + cx * 3;
                        for c in 0..3 {
                            canvas[dst + c] = ((u32::from(canvas[dst + c]) * inv
                                + u32::from(fill_rgb[c]) * cov)
                                / 255) as u8;
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn rotate_rgb_buffer(src: &[u8], w: u32, h: u32, rotate_cw: i32) -> (u32, u32, Vec<u8>) {
    let wu = w as usize;
    let hu = h as usize;
    match rotate_cw {
        90 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    let s = (y * wu + x) * 3;
                    let nx = hu - 1 - y;
                    let ny = x;
                    let d = (ny * hu + nx) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                }
            }
            (h, w, dst)
        }
        180 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    let s = (y * wu + x) * 3;
                    let d = ((hu - 1 - y) * wu + (wu - 1 - x)) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                }
            }
            (w, h, dst)
        }
        270 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    let s = (y * wu + x) * 3;
                    let nx = y;
                    let ny = wu - 1 - x;
                    let d = (ny * hu + nx) * 3;
                    dst[d..d + 3].copy_from_slice(&src[s..s + 3]);
                }
            }
            (h, w, dst)
        }
        _ => (w, h, src.to_vec()),
    }
}

fn rotate_gray_buffer(src: &[u8], w: u32, h: u32, rotate_cw: i32) -> (u32, u32, Vec<u8>) {
    let wu = w as usize;
    let hu = h as usize;
    match rotate_cw {
        90 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    dst[x * hu + (hu - 1 - y)] = src[y * wu + x];
                }
            }
            (h, w, dst)
        }
        180 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    dst[(hu - 1 - y) * wu + (wu - 1 - x)] = src[y * wu + x];
                }
            }
            (w, h, dst)
        }
        270 => {
            let mut dst = vec![0u8; src.len()];
            for y in 0..hu {
                for x in 0..wu {
                    dst[(wu - 1 - x) * hu + y] = src[y * wu + x];
                }
            }
            (h, w, dst)
        }
        _ => (w, h, src.to_vec()),
    }
}

fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn push_png_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(chunk_type);
    out.extend_from_slice(payload);
    let crc = crc32_ieee(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

pub(crate) fn decode_jpeg_to_rgb_pixels(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    match decode_jpeg_to_rgb(bytes)? {
        DecodedRaster::Rgb {
            width,
            height,
            pixels,
        } => Some((width, height, pixels)),
        DecodedRaster::Mask { .. } => None,
    }
}

/// Pure-Rust PNG encoder using fast zlib DEFLATE compression (`flate2`) and PNG Sub filtering so
/// high-resolution scanned/composited pages stay compact (typically 150-500 KB instead of 15+ MB).
pub(crate) fn encode_png_compressed(
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    pixels: &[u8],
    row_bytes: usize,
    max_output_bytes: usize,
) -> Option<Vec<u8>> {
    let bpp: usize = match (color_type, bit_depth) {
        (2, 8) => 3,
        (0, 8) => 1,
        _ => 0,
    };
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    let mut filtered_row = vec![0u8; row_bytes + 1];
    for y in 0..(height as usize) {
        let start = y * row_bytes;
        let row = &pixels[start..start + row_bytes];
        if bpp > 0 {
            filtered_row[0] = 1; // Filter type 1 (Sub)
            for i in 0..row_bytes {
                let left = if i >= bpp { row[i - bpp] } else { 0 };
                filtered_row[i + 1] = row[i].wrapping_sub(left);
            }
        } else {
            filtered_row[0] = 0; // Filter type 0 (None)
            filtered_row[1..].copy_from_slice(row);
        }
        encoder.write_all(&filtered_row).ok()?;
    }
    let zlib = encoder.finish().ok()?;
    if zlib.len().saturating_add(128) > max_output_bytes {
        return None;
    }

    let mut png = Vec::with_capacity(zlib.len() + 64);
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = bit_depth;
    ihdr[9] = color_type;
    ihdr[10] = 0; // compression
    ihdr[11] = 0; // filter
    ihdr[12] = 0; // interlace
    push_png_chunk(&mut png, b"IHDR", &ihdr);
    push_png_chunk(&mut png, b"IDAT", &zlib);
    push_png_chunk(&mut png, b"IEND", &[]);
    (png.len() <= max_output_bytes).then_some(png)
}

/// Extract text per page from raw PDF bytes in pure Rust, reporting whether resource budgets
/// truncated extraction.
pub(crate) fn extract_pdf_pure_rust_full(data: &[u8]) -> PureRustPdfResult {
    let mut budget = PdfBudget::new();
    let doc = PdfDoc::parse(data, &mut budget);
    let pages = doc.collect_pages(&mut budget);
    if !pages.is_empty() {
        let mut font_cache: HashMap<u32, FontDecoder> = HashMap::new();
        let mut out_pages = Vec::with_capacity(pages.len());
        for page in pages {
            if budget.is_exhausted() {
                break;
            }
            let mut page_text = String::new();
            let font_map = doc.resolve_font_map(&page.resources, &mut font_cache, &mut budget);
            let xobjects = doc.resolve_xobjects(&page.resources);
            if page.content_streams.len() == 1 {
                if let Some(bytes) = doc.decode_object_stream(&page.content_streams[0], &mut budget)
                {
                    if budget.charge_interpreted(bytes.len()) {
                        let mut ctx = StreamExtractCtx {
                            doc: &doc,
                            font_cache: &mut font_cache,
                            budget: &mut budget,
                            xobject_stack: Vec::new(),
                            depth: 0,
                        };
                        ctx.extract_stream(&bytes, &font_map, &xobjects, &mut page_text);
                    }
                }
            } else if !page.content_streams.is_empty() {
                let mut combined_stream = Vec::new();
                for content_ref in &page.content_streams {
                    if budget.is_exhausted() {
                        break;
                    }
                    if let Some(bytes) = doc.decode_object_stream(content_ref, &mut budget) {
                        let sep = usize::from(!combined_stream.is_empty());
                        if combined_stream
                            .len()
                            .saturating_add(sep)
                            .saturating_add(bytes.len())
                            > MAX_COMBINED_PAGE_STREAM_BYTES
                        {
                            budget.truncated = true;
                            break;
                        }
                        if sep == 1 {
                            combined_stream.push(b'\n');
                        }
                        combined_stream.extend_from_slice(&bytes);
                    }
                }
                if !combined_stream.is_empty() && budget.charge_interpreted(combined_stream.len()) {
                    let mut ctx = StreamExtractCtx {
                        doc: &doc,
                        font_cache: &mut font_cache,
                        budget: &mut budget,
                        xobject_stack: Vec::new(),
                        depth: 0,
                    };
                    ctx.extract_stream(&combined_stream, &font_map, &xobjects, &mut page_text);
                }
            }
            out_pages.push(page_text.trim().to_owned());
        }
        return PureRustPdfResult {
            pages: out_pages,
            truncated: budget.truncated,
        };
    }

    // Fallback for minimal synthetic PDF fragments that have streams without a `/Catalog` / `/Pages` tree.
    let mut fallback = String::new();
    let empty_fonts = HashMap::new();
    let empty_xobjs = HashMap::new();
    let mut font_cache = HashMap::new();
    let mut obj_ids: Vec<u32> = doc.objects.keys().copied().collect();
    obj_ids.sort_unstable();
    for id in obj_ids {
        if budget.is_exhausted() {
            break;
        }
        let Some(PdfObj::Stream { dict, .. }) = doc.objects.get(&id) else {
            continue;
        };
        if is_non_content_stream(dict) {
            continue;
        }
        if let Some(bytes) = doc.decode_stream_by_id(id, &mut budget) {
            if !budget.charge_interpreted(bytes.len()) {
                break;
            }
            let mut ctx = StreamExtractCtx {
                doc: &doc,
                font_cache: &mut font_cache,
                budget: &mut budget,
                xobject_stack: Vec::new(),
                depth: 0,
            };
            ctx.extract_stream(&bytes, &empty_fonts, &empty_xobjs, &mut fallback);
        }
    }
    let pages = if fallback.trim().is_empty() {
        Vec::new()
    } else {
        vec![fallback.trim().to_owned()]
    };
    PureRustPdfResult {
        pages,
        truncated: budget.truncated,
    }
}

fn is_non_content_stream(dict: &BTreeMap<String, PdfObj>) -> bool {
    if let Some(PdfObj::Name(t)) = dict.get("Type") {
        if matches!(t.as_str(), "ObjStm" | "XRef" | "Metadata") {
            return true;
        }
    }
    if let Some(PdfObj::Name(st)) = dict.get("Subtype") {
        if matches!(
            st.as_str(),
            "Image" | "Type1C" | "CIDFontType0C" | "OpenType" | "XML"
        ) {
            return true;
        }
    }
    dict.contains_key("Length1") || dict.contains_key("Length2")
}

// ── PDF Object Model & Lexer ───────────────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum PdfObj {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    Name(String),
    Str,
    Array(Vec<PdfObj>),
    Dict(BTreeMap<String, PdfObj>),
    Ref(u32),
    Stream {
        dict: BTreeMap<String, PdfObj>,
        data: Range<usize>,
    },
}

impl PdfObj {
    fn as_dict(&self) -> Option<&BTreeMap<String, PdfObj>> {
        match self {
            PdfObj::Dict(d) | PdfObj::Stream { dict: d, .. } => Some(d),
            _ => None,
        }
    }

    fn as_int(&self) -> Option<i64> {
        match self {
            PdfObj::Int(n) => Some(*n),
            PdfObj::Real(f) if f.is_finite() => Some(*f as i64),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            PdfObj::Int(n) => Some(*n as f64),
            PdfObj::Real(f) if f.is_finite() => Some(*f),
            _ => None,
        }
    }

    fn as_bool(&self) -> Option<bool> {
        match self {
            PdfObj::Bool(b) => Some(*b),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&str> {
        match self {
            PdfObj::Name(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PdfObj]> {
        match self {
            PdfObj::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | b'\t' | b'\n' | 0x0c | b'\r' | b' ')
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn skip_ws_and_comments(data: &[u8], mut pos: usize) -> usize {
    while pos < data.len() {
        let b = data[pos];
        if is_pdf_ws(b) {
            pos += 1;
        } else if b == b'%' {
            while pos < data.len() && data[pos] != b'\n' && data[pos] != b'\r' {
                pos += 1;
            }
        } else {
            break;
        }
    }
    pos
}

fn find_subslice(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|rel| from + rel)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn parse_literal_bytes(data: &[u8], start_paren: usize) -> Option<(Vec<u8>, usize)> {
    let mut idx = start_paren + 1;
    let mut depth = 1usize;
    let mut bytes = Vec::new();
    while idx < data.len() {
        let b = data[idx];
        idx += 1;
        match b {
            b'(' => {
                depth += 1;
                bytes.push(b);
            }
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((bytes, idx));
                }
                bytes.push(b);
            }
            b'\\' => {
                let &esc = data.get(idx)?;
                idx += 1;
                match esc {
                    b'n' => bytes.push(b'\n'),
                    b'r' => bytes.push(b'\r'),
                    b't' => bytes.push(b'\t'),
                    b'b' => bytes.push(0x08),
                    b'f' => bytes.push(0x0c),
                    b'(' | b')' | b'\\' => bytes.push(esc),
                    b'\r' => {
                        if data.get(idx) == Some(&b'\n') {
                            idx += 1;
                        }
                    }
                    b'\n' => {}
                    b'0'..=b'7' => {
                        let mut val = u32::from(esc - b'0');
                        for _ in 0..2 {
                            if let Some(&d) = data.get(idx).filter(|&&b| (b'0'..=b'7').contains(&b))
                            {
                                val = val * 8 + u32::from(d - b'0');
                                idx += 1;
                            } else {
                                break;
                            }
                        }
                        bytes.push((val & 0xff) as u8);
                    }
                    other => bytes.push(other),
                }
            }
            other => bytes.push(other),
        }
    }
    None
}

fn parse_hex_bytes(data: &[u8], start_lt: usize) -> Option<(Vec<u8>, usize)> {
    let mut idx = start_lt + 1;
    let mut nibbles = Vec::new();
    while idx < data.len() {
        let b = data[idx];
        idx += 1;
        if b == b'>' {
            if nibbles.len() % 2 == 1 {
                nibbles.push(0);
            }
            let raw = nibbles
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&c| (c[0] << 4) | c[1])
                .collect();
            return Some((raw, idx));
        }
        if is_pdf_ws(b) {
            continue;
        }
        nibbles.push(hex_nibble(b)?);
    }
    None
}

fn parse_name(data: &[u8], start_slash: usize) -> (String, usize) {
    let mut idx = start_slash + 1;
    let mut bytes = Vec::new();
    while idx < data.len() && !is_pdf_ws(data[idx]) && !is_pdf_delim(data[idx]) {
        if data[idx] == b'#' && idx + 2 < data.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(data[idx + 1]), hex_nibble(data[idx + 2])) {
                bytes.push((hi << 4) | lo);
                idx += 3;
                continue;
            }
        }
        bytes.push(data[idx]);
        idx += 1;
    }
    (String::from_utf8_lossy(&bytes).into_owned(), idx)
}

fn parse_obj(data: &[u8], pos: usize, depth: usize) -> Option<(PdfObj, usize)> {
    if depth > MAX_PARSE_DEPTH {
        return None;
    }
    let pos = skip_ws_and_comments(data, pos);
    let &b = data.get(pos)?;
    match b {
        b'(' => {
            let (_, next) = parse_literal_bytes(data, pos)?;
            Some((PdfObj::Str, next))
        }
        b'<' if data.get(pos + 1) == Some(&b'<') => {
            let mut idx = pos + 2;
            let mut map = BTreeMap::new();
            loop {
                idx = skip_ws_and_comments(data, idx);
                if data.get(idx..idx + 2) == Some(b">>") {
                    idx += 2;
                    break;
                }
                if idx >= data.len() || data[idx] != b'/' {
                    break;
                }
                let (key, after_key) = parse_name(data, idx);
                let (val, after_val) = parse_obj(data, after_key, depth + 1)?;
                map.insert(key, val);
                idx = after_val;
            }
            Some((PdfObj::Dict(map), idx))
        }
        b'<' => {
            let (_, next) = parse_hex_bytes(data, pos)?;
            Some((PdfObj::Str, next))
        }
        b'[' => {
            let mut idx = pos + 1;
            let mut items = Vec::new();
            loop {
                idx = skip_ws_and_comments(data, idx);
                if idx >= data.len() || data[idx] == b']' {
                    if idx < data.len() {
                        idx += 1;
                    }
                    break;
                }
                let (item, after_item) = parse_obj(data, idx, depth + 1)?;
                items.push(item);
                idx = after_item;
            }
            Some((PdfObj::Array(items), idx))
        }
        b'/' => {
            let (name, next) = parse_name(data, pos);
            Some((PdfObj::Name(name), next))
        }
        _ => {
            let start = pos;
            let mut idx = pos;
            while idx < data.len() && !is_pdf_ws(data[idx]) && !is_pdf_delim(data[idx]) {
                idx += 1;
            }
            if idx == start {
                return None;
            }
            let tok = std::str::from_utf8(&data[start..idx]).ok()?;
            match tok {
                "null" => Some((PdfObj::Null, idx)),
                "true" => Some((PdfObj::Bool(true), idx)),
                "false" => Some((PdfObj::Bool(false), idx)),
                _ => {
                    if let Ok(n) = tok.parse::<i64>() {
                        // Look ahead for indirect reference `<obj> <gen> R`.
                        if n >= 0 {
                            let p2 = skip_ws_and_comments(data, idx);
                            let mut e2 = p2;
                            while e2 < data.len() && data[e2].is_ascii_digit() {
                                e2 += 1;
                            }
                            if e2 > p2
                                && std::str::from_utf8(&data[p2..e2])
                                    .unwrap_or("")
                                    .parse::<u16>()
                                    .is_ok()
                            {
                                let p3 = skip_ws_and_comments(data, e2);
                                if data.get(p3) == Some(&b'R')
                                    && data
                                        .get(p3 + 1)
                                        .is_none_or(|&c| is_pdf_ws(c) || is_pdf_delim(c))
                                {
                                    return Some((PdfObj::Ref(n as u32), p3 + 1));
                                }
                            }
                        }
                        return Some((PdfObj::Int(n), idx));
                    }
                    if let Ok(f) = tok.parse::<f64>() {
                        return Some((PdfObj::Real(f), idx));
                    }
                    None
                }
            }
        }
    }
}

// ── Document Parser (Objects + ObjStm + Trailers) ──────────────────────────────────────────────

struct PdfDoc<'a> {
    data: &'a [u8],
    objects: HashMap<u32, PdfObj>,
    /// Objects unpacked from PDF 1.5+ `/Type /ObjStm` streams (stored separately because they own
    /// their parsed `PdfObj` without referencing `self.data`).
    root_ref: Option<u32>,
}

impl<'a> PdfDoc<'a> {
    fn parse(data: &'a [u8], budget: &mut PdfBudget) -> Self {
        let mut objects: HashMap<u32, PdfObj> = HashMap::new();
        let mut root_ref: Option<u32> = None;
        let mut objstm_ids: Vec<u32> = Vec::new();

        let mut pos = 0usize;
        let mut scan_steps = 0usize;
        while pos < data.len() {
            scan_steps += 1;
            if scan_steps.is_multiple_of(8192) && !budget.check_deadline() {
                break;
            }
            // Scan for indirect object headers `<num> <gen> obj` or `trailer`.
            let b = data[pos];
            if b == b't' && data.get(pos..pos + 7) == Some(b"trailer") {
                let prev_ok = pos == 0 || is_pdf_ws(data[pos - 1]) || is_pdf_delim(data[pos - 1]);
                let next_ok = data
                    .get(pos + 7)
                    .is_some_and(|&c| is_pdf_ws(c) || c == b'<');
                if prev_ok && next_ok {
                    if let Some((PdfObj::Dict(d), after)) = parse_obj(data, pos + 7, 0) {
                        if let Some(PdfObj::Ref(r)) = d.get("Root") {
                            root_ref = Some(*r);
                        }
                        pos = after;
                        continue;
                    }
                }
            }

            if b.is_ascii_digit()
                && (pos == 0
                    || data[pos - 1] == b'\n'
                    || data[pos - 1] == b'\r'
                    || data[pos - 1] == b' ')
            {
                if let Some((obj_num, body_pos)) = parse_obj_header(data, pos) {
                    if let Some((obj, after_obj)) = parse_obj(data, body_pos, 0) {
                        let after_ws = skip_ws_and_comments(data, after_obj);
                        if let PdfObj::Dict(dict) = obj {
                            if data.get(after_ws..after_ws + 6) == Some(b"stream")
                                && matches!(data.get(after_ws + 6), Some(b'\r' | b'\n'))
                            {
                                let stream_start =
                                    if data.get(after_ws + 6..after_ws + 8) == Some(b"\r\n") {
                                        after_ws + 8
                                    } else {
                                        after_ws + 7
                                    };
                                let stream_end = find_stream_end(data, stream_start, &dict);
                                if dict.get("Type").and_then(PdfObj::as_name) == Some("ObjStm") {
                                    objstm_ids.push(obj_num);
                                }
                                if dict.get("Type").and_then(PdfObj::as_name) == Some("XRef") {
                                    if let Some(PdfObj::Ref(r)) = dict.get("Root") {
                                        root_ref = Some(*r);
                                    }
                                }
                                let next_pos = find_subslice(data, b"endobj", stream_end)
                                    .map_or(stream_end, |p| p + 6);
                                objects.insert(
                                    obj_num,
                                    PdfObj::Stream {
                                        dict,
                                        data: stream_start..stream_end,
                                    },
                                );
                                pos = next_pos;
                                continue;
                            } else {
                                if dict.get("Type").and_then(PdfObj::as_name) == Some("Catalog")
                                    && root_ref.is_none()
                                {
                                    root_ref = Some(obj_num);
                                }
                                objects.insert(obj_num, PdfObj::Dict(dict));
                                pos = after_ws;
                                continue;
                            }
                        } else {
                            objects.insert(obj_num, obj);
                            pos = after_ws;
                            continue;
                        }
                    }
                }
            }
            pos += 1;
        }

        let mut doc = PdfDoc {
            data,
            objects,
            root_ref,
        };

        // Unpack PDF 1.5+ Object Streams (`/Type /ObjStm`) so compressed Font/Encoding/Pages
        // dictionaries are directly resolvable.
        objstm_ids.sort_unstable();
        objstm_ids.dedup();
        let mut unpacked: Vec<(u32, PdfObj)> = Vec::new();
        for stm_id in objstm_ids {
            if !budget.check_deadline() || unpacked.len() >= MAX_TOTAL_OBJSTM_OBJECTS {
                if unpacked.len() >= MAX_TOTAL_OBJSTM_OBJECTS {
                    budget.truncated = true;
                }
                break;
            }
            if let Some(PdfObj::Stream { dict, .. }) = doc.objects.get(&stm_id) {
                let n = dict.get("N").and_then(PdfObj::as_int).unwrap_or(0).max(0) as usize;
                let first = dict
                    .get("First")
                    .and_then(PdfObj::as_int)
                    .unwrap_or(0)
                    .max(0) as usize;
                if n > 0 && n <= 100_000 {
                    if let Some(decoded) = doc.decode_stream_by_id(stm_id, budget) {
                        if first <= decoded.len() {
                            let mut hpos = 0usize;
                            let remaining_objs =
                                MAX_TOTAL_OBJSTM_OBJECTS.saturating_sub(unpacked.len());
                            let cap = n.min(remaining_objs);
                            let mut pairs = Vec::with_capacity(cap);
                            for _ in 0..cap {
                                let Some((PdfObj::Int(num), p1)) =
                                    parse_obj(&decoded[..first], hpos, 0)
                                else {
                                    break;
                                };
                                let Some((PdfObj::Int(rel), p2)) =
                                    parse_obj(&decoded[..first], p1, 0)
                                else {
                                    break;
                                };
                                if num > 0 && rel >= 0 {
                                    pairs.push((num as u32, first + rel as usize));
                                }
                                hpos = p2;
                            }
                            for (num, abs_off) in pairs {
                                if abs_off < decoded.len() {
                                    if let Some((obj, _)) = parse_obj(&decoded, abs_off, 0) {
                                        unpacked.push((num, obj));
                                    }
                                }
                            }
                            if n > cap {
                                budget.truncated = true;
                            }
                        }
                    }
                }
            }
        }
        for (num, obj) in unpacked {
            if doc.root_ref.is_none()
                && obj
                    .as_dict()
                    .and_then(|d| d.get("Type"))
                    .and_then(PdfObj::as_name)
                    == Some("Catalog")
            {
                doc.root_ref = Some(num);
            }
            doc.objects.entry(num).or_insert(obj);
        }

        if doc.root_ref.is_none() {
            doc.root_ref = doc.objects.iter().find_map(|(&id, obj)| {
                (obj.as_dict()
                    .and_then(|d| d.get("Type"))
                    .and_then(PdfObj::as_name)
                    == Some("Catalog"))
                .then_some(id)
            });
        }

        doc
    }

    fn resolve_with_id<'b>(&'b self, obj: &'b PdfObj) -> Option<(Option<u32>, &'b PdfObj)> {
        let mut cur = obj;
        let mut last_id = None;
        for _ in 0..16 {
            match cur {
                PdfObj::Ref(id) => {
                    last_id = Some(*id);
                    cur = self.objects.get(id)?;
                }
                other => return Some((last_id, other)),
            }
        }
        None
    }

    fn resolve<'b>(&'b self, obj: &'b PdfObj) -> Option<&'b PdfObj> {
        self.resolve_with_id(obj).map(|(_, o)| o)
    }

    fn resolve_id(&self, id: u32) -> Option<&PdfObj> {
        let obj = self.objects.get(&id)?;
        self.resolve(obj)
    }

    fn decode_stream_by_id(&self, id: u32, budget: &mut PdfBudget) -> Option<Rc<Vec<u8>>> {
        if let Some(cached) = budget.stream_cache.get(&id) {
            return cached.clone();
        }
        let obj = self.objects.get(&id)?;
        let (target_id, resolved) = self.resolve_with_id(obj)?;
        let cache_key = target_id.unwrap_or(id);
        if let Some(cached) = budget.stream_cache.get(&cache_key) {
            return cached.clone();
        }
        let decoded = self.decode_stream_obj(resolved, budget).map(Rc::new);
        budget.stream_cache.insert(cache_key, decoded.clone());
        if cache_key != id {
            budget.stream_cache.insert(id, decoded.clone());
        }
        decoded
    }

    fn decode_object_stream(&self, obj: &PdfObj, budget: &mut PdfBudget) -> Option<Rc<Vec<u8>>> {
        let (target_id, resolved) = self.resolve_with_id(obj)?;
        if let Some(id) = target_id {
            if let Some(cached) = budget.stream_cache.get(&id) {
                return cached.clone();
            }
            let decoded = self.decode_stream_obj(resolved, budget).map(Rc::new);
            budget.stream_cache.insert(id, decoded.clone());
            return decoded;
        }
        self.decode_stream_obj(resolved, budget).map(Rc::new)
    }

    fn decode_stream_obj(&self, obj: &PdfObj, budget: &mut PdfBudget) -> Option<Vec<u8>> {
        if !budget.check_deadline() {
            return None;
        }
        let PdfObj::Stream { dict, data } = obj else {
            return None;
        };
        let raw = self.data.get(data.clone())?;
        let remaining = budget.remaining_decompressed_bytes();
        if remaining == 0 {
            budget.truncated = true;
            return None;
        }
        let stream_limit = MAX_SINGLE_STREAM_BYTES.min(remaining);
        let filters = self.extract_filters(dict);
        let parms = self.extract_decode_parms(dict);

        if filters.is_empty() {
            if raw.len() > stream_limit {
                budget.truncated = true;
                return None;
            }
            if !budget.charge_decompressed(raw.len()) {
                return None;
            }
            return Some(raw.to_vec());
        }

        if raw.len() > MAX_SINGLE_STREAM_BYTES {
            budget.truncated = true;
            return None;
        }

        let mut buf = raw.to_vec();
        for (idx, filter) in filters.iter().enumerate() {
            if !budget.check_deadline() {
                return None;
            }
            match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let inflated = inflate_zlib(&buf, stream_limit)
                        .or_else(|_| inflate_raw(&buf, stream_limit))
                        .ok()?;
                    let parm = parms.get(idx).and_then(|p| p.as_ref());
                    buf = if let Some(p) = parm {
                        apply_predictor(&inflated, p).unwrap_or(inflated)
                    } else {
                        inflated
                    };
                }
                "ASCIIHexDecode" | "AHx" => {
                    buf = decode_ascii_hex(&buf, stream_limit)?;
                }
                "ASCII85Decode" | "A85" => {
                    buf = decode_ascii85(&buf, stream_limit)?;
                }
                // Unsupported image/crypto filters (DCTDecode, JPXDecode, JBIG2Decode, etc.)
                _ => return None,
            }
            if buf.len() > stream_limit {
                budget.truncated = true;
                return None;
            }
        }
        if !budget.charge_decompressed(buf.len()) {
            return None;
        }
        Some(buf)
    }

    fn extract_filters(&self, dict: &BTreeMap<String, PdfObj>) -> Vec<String> {
        let Some(f) = dict.get("Filter").and_then(|o| self.resolve(o)) else {
            return Vec::new();
        };
        match f {
            PdfObj::Name(n) => vec![n.clone()],
            PdfObj::Array(arr) => arr
                .iter()
                .filter_map(|item| self.resolve(item)?.as_name().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        }
    }

    fn extract_decode_parms(
        &self,
        dict: &BTreeMap<String, PdfObj>,
    ) -> Vec<Option<BTreeMap<String, PdfObj>>> {
        let Some(p) = dict.get("DecodeParms").and_then(|o| self.resolve(o)) else {
            return Vec::new();
        };
        match p {
            PdfObj::Dict(d) => vec![Some(d.clone())],
            PdfObj::Array(arr) => arr
                .iter()
                .map(|item| self.resolve(item).and_then(PdfObj::as_dict).cloned())
                .collect(),
            _ => Vec::new(),
        }
    }

    fn extract_box(&self, dict: &BTreeMap<String, PdfObj>, key: &str) -> Option<[f64; 4]> {
        let arr = dict
            .get(key)
            .and_then(|o| self.resolve(o))
            .and_then(PdfObj::as_array)?;
        if arr.len() < 4 {
            return None;
        }
        let x0 = self.resolve(&arr[0])?.as_f64()?;
        let y0 = self.resolve(&arr[1])?.as_f64()?;
        let x1 = self.resolve(&arr[2])?.as_f64()?;
        let y1 = self.resolve(&arr[3])?.as_f64()?;
        let bx0 = x0.min(x1);
        let by0 = y0.min(y1);
        let bx1 = x0.max(x1);
        let by1 = y0.max(y1);
        if bx1 - bx0 > 0.0 && by1 - by0 > 0.0 {
            Some([bx0, by0, bx1, by1])
        } else {
            None
        }
    }

    fn collect_pages(&self, budget: &mut PdfBudget) -> Vec<PageInfo> {
        let Some(root_id) = self.root_ref else {
            return Vec::new();
        };
        let Some(catalog) = self.resolve_id(root_id).and_then(PdfObj::as_dict) else {
            return Vec::new();
        };
        let Some(pages_obj) = catalog.get("Pages") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut visited = HashSet::new();
        self.walk_pages(
            pages_obj,
            &BTreeMap::new(),
            [0.0, 0.0, 612.0, 792.0],
            None,
            0,
            0,
            &mut visited,
            &mut out,
            budget,
        );
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_pages(
        &self,
        node_ref: &PdfObj,
        inherited_resources: &BTreeMap<String, PdfObj>,
        inherited_media_box: [f64; 4],
        inherited_crop_box: Option<[f64; 4]>,
        inherited_rotate: i32,
        depth: usize,
        visited: &mut HashSet<u32>,
        out: &mut Vec<PageInfo>,
        budget: &mut PdfBudget,
    ) {
        if depth > MAX_PAGE_TREE_DEPTH || !budget.check_deadline() {
            return;
        }
        if out.len() >= MAX_PAGES {
            budget.truncated = true;
            return;
        }
        if let PdfObj::Ref(id) = node_ref {
            if !visited.insert(*id) {
                return;
            }
        }
        let Some(dict) = self.resolve(node_ref).and_then(PdfObj::as_dict) else {
            return;
        };
        let merged_resources = match dict
            .get("Resources")
            .and_then(|r| self.resolve(r))
            .and_then(PdfObj::as_dict)
        {
            Some(own) => merge_resources(inherited_resources, own, self),
            None => inherited_resources.clone(),
        };
        let media_box = self
            .extract_box(dict, "MediaBox")
            .unwrap_or(inherited_media_box);
        let crop_box = self.extract_box(dict, "CropBox").or(inherited_crop_box);
        let rotate = dict
            .get("Rotate")
            .and_then(|r| self.resolve(r))
            .and_then(PdfObj::as_int)
            .map(|r| {
                let norm = r.rem_euclid(360);
                match norm {
                    90 | 180 | 270 => norm as i32,
                    _ => 0,
                }
            })
            .unwrap_or(inherited_rotate);

        let node_type = dict.get("Type").and_then(PdfObj::as_name);
        if node_type == Some("Page")
            || (!dict.contains_key("Kids") && dict.contains_key("Contents"))
        {
            let mut content_streams = Vec::new();
            if let Some(contents) = dict.get("Contents") {
                match self.resolve(contents) {
                    Some(PdfObj::Array(arr)) => {
                        for item in arr {
                            content_streams.push(item.clone());
                        }
                    }
                    Some(PdfObj::Stream { .. }) => {
                        content_streams.push(contents.clone());
                    }
                    _ => {}
                }
            }
            out.push(PageInfo {
                resources: merged_resources,
                content_streams,
                media_box,
                crop_box,
                rotate,
            });
            return;
        }

        if let Some(kids) = dict
            .get("Kids")
            .and_then(|k| self.resolve(k))
            .and_then(PdfObj::as_array)
        {
            for kid in kids {
                if out.len() >= MAX_PAGES {
                    budget.truncated = true;
                    break;
                }
                self.walk_pages(
                    kid,
                    &merged_resources,
                    media_box,
                    crop_box,
                    rotate,
                    depth + 1,
                    visited,
                    out,
                    budget,
                );
            }
        }
    }

    fn resolve_font_map(
        &self,
        resources: &BTreeMap<String, PdfObj>,
        font_cache: &mut HashMap<u32, FontDecoder>,
        budget: &mut PdfBudget,
    ) -> HashMap<String, FontDecoder> {
        let mut map = HashMap::new();
        let Some(fonts_dict) = resources
            .get("Font")
            .and_then(|f| self.resolve(f))
            .and_then(PdfObj::as_dict)
        else {
            return map;
        };
        for (font_name, font_obj) in fonts_dict {
            let decoder = if let PdfObj::Ref(id) = font_obj {
                if let Some(cached) = font_cache.get(id) {
                    cached.clone()
                } else {
                    let built = self.build_font_decoder(font_obj, budget);
                    font_cache.insert(*id, built.clone());
                    built
                }
            } else {
                self.build_font_decoder(font_obj, budget)
            };
            map.insert(font_name.clone(), decoder);
        }
        map
    }

    fn resolve_xobjects(&self, resources: &BTreeMap<String, PdfObj>) -> HashMap<String, PdfObj> {
        let mut map = HashMap::new();
        let Some(xobj_dict) = resources
            .get("XObject")
            .and_then(|x| self.resolve(x))
            .and_then(PdfObj::as_dict)
        else {
            return map;
        };
        for (name, obj) in xobj_dict {
            map.insert(name.clone(), obj.clone());
        }
        map
    }

    fn build_font_decoder(&self, font_obj: &PdfObj, budget: &mut PdfBudget) -> FontDecoder {
        let Some(dict) = self.resolve(font_obj).and_then(PdfObj::as_dict) else {
            return FontDecoder::default();
        };

        let subtype = dict
            .get("Subtype")
            .and_then(PdfObj::as_name)
            .unwrap_or_default();
        let encoding_obj = dict.get("Encoding").and_then(|e| self.resolve(e));
        let is_identity_cid = subtype == "Type0"
            && encoding_obj
                .and_then(PdfObj::as_name)
                .is_some_and(|n| n == "Identity-H" || n == "Identity-V");

        // 1. `/ToUnicode` CMap stream (authoritative for subsetted TrueType, Type0 CID, etc.)
        let to_unicode = dict
            .get("ToUnicode")
            .and_then(|tu| self.decode_object_stream(tu, budget))
            .map(|bytes| parse_tounicode_cmap(&bytes, budget))
            .filter(|cmap| !cmap.is_empty());

        // 2. Simple `/Encoding` name or dictionary with `/BaseEncoding` + `/Differences`.
        let mut byte_map: Option<[Option<char>; 256]> = None;
        let mut multi_map: HashMap<u8, String> = HashMap::new();
        match encoding_obj {
            Some(PdfObj::Name(name)) => {
                if let Some(base) = base_encoding_table(name) {
                    byte_map = Some(base);
                }
            }
            Some(PdfObj::Dict(enc_dict)) => {
                let base_name = enc_dict
                    .get("BaseEncoding")
                    .and_then(|b| self.resolve(b))
                    .and_then(PdfObj::as_name)
                    .unwrap_or("WinAnsiEncoding");
                let mut table = base_encoding_table(base_name).unwrap_or_else(win_ansi_table);
                if let Some(diffs) = enc_dict
                    .get("Differences")
                    .and_then(|d| self.resolve(d))
                    .and_then(PdfObj::as_array)
                {
                    let mut code: usize = 0;
                    for item in diffs {
                        match item {
                            PdfObj::Int(n) if *n >= 0 => {
                                code = *n as usize;
                            }
                            PdfObj::Name(glyph) => {
                                if code < 256 {
                                    if let Some(mapped) = glyph_name_to_unicode(glyph) {
                                        let mut chars = mapped.chars();
                                        if let (Some(c), None) = (chars.next(), chars.next()) {
                                            table[code] = Some(c);
                                            multi_map.remove(&(code as u8));
                                        } else {
                                            table[code] = None;
                                            multi_map.insert(code as u8, mapped);
                                        }
                                    }
                                }
                                code += 1;
                            }
                            _ => {}
                        }
                    }
                }
                byte_map = Some(table);
            }
            _ => {}
        }

        FontDecoder {
            to_unicode,
            byte_map,
            multi_map,
            is_identity_cid,
        }
    }
}

struct PageInfo {
    resources: BTreeMap<String, PdfObj>,
    content_streams: Vec<PdfObj>,
    media_box: [f64; 4],
    crop_box: Option<[f64; 4]>,
    rotate: i32,
}

fn merge_resources(
    parent: &BTreeMap<String, PdfObj>,
    child: &BTreeMap<String, PdfObj>,
    doc: &PdfDoc<'_>,
) -> BTreeMap<String, PdfObj> {
    let mut merged = parent.clone();
    for (k, v) in child {
        if matches!(k.as_str(), "Font" | "XObject") {
            let mut sub = merged
                .get(k)
                .and_then(|o| doc.resolve(o))
                .and_then(PdfObj::as_dict)
                .cloned()
                .unwrap_or_default();
            if let Some(child_sub) = doc.resolve(v).and_then(PdfObj::as_dict) {
                for (sk, sv) in child_sub {
                    sub.insert(sk.clone(), sv.clone());
                }
            }
            merged.insert(k.clone(), PdfObj::Dict(sub));
        } else {
            merged.insert(k.clone(), v.clone());
        }
    }
    merged
}

fn parse_obj_header(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let mut i = pos;
    while i < data.len() && data[i].is_ascii_digit() {
        i += 1;
    }
    if i == pos || i - pos > 10 {
        return None;
    }
    let obj_num = std::str::from_utf8(&data[pos..i])
        .ok()?
        .parse::<u32>()
        .ok()?;
    let p2 = skip_ws_and_comments(data, i);
    if p2 == i {
        return None;
    }
    let mut j = p2;
    while j < data.len() && data[j].is_ascii_digit() {
        j += 1;
    }
    if j == p2 || j - p2 > 5 {
        return None;
    }
    let p3 = skip_ws_and_comments(data, j);
    if p3 == j || data.get(p3..p3 + 3) != Some(b"obj") {
        return None;
    }
    if data
        .get(p3 + 3)
        .is_some_and(|&c| !is_pdf_ws(c) && !is_pdf_delim(c))
    {
        return None;
    }
    Some((obj_num, p3 + 3))
}

fn find_stream_end(data: &[u8], stream_start: usize, dict: &BTreeMap<String, PdfObj>) -> usize {
    if let Some(len) = dict.get("Length").and_then(PdfObj::as_int) {
        if len >= 0 {
            let candidate = stream_start.saturating_add(len as usize);
            if candidate <= data.len() {
                let after = skip_ws_and_comments(data, candidate);
                if data.get(after..after + 9) == Some(b"endstream") {
                    return candidate;
                }
            }
        }
    }
    let Some(end_kw) = find_subslice(data, b"endstream", stream_start) else {
        return data.len();
    };
    let mut end = end_kw;
    if end >= stream_start + 2 && &data[end - 2..end] == b"\r\n" {
        end -= 2;
    } else if end > stream_start && matches!(data[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    end
}

// ── Stream Filter Helpers (Predictors, ASCIIHex, ASCII85) ──────────────────────────────────────

fn apply_predictor(input: &[u8], parms: &BTreeMap<String, PdfObj>) -> Option<Vec<u8>> {
    let predictor = parms.get("Predictor").and_then(PdfObj::as_int).unwrap_or(1);
    if predictor <= 1 {
        return None;
    }
    let columns = parms
        .get("Columns")
        .and_then(PdfObj::as_int)
        .unwrap_or(1)
        .max(1) as usize;
    let colors = parms
        .get("Colors")
        .and_then(PdfObj::as_int)
        .unwrap_or(1)
        .clamp(1, 16) as usize;
    let bpc = parms
        .get("BitsPerComponent")
        .and_then(PdfObj::as_int)
        .unwrap_or(8)
        .clamp(1, 16) as usize;
    let bpp = (colors * bpc).div_ceil(8).max(1);
    let row_bytes = (columns * colors * bpc).div_ceil(8);
    if row_bytes == 0 || row_bytes > MAX_SINGLE_STREAM_BYTES {
        return None;
    }

    if predictor == 2 {
        // TIFF Predictor 2 (horizontal differencing, 8-bit)
        if bpc != 8 {
            return None;
        }
        let mut out = input.to_vec();
        for row in out.chunks_mut(row_bytes) {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        return Some(out);
    }

    if predictor >= 10 {
        let stride = row_bytes + 1;
        let mut out = Vec::with_capacity(input.len());
        let mut prev_row = vec![0u8; row_bytes];
        for chunk in input.chunks(stride) {
            if chunk.len() < 2 {
                break;
            }
            let filter_type = chunk[0];
            let src = &chunk[1..];
            let mut row = vec![0u8; src.len()];
            for i in 0..src.len() {
                let raw = src[i];
                let left = if i >= bpp { row[i - bpp] } else { 0 };
                let up = prev_row.get(i).copied().unwrap_or(0);
                let up_left = if i >= bpp {
                    prev_row.get(i - bpp).copied().unwrap_or(0)
                } else {
                    0
                };
                row[i] = match filter_type {
                    0 => raw,
                    1 => raw.wrapping_add(left),
                    2 => raw.wrapping_add(up),
                    3 => raw.wrapping_add(((u16::from(left) + u16::from(up)) / 2) as u8),
                    4 => raw.wrapping_add(paeth_predictor(left, up, up_left)),
                    _ => raw,
                };
            }
            out.extend_from_slice(&row);
            if row.len() == row_bytes {
                prev_row = row;
            }
        }
        return Some(out);
    }

    None
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let a = i32::from(a);
    let b = i32::from(b);
    let c = i32::from(c);
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn decode_ascii_hex(input: &[u8], limit: usize) -> Option<Vec<u8>> {
    let max_nibbles = limit.saturating_mul(2);
    let mut nibbles = Vec::new();
    for &b in input {
        if b == b'>' {
            break;
        }
        if let Some(n) = hex_nibble(b) {
            if nibbles.len() >= max_nibbles {
                return None;
            }
            nibbles.push(n);
        }
    }
    if nibbles.len() % 2 == 1 {
        nibbles.push(0);
    }
    Some(
        nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| (c[0] << 4) | c[1])
            .collect(),
    )
}

fn decode_ascii85(input: &[u8], limit: usize) -> Option<Vec<u8>> {
    const POW85: [u64; 5] = [85 * 85 * 85 * 85, 85 * 85 * 85, 85 * 85, 85, 1];
    let mut out = Vec::new();
    let mut group = [0u64; 5];
    let mut count = 0usize;
    let mut i = 0usize;
    while i < input.len() {
        let b = input[i];
        i += 1;
        if is_pdf_ws(b) {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && count == 0 {
            if out.len().saturating_add(4) > limit {
                return None;
            }
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return None;
        }
        group[count] = u64::from(b - b'!');
        count += 1;
        if count == 5 {
            let val = group[0] * POW85[0]
                + group[1] * POW85[1]
                + group[2] * POW85[2]
                + group[3] * POW85[3]
                + group[4];
            if val > u64::from(u32::MAX) {
                return None;
            }
            if out.len().saturating_add(4) > limit {
                return None;
            }
            out.extend_from_slice(&(val as u32).to_be_bytes());
            count = 0;
        }
    }
    if count == 1 {
        return None;
    }
    if count > 1 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let val = group[0] * POW85[0]
            + group[1] * POW85[1]
            + group[2] * POW85[2]
            + group[3] * POW85[3]
            + group[4];
        if val > u64::from(u32::MAX) {
            return None;
        }
        let extra = count - 1;
        if out.len().saturating_add(extra) > limit {
            return None;
        }
        let bytes = (val as u32).to_be_bytes();
        out.extend_from_slice(&bytes[..extra]);
    }
    Some(out)
}

// ── ToUnicode CMap Parser & Font Decoder ───────────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct BfRangeSegment {
    start: u32,
    end: u32,
    base_start: u32,
    order: u32,
    dst_start: Rc<[u8]>,
}

struct RawBfRange {
    start: u32,
    end: u32,
    order: u32,
    dst_start: Rc<[u8]>,
}

#[derive(Clone, Debug, Default)]
struct ToUnicodeCMap {
    /// Allowed code byte lengths from `begincodespacerange` (or inferred from entries), sorted descending.
    code_lengths: Vec<usize>,
    /// Explicit discrete mappings `(code_byte_len, code_value) -> (order, decoded Unicode string)`.
    map: HashMap<(usize, u32), (u32, String)>,
    /// Compact non-overlapping linear `bfrange` segments per `code_byte_len`, sorted by `start`.
    ranges: HashMap<usize, Vec<BfRangeSegment>>,
}

impl ToUnicodeCMap {
    fn is_empty(&self) -> bool {
        self.map.is_empty() && self.ranges.is_empty()
    }

    fn lookup_range(&self, byte_len: usize, code: u32) -> Option<&BfRangeSegment> {
        let segs = self.ranges.get(&byte_len)?;
        let idx = segs.partition_point(|seg| seg.start <= code);
        let seg = segs.get(idx.checked_sub(1)?)?;
        (code <= seg.end).then_some(seg)
    }

    fn decode(&self, raw: &[u8]) -> String {
        let mut out = String::new();
        let mut i = 0usize;
        while i < raw.len() {
            let mut matched = false;
            for &len in &self.code_lengths {
                if len == 0 || i + len > raw.len() {
                    continue;
                }
                let code = bytes_to_u32(&raw[i..i + len]);
                let map_hit = self.map.get(&(len, code));
                let range_hit = self.lookup_range(len, code);
                match (map_hit, range_hit) {
                    (Some((mo, s)), Some(seg)) => {
                        if *mo >= seg.order {
                            out.push_str(s);
                        } else {
                            push_bfrange_offset(&mut out, &seg.dst_start, code - seg.base_start);
                        }
                        i += len;
                        matched = true;
                        break;
                    }
                    (Some((_, s)), None) => {
                        out.push_str(s);
                        i += len;
                        matched = true;
                        break;
                    }
                    (None, Some(seg)) => {
                        push_bfrange_offset(&mut out, &seg.dst_start, code - seg.base_start);
                        i += len;
                        matched = true;
                        break;
                    }
                    (None, None) => {}
                }
            }
            if !matched {
                // Advance by the smallest known codespace width (e.g. 2 for Identity-H, else 1).
                let step = self
                    .code_lengths
                    .last()
                    .copied()
                    .unwrap_or(1)
                    .min(raw.len() - i)
                    .max(1);
                if step == 1 {
                    if let Some(c) = decode_win_ansi_byte(raw[i]) {
                        out.push(c);
                    }
                }
                i += step;
            }
        }
        out
    }
}

/// Flatten potentially overlapping `bfrange` entries for a single code width into sorted,
/// non-overlapping segments preserving CMap last-definition-wins precedence in O(K log K) time.
fn build_disjoint_bfranges(raw_ranges: &[RawBfRange]) -> Vec<BfRangeSegment> {
    if raw_ranges.is_empty() {
        return Vec::new();
    }
    let mut coords: Vec<u64> = Vec::with_capacity(raw_ranges.len() * 2);
    let mut starts: Vec<usize> = (0..raw_ranges.len()).collect();
    for r in raw_ranges {
        coords.push(u64::from(r.start));
        coords.push(u64::from(r.end) + 1);
    }
    coords.sort_unstable();
    coords.dedup();
    starts.sort_unstable_by_key(|&idx| raw_ranges[idx].start);

    let mut active: BinaryHeap<(u32, usize)> = BinaryHeap::new();
    let mut out: Vec<BfRangeSegment> = Vec::with_capacity(raw_ranges.len());
    let mut start_ptr = 0usize;

    for pair in coords.windows(2) {
        let c0 = pair[0];
        let c1 = pair[1];
        while start_ptr < starts.len() && u64::from(raw_ranges[starts[start_ptr]].start) == c0 {
            let idx = starts[start_ptr];
            active.push((raw_ranges[idx].order, idx));
            start_ptr += 1;
        }
        while let Some(&(_, idx)) = active.peek() {
            if u64::from(raw_ranges[idx].end) < c0 {
                active.pop();
            } else {
                break;
            }
        }
        if let Some(&(_, winner_idx)) = active.peek() {
            let winner = &raw_ranges[winner_idx];
            let seg_start = c0 as u32;
            let seg_end = (c1 - 1) as u32;
            if let Some(prev) = out.last_mut() {
                if prev.order == winner.order && u64::from(prev.end) + 1 == c0 {
                    prev.end = seg_end;
                    continue;
                }
            }
            out.push(BfRangeSegment {
                start: seg_start,
                end: seg_end,
                base_start: winner.start,
                order: winner.order,
                dst_start: Rc::clone(&winner.dst_start),
            });
        }
    }
    out
}

fn push_bfrange_offset(out: &mut String, dst_start: &[u8], offset: u32) {
    if dst_start.is_empty() {
        return;
    }
    if dst_start.len() == 1 {
        out.push(char::from(dst_start[0].wrapping_add(offset as u8)));
        return;
    }
    if dst_start.len() == 2 {
        let unit = u16::from_be_bytes([dst_start[0], dst_start[1]]).wrapping_add(offset as u16);
        out.push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
        return;
    }
    let mut buf = dst_start.to_vec();
    let last = buf.len() - 2;
    let val = u16::from_be_bytes([buf[last], buf[last + 1]]).wrapping_add(offset as u16);
    let [hi, lo] = val.to_be_bytes();
    buf[last] = hi;
    buf[last + 1] = lo;
    out.push_str(&clamp_cmap_value(utf16be_bytes_to_string(&buf)));
}

fn bytes_to_u32(bytes: &[u8]) -> u32 {
    let mut v = 0u32;
    for &b in bytes.iter().take(4) {
        v = (v << 8) | u32::from(b);
    }
    v
}

fn utf16be_bytes_to_string(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    if bytes.len() == 1 {
        return char::from(bytes[0]).to_string();
    }
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_be_bytes(pair))
        .collect();
    String::from_utf16_lossy(&units)
}

#[derive(Debug)]
enum CMapTok {
    Hex(Vec<u8>),
    LBracket,
    RBracket,
    Word(String),
}

fn tokenize_cmap(data: &[u8]) -> Vec<CMapTok> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    while i < data.len() {
        i = skip_ws_and_comments(data, i);
        if i >= data.len() {
            break;
        }
        match data[i] {
            b'<' if data.get(i + 1) == Some(&b'<') => {
                i += 2;
            }
            b'>' if data.get(i + 1) == Some(&b'>') => {
                i += 2;
            }
            b'<' => {
                if let Some((bytes, next)) = parse_hex_bytes(data, i) {
                    tokens.push(CMapTok::Hex(bytes));
                    i = next;
                } else {
                    i += 1;
                }
            }
            b'[' => {
                tokens.push(CMapTok::LBracket);
                i += 1;
            }
            b']' => {
                tokens.push(CMapTok::RBracket);
                i += 1;
            }
            b'(' => {
                if let Some((_, next)) = parse_literal_bytes(data, i) {
                    i = next;
                } else {
                    i += 1;
                }
            }
            b'/' => {
                let (_, next) = parse_name(data, i);
                i = next;
            }
            _ => {
                let start = i;
                while i < data.len() && !is_pdf_ws(data[i]) && !is_pdf_delim(data[i]) {
                    i += 1;
                }
                if i > start {
                    if let Ok(w) = std::str::from_utf8(&data[start..i]) {
                        tokens.push(CMapTok::Word(w.to_owned()));
                    }
                } else {
                    i += 1;
                }
            }
        }
    }
    tokens
}

fn clamp_cmap_value(decoded: String) -> String {
    if decoded.len() <= MAX_CMAP_VALUE_BYTES {
        return decoded;
    }
    let mut cut = MAX_CMAP_VALUE_BYTES;
    while cut > 0 && !decoded.is_char_boundary(cut) {
        cut -= 1;
    }
    decoded[..cut].to_owned()
}

fn parse_tounicode_cmap(data: &[u8], budget: &mut PdfBudget) -> ToUnicodeCMap {
    let tokens = tokenize_cmap(data);
    let mut lengths_set: HashSet<usize> = HashSet::new();
    let mut map: HashMap<(usize, u32), (u32, String)> = HashMap::new();
    let mut raw_ranges: HashMap<usize, Vec<RawBfRange>> = HashMap::new();
    let mut next_order = 0u32;

    let mut i = 0usize;
    'outer: while i < tokens.len() {
        if !budget.check_deadline() || budget.cmap_entries >= MAX_TOTAL_CMAP_ENTRIES {
            if budget.cmap_entries >= MAX_TOTAL_CMAP_ENTRIES {
                budget.truncated = true;
            }
            break;
        }
        let CMapTok::Word(word) = &tokens[i] else {
            i += 1;
            continue;
        };
        match word.as_str() {
            "begincodespacerange" => {
                i += 1;
                while i + 1 < tokens.len() {
                    if matches!(&tokens[i], CMapTok::Word(w) if w == "endcodespacerange") {
                        i += 1;
                        break;
                    }
                    if let (CMapTok::Hex(lo), CMapTok::Hex(hi)) = (&tokens[i], &tokens[i + 1]) {
                        if !lo.is_empty() && lo.len() == hi.len() && lo.len() <= 4 {
                            lengths_set.insert(lo.len());
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            "beginbfchar" => {
                i += 1;
                while i + 1 < tokens.len() {
                    if matches!(&tokens[i], CMapTok::Word(w) if w == "endbfchar") {
                        i += 1;
                        break;
                    }
                    if let (CMapTok::Hex(src), CMapTok::Hex(dst)) = (&tokens[i], &tokens[i + 1]) {
                        if !src.is_empty() && src.len() <= 4 {
                            lengths_set.insert(src.len());
                            let code = bytes_to_u32(src);
                            let dst_slice = &dst[..dst.len().min(MAX_CMAP_VALUE_BYTES * 2)];
                            let decoded = clamp_cmap_value(utf16be_bytes_to_string(dst_slice));
                            if !decoded.is_empty() {
                                if next_order.is_multiple_of(4096) && !budget.check_deadline() {
                                    break 'outer;
                                }
                                if !budget.charge_cmap_entry() {
                                    break 'outer;
                                }
                                map.insert((src.len(), code), (next_order, decoded));
                                next_order = next_order.saturating_add(1);
                            }
                        }
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
            }
            "beginbfrange" => {
                i += 1;
                while i + 2 < tokens.len() {
                    if matches!(&tokens[i], CMapTok::Word(w) if w == "endbfrange") {
                        i += 1;
                        break;
                    }
                    let (CMapTok::Hex(lo), CMapTok::Hex(hi)) = (&tokens[i], &tokens[i + 1]) else {
                        i += 1;
                        continue;
                    };
                    if lo.is_empty() || lo.len() != hi.len() || lo.len() > 4 {
                        i += 2;
                        continue;
                    }
                    let byte_len = lo.len();
                    lengths_set.insert(byte_len);
                    let start = bytes_to_u32(lo);
                    let end = bytes_to_u32(hi);
                    i += 2;

                    match &tokens[i] {
                        CMapTok::Hex(dst_start) => {
                            if end >= start
                                && end - start <= MAX_BFRANGE_SPAN
                                && !dst_start.is_empty()
                                && dst_start.len() <= MAX_CMAP_VALUE_BYTES * 2
                            {
                                if next_order.is_multiple_of(4096) && !budget.check_deadline() {
                                    break 'outer;
                                }
                                if !budget.charge_cmap_entry() {
                                    break 'outer;
                                }
                                raw_ranges.entry(byte_len).or_default().push(RawBfRange {
                                    start,
                                    end,
                                    order: next_order,
                                    dst_start: Rc::from(dst_start.as_slice()),
                                });
                                next_order = next_order.saturating_add(1);
                            }
                            i += 1;
                        }
                        CMapTok::LBracket => {
                            i += 1;
                            let mut code = start;
                            while i < tokens.len() {
                                match &tokens[i] {
                                    CMapTok::RBracket => {
                                        i += 1;
                                        break;
                                    }
                                    CMapTok::Hex(dst) => {
                                        if code <= end && code - start <= MAX_BFRANGE_SPAN {
                                            let dst_slice =
                                                &dst[..dst.len().min(MAX_CMAP_VALUE_BYTES * 2)];
                                            let decoded = clamp_cmap_value(
                                                utf16be_bytes_to_string(dst_slice),
                                            );
                                            if !decoded.is_empty() {
                                                if next_order.is_multiple_of(4096)
                                                    && !budget.check_deadline()
                                                {
                                                    break 'outer;
                                                }
                                                if !budget.charge_cmap_entry() {
                                                    break 'outer;
                                                }
                                                map.insert((byte_len, code), (next_order, decoded));
                                                next_order = next_order.saturating_add(1);
                                            }
                                            code = code.saturating_add(1);
                                        }
                                        i += 1;
                                    }
                                    _ => {
                                        i += 1;
                                    }
                                }
                            }
                        }
                        _ => {
                            i += 1;
                        }
                    }
                }
            }
            _ => {
                i += 1;
            }
        }
    }

    let ranges: HashMap<usize, Vec<BfRangeSegment>> = raw_ranges
        .into_iter()
        .map(|(byte_len, raw)| (byte_len, build_disjoint_bfranges(&raw)))
        .filter(|(_, segs)| !segs.is_empty())
        .collect();

    let mut code_lengths: Vec<usize> = lengths_set.into_iter().collect();
    // Try longer codes before shorter codes when decoding mixed-width CMaps.
    code_lengths.sort_unstable_by(|a, b| b.cmp(a));
    if code_lengths.is_empty() {
        code_lengths.push(1);
    }
    ToUnicodeCMap {
        code_lengths,
        map,
        ranges,
    }
}

#[derive(Clone, Debug, Default)]
struct FontDecoder {
    to_unicode: Option<ToUnicodeCMap>,
    byte_map: Option<[Option<char>; 256]>,
    multi_map: HashMap<u8, String>,
    is_identity_cid: bool,
}

impl FontDecoder {
    fn decode(&self, raw: &[u8]) -> String {
        if let Some(cmap) = &self.to_unicode {
            return cmap.decode(raw);
        }
        if let Some(table) = &self.byte_map {
            let mut out = String::with_capacity(raw.len());
            for &b in raw {
                if let Some(s) = self.multi_map.get(&b) {
                    out.push_str(s);
                } else if let Some(c) = table[usize::from(b)] {
                    out.push(c);
                } else if matches!(b, b'\n' | b'\r' | b'\t') {
                    out.push(b as char);
                }
            }
            return out;
        }
        if raw.len() >= 2 && raw[0] == 0xfe && raw[1] == 0xff {
            return utf16be_bytes_to_string(&raw[2..]);
        }
        if self.is_identity_cid && raw.len() >= 2 && raw.len().is_multiple_of(2) {
            let candidate = utf16be_bytes_to_string(raw);
            if candidate
                .chars()
                .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t'))
            {
                return candidate;
            }
        }
        decode_win_ansi_bytes(raw)
    }
}

fn decode_win_ansi_byte(b: u8) -> Option<char> {
    match b {
        0x09 | 0x0a | 0x0d => Some(b as char),
        0x20..=0x7e | 0xa0..=0xff => Some(b as char),
        0x80 => Some('\u{20AC}'), // €
        0x82 => Some('\u{201A}'), // ‚
        0x83 => Some('\u{0192}'), // ƒ
        0x84 => Some('\u{201E}'), // „
        0x85 => Some('\u{2026}'), // …
        0x86 => Some('\u{2020}'), // †
        0x87 => Some('\u{2021}'), // ‡
        0x88 => Some('\u{02C6}'), // ˆ
        0x89 => Some('\u{2030}'), // ‰
        0x8A => Some('\u{0160}'), // Š
        0x8B => Some('\u{2039}'), // ‹
        0x8C => Some('\u{0152}'), // Œ
        0x8E => Some('\u{017D}'), // Ž
        0x91 => Some('\u{2018}'), // ‘
        0x92 => Some('\u{2019}'), // ’
        0x93 => Some('\u{201C}'), // “
        0x94 => Some('\u{201D}'), // ”
        0x95 => Some('\u{2022}'), // •
        0x96 => Some('\u{2013}'), // –
        0x97 => Some('\u{2014}'), // —
        0x98 => Some('\u{02DC}'), // ˜
        0x99 => Some('\u{2122}'), // ™
        0x9A => Some('\u{0161}'), // š
        0x9B => Some('\u{203A}'), // ›
        0x9C => Some('\u{0153}'), // œ
        0x9E => Some('\u{017E}'), // ž
        0x9F => Some('\u{0178}'), // Ÿ
        _ => None,
    }
}

fn decode_win_ansi_bytes(raw: &[u8]) -> String {
    let mut out = String::with_capacity(raw.len());
    for &b in raw {
        if let Some(c) = decode_win_ansi_byte(b) {
            out.push(c);
        }
    }
    out
}

fn win_ansi_table() -> [Option<char>; 256] {
    let mut t = [None; 256];
    for (i, slot) in t.iter_mut().enumerate() {
        *slot = decode_win_ansi_byte(i as u8);
    }
    t
}

fn mac_roman_table() -> [Option<char>; 256] {
    let mut t = [None; 256];
    for (i, slot) in t.iter_mut().enumerate().take(0x7f).skip(0x20) {
        *slot = Some(i as u8 as char);
    }
    const HIGH: [char; 128] = [
        'Ä', 'Å', 'Ç', 'É', 'Ñ', 'Ö', 'Ü', 'á', 'à', 'â', 'ä', 'ã', 'å', 'ç', 'é', 'è', 'ê', 'ë',
        'í', 'ì', 'î', 'ï', 'ñ', 'ó', 'ò', 'ô', 'ö', 'õ', 'ú', 'ù', 'û', 'ü', '†', '°', '¢', '£',
        '§', '•', '¶', 'ß', '®', '©', '™', '´', '¨', '≠', 'Æ', 'Ø', '∞', '±', '≤', '≥', '¥', 'µ',
        '∂', '∑', '∏', 'π', '∫', 'ª', 'º', 'Ω', 'æ', 'ø', '¿', '¡', '¬', '√', 'ƒ', '≈', '∆', '«',
        '»', '…', '\u{00A0}', 'À', 'Ã', 'Õ', 'Œ', 'œ', '–', '—', '“', '”', '‘', '’', '÷', '◊', 'ÿ',
        'Ÿ', '⁄', '€', '‹', '›', 'ﬁ', 'ﬂ', '‡', '·', '‚', '„', '‰', 'Â', 'Ê', 'Á', 'Ë', 'È', 'Í',
        'Î', 'Ï', 'Ì', 'Ó', 'Ô', '\u{F8FF}', 'Ò', 'Ú', 'Û', 'Ù', 'ı', 'ˆ', '˜', '¯', '˘', '˙', '˚',
        '¸', '˝', '˛', 'ˇ',
    ];
    for (offset, &ch) in HIGH.iter().enumerate() {
        t[0x80 + offset] = Some(ch);
    }
    t
}

fn base_encoding_table(name: &str) -> Option<[Option<char>; 256]> {
    match name {
        "WinAnsiEncoding" | "StandardEncoding" | "PDFDocEncoding" => Some(win_ansi_table()),
        "MacRomanEncoding" | "MacExpertEncoding" => Some(mac_roman_table()),
        _ => None,
    }
}

/// Map standard Adobe Glyph List names, `uniXXXX`, `uXXXX`, and PostScript `afii10xxx` Cyrillic
/// glyph names to Unicode strings.
fn glyph_name_to_unicode(name: &str) -> Option<String> {
    let base = name.split('.').next().unwrap_or(name);
    if base.is_empty() || base == ".notdef" {
        return None;
    }
    // Single ASCII letter or digit glyph name (e.g. `A`, `z`).
    if base.len() == 1 {
        let b = base.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(base.to_owned());
        }
    }
    // `uniXXXX` or `uniXXXXYYYY`
    if let Some(hex) = base.strip_prefix("uni") {
        if !hex.is_empty() && hex.len() % 4 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let units: Vec<u16> = hex
                .as_bytes()
                .as_chunks::<4>()
                .0
                .iter()
                .filter_map(|chunk| u16::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok())
                .collect();
            if !units.is_empty() {
                return Some(String::from_utf16_lossy(&units));
            }
        }
    }
    // `uXXXX` / `uXXXXX`
    if let Some(hex) = base.strip_prefix('u') {
        if (4..=6).contains(&hex.len()) && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                if let Some(c) = char::from_u32(cp) {
                    return Some(c.to_string());
                }
            }
        }
    }
    // Classic PostScript Cyrillic `afii10017..afii10193`
    if let Some(num) = base
        .strip_prefix("afii")
        .and_then(|s| s.parse::<u32>().ok())
    {
        if let Some(ch) = afii_cyrillic_char(num) {
            return Some(ch.to_string());
        }
    }
    let mapped = match base {
        "space" | "nbspace" | "nonbreakingspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" | "sfthyphen" | "softhyphen" => "-",
        "minus" => "−",
        "period" => ".",
        "slash" | "fraction" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        "endash" => "–",
        "emdash" => "—",
        "quoteleft" => "‘",
        "quoteright" => "’",
        "quotedblleft" => "“",
        "quotedblright" => "”",
        "quotedblbase" => "„",
        "guillemotleft" => "«",
        "guillemotright" => "»",
        "ellipsis" => "…",
        "bullet" | "periodcentered" => "•",
        "degree" => "°",
        "plusminus" => "±",
        "multiply" => "×",
        "divide" => "÷",
        "section" => "§",
        "copyright" => "©",
        "registered" => "®",
        "trademark" => "™",
        "Euro" => "€",
        "sterling" => "£",
        "yen" => "¥",
        "mu" => "µ",
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ε",
        "theta" => "θ",
        "lambda" => "λ",
        "pi" => "π",
        "rho" => "ρ",
        "sigma" => "σ",
        "tau" => "τ",
        "phi" => "φ",
        "omega" => "ω",
        "Delta" => "Δ",
        "Sigma" | "summation" => "Σ",
        "Omega" => "Ω",
        "lessequal" => "≤",
        "greaterequal" => "≥",
        "notequal" => "≠",
        "approxequal" => "≈",
        "infinity" => "∞",
        "integral" => "∫",
        "radical" => "√",
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        "numero" | "afii61352" => "№",
        _ => return None,
    };
    Some(mapped.to_owned())
}

fn afii_cyrillic_char(num: u32) -> Option<char> {
    match num {
        // А..Е (10017..10022), Ё (10023), Ж..Я (10024..10049)
        10017..=10022 => char::from_u32(0x0410 + (num - 10017)),
        10023 => Some('Ё'),
        10024..=10049 => char::from_u32(0x0416 + (num - 10024)),
        // а..е (10065..10070), ё (10071), ж..я (10072..10097)
        10065..=10070 => char::from_u32(0x0430 + (num - 10065)),
        10071 => Some('ё'),
        10072..=10097 => char::from_u32(0x0436 + (num - 10072)),
        _ => None,
    }
}

// ── Content Stream Interpreter ─────────────────────────────────────────────────────────────────

#[derive(Debug)]
enum OpOperand {
    Num(f64),
    Name(String),
    Str(Vec<u8>),
    Array(Vec<TjItem>),
}

#[derive(Debug)]
enum TjItem {
    Str(Vec<u8>),
    Num(f64),
}

struct StreamExtractCtx<'a, 'b> {
    doc: &'a PdfDoc<'a>,
    font_cache: &'b mut HashMap<u32, FontDecoder>,
    budget: &'b mut PdfBudget,
    xobject_stack: Vec<u32>,
    depth: usize,
}

impl StreamExtractCtx<'_, '_> {
    fn extract_stream(
        &mut self,
        stream: &[u8],
        fonts: &HashMap<String, FontDecoder>,
        xobjects: &HashMap<String, PdfObj>,
        out: &mut String,
    ) {
        let mut idx = 0usize;
        let mut in_text = false;
        let mut operands: Vec<OpOperand> = Vec::new();
        let mut font_stack: Vec<(Option<String>, f64)> = Vec::new();
        let mut current_font: Option<String> = None;
        let mut current_font_size: f64 = 12.0;
        let mut cur_x: f64 = 0.0;
        let mut cur_y: f64 = 0.0;
        let mut leading: f64 = 0.0;
        let mut has_emitted_in_bt = false;
        let mut ops_seen = 0usize;

        let default_font = FontDecoder::default();

        while idx < stream.len() {
            if self.budget.text_exhausted() {
                self.budget.truncated = true;
                break;
            }
            ops_seen += 1;
            if ops_seen.is_multiple_of(512) && self.budget.is_exhausted() {
                break;
            }
            idx = skip_ws_and_comments(stream, idx);
            if idx >= stream.len() {
                break;
            }
            let b = stream[idx];
            match b {
                b'(' => {
                    if let Some((bytes, next)) = parse_literal_bytes(stream, idx) {
                        operands.push(OpOperand::Str(bytes));
                        idx = next;
                        continue;
                    }
                    idx += 1;
                }
                b'<' if stream.get(idx + 1) == Some(&b'<') => {
                    // Inline dictionary (e.g. BDC properties): skip cleanly.
                    if let Some((_, next)) = parse_obj(stream, idx, 0) {
                        idx = next;
                    } else {
                        idx += 2;
                    }
                }
                b'<' => {
                    if let Some((bytes, next)) = parse_hex_bytes(stream, idx) {
                        operands.push(OpOperand::Str(bytes));
                        idx = next;
                        continue;
                    }
                    idx += 1;
                }
                b'[' => {
                    let (items, next) = parse_tj_array(stream, idx);
                    operands.push(OpOperand::Array(items));
                    idx = next;
                }
                b'/' => {
                    let (name, next) = parse_name(stream, idx);
                    operands.push(OpOperand::Name(name));
                    idx = next;
                }
                b'0'..=b'9' | b'-' | b'+' | b'.' => {
                    let start = idx;
                    idx += 1;
                    while idx < stream.len()
                        && !is_pdf_ws(stream[idx])
                        && !is_pdf_delim(stream[idx])
                    {
                        idx += 1;
                    }
                    if let Ok(num) = std::str::from_utf8(&stream[start..idx])
                        .unwrap_or("")
                        .parse::<f64>()
                    {
                        operands.push(OpOperand::Num(num));
                    }
                }
                _ => {
                    let start = idx;
                    while idx < stream.len()
                        && !is_pdf_ws(stream[idx])
                        && !is_pdf_delim(stream[idx])
                    {
                        idx += 1;
                    }
                    if idx == start {
                        idx += 1;
                        continue;
                    }
                    let op = &stream[start..idx];
                    match op {
                        b"q" => {
                            font_stack.push((current_font.clone(), current_font_size));
                        }
                        b"Q" => {
                            if let Some((f, sz)) = font_stack.pop() {
                                current_font = f;
                                current_font_size = sz;
                            }
                        }
                        b"BT" => {
                            in_text = true;
                            cur_x = 0.0;
                            cur_y = 0.0;
                            has_emitted_in_bt = false;
                        }
                        b"ET" => {
                            if in_text && !out.is_empty() && !out.ends_with('\n') {
                                let _ = self.budget.push_char(out, '\n');
                            }
                            in_text = false;
                        }
                        b"Tf" => {
                            if operands.len() >= 2 {
                                if let OpOperand::Num(sz) = operands[operands.len() - 1] {
                                    if sz.is_finite() && sz.abs() > 0.1 {
                                        current_font_size = sz.abs();
                                    }
                                }
                                if let OpOperand::Name(name) = &operands[operands.len() - 2] {
                                    current_font = Some(name.clone());
                                }
                            }
                        }
                        b"TL" => {
                            if let Some(OpOperand::Num(l)) = operands.last() {
                                leading = *l;
                            }
                        }
                        b"Td" | b"TD" if in_text => {
                            if operands.len() >= 2 {
                                if let (OpOperand::Num(tx), OpOperand::Num(ty)) =
                                    (&operands[operands.len() - 2], &operands[operands.len() - 1])
                                {
                                    if op == b"TD" {
                                        leading = -ty;
                                    }
                                    let dy = ty.abs();
                                    if has_emitted_in_bt {
                                        if dy > current_font_size * 0.35 {
                                            if !out.ends_with('\n') && !out.is_empty() {
                                                let _ = self.budget.push_char(out, '\n');
                                            }
                                        } else if tx.abs() > current_font_size * 0.25
                                            && !out.is_empty()
                                            && !out.ends_with([' ', '\n', '\t'])
                                        {
                                            let _ = self.budget.push_char(out, ' ');
                                        }
                                    }
                                    cur_x += tx;
                                    cur_y += ty;
                                }
                            }
                        }
                        b"Tm" if in_text => {
                            if operands.len() >= 6 {
                                if let (OpOperand::Num(e), OpOperand::Num(f)) =
                                    (&operands[operands.len() - 2], &operands[operands.len() - 1])
                                {
                                    if has_emitted_in_bt {
                                        let dy = (f - cur_y).abs();
                                        if dy > current_font_size * 0.35 {
                                            if !out.ends_with('\n') && !out.is_empty() {
                                                let _ = self.budget.push_char(out, '\n');
                                            }
                                        } else if (*e - cur_x).abs() > current_font_size * 0.25
                                            && !out.is_empty()
                                            && !out.ends_with([' ', '\n', '\t'])
                                        {
                                            let _ = self.budget.push_char(out, ' ');
                                        }
                                    }
                                    cur_x = *e;
                                    cur_y = *f;
                                }
                            }
                        }
                        b"T*" if in_text => {
                            cur_y -= leading;
                            if has_emitted_in_bt && !out.ends_with('\n') && !out.is_empty() {
                                let _ = self.budget.push_char(out, '\n');
                            }
                        }
                        b"Tj" if in_text => {
                            if let Some(OpOperand::Str(raw)) = operands.pop() {
                                let decoder = current_font
                                    .as_deref()
                                    .and_then(|n| fonts.get(n))
                                    .unwrap_or(&default_font);
                                let decoded = decoder.decode(&raw);
                                if !decoded.is_empty() {
                                    let ok = self.budget.push_text(out, &decoded);
                                    has_emitted_in_bt = true;
                                    if !ok {
                                        break;
                                    }
                                }
                            }
                        }
                        b"TJ" if in_text => {
                            if let Some(OpOperand::Array(items)) = operands.pop() {
                                let decoder = current_font
                                    .as_deref()
                                    .and_then(|n| fonts.get(n))
                                    .unwrap_or(&default_font);
                                for item in items {
                                    match item {
                                        TjItem::Str(raw) => {
                                            let decoded = decoder.decode(&raw);
                                            if !decoded.is_empty() {
                                                let ok = self.budget.push_text(out, &decoded);
                                                has_emitted_in_bt = true;
                                                if !ok {
                                                    break;
                                                }
                                            }
                                        }
                                        TjItem::Num(adjust) => {
                                            if adjust <= -120.0
                                                && !out.is_empty()
                                                && !out.ends_with([' ', '\n', '\t'])
                                                && !self.budget.push_char(out, ' ')
                                            {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        b"'" | b"\"" if in_text => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                let _ = self.budget.push_char(out, '\n');
                            }
                            if let Some(OpOperand::Str(raw)) = operands.pop() {
                                let decoder = current_font
                                    .as_deref()
                                    .and_then(|n| fonts.get(n))
                                    .unwrap_or(&default_font);
                                let decoded = decoder.decode(&raw);
                                if !decoded.is_empty() {
                                    let ok = self.budget.push_text(out, &decoded);
                                    has_emitted_in_bt = true;
                                    if !ok {
                                        break;
                                    }
                                }
                            }
                        }
                        b"Do" if self.depth < MAX_XOBJECT_DEPTH => {
                            if let Some(OpOperand::Name(name)) = operands.pop() {
                                if !self.budget.charge_do_call() {
                                    break;
                                }
                                if let Some(xobj_ref) = xobjects.get(&name) {
                                    if let Some((xobj_id, PdfObj::Stream { dict, .. })) =
                                        self.doc.resolve_with_id(xobj_ref)
                                    {
                                        if dict.get("Subtype").and_then(PdfObj::as_name)
                                            == Some("Form")
                                        {
                                            if let Some(id) = xobj_id {
                                                if self.xobject_stack.contains(&id) {
                                                    operands.clear();
                                                    continue;
                                                }
                                            }
                                            if let Some(form_bytes) =
                                                self.doc.decode_object_stream(xobj_ref, self.budget)
                                            {
                                                if !self.budget.charge_interpreted(form_bytes.len())
                                                {
                                                    break;
                                                }
                                                let form_res = dict
                                                    .get("Resources")
                                                    .and_then(|r| self.doc.resolve(r))
                                                    .and_then(PdfObj::as_dict);
                                                let own_fonts = form_res
                                                    .filter(|r| r.contains_key("Font"))
                                                    .map(|r| {
                                                        self.doc.resolve_font_map(
                                                            r,
                                                            self.font_cache,
                                                            self.budget,
                                                        )
                                                    });
                                                let own_xobjs = form_res
                                                    .filter(|r| r.contains_key("XObject"))
                                                    .map(|r| self.doc.resolve_xobjects(r));
                                                let active_fonts =
                                                    own_fonts.as_ref().unwrap_or(fonts);
                                                let active_xobjs =
                                                    own_xobjs.as_ref().unwrap_or(xobjects);
                                                if let Some(id) = xobj_id {
                                                    self.xobject_stack.push(id);
                                                }
                                                self.depth += 1;
                                                self.extract_stream(
                                                    &form_bytes,
                                                    active_fonts,
                                                    active_xobjs,
                                                    out,
                                                );
                                                self.depth -= 1;
                                                if xobj_id.is_some() {
                                                    self.xobject_stack.pop();
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
            }
        }
    }
}

fn parse_tj_array(data: &[u8], start_bracket: usize) -> (Vec<TjItem>, usize) {
    let mut idx = start_bracket + 1;
    let mut items = Vec::new();
    while idx < data.len() {
        idx = skip_ws_and_comments(data, idx);
        if idx >= data.len() {
            break;
        }
        match data[idx] {
            b']' => {
                idx += 1;
                break;
            }
            b'(' => {
                if let Some((bytes, next)) = parse_literal_bytes(data, idx) {
                    items.push(TjItem::Str(bytes));
                    idx = next;
                } else {
                    break;
                }
            }
            b'<' if data.get(idx + 1) != Some(&b'<') => {
                if let Some((bytes, next)) = parse_hex_bytes(data, idx) {
                    items.push(TjItem::Str(bytes));
                    idx = next;
                } else {
                    break;
                }
            }
            b'0'..=b'9' | b'-' | b'+' | b'.' => {
                let start = idx;
                idx += 1;
                while idx < data.len() && !is_pdf_ws(data[idx]) && !is_pdf_delim(data[idx]) {
                    idx += 1;
                }
                if let Ok(num) = std::str::from_utf8(&data[start..idx])
                    .unwrap_or("")
                    .parse::<f64>()
                {
                    items.push(TjItem::Num(num));
                }
            }
            _ => {
                idx += 1;
            }
        }
    }
    (items, idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wrap raw bytes into a valid RFC 1950 zlib stream using stored DEFLATE blocks (no external
    /// compressor required in tests).
    fn zlib_store(data: &[u8]) -> Vec<u8> {
        let mut out = vec![0x78u8, 0x01];
        let mut pos = 0usize;
        loop {
            let chunk_len = (data.len() - pos).min(65535);
            let is_final = pos + chunk_len >= data.len();
            out.push(u8::from(is_final));
            let len16 = chunk_len as u16;
            out.extend_from_slice(&len16.to_le_bytes());
            out.extend_from_slice(&(!len16).to_le_bytes());
            out.extend_from_slice(&data[pos..pos + chunk_len]);
            pos += chunk_len;
            if is_final {
                break;
            }
        }
        let mut s1: u32 = 1;
        let mut s2: u32 = 0;
        for &b in data {
            s1 = (s1 + u32::from(b)) % 65521;
            s2 = (s2 + s1) % 65521;
        }
        let adler = (s2 << 16) | s1;
        out.extend_from_slice(&adler.to_be_bytes());
        out
    }

    fn build_pdf(objects: &[(u32, Vec<u8>)], root_id: u32) -> Vec<u8> {
        let mut pdf = b"%PDF-1.5\n".to_vec();
        for (id, body) in objects {
            pdf.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
            pdf.extend_from_slice(body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        pdf.extend_from_slice(format!("trailer\n<< /Root {root_id} 0 R >>\n%%EOF\n").as_bytes());
        pdf
    }

    fn stream_obj(dict_entries: &str, payload: &[u8]) -> Vec<u8> {
        let mut v =
            format!("<< {dict_entries} /Length {} >>\nstream\n", payload.len()).into_bytes();
        v.extend_from_slice(payload);
        v.extend_from_slice(b"\nendstream");
        v
    }

    #[test]
    fn decodes_shifted_subset_type0_cid_font_with_tounicode_cmap_and_cyrillic() {
        // Simulates a Word/LaTeX PDF where glyph codes 0x0001..0x000B are shifted away from ASCII
        // and include both Latin, ligatures (`fi`), and Russian Cyrillic via ToUnicode CMap.
        let cmap = br#"
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
3 beginbfchar
<0001> <0053>
<0002> <006C>
<000A> <00660069>
endbfchar
2 beginbfrange
<0003> <0005> <006F>
<0010> <0012> [<0411> <043B> <0430>]
endbfrange
endcmap
end
end
"#;
        // 0001='S', 0002='l', 0003='o', 0004='p', 0005='q' (wait: o+1=p, o+2=q), 000A="fi"
        // Let's also map 0006='e' cleanly in bfchar via a second test token, and check:
        // <0001000200030004> -> "Slop", <000A> -> "fi", <001000110012> -> "Бла"
        let content = b"BT\n/F1 12 Tf\n10 700 Td\n[<0001000200030004> -180 <000A> -200 <001000110012>] TJ\nET\n";
        let cmap_z = zlib_store(cmap);
        let content_z = zlib_store(content);

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>".to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 5 0 R >>"
                        .to_vec(),
                ),
                (5, stream_obj("/Filter /FlateDecode", &cmap_z)),
                (6, stream_obj("/Filter /FlateDecode", &content_z)),
            ],
            1,
        );

        let pages = extract_pdf_pages_pure_rust(&pdf);
        assert_eq!(pages.len(), 1);
        assert_eq!(pages[0], "Slop fi Бла");
    }

    #[test]
    fn decodes_custom_differences_encoding_including_afii_cyrillic_and_uni_glyphs() {
        // Shifted 1-byte encoding where bytes 1..6 map to Russian & math symbols via /Differences.
        let content = b"BT\n/F1 11 Tf\n(\x01\x02\x03\x04\x05\x06) Tj\nET\n";
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>".to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Font /Subtype /Type1 /Encoding 5 0 R >>".to_vec(),
                ),
                (
                    5,
                    b"<< /Type /Encoding /BaseEncoding /WinAnsiEncoding /Differences [1 /afii10017 /afii10070 /uni0416 /degree /plusminus /fi] >>".to_vec(),
                ),
                (6, stream_obj("", content)),
            ],
            1,
        );

        let pages = extract_pdf_pages_pure_rust(&pdf);
        assert_eq!(pages, vec!["АеЖ°±fi"]);
    }

    #[test]
    fn unpacks_pdf15_objstm_and_orders_pages_with_form_xobject_and_font_switching() {
        // Put Page 1 (obj 3), Page 2 (obj 4), and Font F1 (obj 5) inside a compressed /ObjStm (obj 10),
        // while Page 2 appears before Page 1 in object order, and Page 1 invokes a Form XObject.
        let obj3 = b"<< /Type /Page /Parent 2 0 R /Contents 7 0 R /Resources << /XObject << /Fm1 9 0 R >> >> >>";
        let obj4 = b"<< /Type /Page /Parent 2 0 R /Contents 8 0 R >>";
        let obj5 = b"<< /Type /Font /Subtype /TrueType /ToUnicode 6 0 R >>";
        let off3 = 0usize;
        let off4 = obj3.len() + 1;
        let off5 = off4 + obj4.len() + 1;
        let header = format!("3 {off3} 4 {off4} 5 {off5}\n");
        let first = header.len();
        let mut objstm_raw = header.into_bytes();
        objstm_raw.extend_from_slice(obj3);
        objstm_raw.push(b'\n');
        objstm_raw.extend_from_slice(obj4);
        objstm_raw.push(b'\n');
        objstm_raw.extend_from_slice(obj5);
        let objstm_z = zlib_store(&objstm_raw);

        let cmap = b"1 begincodespacerange\n<00> <FF>\nendcodespacerange\n1 beginbfrange\n<01> <03> <0041>\nendbfrange\n";
        let page1_content = b"BT /F1 12 Tf 0 700 Td (\x01\x02\x03) Tj ET\n/Fm1 Do\n";
        let page2_content = b"BT /F2 12 Tf 0 700 Td (Second page) Tj 0 -16 Td (Line two) Tj ET\n";
        let form_content = b"BT /F2 10 Tf 0 0 Td (From form) Tj ET\n";

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                // Inherited Resources on `/Pages` supplies `/F1` and `/F2` to both pages!
                (
                    2,
                    b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /Resources << /Font << /F1 5 0 R /F2 11 0 R >> >> >>".to_vec(),
                ),
                (6, stream_obj("", cmap)),
                (7, stream_obj("", page1_content)),
                (8, stream_obj("", page2_content)),
                (9, stream_obj("/Type /XObject /Subtype /Form", form_content)),
                (
                    10,
                    stream_obj(
                        &format!("/Type /ObjStm /N 3 /First {first} /Filter /FlateDecode"),
                        &objstm_z,
                    ),
                ),
                (
                    11,
                    b"<< /Type /Font /Subtype /Type1 /Encoding /WinAnsiEncoding >>".to_vec(),
                ),
            ],
            1,
        );

        let pages = extract_pdf_pages_pure_rust(&pdf);
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0], "ABC\nFrom form");
        assert_eq!(pages[1], "Second page\nLine two");
    }

    #[test]
    fn handles_same_line_td_as_space_and_vertical_td_as_newline() {
        let content =
            b"BT /F1 12 Tf 100 700 Td (Three-Dimensional) Tj 110 0 Td (Analysis) Tj 0 -18 Td (Blagodatnoe) Tj ET\n";
        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
                ),
                (4, stream_obj("", content)),
            ],
            1,
        );
        let pages = extract_pdf_pages_pure_rust(&pdf);
        assert_eq!(pages, vec!["Three-Dimensional Analysis\nBlagodatnoe"]);
    }

    #[test]
    fn handles_wide_tounicode_cmap_bfrange_without_expansion_blowup() {
        // 400 bfrange entries spanning 65,536 codes each (~26M logical codes).
        // Compact range storage keeps memory O(ranges) without truncating multi-font CJK CMaps.
        let mut cmap = String::from(
            "1 begincodespacerange\n<00000000> <FFFFFFFF>\nendcodespacerange\n400 beginbfrange\n",
        );
        for prefix in 0..400u32 {
            cmap.push_str(&format!("<{prefix:04X}0000> <{prefix:04X}FFFF> <0041>\n"));
        }
        cmap.push_str("endbfrange\n");
        let cmap_z = zlib_store(cmap.as_bytes());
        // Decode codes from both the first range (0x0000_0000 -> 'A') and last range (0x018F_0001 -> 'B').
        let content = b"BT /F1 12 Tf <00000000018F0001> Tj ET\n";

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 6 0 R >>".to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Font /Subtype /Type0 /Encoding /Identity-H /ToUnicode 5 0 R >>"
                        .to_vec(),
                ),
                (5, stream_obj("/Filter /FlateDecode", &cmap_z)),
                (6, stream_obj("", content)),
            ],
            1,
        );

        let started = Instant::now();
        let res = extract_pdf_pure_rust_full(&pdf);
        assert!(
            !res.truncated,
            "compact bfrange storage should handle 400 wide ranges without truncating"
        );
        assert!(
            started.elapsed().as_secs() < 2,
            "wide bfrange CMap took too long: {:?}",
            started.elapsed()
        );
        assert_eq!(res.pages, vec!["AB"]);
    }

    #[test]
    fn bfrange_preserves_overlap_precedence_and_enforces_entry_budget() {
        // Test overlapping bfrange + bfchar last-definition-wins precedence and multi-unit UTF-16BE tail increment.
        let cmap_data = br#"
1 begincodespacerange
<0000> <FFFF>
endcodespacerange
1 beginbfrange
<0001> <0006> <0041>
endbfrange
1 beginbfchar
<0003> <0058>
endbfchar
1 beginbfrange
<0004> <0005> <0061>
endbfrange
1 beginbfrange
<0010> <0011> <00460069>
endbfrange
"#;
        let mut budget = PdfBudget::new();
        let cmap = parse_tounicode_cmap(cmap_data, &mut budget);
        assert!(!budget.truncated);
        // 0001='A', 0002='B', 0003='X' (bfchar override), 0004='a', 0005='b' (later bfrange override),
        // 0006='F' (first bfrange resumes at offset 5), 0010="Fi", 0011="Fj".
        let raw = [
            0x00, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00, 0x05, 0x00, 0x06, 0x00, 0x10,
            0x00, 0x11,
        ];
        assert_eq!(cmap.decode(&raw), "ABXabFFiFj");

        // Verify entry budget still caps pathological CMap entry counts and marks truncation.
        let mut tight_budget = PdfBudget::new();
        tight_budget.cmap_entries = MAX_TOTAL_CMAP_ENTRIES - 2;
        let capped = parse_tounicode_cmap(cmap_data, &mut tight_budget);
        assert!(tight_budget.truncated);
        assert_eq!(capped.decode(&[0x00, 0x01, 0x00, 0x03]), "AX");
        // Third entry (<0004> <0005> <0061>) was dropped after budget exhaustion, so 0004 stays 'D' from first range.
        assert_eq!(capped.decode(&[0x00, 0x04]), "D");
    }

    #[test]
    fn caches_and_caps_repeated_flate_contents_references() {
        // Single ~2 MB stream referenced 32 times in `/Contents [4 0 R x32]` (~64 MB uncapped).
        let mut payload = b"BT /F1 12 Tf (".to_vec();
        payload.resize(2 * 1024 * 1024, b'X');
        payload.extend_from_slice(b") Tj ET\n");
        let compressed = zlib_store(&payload);
        let refs = std::iter::repeat_n("4 0 R", 32)
            .collect::<Vec<_>>()
            .join(" ");
        let page_dict = format!("<< /Type /Page /Parent 2 0 R /Contents [{refs}] >>");

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (3, page_dict.into_bytes()),
                (4, stream_obj("/Filter /FlateDecode", &compressed)),
            ],
            1,
        );

        let started = Instant::now();
        let res = extract_pdf_pure_rust_full(&pdf);
        assert!(
            res.truncated,
            "expected repeated /Contents stream bomb to trigger truncation"
        );
        assert!(
            res.pages.iter().map(String::len).sum::<usize>() <= MAX_TOTAL_TEXT_BYTES,
            "output exceeded MAX_TOTAL_TEXT_BYTES"
        );
        assert!(
            started.elapsed().as_secs() < 5,
            "repeated /Contents bomb took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn stops_exponential_form_xobject_recursion_and_fanout_bomb() {
        // Case A: direct self-recursion (/Fm1 calls /Fm1 8 times).
        let self_form =
            b"BT (hi) Tj ET\n/Fm1 Do /Fm1 Do /Fm1 Do /Fm1 Do /Fm1 Do /Fm1 Do /Fm1 Do /Fm1 Do\n";
        let self_pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                ),
                (4, stream_obj("", b"/Fm1 Do\n")),
                (
                    5,
                    stream_obj(
                        "/Type /XObject /Subtype /Form /Resources << /XObject << /Fm1 5 0 R >> >>",
                        self_form,
                    ),
                ),
            ],
            1,
        );
        let started = Instant::now();
        let res_self = extract_pdf_pure_rust_full(&self_pdf);
        assert_eq!(res_self.pages, vec!["hi"]);
        assert!(
            started.elapsed().as_secs() < 2,
            "self-recursive Form XObject took too long: {:?}",
            started.elapsed()
        );

        // Case B: acyclic DAG fanout (F1 -> 8x F2 -> 8x F3 -> ... -> 8x F7 = 8^6 = 262,144 calls).
        let mut objects: Vec<(u32, Vec<u8>)> = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 10 0 R >> >> /Contents 4 0 R >>".to_vec(),
            ),
            (4, stream_obj("", b"/F1 Do\n")),
        ];
        for level in 1..7u32 {
            let obj_id = 9 + level;
            let next_id = obj_id + 1;
            let body = format!(
                "/F{} Do /F{} Do /F{} Do /F{} Do /F{} Do /F{} Do /F{} Do /F{} Do\n",
                level + 1,
                level + 1,
                level + 1,
                level + 1,
                level + 1,
                level + 1,
                level + 1,
                level + 1
            );
            let res_hdr = format!(
                "/Type /XObject /Subtype /Form /Resources << /XObject << /F{} {} 0 R >> >>",
                level + 1,
                next_id
            );
            objects.push((obj_id, stream_obj(&res_hdr, body.as_bytes())));
        }
        objects.push((
            16,
            stream_obj("/Type /XObject /Subtype /Form", b"BT (x) Tj ET\n"),
        ));
        let dag_pdf = build_pdf(&objects, 1);
        let started = Instant::now();
        let res_dag = extract_pdf_pure_rust_full(&dag_pdf);
        assert!(
            res_dag.truncated,
            "expected acyclic Form XObject fanout to hit MAX_TOTAL_DO_CALLS"
        );
        assert!(
            started.elapsed().as_secs() < 5,
            "Form XObject DAG fanout took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn caches_and_caps_large_flate_form_xobject_fanout() {
        // Large ~4 MB Flate Form XObject invoked repeatedly via a 2-way DAG (2^7 = 128 calls -> 512 MB uncapped).
        let mut leaf = b"BT (ok) Tj ET\n".to_vec();
        leaf.resize(4 * 1024 * 1024, b' ');
        let leaf_z = zlib_store(&leaf);

        let mut objects: Vec<(u32, Vec<u8>)> = vec![
            (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
            (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
            (
                3,
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /F1 10 0 R >> >> /Contents 4 0 R >>".to_vec(),
            ),
            (4, stream_obj("", b"/F1 Do\n")),
        ];
        for level in 1..7u32 {
            let obj_id = 9 + level;
            let next_id = obj_id + 1;
            let body = format!("/F{} Do /F{} Do\n", level + 1, level + 1);
            let res_hdr = format!(
                "/Type /XObject /Subtype /Form /Resources << /XObject << /F{} {} 0 R >> >>",
                level + 1,
                next_id
            );
            objects.push((obj_id, stream_obj(&res_hdr, body.as_bytes())));
        }
        objects.push((
            16,
            stream_obj(
                "/Type /XObject /Subtype /Form /Filter /FlateDecode",
                &leaf_z,
            ),
        ));
        let pdf = build_pdf(&objects, 1);

        let started = Instant::now();
        let res = extract_pdf_pure_rust_full(&pdf);
        assert!(
            res.truncated,
            "expected large Form XObject fanout to hit interpreted-bytes budget"
        );
        assert!(
            started.elapsed().as_secs() < 5,
            "large Form XObject fanout took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn decode_ascii85_rejects_overflow_groups_without_panicking() {
        // Valid ASCII85 ("Man ") and max u32 ("s8W-!" == 0xFFFF_FFFF)
        assert_eq!(decode_ascii85(b"9jqo^~>", 1024), Some(b"Man ".to_vec()));
        assert_eq!(
            decode_ascii85(b"s8W-!~>", 1024),
            Some(vec![0xff, 0xff, 0xff, 0xff])
        );
        // Overflow groups (`uuuuu` = 84*85^4 + ... > u32::MAX, `s8W-"` = 0x1_0000_0000, partial `uuuu`)
        assert_eq!(decode_ascii85(b"uuuuu~>", 1024), None);
        assert_eq!(decode_ascii85(b"s8W-\"~>", 1024), None);
        assert_eq!(decode_ascii85(b"uuuu~>", 1024), None);
        // Single dangling char is invalid per spec
        assert_eq!(decode_ascii85(b"a~>", 1024), None);
        // Enforces output byte limit
        assert_eq!(decode_ascii85(b"zzzzz~>", 8), None);
    }

    #[test]
    fn extracts_jpeg_flate_rgb_and_1bit_gray_images_from_scanned_pdf() {
        // Minimal valid JPEG SOI + EOI bytes
        let fake_jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0x00, 0xFF, 0xD9,
        ];
        // 16x16 8-bit RGB raster (768 bytes)
        let rgb_pixels = vec![0x7Fu8; 16 * 16 * 3];
        // 16x16 1-bit grayscale B&W raster (32 bytes)
        let bw_pixels = vec![0xAAu8; 16 * 2];

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Im1 5 0 R /ImMask 8 0 R >> >> >>".to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 9 0 R >> >> >>".to_vec(),
                ),
                (
                    5,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 32 /Height 32 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode",
                        &fake_jpeg,
                    ),
                ),
                (
                    6,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceRGB /BitsPerComponent 8",
                        &rgb_pixels,
                    ),
                ),
                (
                    7,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceGray /BitsPerComponent 1",
                        &bw_pixels,
                    ),
                ),
                (
                    8,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /ImageMask true /Width 32 /Height 32 /BitsPerComponent 1",
                        &[0xFFu8; 128],
                    ),
                ),
                (
                    9,
                    stream_obj(
                        "/Type /XObject /Subtype /Form /Resources << /XObject << /ImRgb 6 0 R /ImBw 7 0 R >> >>",
                        b"",
                    ),
                ),
            ],
            1,
        );

        let res = extract_pdf_images_pure_rust(&pdf, None, 30);
        assert_eq!(res.page_count, 2);
        assert_eq!(
            res.images.len(),
            3,
            "expected JPEG + RGB PNG + 1-bit PNG (skipping ImageMask)"
        );
        assert_eq!(res.images[0].page, 1);
        assert_eq!(res.images[0].mime_type, "image/jpeg");
        assert_eq!(res.images[0].bytes, fake_jpeg);

        assert_eq!(res.images[1].page, 2);
        assert_eq!(res.images[1].mime_type, "image/png");
        assert!(res.images[1].bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        assert_eq!(res.images[2].page, 2);
        assert_eq!(res.images[2].mime_type, "image/png");
        assert!(res.images[2].bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        // Page filter extracts only page 2.
        let p2 = extract_pdf_images_pure_rust(&pdf, Some(&[2]), 30);
        assert_eq!(p2.images.len(), 2);
        assert!(p2.images.iter().all(|img| img.page == 2));
    }

    #[test]
    fn composites_mrc_ccitt_g4_image_mask_and_applies_page_rotate_180() {
        // Encode a 16x16 CCITT Group 4 1-bit mask where the top-left 8x8 quadrant is painted
        // (Color::Black -> sample 0 -> painted with fill color) and the rest is transparent.
        let g4_bytes = {
            let mut enc = fax::encoder::Encoder::new(fax::VecWriter::new());
            for y in 0..16u16 {
                let row: Vec<fax::Color> = (0..16u16)
                    .map(|x| {
                        if y < 8 && x < 8 {
                            fax::Color::Black
                        } else {
                            fax::Color::White
                        }
                    })
                    .collect();
                enc.encode_line(row.into_iter(), 16).unwrap();
            }
            enc.finish().unwrap().finish()
        };
        // White 16x16 RGB background layer.
        let bg_rgb = vec![255u8; 16 * 16 * 3];
        // Page content stream paints background + dark-red CCITT Group 4 mask across full page.
        let content =
            b"q\n16 0 0 16 0 0 cm\n/Bg Do\nQ\nq\n0.8 0.1 0.1 rg\n16 0 0 16 0 0 cm\n/Mask Do\nQ\n";

        let pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 16 16] >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Rotate 0 /Contents 7 0 R /Resources << /XObject << /Bg 5 0 R /Mask 6 0 R >> >> >>".to_vec(),
                ),
                (
                    4,
                    b"<< /Type /Page /Parent 2 0 R /Rotate 180 /Contents 7 0 R /Resources << /XObject << /Bg 5 0 R /Mask 6 0 R >> >> >>".to_vec(),
                ),
                (
                    5,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceRGB /BitsPerComponent 8",
                        &bg_rgb,
                    ),
                ),
                (
                    6,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /ImageMask true /Width 16 /Height 16 /BitsPerComponent 1 /Filter /CCITTFaxDecode /DecodeParms << /Columns 16 /K -1 >>",
                        &g4_bytes,
                    ),
                ),
                (7, stream_obj("", content)),
            ],
            1,
        );

        let res = extract_pdf_images_pure_rust(&pdf, None, 10);
        assert_eq!(res.page_count, 2);
        assert_eq!(
            res.images.len(),
            2,
            "expected 1 composited PNG per MRC page"
        );
        assert_eq!(res.skipped_unsupported, 0);
        for img in &res.images {
            assert_eq!(img.mime_type, "image/png");
            assert!(img.bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
            assert_eq!(img.width, 16);
            assert_eq!(img.height, 16);
        }
        // Page 1 (Rotate 0) and Page 2 (Rotate 180) must produce different PNG bytes because the
        // asymmetric top-left dark-red quadrant moved to the bottom-right corner on Page 2.
        assert_ne!(res.images[0].bytes, res.images[1].bytes);

        // Standalone 1-bit CCITT Group 4 scan (without ImageMask) also extracts cleanly to PNG.
        let ccitt_pdf = build_pdf(
            &[
                (1, b"<< /Type /Catalog /Pages 2 0 R >>".to_vec()),
                (2, b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec()),
                (
                    3,
                    b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Scan 4 0 R >> >> >>"
                        .to_vec(),
                ),
                (
                    4,
                    stream_obj(
                        "/Type /XObject /Subtype /Image /Width 16 /Height 16 /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /CCITTFaxDecode /DecodeParms << /Columns 16 /K -1 >>",
                        &g4_bytes,
                    ),
                ),
            ],
            1,
        );
        let standalone = extract_pdf_images_pure_rust(&ccitt_pdf, None, 10);
        assert_eq!(standalone.images.len(), 1);
        assert_eq!(standalone.images[0].mime_type, "image/png");
        assert!(standalone.images[0].bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(standalone.skipped_unsupported, 0);
    }
}
