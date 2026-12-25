//! `dwg_read`: what is written in a DWG or DXF drawing, without a CAD program.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use acadrust::entities::mtext_format::parse_mtext;
use acadrust::entities::Dimension;
use acadrust::objects::ObjectType;
use acadrust::{CadDocument, DwgReader, DxfReader, EntityType};
use encoding_rs::Encoding;
use serde_json::{json, Map, Value};

use crate::excel_tools::{resolve_workspace_path, with_status};

const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
const DEFAULT_ITEMS: usize = 5_000;
const MAX_ITEMS: usize = 50_000;
/// Blocks may contain each other, and a damaged file may contain a circle.
const MAX_DEPTH: usize = 8;
const MAX_VISITED: usize = 2_000_000;

pub(crate) fn dwg_read(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(read(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

pub(crate) fn encoding_of(args: &Value) -> Result<Option<&'static Encoding>, String> {
    match args["encoding"].as_str().map(str::trim) {
        None | Some("") => Ok(None),
        Some(name) => Encoding::for_label(name.replace("cp125", "windows-125").as_bytes())
            .map(Some)
            .ok_or_else(|| format!("unknown encoding {name}")),
    }
}

/// Read the drawing at `path` of the arguments.
pub(crate) fn load(
    root: &Path,
    profile: Option<&Path>,
    args: &Value,
) -> Result<CadDocument, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let path = resolve_workspace_path(root, profile, raw, true)?;
    let size = std::fs::metadata(&path)
        .map_err(|e| format!("failed inspecting {raw}: {e}"))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "the drawing is too large ({size} bytes, the limit is {MAX_FILE_BYTES})"
        ));
    }
    let data = std::fs::read(&path).map_err(|e| format!("failed reading {raw}: {e}"))?;
    catch_unwind(AssertUnwindSafe(|| open(data)))
        .unwrap_or_else(|_| Err("the file is damaged or uses an unknown feature".to_owned()))
        .map_err(|e| format!("cannot read the drawing {raw}: {e}"))
}

fn read(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().unwrap_or("");
    let doc = load(root, profile, args)?;
    let encoding = encoding_of(args)?;
    // Filters are written in the real encoding.
    let mut args = args.clone();
    if let Some(encoding) = encoding {
        for name in ["layer", "layout", "search"] {
            let text = args[name].as_str().unwrap_or("");
            let (bytes, _, lost) = encoding.encode(text);
            if !text.is_ascii() && !lost {
                let (stored, _) = encoding_rs::WINDOWS_1252.decode_without_bom_handling(&bytes);
                args[name] = json!(stored);
            }
        }
    }
    let mut result = catch_unwind(AssertUnwindSafe(|| describe(&doc, &args)))
        .map_err(|_| format!("cannot read the drawing {raw}: its contents are damaged"))?;
    if let Some(encoding) = encoding {
        recode_all(&mut result, encoding);
    }
    result["path"] = json!(raw);
    Ok(result)
}

pub(crate) fn open(data: Vec<u8>) -> Result<CadDocument, String> {
    if data.starts_with(b"AC10") {
        return DwgReader::from_stream(Cursor::new(data))
            .read()
            .map_err(|e| e.to_string());
    }
    let head = &data[..data.len().min(4096)];
    let is_dxf = head.starts_with(b"AutoCAD Binary DXF")
        || String::from_utf8_lossy(head).contains("SECTION");
    if !is_dxf {
        return Err("not a DWG or DXF file".to_owned());
    }
    DxfReader::from_reader(Cursor::new(data))
        .and_then(DxfReader::read)
        .map_err(|e| e.to_string())
}

/// Where a block puts its contents: `x' = a*x + c*y + e`, `y' = b*x + d*y + f`.
#[derive(Clone, Copy)]
struct Place([f64; 6]);

