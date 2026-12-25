//! `dwg_edit`: replace the texts of a DWG or DXF drawing, for example with their translation.
//!
//! Everything else keeps the bytes it had. The result is read again before it is saved.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;

use acadrust::entities::attribute_definition::HorizontalAlignment;
use acadrust::entities::{AttributeEntity, TextHorizontalAlignment};
use acadrust::tables::TextStyle;
use acadrust::types::{DxfVersion, Vector3};
use acadrust::{CadDocument, DwgWriter, DxfWriter, EntityType, Handle};
use encoding_rs::Encoding;
use serde_json::{json, Value};

use crate::cad::{encoding_of, kind, load, plain, plain_mtext, recoded, shown_dimension};
use crate::excel_tools::{resolve_workspace_path, with_status, write_file_atomically};

/// Narrower letters are hard to read.
const MIN_WIDTH: f64 = 0.6;
const LISTED: usize = 50;

pub(crate) fn dwg_edit(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(edit(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn edit(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let out = args["out_path"].as_str().ok_or("out_path is required")?;
    let as_dxf = match out.to_ascii_lowercase().rsplit_once('.') {
        Some((_, "dwg")) => false,
        Some((_, "dxf")) => true,
        _ => return Err("out_path must end with .dwg or .dxf".to_owned()),
    };
    let target = resolve_workspace_path(root, profile, out, false)?;
    let replace = args["replace"]
        .as_object()
        .filter(|map| !map.is_empty())
        .ok_or("replace must be a dictionary {text of the drawing: new text}")?;
    let mut wanted = HashMap::new();
    for (old, new) in replace {
        let new = new.as_str().ok_or("replace: both sides must be texts")?;
        wanted.insert(key(old), (old.as_str(), new));
    }
    let encoding = encoding_of(args)?;
    let mut doc = load(root, profile, args)?;
    let font = args["font"].as_str().map(str::trim);
    let mut editor = Editor {
        wanted,
        encoding,
        font: font.filter(|f| !f.is_empty()).unwrap_or("Arial").to_owned(),
        old_page: (doc.version < DxfVersion::AC1021).then(|| code_page(&doc.header.code_page)),
        styles: styles_without_letters(&doc),
        used: BTreeSet::new(),
        need_font: BTreeSet::new(),
        condensed: 0,
        too_long: Vec::new(),
    };
    let damaged = |_| "the contents of the drawing are damaged".to_owned();
    let changed = catch_unwind(AssertUnwindSafe(|| editor.apply(&mut doc))).map_err(damaged)??;
    let missing: Vec<&str> = editor
        .wanted
        .iter()
        .filter(|(key, _)| !editor.used.contains(*key))
        .map(|(_, (old, _))| *old)
        .collect();
    if changed.is_empty() {
        return Err("none of the texts was found: take them from dwg_read exactly".to_owned());
    }

    let bytes = catch_unwind(AssertUnwindSafe(|| {
        if as_dxf {
            DxfWriter::new(&doc).write_to_vec()
        } else {
            DwgWriter::write_to_vec(&doc)
        }
        .map_err(|e| e.to_string())
    }))
    .unwrap_or_else(|_| Err("the drawing has contents that cannot be written".to_owned()))
    .map_err(|e| format!("cannot write the drawing: {e}"))?;
    check(&doc, &bytes, &changed)
        .map_err(|e| format!("the drawing was not saved, because it would be damaged: {e}"))?;
    write_file_atomically(&target, |file| {
        std::io::Write::write_all(file, &bytes).map_err(|e| e.to_string())
    })?;

    let mut result = json!({
        "path": out,
        "replaced": changed.len(),
        "not_found": missing.iter().take(LISTED).collect::<Vec<_>>(),
        "not_found_count": missing.len(),
        "condensed": editor.condensed,
        "too_long_count": editor.too_long.len(),
        "too_long": editor.too_long.iter().take(LISTED).collect::<Vec<_>>(),
    });
    if !editor.need_font.is_empty() {
        result["notes"] = json!([format!(
            "some texts used CAD fonts, which may have no letters of the new language; they now \
             use {}",
            editor.font
        )]);
    }
    Ok(result)
}

/// Texts are found also when spaces and line breaks differ.
fn key(text: &str) -> String {
    let words = text.split_whitespace().collect::<Vec<_>>().join(" ");
    words.replace(['⌀', '∅'], "Ø")
}

fn code_page(name: &str) -> &'static Encoding {
    let number = name.rsplit('_').next().unwrap_or("");
    let label = match number {
        "932" => "shift_jis".to_owned(),
        "936" => "gbk".to_owned(),
        "949" => "euc-kr".to_owned(),
        "950" => "big5".to_owned(),
        _ => format!("windows-{number}"),
    };
    Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252)
}

/// Styles with a CAD font (SHX): most of them hold only Latin, or Latin and Chinese.
fn styles_without_letters(doc: &CadDocument) -> BTreeSet<String> {
    let styles = doc.text_styles.iter().filter(|style| {
        let file = style.font_file.to_ascii_lowercase();
        let outline = [".ttf", ".ttc", ".otf"].iter().any(|e| file.ends_with(e));
        !outline && style.true_type_font.is_empty()
    });
    styles.map(|style| style.name.to_lowercase()).collect()
}

struct Editor<'a> {
    /// Normalized old text: the old text as given, the new one.
    wanted: HashMap<String, (&'a str, &'a str)>,
    encoding: Option<&'static Encoding>,
    font: String,
    /// The encoding of files before AutoCAD 2007; later ones hold any letter.
    old_page: Option<&'static Encoding>,
    styles: BTreeSet<String>,
    used: BTreeSet<String>,
    /// Styles that must get another font for the new texts.
    need_font: BTreeSet<String>,
    condensed: usize,
    too_long: Vec<String>,
}

