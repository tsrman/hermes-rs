//! Pure-Rust PDF text extractor with full `ToUnicode` CMap, CID/Identity-H, `/Encoding`
//! `/Differences`, PDF 1.5+ `/ObjStm` (compressed object streams), `/Pages` tree traversal,
//! and Form XObject (`Do`) support.
//!
//! Used by `doc_extract` whenever external `pdftotext` is unavailable (e.g. Windows) so PDFs with
//! subsetted TrueType/Type0 CID fonts, shifted glyph encodings, or Cyrillic/Unicode mappings
//! extract cleanly without third-party dependencies.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use crate::doc_extract::{inflate_raw, inflate_zlib};

const MAX_SINGLE_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_PAGE_TREE_DEPTH: usize = 32;
const MAX_XOBJECT_DEPTH: usize = 8;
const MAX_BFRANGE_SPAN: u32 = 65_536;
const MAX_PARSE_DEPTH: usize = 64;

/// Extract text per page from raw PDF bytes in pure Rust.
/// Returns one entry per page when a `/Pages` tree is present, or a single entry for minimal
/// header-only/stream-only PDFs.
pub(crate) fn extract_pdf_pages_pure_rust(data: &[u8]) -> Vec<String> {
    let doc = PdfDoc::parse(data);
    let pages = doc.collect_pages();
    if !pages.is_empty() {
        let mut font_cache: HashMap<u32, FontDecoder> = HashMap::new();
        let mut out_pages = Vec::with_capacity(pages.len());
        for page in pages {
            let mut page_text = String::new();
            let font_map = doc.resolve_font_map(&page.resources, &mut font_cache);
            let xobjects = doc.resolve_xobjects(&page.resources);
            let mut combined_stream = Vec::new();
            for content_ref in &page.content_streams {
                if let Some(bytes) = doc.decode_object_stream(content_ref) {
                    if !combined_stream.is_empty() {
                        combined_stream.push(b'\n');
                    }
                    combined_stream.extend_from_slice(&bytes);
                }
            }
            if !combined_stream.is_empty() {
                let mut ctx = StreamExtractCtx {
                    doc: &doc,
                    font_cache: &mut font_cache,
                    depth: 0,
                };
                ctx.extract_stream(&combined_stream, &font_map, &xobjects, &mut page_text);
            }
            out_pages.push(page_text.trim().to_owned());
        }
        return out_pages;
    }

    // Fallback for minimal synthetic PDF fragments that have streams without a `/Catalog` / `/Pages` tree.
    let mut fallback = String::new();
    let empty_fonts = HashMap::new();
    let empty_xobjs = HashMap::new();
    let mut font_cache = HashMap::new();
    let mut obj_ids: Vec<u32> = doc.objects.keys().copied().collect();
    obj_ids.sort_unstable();
    for id in obj_ids {
        let Some(PdfObj::Stream { dict, .. }) = doc.objects.get(&id) else {
            continue;
        };
        if is_non_content_stream(dict) {
            continue;
        }
        if let Some(bytes) = doc.decode_stream_by_id(id) {
            let mut ctx = StreamExtractCtx {
                doc: &doc,
                font_cache: &mut font_cache,
                depth: 0,
            };
            ctx.extract_stream(&bytes, &empty_fonts, &empty_xobjs, &mut fallback);
        }
    }
    if fallback.trim().is_empty() {
        Vec::new()
    } else {
        vec![fallback.trim().to_owned()]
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
    Bool,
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
                "true" | "false" => Some((PdfObj::Bool, idx)),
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
    fn parse(data: &'a [u8]) -> Self {
        let mut objects: HashMap<u32, PdfObj> = HashMap::new();
        let mut root_ref: Option<u32> = None;
        let mut objstm_ids: Vec<u32> = Vec::new();

        let mut pos = 0usize;
        while pos < data.len() {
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
            if let Some(PdfObj::Stream { dict, .. }) = doc.objects.get(&stm_id) {
                let n = dict.get("N").and_then(PdfObj::as_int).unwrap_or(0).max(0) as usize;
                let first = dict
                    .get("First")
                    .and_then(PdfObj::as_int)
                    .unwrap_or(0)
                    .max(0) as usize;
                if n > 0 && n <= 100_000 {
                    if let Some(decoded) = doc.decode_stream_by_id(stm_id) {
                        if first <= decoded.len() {
                            let mut hpos = 0usize;
                            let mut pairs = Vec::with_capacity(n);
                            for _ in 0..n {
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

    fn resolve<'b>(&'b self, obj: &'b PdfObj) -> Option<&'b PdfObj> {
        let mut cur = obj;
        for _ in 0..16 {
            match cur {
                PdfObj::Ref(id) => cur = self.objects.get(id)?,
                other => return Some(other),
            }
        }
        None
    }

    fn resolve_id(&self, id: u32) -> Option<&PdfObj> {
        let obj = self.objects.get(&id)?;
        self.resolve(obj)
    }

    fn decode_stream_by_id(&self, id: u32) -> Option<Vec<u8>> {
        let obj = self.resolve_id(id)?;
        self.decode_stream_obj(obj)
    }

    fn decode_object_stream(&self, obj: &PdfObj) -> Option<Vec<u8>> {
        let resolved = self.resolve(obj)?;
        self.decode_stream_obj(resolved)
    }

    fn decode_stream_obj(&self, obj: &PdfObj) -> Option<Vec<u8>> {
        let PdfObj::Stream { dict, data } = obj else {
            return None;
        };
        let raw = self.data.get(data.clone())?;
        let filters = self.extract_filters(dict);
        let parms = self.extract_decode_parms(dict);

        let mut buf = raw.to_vec();
        for (idx, filter) in filters.iter().enumerate() {
            match filter.as_str() {
                "FlateDecode" | "Fl" => {
                    let inflated = inflate_zlib(&buf, MAX_SINGLE_STREAM_BYTES)
                        .or_else(|_| inflate_raw(&buf, MAX_SINGLE_STREAM_BYTES))
                        .ok()?;
                    let parm = parms.get(idx).and_then(|p| p.as_ref());
                    buf = if let Some(p) = parm {
                        apply_predictor(&inflated, p).unwrap_or(inflated)
                    } else {
                        inflated
                    };
                }
                "ASCIIHexDecode" | "AHx" => {
                    buf = decode_ascii_hex(&buf);
                }
                "ASCII85Decode" | "A85" => {
                    buf = decode_ascii85(&buf)?;
                }
                // Unsupported image/crypto filters (DCTDecode, JPXDecode, JBIG2Decode, etc.)
                _ => return None,
            }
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

    fn collect_pages(&self) -> Vec<PageInfo> {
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
        self.walk_pages(pages_obj, &BTreeMap::new(), 0, &mut visited, &mut out);
        out
    }

    fn walk_pages(
        &self,
        node_ref: &PdfObj,
        inherited_resources: &BTreeMap<String, PdfObj>,
        depth: usize,
        visited: &mut HashSet<u32>,
        out: &mut Vec<PageInfo>,
    ) {
        if depth > MAX_PAGE_TREE_DEPTH {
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
            });
            return;
        }

        if let Some(kids) = dict
            .get("Kids")
            .and_then(|k| self.resolve(k))
            .and_then(PdfObj::as_array)
        {
            for kid in kids {
                self.walk_pages(kid, &merged_resources, depth + 1, visited, out);
            }
        }
    }

    fn resolve_font_map(
        &self,
        resources: &BTreeMap<String, PdfObj>,
        font_cache: &mut HashMap<u32, FontDecoder>,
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
                    let built = self.build_font_decoder(font_obj);
                    font_cache.insert(*id, built.clone());
                    built
                }
            } else {
                self.build_font_decoder(font_obj)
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

    fn build_font_decoder(&self, font_obj: &PdfObj) -> FontDecoder {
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
            .and_then(|tu| self.decode_object_stream(tu))
            .map(|bytes| parse_tounicode_cmap(&bytes))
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

fn decode_ascii_hex(input: &[u8]) -> Vec<u8> {
    let mut nibbles = Vec::new();
    for &b in input {
        if b == b'>' {
            break;
        }
        if let Some(n) = hex_nibble(b) {
            nibbles.push(n);
        }
    }
    if nibbles.len() % 2 == 1 {
        nibbles.push(0);
    }
    nibbles
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| (c[0] << 4) | c[1])
        .collect()
}

fn decode_ascii85(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut group = [0u32; 5];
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
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return None;
        }
        group[count] = u32::from(b - b'!');
        count += 1;
        if count == 5 {
            let val = group[0] * 85u32.pow(4)
                + group[1] * 85u32.pow(3)
                + group[2] * 85u32.pow(2)
                + group[3] * 85
                + group[4];
            out.extend_from_slice(&val.to_be_bytes());
            count = 0;
        }
    }
    if count > 1 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let val = group[0] * 85u32.pow(4)
            + group[1] * 85u32.pow(3)
            + group[2] * 85u32.pow(2)
            + group[3] * 85
            + group[4];
        let bytes = val.to_be_bytes();
        out.extend_from_slice(&bytes[..count - 1]);
    }
    Some(out)
}

// ── ToUnicode CMap Parser & Font Decoder ───────────────────────────────────────────────────────

#[derive(Clone, Debug, Default)]
struct ToUnicodeCMap {
    /// Allowed code byte lengths from `begincodespacerange` (or inferred from entries), sorted descending.
    code_lengths: Vec<usize>,
    /// Mapping `(code_byte_len, code_value) -> decoded Unicode string`.
    map: HashMap<(usize, u32), String>,
}

impl ToUnicodeCMap {
    fn is_empty(&self) -> bool {
        self.map.is_empty()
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
                if let Some(s) = self.map.get(&(len, code)) {
                    out.push_str(s);
                    i += len;
                    matched = true;
                    break;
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

fn parse_tounicode_cmap(data: &[u8]) -> ToUnicodeCMap {
    let tokens = tokenize_cmap(data);
    let mut lengths_set: HashSet<usize> = HashSet::new();
    let mut map: HashMap<(usize, u32), String> = HashMap::new();

    let mut i = 0usize;
    while i < tokens.len() {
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
                            let decoded = utf16be_bytes_to_string(dst);
                            if !decoded.is_empty() {
                                map.insert((src.len(), code), decoded);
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
                            {
                                let mut cur = dst_start.clone();
                                for code in start..=end {
                                    let decoded = utf16be_bytes_to_string(&cur);
                                    if !decoded.is_empty() {
                                        map.insert((byte_len, code), decoded);
                                    }
                                    increment_utf16be_tail(&mut cur);
                                }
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
                                            let decoded = utf16be_bytes_to_string(dst);
                                            if !decoded.is_empty() {
                                                map.insert((byte_len, code), decoded);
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

    let mut code_lengths: Vec<usize> = lengths_set.into_iter().collect();
    // Try longer codes before shorter codes when decoding mixed-width CMaps.
    code_lengths.sort_unstable_by(|a, b| b.cmp(a));
    if code_lengths.is_empty() {
        code_lengths.push(1);
    }
    ToUnicodeCMap { code_lengths, map }
}

fn increment_utf16be_tail(bytes: &mut [u8]) {
    if bytes.len() >= 2 {
        let last = bytes.len() - 2;
        let val = u16::from_be_bytes([bytes[last], bytes[last + 1]]).wrapping_add(1);
        let [hi, lo] = val.to_be_bytes();
        bytes[last] = hi;
        bytes[last + 1] = lo;
    } else if let Some(b) = bytes.last_mut() {
        *b = b.wrapping_add(1);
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

        let default_font = FontDecoder::default();

        while idx < stream.len() {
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
                                out.push('\n');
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
                                                out.push('\n');
                                            }
                                        } else if tx.abs() > current_font_size * 0.25
                                            && !out.is_empty()
                                            && !out.ends_with([' ', '\n', '\t'])
                                        {
                                            out.push(' ');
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
                                                out.push('\n');
                                            }
                                        } else if (*e - cur_x).abs() > current_font_size * 0.25
                                            && !out.is_empty()
                                            && !out.ends_with([' ', '\n', '\t'])
                                        {
                                            out.push(' ');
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
                                out.push('\n');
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
                                    out.push_str(&decoded);
                                    has_emitted_in_bt = true;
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
                                                out.push_str(&decoded);
                                                has_emitted_in_bt = true;
                                            }
                                        }
                                        TjItem::Num(adjust) => {
                                            if adjust <= -120.0
                                                && !out.is_empty()
                                                && !out.ends_with([' ', '\n', '\t'])
                                            {
                                                out.push(' ');
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        b"'" | b"\"" if in_text => {
                            if !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                            if let Some(OpOperand::Str(raw)) = operands.pop() {
                                let decoder = current_font
                                    .as_deref()
                                    .and_then(|n| fonts.get(n))
                                    .unwrap_or(&default_font);
                                let decoded = decoder.decode(&raw);
                                if !decoded.is_empty() {
                                    out.push_str(&decoded);
                                    has_emitted_in_bt = true;
                                }
                            }
                        }
                        b"Do" if self.depth < MAX_XOBJECT_DEPTH => {
                            if let Some(OpOperand::Name(name)) = operands.pop() {
                                if let Some(xobj_ref) = xobjects.get(&name) {
                                    if let Some(PdfObj::Stream { dict, .. }) =
                                        self.doc.resolve(xobj_ref)
                                    {
                                        if dict.get("Subtype").and_then(PdfObj::as_name)
                                            == Some("Form")
                                        {
                                            if let Some(form_bytes) =
                                                self.doc.decode_object_stream(xobj_ref)
                                            {
                                                let form_res = dict
                                                    .get("Resources")
                                                    .and_then(|r| self.doc.resolve(r))
                                                    .and_then(PdfObj::as_dict)
                                                    .cloned()
                                                    .unwrap_or_default();
                                                let form_fonts = if form_res.contains_key("Font") {
                                                    self.doc.resolve_font_map(
                                                        &form_res,
                                                        self.font_cache,
                                                    )
                                                } else {
                                                    fonts.clone()
                                                };
                                                let form_xobjs = if form_res.contains_key("XObject")
                                                {
                                                    self.doc.resolve_xobjects(&form_res)
                                                } else {
                                                    xobjects.clone()
                                                };
                                                self.depth += 1;
                                                self.extract_stream(
                                                    &form_bytes,
                                                    &form_fonts,
                                                    &form_xobjs,
                                                    out,
                                                );
                                                self.depth -= 1;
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
}