impl Place {
    const WORLD: Self = Self([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);

    fn at(&self, x: f64, y: f64) -> (f64, f64) {
        let [a, b, c, d, e, f] = self.0;
        (a * x + c * y + e, b * x + d * y + f)
    }

    fn scale(&self) -> f64 {
        let [a, b, c, d, ..] = self.0;
        (a * d - b * c).abs().sqrt()
    }

    fn inside(&self, insert: &acadrust::entities::Insert, base: (f64, f64)) -> Self {
        let (sin, cos) = insert.rotation.sin_cos();
        let (sx, sy) = (insert.x_scale(), insert.y_scale());
        let (a, b, c, d) = (cos * sx, sin * sx, -sin * sy, cos * sy);
        let e = insert.insert_point.x - a * base.0 - c * base.1;
        let f = insert.insert_point.y - b * base.0 - d * base.1;
        let turn = |x: f64, y: f64| {
            let [a, b, c, d, ..] = self.0;
            (a * x + c * y, b * x + d * y)
        };
        let ((a, b), (c, d), (e, f)) = (turn(a, b), turn(c, d), self.at(e, f));
        Self([a, b, c, d, e, f])
    }
}

struct Reader<'a> {
    doc: &'a CadDocument,
    blocks: HashMap<String, &'a acadrust::tables::BlockRecord>,
    layer: Option<String>,
    search: Option<String>,
    layout: String,
    visited: usize,
    texts: Vec<Found>,
    dimensions: Vec<Found>,
    tables: Vec<Found>,
    inserts: Vec<Found>,
    kinds: BTreeMap<String, usize>,
    layers: BTreeMap<String, usize>,
    used_blocks: BTreeMap<String, usize>,
    unknown: BTreeMap<String, usize>,
}

struct Found {
    layout: usize,
    x: f64,
    y: f64,
    height: f64,
    item: Map<String, Value>,
}

fn round(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// Characters that AutoCAD writes as codes.
pub(crate) fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['%', '\\']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let code = rest
            .strip_prefix("%%")
            .and_then(|t| t.chars().next())
            .map(|c| c.to_ascii_lowercase());
        let sign = match code {
            Some('c') => Some("Ø"),
            Some('d') => Some("°"),
            Some('p') => Some("±"),
            Some('u' | 'o' | 'k') => Some(""),
            Some('%') => Some("%"),
            // Between the cells of a tolerance frame.
            Some('v') => Some(" | "),
            _ => None,
        };
        if let Some(sign) = sign {
            out.push_str(sign);
            rest = &rest[3..];
            continue;
        }
        let letter = rest
            .strip_prefix("\\U+")
            .and_then(|t| t.get(..4))
            .and_then(|hex| u32::from_str_radix(hex, 16).ok())
            .and_then(char::from_u32);
        if let Some(letter) = letter {
            out.push(letter);
            rest = &rest[7..];
            continue;
        }
        out.push_str(&rest[..1]);
        rest = &rest[1..];
    }
    out.push_str(rest);
    out.trim().to_owned()
}

/// A drawing may name the wrong code page: its Russian or Chinese then reads as `Ïîç` or `»ù´¡`.
fn is_garbled(text: &str) -> bool {
    let mut run = 0;
    text.chars().any(|c| {
        run = if matches!(c, '\u{a1}'..='\u{ff}') {
            run + 1
        } else {
            0
        };
        run >= 4
    })
}

/// Read such a text anew in its real encoding.
pub(crate) fn recoded(text: &str, encoding: &'static Encoding) -> Option<String> {
    if text.is_ascii() {
        return None;
    }
    let (bytes, _, lost) = encoding_rs::WINDOWS_1252.encode(text);
    if lost {
        return None;
    }
    let (text, _, broken) = encoding.decode(&bytes);
    (!broken).then(|| text.into_owned())
}