/// About how wide a text is, in units of its height.
fn width_of(text: &str) -> f64 {
    let line = |line: &str| -> f64 {
        line.chars()
            .map(|c| match c {
                '\u{2e80}'.. => 1.4,
                ' ' | '.' | ',' | ':' | ';' | '\'' | '|' | '!' | 'i' | 'j' | 'l' | 't' | 'f'
                | 'I' | '(' | ')' | '-' | '/' => 0.42,
                'ш' | 'щ' | 'ж' | 'ю' | 'ы' | 'м' | 'ф' | 'm' | 'w' => 1.08,
                'Ш' | 'Щ' | 'Ж' | 'Ю' | 'Ы' | 'М' | 'Ф' | 'M' | 'W' => 1.25,
                c if c.is_uppercase() => 0.98,
                _ => 0.78,
            })
            .sum()
    };
    text.lines().map(line).fold(0.0, f64::max)
}

/// The formatting at the beginning of an MTEXT, without its font and width.
fn leading_format(raw: &str) -> (String, f64) {
    let (mut rest, mut kept, mut width) = (raw, String::new(), 1.0);
    loop {
        rest = rest.trim_start_matches('{');
        let Some(code) = rest.strip_prefix('\\').and_then(|t| t.chars().next()) else {
            break;
        };
        match code {
            'L' | 'O' | 'K' => {
                kept.push_str(&rest[..2]);
                rest = &rest[2..];
            }
            'f' | 'F' | 'H' | 'C' | 'c' | 'W' | 'Q' | 'T' | 'A' | 'p' => {
                let Some(end) = rest.find(';') else { break };
                match code {
                    'f' | 'F' => {}
                    'W' => width = rest[2..end].trim_end_matches('x').parse().unwrap_or(1.0),
                    _ => kept.push_str(&rest[..=end]),
                }
                rest = &rest[end + 1..];
            }
            _ => break,
        }
    }
    (kept, width)
}