fn recode_all(value: &mut Value, encoding: &'static Encoding) {
    match value {
        Value::String(text) => {
            if let Some(new) = recoded(text, encoding) {
                *text = new;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| recode_all(v, encoding)),
        Value::Object(map) => {
            let old = std::mem::take(map);
            for (key, mut value) in old {
                recode_all(&mut value, encoding);
                map.insert(recoded(&key, encoding).unwrap_or(key), value);
            }
        }
        _ => {}
    }
}

pub(crate) fn plain_mtext(text: &str) -> String {
    plain(&parse_mtext(text, true).to_plain_text())
}

/// The text a dimension shows instead of its bare value, and that value.
pub(crate) fn shown_dimension(dimension: &Dimension) -> Option<(String, String)> {
    let value = round(dimension.measurement()).to_string();
    let text = plain_mtext(dimension.base().text_override()?);
    (!text.is_empty() && text != "<>").then(|| (text.replace("<>", &value), value))
}

impl Reader<'_> {
    fn wanted(&self, layer: &str, texts: &[&str]) -> bool {
        self.layer
            .as_ref()
            .is_none_or(|wanted| layer.to_lowercase() == *wanted)
            && self
                .search
                .as_ref()
                .is_none_or(|wanted| texts.iter().any(|t| t.to_lowercase().contains(wanted)))
    }

    fn found(
        &self,
        layout: usize,
        layer: &str,
        at: (f64, f64),
        height: f64,
        block: Option<&str>,
        what: Value,
    ) -> Found {
        let mut item = match what {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        item.insert("layer".into(), json!(layer));
        item.insert("layout".into(), json!(self.layout));
        item.insert("x".into(), json!(round(at.0)));
        item.insert("y".into(), json!(round(at.1)));
        if let Some(block) = block {
            item.insert("block".into(), json!(block));
        }
        Found {
            layout,
            x: at.0,
            y: at.1,
            height,
            item,
        }
    }

    fn text(
        &mut self,
        layout: usize,
        layer: &str,
        text: String,
        at: (f64, f64),
        height: f64,
        block: Option<&str>,
    ) {
        if text.is_empty() || !self.wanted(layer, &[&text]) {
            return;
        }
        let what = json!({"text": text, "height": round(height)});
        let found = self.found(layout, layer, at, height, block, what);
        self.texts.push(found);
    }

    fn visit(
        &mut self,
        layout: usize,
        entity: &EntityType,
        place: Place,
        parent: Option<(&str, &str)>,
        depth: usize,
    ) {
        self.visited += 1;
        if self.visited > MAX_VISITED {
            return;
        }
        let common = entity.common();
        if common.invisible {
            return;
        }
        let block = parent.map(|(name, _)| name);
        // Inside a block, layer 0 means the layer of the insert.
        let layer = match parent {
            Some((_, outer)) if common.layer == "0" => outer,
            _ => common.layer.as_str(),
        };
        let scale = place.scale();
        if depth == 0 {
            *self.kinds.entry(kind(entity)).or_default() += 1;
            *self.layers.entry(layer.to_owned()).or_default() += 1;
        }
        match entity {
            EntityType::Text(t) => {
                let at = place.at(t.insertion_point.x, t.insertion_point.y);
                self.text(layout, layer, plain(&t.value), at, t.height * scale, block);
            }
            EntityType::MText(t) => {
                let at = place.at(t.insertion_point.x, t.insertion_point.y);
                let text = plain_mtext(&t.value);
                self.text(layout, layer, text, at, t.height * scale, block);
            }
            EntityType::MultiLeader(m) if m.context.has_text_contents => {
                let point = &m.context.text_location;
                let text = plain_mtext(&m.context.text_string);
                let height = m.context.text_height * scale;
                self.text(
                    layout,
                    layer,
                    text,
                    place.at(point.x, point.y),
                    height,
                    block,
                );
            }
            EntityType::Tolerance(t) => {
                let at = place.at(t.insertion_point.x, t.insertion_point.y);
                let text = plain_mtext(&t.text);
                self.text(layout, layer, text, at, t.text_height * scale, block);
            }
            EntityType::Dimension(d) => self.dimension(layout, layer, d, place, block),
            EntityType::Table(t) => {
                let rows: Vec<Vec<String>> = t
                    .rows
                    .iter()
                    .map(|row| {
                        let cells = row.cells.iter();
                        cells.map(|c| plain_mtext(c.text_value())).collect()
                    })
                    .collect();
                let all: Vec<&str> = rows.iter().flatten().map(String::as_str).collect();
                if self.wanted(layer, &all) {
                    let at = place.at(t.insertion_point.x, t.insertion_point.y);
                    let what = json!({"rows": rows});
                    let found = self.found(layout, layer, at, 0.0, block, what);
                    self.tables.push(found);
                }
            }
            EntityType::Insert(insert) => self.insert(layout, layer, insert, place, block, depth),
            EntityType::Unknown(u) => {
                *self.unknown.entry(u.dxf_name.clone()).or_default() += 1;
            }
            _ => {}
        }
    }

    fn dimension(
        &mut self,
        layout: usize,
        layer: &str,
        dimension: &Dimension,
        place: Place,
        block: Option<&str>,
    ) {
        let base = dimension.base();
        let value = round(dimension.measurement());
        let shown = shown_dimension(dimension).map(|(text, _)| text);
        if !self.wanted(layer, &[shown.as_deref().unwrap_or(&value.to_string())]) {
            return;
        }
        let kind = match dimension {
            Dimension::Aligned(_) => "aligned",
            Dimension::Linear(_) => "linear",
            Dimension::Radius(_) | Dimension::LargeRadial(_) => "radius",
            Dimension::Diameter(_) => "diameter",
            Dimension::Angular2Ln(_) | Dimension::Angular3Pt(_) => "angle",
            Dimension::Ordinate(_) => "ordinate",
            Dimension::Arc(_) => "arc length",
        };
        let mut what = json!({"value": value, "type": kind});
        if let Some(shown) = shown {
            what["text"] = json!(shown);
        }
        let point = &base.text_middle_point;
        let at = place.at(point.x, point.y);
        let found = self.found(layout, layer, at, 0.0, block, what);
        self.dimensions.push(found);
    }

    fn insert(
        &mut self,
        layout: usize,
        layer: &str,
        insert: &acadrust::entities::Insert,
        place: Place,
        block: Option<&str>,
        depth: usize,
    ) {
        let name = insert.block_name.as_str();
        // The copies of a repeated insert differ only in their place.
        let copies = usize::from(insert.column_count.max(1)) * usize::from(insert.row_count.max(1));
        *self.used_blocks.entry(name.to_owned()).or_default() += copies;
        let mut attributes = Map::new();
        for attribute in &insert.attributes {
            let value = plain_mtext(&attribute.value);
            attributes.insert(attribute.tag.clone(), json!(value));
        }
        let values: Vec<&str> = attributes.values().filter_map(Value::as_str).collect();
        if !attributes.is_empty() && self.wanted(layer, &values) {
            let at = place.at(insert.insert_point.x, insert.insert_point.y);
            let mut what = json!({"name": name, "attributes": attributes});
            if copies > 1 {
                what["copies"] = json!(copies);
            }
            let found = self.found(layout, layer, at, 0.0, block, what);
            self.inserts.push(found);
        }
        if depth >= MAX_DEPTH {
            return;
        }
        let Some(record) = self.blocks.get(&name.to_lowercase()).copied() else {
            return;
        };
        let inner = place.inside(insert, (record.base_point.x, record.base_point.y));
        for handle in &record.entity_handles {
            if let Some(entity) = self.doc.get_entity(*handle) {
                self.visit(layout, entity, inner, Some((name, layer)), depth + 1);
            }
        }
    }
}

pub(crate) fn kind(entity: &EntityType) -> String {
    match entity {
        EntityType::Unknown(unknown) => unknown.dxf_name.clone(),
        known => known.as_entity().entity_type().to_owned(),
    }
}

/// Reading order: sheet by sheet, line by line from the top.
fn in_order(mut found: Vec<Found>, limit: usize) -> (Vec<Value>, usize) {
    let total = found.len();
    found.sort_by(|a, b| {
        a.layout
            .cmp(&b.layout)
            .then(b.y.total_cmp(&a.y))
            .then(a.x.total_cmp(&b.x))
    });
    // Texts of one table row are rarely at exactly the same height.
    let mut start = 0;
    for i in 1..=found.len() {
        let same = i < found.len()
            && found[i].layout == found[start].layout
            && found[start].y - found[i].y <= found[start].height * 0.6;
        if !same {
            found[start..i].sort_by(|a, b| a.x.total_cmp(&b.x));
            start = i;
        }
    }
    let items = found.into_iter().take(limit);
    (items.map(|f| Value::Object(f.item)).collect(), total)
}

fn units(code: i16) -> &'static str {
    match code {
        1 => "inches",
        2 => "feet",
        4 => "millimeters",
        5 => "centimeters",
        6 => "meters",
        7 => "kilometers",
        _ => "not set",
    }
}

fn describe(doc: &CadDocument, args: &Value) -> Value {
    let filter = |name: &str| {
        let text = args[name].as_str().map(str::trim).filter(|t| !t.is_empty());
        text.map(str::to_lowercase)
    };
    let only_layout = filter("layout");
    let limit = args["max_items"]
        .as_u64()
        .map_or(DEFAULT_ITEMS, |n| (n as usize).clamp(1, MAX_ITEMS));

    let mut sheets: Vec<(i16, String, acadrust::Handle)> = doc
        .objects
        .values()
        .filter_map(|object| match object {
            ObjectType::Layout(l) => Some((l.tab_order, l.name.clone(), l.block_record)),
            _ => None,
        })
        .collect();
    sheets.sort();
    let records: Vec<_> = doc.block_records.iter().collect();
    if sheets.is_empty() {
        // Old formats have no layouts, only the two spaces.
        for (i, name) in ["*Model_Space", "*Paper_Space"].iter().enumerate() {
            let record = records.iter().find(|r| r.name.eq_ignore_ascii_case(name));
            if let Some(record) = record {
                let shown = if i == 0 { "Model" } else { "Layout1" };
                sheets.push((i as i16, shown.to_owned(), record.handle));
            }
        }
    }

    let mut reader = Reader {
        doc,
        blocks: records
            .iter()
            .map(|r| (r.name.to_lowercase(), *r))
            .collect(),
        layer: filter("layer"),
        search: filter("search"),
        layout: String::new(),
        visited: 0,
        texts: Vec::new(),
        dimensions: Vec::new(),
        tables: Vec::new(),
        inserts: Vec::new(),
        kinds: BTreeMap::new(),
        layers: BTreeMap::new(),
        used_blocks: BTreeMap::new(),
        unknown: BTreeMap::new(),
    };
    let mut layouts = Vec::new();
    for (index, (_, name, handle)) in sheets.iter().enumerate() {
        let record = records.iter().find(|r| r.handle == *handle);
        let entities = record.map_or(&[][..], |r| &r.entity_handles[..]);
        layouts.push(json!({"name": name, "entities": entities.len()}));
        if only_layout
            .as_ref()
            .is_some_and(|l| name.to_lowercase() != *l)
        {
            continue;
        }
        reader.layout.clone_from(name);
        for entity in entities.iter().filter_map(|h| doc.get_entity(*h)) {
            reader.visit(index, entity, Place::WORLD, None, 0);
        }
    }

    let layers: Vec<Value> = doc
        .layers
        .iter()
        .map(|layer| {
            let count = reader.layers.get(&layer.name).copied().unwrap_or(0);
            let mut item = json!({"name": layer.name, "entities": count});
            if layer.flags.off || layer.flags.frozen {
                item["hidden"] = json!(true);
            }
            item
        })
        .collect();
    let external: Vec<&str> = records
        .iter()
        .filter(|r| !r.xref_path.is_empty())
        .map(|r| r.xref_path.as_str())
        .collect();
    let mut notes = Vec::new();
    if reader.visited > MAX_VISITED {
        notes.push("the drawing is too complex and was not read to the end".to_owned());
    }
    if !external.is_empty() {
        notes.push("external references are other files: their contents are not here".to_owned());
    }
    if !reader.unknown.is_empty() {
        notes.push(
            "some objects come from a CAD add-on and could not be read, so texts may be missing; \
             the person can export the drawing to plain AutoCAD objects or to PDF"
                .to_owned(),
        );
    }

    let garbled = reader.texts.iter().chain(&reader.inserts);
    if garbled
        .filter(|found| found.item.values().any(|v| is_garbled(&v.to_string())))
        .count()
        > 0
        && args["encoding"].as_str().is_none_or(str::is_empty)
    {
        notes.push(
            "some texts are garbled, because the drawing names a wrong code page: call again with \
             encoding='cp1251' (Russian), 'gbk' (Chinese), 'big5', 'shift_jis' or 'euc-kr'"
                .to_owned(),
        );
    }

    let mut result = json!({
        "version": doc.version.to_string(),
        "units": units(doc.header.insertion_units),
        "layouts": layouts,
        "layers": layers,
        "entities": reader.kinds,
    });
    let blocks: Map<String, Value> = reader
        .used_blocks
        .into_iter()
        .filter(|(name, _)| !name.starts_with('*'))
        .map(|(name, count)| (name, json!(count)))
        .collect();
    result["blocks"] = Value::Object(blocks);
    let mut cut = Map::new();
    for (name, found) in [
        ("texts", reader.texts),
        ("dimensions", reader.dimensions),
        ("tables", reader.tables),
        ("inserts", reader.inserts),
    ] {
        let (items, total) = in_order(found, limit);
        if total > items.len() {
            cut.insert(name.into(), json!(total));
        }
        result[name] = Value::Array(items);
    }
    result["truncated"] = json!(!cut.is_empty());
    if !cut.is_empty() {
        notes.push(format!(
            "only {limit} items of a list are returned; the full numbers are {}. Filter with \
             layer, layout or search",
            Value::Object(cut)
        ));
    }
    if !external.is_empty() {
        result["external_references"] = json!(external);
    }
    if !reader.unknown.is_empty() {
        result["not_understood"] = json!(reader.unknown);
    }
    if !notes.is_empty() {
        result["notes"] = json!(notes);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use acadrust::entities::{AttributeEntity, DimensionLinear, Insert, MText, Text};
    use acadrust::tables::BlockRecord;
    use acadrust::types::{DxfVersion, Vector3};
    use acadrust::DwgWriter;

    fn at(x: f64, y: f64) -> Vector3 {
        Vector3::new(x, y, 0.0)
    }

    fn drawing(version: DxfVersion) -> CadDocument {
        let mut doc = CadDocument::with_version(version);
        doc.header.code_page = "ANSI_1251".to_owned();
        doc.header.insertion_units = 4;
        let mut text = |value: &str, x: f64, y: f64| {
            let text = Text::with_value(value, at(x, y)).with_height(5.0);
            doc.add_entity(EntityType::Text(text)).unwrap();
        };
        // Two rows of a drawn table; the cells are not at exactly the same height.
        text("Болт М10", 50.0, 81.0);
        text("Поз. 1", 10.0, 80.0);
        text("Поз. 2", 10.0, 60.0);
        text("%%c20 %%p0.1", 50.0, 60.0);
        let mut note = MText::new();
        note.value = "{\\fArial|b1;Масса}\\P12 кг".to_owned();
        note.insertion_point = at(10.0, 20.0);
        note.height = 5.0;
        doc.add_entity(EntityType::MText(Box::new(note))).unwrap();
        let size = DimensionLinear::new(at(0.0, 0.0), at(250.0, 0.0));
        doc.add_entity(EntityType::Dimension(Box::new(Dimension::Linear(size))))
            .unwrap();
        doc
    }

    fn run(bytes: &[u8], args: Value) -> Value {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.dwg"), bytes).unwrap();
        let mut args = args;
        args["path"] = json!("a.dwg");
        dwg_read(dir.path(), None, &args)
    }

    fn texts(result: &Value) -> Vec<&str> {
        let items = result["texts"].as_array().unwrap().iter();
        items.map(|t| t["text"].as_str().unwrap()).collect()
    }

    #[test]
    fn russian_texts_and_dimensions_of_old_and_new_formats() {
        for version in [DxfVersion::AC1015, DxfVersion::AC1018, DxfVersion::AC1032] {
            let bytes = DwgWriter::write_to_vec(&drawing(version)).unwrap();
            let result = run(&bytes, json!({}));
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(result["units"], "millimeters");
            assert_eq!(
                texts(&result),
                ["Поз. 1", "Болт М10", "Поз. 2", "Ø20 ±0.1", "Масса\n12 кг"],
                "{version:?}"
            );
            assert_eq!(result["dimensions"][0]["value"], 250.0, "{result}");

            let result = run(&bytes, json!({"search": "болт", "max_items": 1}));
            assert_eq!(texts(&result), ["Болт М10"]);
            assert_eq!(result["truncated"], false);
            let result = run(&bytes, json!({"max_items": 1}));
            assert_eq!(result["truncated"], true);
            assert_eq!(texts(&result), ["Поз. 1"]);
        }
    }

    #[test]
    fn texts_and_attributes_of_blocks_are_placed_on_the_sheet() {
        let mut doc = drawing(DxfVersion::AC1032);
        let mut record = BlockRecord::new("ШТАМП");
        record.handle = doc.allocate_handle();
        let owner = record.handle;
        doc.block_records.add(record).unwrap();
        let mut inner = Text::with_value("Лист", at(1.0, 2.0)).with_height(1.0);
        inner.common.owner_handle = owner;
        doc.add_entity(EntityType::Text(inner)).unwrap();
        // The block contains itself, as in a damaged file.
        let mut circle = Insert::new("ШТАМП", at(0.0, 0.0));
        circle.common.owner_handle = owner;
        doc.add_entity(EntityType::Insert(circle)).unwrap();
        let mut insert = Insert::new("ШТАМП", at(100.0, 200.0)).with_uniform_scale(2.0);
        insert
            .attributes
            .push(AttributeEntity::new("НОМЕР".into(), "АБВ.001".into()));
        doc.add_entity(EntityType::Insert(insert)).unwrap();

        let result = describe(&doc, &json!({"search": "лист"}));
        let first = &result["texts"][0];
        assert_eq!((&first["x"], &first["y"]), (&json!(102.0), &json!(204.0)));
        assert_eq!(first["height"], 2.0);
        assert_eq!(first["block"], "ШТАМП");
        let result = describe(&doc, &json!({}));
        assert_eq!(result["inserts"][0]["attributes"]["НОМЕР"], "АБВ.001");
    }

    #[test]
    fn damaged_and_foreign_files_give_an_error() {
        let bytes = DwgWriter::write_to_vec(&drawing(DxfVersion::AC1032)).unwrap();
        for bad in [&b"hello"[..], b"AC1032", &bytes[..bytes.len() / 3]] {
            let result = run(bad, json!({}));
            assert_eq!(result["status"], "error", "{result}");
        }
    }

    #[test]
    fn a_wrong_code_page_is_noticed_and_corrected() {
        let mut doc = CadDocument::with_version(DxfVersion::AC1032);
        for (text, encoding) in [
            ("Поз. Кол.", encoding_rs::WINDOWS_1251),
            ("基础设计 C30", encoding_rs::GBK),
        ] {
            let bytes = encoding.encode(text).0;
            let garbled = encoding_rs::WINDOWS_1252
                .decode_without_bom_handling(&bytes)
                .0;
            let text = Text::with_value(garbled, at(0.0, 0.0)).with_height(1.0);
            doc.add_entity(EntityType::Text(text)).unwrap();
        }
        let bytes = DwgWriter::write_to_vec(&doc).unwrap();
        let result = run(&bytes, json!({}));
        assert!(
            result["notes"][0].as_str().unwrap().contains("cp1251"),
            "{result}"
        );
        let result = run(&bytes, json!({"encoding": "cp1251", "search": "поз"}));
        assert_eq!(texts(&result), ["Поз. Кол."], "{result}");
        let result = run(&bytes, json!({"encoding": "gbk", "search": "设计"}));
        assert_eq!(texts(&result), ["基础设计 C30"], "{result}");
        assert_eq!(result["notes"], Value::Null);
        assert_eq!(run(&bytes, json!({"encoding": "x"}))["status"], "error");
        assert!(!is_garbled("Notes d'exécution, 45° ±0.1 Größe"));
    }

    #[test]
    fn codes_in_texts() {
        assert_eq!(plain("%%u45%%d%%u \\U+2205 50% \\x %%"), "45° ∅ 50% \\x %%");
    }
}