impl Editor<'_> {
    fn find(&mut self, shown: &str) -> Option<String> {
        let real = self.encoding.and_then(|e| recoded(shown, e));
        for text in [Some(shown), real.as_deref()].into_iter().flatten() {
            let key = key(text);
            if let Some((_, new)) = self.wanted.get(&key) {
                let new = (*new).to_owned();
                self.used.insert(key);
                return (new != shown).then_some(new);
            }
        }
        None
    }

    /// How much to condense the new text, so that it takes the place of the old one.
    fn fit(&mut self, old: &str, new: &str) -> f64 {
        let (old, wide) = (width_of(old), width_of(new));
        if wide <= old * 1.05 {
            return 1.0;
        }
        self.condensed += 1;
        if old / wide < MIN_WIDTH {
            self.too_long.push(new.to_owned());
        }
        (old / wide).max(MIN_WIDTH)
    }

    /// Letters outside the code page of an old file are written as `\U+0416`.
    fn storable(&self, text: &str) -> String {
        let Some(page) = self.old_page else {
            return text.to_owned();
        };
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            let mut one = [0; 4];
            if c.is_ascii() || !page.encode(c.encode_utf8(&mut one)).2 {
                out.push(c);
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\U+{unit:04X}"));
                }
            }
        }
        out
    }

    /// Signs that CAD fonts know only by their codes.
    fn signs(text: &str) -> String {
        text.replace(['⌀', '∅', 'Ø'], "%%c")
            .replace('°', "%%d")
            .replace('±', "%%p")
    }

    fn simple(&self, new: &str) -> String {
        let line = new.split_whitespace().collect::<Vec<_>>().join(" ");
        self.storable(&Self::signs(&line))
    }

    fn formatted(&self, raw: &str, new: &str, fit: f64) -> String {
        let (format, width) = leading_format(raw);
        let mut out = format;
        let width = width * fit;
        if (width - 1.0).abs() > 0.005 {
            out.push_str(&format!("\\W{width:.3};"));
        }
        let text = new
            .trim()
            .replace('\\', "\\\\")
            .replace('{', "\\{")
            .replace('}', "\\}")
            .replace("\r\n", "\n")
            .replace('\n', "\\P");
        let text = self.storable(&Self::signs(&text));
        if new.is_ascii() {
            return format!("{out}{text}");
        }
        let cyrillic = new.chars().any(|c| ('\u{400}'..='\u{4ff}').contains(&c));
        let charset = if cyrillic { 204 } else { 0 };
        format!("{{{out}\\f{}|b0|i0|c{charset}|p34;{text}}}", self.font)
    }

    /// The new value of an MTEXT-like text.
    fn mtext(&mut self, raw: &str) -> Option<(String, f64)> {
        let shown = plain_mtext(raw);
        let new = self.find(&shown)?;
        let fit = self.fit(&shown, &new);
        Some((self.formatted(raw, &new, fit), width_of(&new) * fit))
    }

    fn style_for(&mut self, style: &str, new: &str) -> Option<String> {
        let name = if style.is_empty() { "Standard" } else { style };
        if new.is_ascii() || !self.styles.contains(&name.to_lowercase()) {
            return None;
        }
        self.need_font.insert(name.to_owned());
        Some(outline_name(name))
    }

    fn change(&mut self, entity: &mut EntityType) -> bool {
        match entity {
            EntityType::Text(t) => {
                let shown = plain(&t.value);
                let Some(new) = self.find(&shown) else {
                    return false;
                };
                use TextHorizontalAlignment as Align;
                let anchor = match t.horizontal_alignment {
                    Align::Left => 0.0,
                    Align::Center | Align::Middle => 0.5,
                    Align::Right => 1.0,
                    // The program itself fits these between two points.
                    Align::Aligned | Align::Fit => -1.0,
                };
                if anchor >= 0.0 {
                    let fit = self.fit(&shown, &new);
                    let less = (width_of(&shown) - width_of(&new) * fit) * t.height;
                    shift(
                        &mut t.insertion_point,
                        t.rotation,
                        less * t.width_factor * anchor,
                    );
                    t.width_factor *= fit;
                }
                if let Some(style) = self.style_for(&t.style, &new) {
                    t.style = style;
                }
                t.value = self.simple(&new);
                true
            }
            EntityType::MText(t) => {
                let Some((value, width)) = self.mtext(&t.value) else {
                    return false;
                };
                // A single line stays a single line.
                if t.rectangle_width > 0.0 && !value.contains("\\P") {
                    let one_line = width_of(&plain_mtext(&t.value)) * t.height <= t.rectangle_width;
                    if one_line {
                        t.rectangle_width = t.rectangle_width.max(width * t.height * 1.05);
                    }
                }
                t.value = value;
                true
            }
            EntityType::MultiLeader(m) => match self.mtext(&m.context.text_string) {
                Some((value, _)) => {
                    m.context.text_string = value;
                    true
                }
                None => false,
            },
            EntityType::Dimension(d) => {
                let Some((shown, value)) = shown_dimension(d) else {
                    return false;
                };
                let Some(new) = self.find(&shown) else {
                    return false;
                };
                let raw = d.base().text_override().unwrap_or("").to_owned();
                let fit = self.fit(&shown, &new);
                let mut text = self.formatted(&raw, &new, fit);
                if raw.contains("<>") {
                    text = text.replacen(&value, "<>", 1);
                }
                d.base_mut().set_text_override(Some(text));
                true
            }
            EntityType::Table(t) => {
                let mut changed = false;
                for cell in t.rows.iter_mut().flat_map(|row| &mut row.cells) {
                    if let Some((value, _)) = self.mtext(cell.text_value()) {
                        cell.set_text(&value);
                        changed = true;
                    }
                }
                changed
            }
            EntityType::Insert(insert) => {
                let mut changed = false;
                for attribute in &mut insert.attributes {
                    changed |= self.attribute(attribute);
                }
                changed
            }
            EntityType::AttributeEntity(a) => self.attribute(a),
            EntityType::AttributeDefinition(a) => {
                let shown = plain_mtext(&a.default_value);
                let Some(new) = self.find(&shown) else {
                    return false;
                };
                a.width_factor *= self.fit(&shown, &new);
                if let Some(style) = self.style_for(&a.text_style, &new) {
                    a.text_style = style;
                }
                a.default_value = self.simple(&new);
                true
            }
            _ => false,
        }
    }

    fn attribute(&mut self, a: &mut AttributeEntity) -> bool {
        let shown = plain_mtext(&a.value);
        let Some(new) = self.find(&shown) else {
            return false;
        };
        use HorizontalAlignment as Align;
        let anchor = match a.horizontal_alignment {
            Align::Left => 0.0,
            Align::Center | Align::Middle => 0.5,
            Align::Right => 1.0,
            Align::Aligned | Align::Fit => -1.0,
        };
        if anchor >= 0.0 {
            let fit = self.fit(&shown, &new);
            let less = (width_of(&shown) - width_of(&new) * fit) * a.height;
            let by = less * a.width_factor * anchor;
            shift(&mut a.insertion_point, a.rotation, by);
            a.width_factor *= fit;
        }
        if let Some(style) = self.style_for(&a.text_style, &new) {
            a.text_style = style;
        }
        a.value = self.simple(&new);
        true
    }

    fn apply(&mut self, doc: &mut CadDocument) -> Result<BTreeMap<Handle, Vec<String>>, String> {
        let handles: Vec<Handle> = doc.entities().map(|e| e.common().handle).collect();
        let mut changed = BTreeMap::new();
        for handle in handles {
            // Only a changed entity is written anew.
            let Some(mut entity) = doc.get_entity(handle).cloned() else {
                continue;
            };
            if self.change(&mut entity) {
                changed.insert(handle, texts_of(&entity));
                if let Some(place) = doc.get_entity_mut(handle) {
                    *place = entity;
                    place.common_mut().raw_record = None;
                }
            }
        }
        for name in &self.need_font {
            let known = doc.text_styles.get(name).cloned();
            let mut style = known.unwrap_or_else(|| TextStyle::new(name));
            style.name = outline_name(name);
            if doc.text_styles.get(&style.name).is_some() {
                continue;
            }
            style.handle = doc.allocate_handle();
            style.font_file = format!("{}.ttf", self.font.to_lowercase());
            style.big_font_file = String::new();
            style.true_type_font = self.font.clone();
            doc.text_styles.add(style).map_err(|e| e.to_string())?;
        }
        Ok(changed)
    }
}

fn outline_name(style: &str) -> String {
    format!("{style}_TTF")
}

fn shift(point: &mut Vector3, rotation: f64, by: f64) {
    point.x += rotation.cos() * by;
    point.y += rotation.sin() * by;
}

/// What a person sees in the texts of an entity.
fn texts_of(entity: &EntityType) -> Vec<String> {
    match entity {
        EntityType::Text(t) => vec![plain(&t.value)],
        EntityType::MText(t) => vec![plain_mtext(&t.value)],
        EntityType::MultiLeader(m) => vec![plain_mtext(&m.context.text_string)],
        EntityType::Dimension(d) => shown_dimension(d).into_iter().map(|(t, _)| t).collect(),
        EntityType::Table(t) => {
            let cells = t.rows.iter().flat_map(|row| &row.cells);
            cells.map(|cell| plain_mtext(cell.text_value())).collect()
        }
        EntityType::Insert(i) => i.attributes.iter().map(|a| plain_mtext(&a.value)).collect(),
        EntityType::AttributeEntity(a) => vec![plain_mtext(&a.value)],
        EntityType::AttributeDefinition(a) => vec![plain_mtext(&a.default_value)],
        _ => Vec::new(),
    }
}

fn check(
    doc: &CadDocument,
    bytes: &[u8],
    changed: &BTreeMap<Handle, Vec<String>>,
) -> Result<(), String> {
    let again = catch_unwind(|| crate::cad::open(bytes.to_vec()))
        .unwrap_or_else(|_| Err("it cannot be read again".to_owned()))?;
    let count = |doc: &CadDocument| {
        let mut kinds = BTreeMap::new();
        for entity in doc.entities() {
            *kinds.entry(kind(entity)).or_insert(0usize) += 1;
        }
        kinds
    };
    let (before, after) = (count(doc), count(&again));
    if before != after {
        let lost = before.iter().find(|(k, n)| after.get(*k) != Some(n));
        return Err(format!("its objects differ ({lost:?})"));
    }
    for (handle, texts) in changed {
        if again.get_entity(*handle).map(texts_of).as_ref() != Some(texts) {
            return Err(format!("a text is not kept: {texts:?}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use acadrust::entities::Dimension;
    use acadrust::entities::{DimensionLinear, Insert, MText, Table, Text};

    fn at(x: f64, y: f64) -> Vector3 {
        Vector3::new(x, y, 0.0)
    }

    fn drawing(version: DxfVersion, page: &str) -> CadDocument {
        let mut doc = CadDocument::with_version(version);
        doc.header.code_page = page.to_owned();
        let mut add = |entity| doc.add_entity(entity).unwrap();
        add(EntityType::Text(
            Text::with_value("设计人", at(0.0, 50.0)).with_height(5.0),
        ));
        let mut middle = Text::with_value("DESIGNED BY", at(100.0, 50.0)).with_height(5.0);
        middle.horizontal_alignment = TextHorizontalAlignment::Center;
        middle.alignment_point = Some(at(130.0, 50.0));
        add(EntityType::Text(middle));
        add(EntityType::Text(
            Text::with_value("GB/T 1591", at(0.0, 30.0)).with_height(5.0),
        ));
        let mut note = MText::new();
        note.value = "{\\fSimSun|b0|i0|c134|p2;\\H3.5;技术要求\\P%%c20}".to_owned();
        note.insertion_point = at(0.0, 20.0);
        note.height = 5.0;
        add(EntityType::MText(Box::new(note)));
        let mut size = DimensionLinear::new(at(0.0, 0.0), at(250.0, 0.0));
        size.base.set_text_override(Some("<> 可调".to_owned()));
        add(EntityType::Dimension(Box::new(Dimension::Linear(size))));
        let mut stamp = Insert::new("STAMP", at(0.0, 0.0));
        let attribute = AttributeEntity::new("NAME".into(), "名称".into());
        stamp.attributes.push(attribute);
        add(EntityType::Insert(stamp));
        let mut table = Table::new(at(0.0, 0.0), 1, 2);
        table.set_cell_text(0, 0, "数量");
        table.set_cell_text(0, 1, "4");
        add(EntityType::Table(Box::new(table)));
        doc
    }

    fn run(bytes: &[u8], args: Value) -> (Value, Value) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.dwg"), bytes).unwrap();
        let mut args = args;
        args["path"] = json!("a.dwg");
        args["out_path"] = json!("out/b.dwg");
        let done = dwg_edit(dir.path(), None, &args);
        let read = json!({"path": "out/b.dwg"});
        (done, crate::cad::dwg_read(dir.path(), None, &read))
    }

    #[test]
    fn texts_are_replaced_by_their_translation() {
        for (version, page) in [
            (DxfVersion::AC1015, "ANSI_936"),
            // Cyrillic does not fit into this code page.
            (DxfVersion::AC1018, "ANSI_1252"),
            (DxfVersion::AC1032, "ANSI_936"),
        ] {
            let mut doc = drawing(version, page);
            if page == "ANSI_1252" {
                // Nor does Chinese.
                for entity in doc.entities_mut() {
                    if let EntityType::Text(t) = entity {
                        if !t.value.is_ascii() {
                            t.value = "\\U+8BBE\\U+8BA1\\U+4EBA".to_owned();
                        }
                    }
                }
            }
            let bytes = DwgWriter::write_to_vec(&doc).unwrap();
            let mut replace = json!({
                "设计人": "Разработал {А}",
                "DESIGNED BY": "Разработал",
                "нет такого": "x",
            });
            if page != "ANSI_1252" {
                replace["技术要求\n⌀20"] = json!("Технические требования\n⌀20");
                replace["250 可调"] = json!("250 регулируется");
                replace["名称"] = json!("Наименование");
                replace["数量"] = json!("Количество");
            }
            let (done, read) = run(&bytes, json!({"replace": replace}));
            assert_eq!(done["status"], "ok", "{version:?} {done}");
            assert_eq!(done["not_found"], json!(["нет такого"]));
            let texts = read["texts"].to_string();
            assert!(texts.contains("Разработал {А}"), "{texts}");
            assert!(texts.contains("GB/T 1591"), "{texts}");
            assert!(!texts.contains("DESIGNED"), "{texts}");
            if page != "ANSI_1252" {
                assert_eq!(done["replaced"], 6);
                assert!(texts.contains("Технические требования\\nØ20"), "{texts}");
                assert_eq!(read["dimensions"][0]["text"], "250 регулируется", "{read}");
                assert_eq!(read["inserts"][0]["attributes"]["NAME"], "Наименование");
                assert_eq!(read["tables"][0]["rows"][0], json!(["Количество", "4"]));
            }
        }
    }

    #[test]
    fn long_texts_are_condensed_around_their_anchor_in_a_font_with_letters() {
        let mut doc = drawing(DxfVersion::AC1032, "ANSI_936");
        let mut style = TextStyle::new("CHINA");
        style.handle = doc.allocate_handle();
        style.font_file = "txt.shx".into();
        style.big_font_file = "hztxt.shx".into();
        doc.text_styles.add(style).unwrap();
        for entity in doc.entities_mut() {
            if let EntityType::Text(t) = entity {
                t.style = "CHINA".into();
            }
        }
        let bytes = DwgWriter::write_to_vec(&doc).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.dwg"), &bytes).unwrap();
        let args = json!({"path": "a.dwg", "out_path": "b.dwg", "replace": {
            "设计人": "Главный разработчик", "DESIGNED BY": "Кто"}});
        let done = dwg_edit(dir.path(), None, &args);
        assert_eq!(done["condensed"], 1, "{done}");
        assert_eq!(done["too_long"], json!(["Главный разработчик"]));
        assert!(done["notes"][0].as_str().unwrap().contains("Arial"));
        let again = crate::cad::open(std::fs::read(dir.path().join("b.dwg")).unwrap()).unwrap();
        let texts: Vec<Text> = again
            .entities()
            .filter_map(|e| match e {
                EntityType::Text(t) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            (texts[0].width_factor, texts[0].insertion_point.x),
            (0.6, 0.0)
        );
        assert!(texts[1].insertion_point.x > 100.0);
        assert_eq!(texts[0].style, "CHINA_TTF");
        assert_eq!(texts[2].style, "CHINA");
        let font = again.text_styles.get("CHINA_TTF").unwrap();
        assert_eq!(
            (font.font_file.as_str(), font.big_font_file.as_str()),
            ("arial.ttf", "")
        );
    }

    #[test]
    fn formatting_and_mistakes() {
        assert_eq!(
            leading_format("{\\fSimSun|b0;\\H2.5x;\\W0.8;\\C1;字\\H1;"),
            ("\\H2.5x;\\C1;".to_owned(), 0.8)
        );
        let bytes = DwgWriter::write_to_vec(&drawing(DxfVersion::AC1032, "ANSI_936")).unwrap();
        for replace in [json!({}), json!({"other": "x"}), json!({"设计人": 5})] {
            let (done, read) = run(&bytes, json!({"replace": replace}));
            assert_eq!(done["status"], "error", "{done}");
            assert_eq!(read["status"], "error");
        }
    }
}
