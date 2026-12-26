//! `pdf_write`: a new PDF from the same blocks as `docx_write`, and pages of other PDF files.

use std::collections::HashMap;
use std::path::Path;

use krilla::geom::Size;
use krilla::metadata::Metadata;
use krilla::page::PageSettings;
use krilla::pdf::PdfDocument;
use serde_json::{json, Value};

use super::{
    parse_inline_runs, parse_markdown_to_doc_blocks, parse_structured_doc_blocks,
    sanitize_hex_color, DocBlock, InlineRun, TableData,
};
use crate::excel_tools::{resolve_workspace_path, with_status};
use crate::pdf_draw::{
    draw_picture, draw_rect, draw_shaped, load_picture, Color, Fonts, Picture, Shaped, Style,
    BLACK, LINE,
};
use crate::pdf_edit::{build, load, page_numbers, save, source};

const CM: f64 = 72.0 / 2.54;
const TEXT: f64 = 11.0;
const CELL: f64 = 9.5;
const PADDING: f64 = 4.0;
const BLUE: Color = [31, 56, 100];
const GRAY: Color = [90, 90, 90];
const RULE: Color = [190, 198, 208];
const SHADE: Color = [234, 239, 246];
const CODE: Color = [243, 244, 246];
const MAX_PAGES: usize = 5_000;

pub(crate) fn pdf_write(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(write(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

enum Mark {
    Text {
        shaped: Shaped,
        at: (f64, f64),
        size: f64,
        color: Color,
        italic: bool,
    },
    Rect([f64; 4], Color),
    Picture(usize, [f64; 4]),
}

enum Sheet {
    Own(Vec<Mark>),
    /// A page of another file.
    Foreign(usize, usize),
}

/// A piece of a line without a place to break it.
struct Word {
    text: String,
    style: Style,
    size: f64,
    color: Color,
    underline: bool,
    strike: bool,
    shaded: bool,
    width: f64,
}

type Row = Vec<Word>;

struct Paragraph {
    size: f64,
    bold: bool,
    italic: bool,
    color: Color,
    indent: f64,
    align: f64,
    before: f64,
    after: f64,
    /// What stands left of the first line: a bullet or a number.
    marker: Option<String>,
    /// Room that must be left below, so that a heading does not end a page.
    keep: f64,
}

impl Default for Paragraph {
    fn default() -> Self {
        Self {
            size: TEXT,
            bold: false,
            italic: false,
            color: BLACK,
            indent: 0.0,
            align: 0.0,
            before: 0.0,
            after: 7.0,
            marker: None,
            keep: 0.0,
        }
    }
}

struct Layout {
    fonts: Fonts,
    width: f64,
    height: f64,
    margin: f64,
    sheets: Vec<Sheet>,
    /// Where the next block starts on the last sheet.
    y: f64,
    pictures: Vec<Picture>,
}

fn alignment(align: Option<&str>) -> Option<f64> {
    match align?.to_ascii_lowercase().as_str() {
        "center" | "centre" => Some(0.5),
        "right" | "end" => Some(1.0),
        "left" | "start" | "justify" => Some(0.0),
        _ => None,
    }
}

fn color_of(run: &InlineRun) -> Option<Color> {
    let hex = sanitize_hex_color(run.color.as_deref()?)?;
    let n = u32::from_str_radix(&hex, 16).ok()?;
    Some([(n >> 16) as u8, (n >> 8) as u8, n as u8])
}

impl Layout {
    fn room(&self) -> f64 {
        self.width - 2.0 * self.margin
    }

    fn bottom(&self) -> f64 {
        self.height - self.margin
    }

    fn new_page(&mut self) {
        self.sheets.push(Sheet::Own(Vec::new()));
        self.y = self.margin;
    }

    fn mark(&mut self, mark: Mark) {
        if !matches!(self.sheets.last(), Some(Sheet::Own(_))) {
            self.new_page();
        }
        if let Some(Sheet::Own(marks)) = self.sheets.last_mut() {
            marks.push(mark);
        }
    }

    /// Go on to the next page unless this much fits.
    fn need(&mut self, height: f64) {
        let own = matches!(self.sheets.last(), Some(Sheet::Own(_)));
        if !own || (self.y + height > self.bottom() + 0.01 && self.y > self.margin) {
            self.new_page();
        }
    }

    fn rows(&mut self, runs: &[InlineRun], base: &Paragraph, width: f64) -> Vec<Row> {
        let mut rows: Vec<Row> = vec![Vec::new()];
        let mut used = 0.0;
        for run in runs {
            let style = Style {
                bold: base.bold || run.bold,
                italic: base.italic || run.italic,
                mono: run.code,
            };
            let size = run.size_pt.map_or(base.size, |pt| pt.clamp(4.0, 96.0));
            let color = color_of(run).unwrap_or(base.color);
            for (at, part) in run.text.split('\n').enumerate() {
                if at > 0 {
                    rows.push(Vec::new());
                    used = 0.0;
                }
                for word in part.split_inclusive(' ') {
                    let solid = self.fonts.width(word.trim_end(), style) * size;
                    if used + solid > width && used > 0.0 {
                        rows.push(Vec::new());
                        used = 0.0;
                    }
                    let pieces = if solid > width {
                        self.fonts.wrap(word, style, width / size)
                    } else {
                        vec![word.to_owned()]
                    };
                    for (at, piece) in pieces.into_iter().enumerate() {
                        if at > 0 {
                            rows.push(Vec::new());
                            used = 0.0;
                        }
                        let wide = self.fonts.width(&piece, style) * size;
                        used += wide;
                        if let Some(row) = rows.last_mut() {
                            row.push(Word {
                                text: piece,
                                style,
                                size,
                                color,
                                underline: run.underline,
                                strike: run.strike,
                                shaded: run.code,
                                width: wide,
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    fn row_height(row: &Row, size: f64) -> f64 {
        row.iter().map(|w| w.size).fold(size, f64::max) * LINE
    }

    fn put_row(&mut self, row: &Row, x: f64, top: f64, width: f64, align: f64, size: f64) {
        let used: f64 = row.iter().map(|w| w.width).sum();
        // The space after the last word does not count.
        let tail = row.last().map_or(0.0, |w| {
            let spaces = w.text.len() - w.text.trim_end().len();
            spaces as f64 * w.size * 0.278
        });
        let mut x = x + (width - used + tail).max(0.0) * align;
        let tallest = row.iter().map(|w| w.size).fold(size, f64::max);
        let base = top + tallest * (LINE - 1.0) / 2.0 + tallest * 0.85;
        for word in row {
            let line = |up: f64| {
                let area = [x, base + up * word.size, word.width, word.size * 0.06];
                Mark::Rect(area, word.color)
            };
            if word.shaded {
                let area = [x, base - word.size * 0.8, word.width, word.size * 1.02];
                self.mark(Mark::Rect(area, CODE));
            }
            let shaped = self.fonts.shape(&word.text, word.style);
            self.mark(Mark::Text {
                shaped,
                at: (x, base),
                size: word.size,
                color: word.color,
                italic: word.style.italic,
            });
            if word.underline {
                self.mark(line(0.11));
            }
            if word.strike {
                self.mark(line(-0.27));
            }
            x += word.width;
        }
    }

    fn paragraph(&mut self, runs: &[InlineRun], look: &Paragraph) {
        let width = self.room() - look.indent;
        let rows = self.rows(runs, look, width);
        if self.y > self.margin {
            self.y += look.before;
        }
        let first = rows
            .first()
            .map_or(0.0, |row| Self::row_height(row, look.size));
        self.need(first + look.keep);
        for (at, row) in rows.iter().enumerate() {
            let height = Self::row_height(row, look.size);
            self.need(height);
            let x = self.margin + look.indent;
            if let Some(marker) = look.marker.as_ref().filter(|_| at == 0) {
                let shaped = self.fonts.shape(marker, Style::default());
                let left = x - shaped.width * look.size - look.size * 0.5;
                let base = self.y + look.size * ((LINE - 1.0) / 2.0 + 0.85);
                self.mark(Mark::Text {
                    shaped,
                    at: (left, base),
                    size: look.size,
                    color: look.color,
                    italic: false,
                });
            }
            self.put_row(row, x, self.y, width, look.align, look.size);
            self.y += height;
        }
        self.y += look.after;
    }

    fn code(&mut self, code: &str) {
        let style = Style {
            mono: true,
            ..Style::default()
        };
        let (size, room) = (9.0, self.room());
        let lines = self.fonts.wrap(code, style, (room - 12.0) / size);
        for line in &lines {
            let height = size * LINE;
            self.need(height);
            let (x, y) = (self.margin, self.y);
            // One area without seams.
            self.mark(Mark::Rect([x, y - 0.3, room, height + 0.6], CODE));
            let shaped = self.fonts.shape(line, style);
            self.mark(Mark::Text {
                shaped,
                at: (x + 6.0, y + size),
                size,
                color: BLACK,
                italic: false,
            });
            self.y += height;
        }
        self.y += 8.0;
    }

    /// Columns as wide as their texts ask for, within the page.
    fn columns(&mut self, table: &TableData) -> Vec<f64> {
        let all: Vec<&Vec<String>> = table.headers.iter().chain(&table.rows).collect();
        let count = all.first().map_or(0, |row| row.len());
        let room = self.room();
        let (mut wanted, mut least) = (vec![0.0_f64; count], vec![0.0_f64; count]);
        for row in all.iter().take(500) {
            for (at, cell) in row.iter().enumerate() {
                let cell: String = cell.chars().take(300).collect();
                let bold = Style {
                    bold: true,
                    ..Style::default()
                };
                let extra = 2.0 * PADDING + 1.0;
                for line in cell.lines() {
                    let width = self.fonts.width(line, bold) * CELL + extra;
                    wanted[at] = wanted[at].max(width);
                }
                for word in cell.split_whitespace() {
                    let width = self.fonts.width(word, bold) * CELL + extra;
                    least[at] = least[at].max(width);
                }
            }
        }
        for width in wanted.iter_mut().chain(&mut least) {
            *width = width.max(16.0);
        }
        let total: f64 = wanted.iter().sum();
        if total <= room {
            // A table of two short columns does not have to span the page.
            let stretch = if total > room * 0.6 {
                room / total
            } else {
                1.0
            };
            return wanted.iter().map(|w| w * stretch).collect();
        }
        let smallest: f64 = least.iter().sum();
        if smallest >= room {
            return least.iter().map(|w| w * room / smallest).collect();
        }
        // What is left goes to the columns with long texts.
        let share = (room - smallest) / (total - smallest);
        let pairs = wanted.iter().zip(&least);
        pairs.map(|(w, l)| l + (w - l) * share).collect()
    }

    fn table(&mut self, table: &TableData) {
        let columns = self.columns(table);
        let header = table.headers.as_ref();
        self.y += 2.0;
        if let Some(header) = header {
            self.table_row(header, &columns, true, None);
        }
        for row in &table.rows {
            self.table_row(row, &columns, false, header);
        }
        self.y += 10.0;
    }

    fn table_row(
        &mut self,
        cells: &[String],
        columns: &[f64],
        head: bool,
        header: Option<&Vec<String>>,
    ) {
        let look = Paragraph {
            size: CELL,
            bold: head,
            ..Paragraph::default()
        };
        let mut texts: Vec<Vec<Row>> = cells
            .iter()
            .zip(columns)
            .map(|(cell, width)| self.rows(&parse_inline_runs(cell), &look, width - 2.0 * PADDING))
            .collect();
        let line = CELL * LINE;
        loop {
            let tallest = texts.iter().map(Vec::len).max().unwrap_or(0).max(1);
            let page = self.bottom() - self.margin;
            let whole = tallest as f64 * line + 2.0 * PADDING;
            let before = self.sheets.len();
            // A row moves to the next page as a whole when it can.
            self.need(whole.min(page));
            if self.sheets.len() > before && before > 0 {
                if let Some(header) = header {
                    self.table_row(header, columns, true, None);
                }
            }
            let free = self.bottom() - self.y - 2.0 * PADDING;
            let fitting = ((free + 0.01) / line).floor().max(1.0) as usize;
            let now = tallest.min(fitting);
            let height = now as f64 * line + 2.0 * PADDING;
            let (left, top) = (self.margin, self.y);
            let total: f64 = columns.iter().sum();
            if head {
                self.mark(Mark::Rect([left, top, total, height], SHADE));
            }
            let mut x = left;
            for (text, width) in texts.iter_mut().zip(columns) {
                let rest = text.split_off(now.min(text.len()));
                for (at, row) in text.iter().enumerate() {
                    let y = top + PADDING + at as f64 * line;
                    self.put_row(row, x + PADDING, y, width - 2.0 * PADDING, 0.0, CELL);
                }
                *text = rest;
                self.mark(Mark::Rect([x, top, 0.5, height], RULE));
                x += width;
            }
            self.mark(Mark::Rect([x, top, 0.5, height], RULE));
            self.mark(Mark::Rect([left, top, total, 0.5], RULE));
            self.mark(Mark::Rect([left, top + height, total + 0.5, 0.5], RULE));
            self.y += height;
            if texts.iter().all(Vec::is_empty) || self.sheets.len() > MAX_PAGES {
                break;
            }
        }
    }

    fn picture(&mut self, picture: Picture, caption: &str, width_cm: Option<f64>, align: f64) {
        let look = Paragraph {
            size: 9.5,
            italic: true,
            color: GRAY,
            align,
            after: 10.0,
            ..Paragraph::default()
        };
        let below = if caption.is_empty() {
            0.0
        } else {
            9.5 * LINE * 2.0 + 4.0
        };
        let page = self.bottom() - self.margin - below;
        let wanted = width_cm
            .filter(|cm| cm.is_finite() && *cm > 0.0)
            .map_or(picture.width * 0.75, |cm| cm * CM);
        let scale = (wanted / picture.width)
            .min(self.room() / picture.width)
            .min(page / picture.height);
        let (width, height) = (picture.width * scale, picture.height * scale);
        self.need(height + below);
        let x = self.margin + (self.room() - width) * align;
        self.pictures.push(picture);
        let area = [x, self.y, width, height];
        self.mark(Mark::Picture(self.pictures.len() - 1, area));
        self.y += height + if caption.is_empty() { 10.0 } else { 4.0 };
        if !caption.is_empty() {
            self.paragraph(&parse_inline_runs(caption), &look);
        }
    }
}

fn page_size(args: &Value) -> Result<(f64, f64), String> {
    let raw = args["page_size"].as_str().unwrap_or("A4").trim();
    let (width, height) = match raw.to_ascii_uppercase().as_str() {
        "A0" => (2383.94, 3370.39),
        "A1" => (1683.78, 2383.94),
        "A2" => (1190.55, 1683.78),
        "A3" => (841.89, 1190.55),
        "" | "A4" => (595.28, 841.89),
        "A5" => (419.53, 595.28),
        "LETTER" => (612.0, 792.0),
        _ => return Err(format!("unknown page_size '{raw}': use A0 to A5 or Letter")),
    };
    Ok(if args["landscape"].as_bool().unwrap_or(false) {
        (height, width)
    } else {
        (width, height)
    })
}

fn write(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let out = args["path"].as_str().ok_or("path is required")?;
    if !out.to_ascii_lowercase().ends_with(".pdf") {
        return Err("path must end with .pdf".to_owned());
    }
    let target = resolve_workspace_path(root, profile, out, false)?;
    let (width, height) = page_size(args)?;
    let mut layout = Layout {
        fonts: Fonts::load(root, profile, args["font"].as_str())?,
        width,
        height,
        margin: args["margin_cm"].as_f64().unwrap_or(2.0).clamp(0.0, 8.0) * CM,
        sheets: Vec::new(),
        y: 0.0,
        pictures: Vec::new(),
    };
    let title = args["title"].as_str().map(str::trim).unwrap_or("");
    if !title.is_empty() {
        let look = Paragraph {
            size: 20.0,
            bold: true,
            color: BLUE,
            after: 14.0,
            ..Paragraph::default()
        };
        layout.paragraph(&parse_inline_runs(title), &look);
    }

    let mut files: Vec<(Vec<u8>, PdfDocument)> = Vec::new();
    let mut next_list = 2;
    let mut written = 0;
    for name in ["blocks", "content"] {
        match &args[name] {
            Value::Null => {}
            Value::String(text) => {
                let blocks = parse_markdown_to_doc_blocks(text, &mut next_list);
                written += blocks.len();
                layout_blocks(&mut layout, root, profile, &blocks)?;
            }
            Value::Array(items) => {
                for (at, item) in items.iter().enumerate() {
                    written += 1;
                    if item["type"].as_str() == Some("pdf") {
                        let raw = item["path"]
                            .as_str()
                            .ok_or(format!("{name}[{at}]: path is required"))?;
                        add_pages(
                            &mut layout,
                            &mut files,
                            load(root, profile, raw)?,
                            &item["pages"],
                        )
                        .map_err(|e| format!("{raw}: {e}"))?;
                        continue;
                    }
                    // One at a time, so that pages of other files come in their place.
                    let blocks =
                        parse_structured_doc_blocks(std::slice::from_ref(item), &mut next_list)
                            .map_err(|e| e.replacen("blocks[0]", &format!("{name}[{at}]"), 1))?;
                    layout_blocks(&mut layout, root, profile, &blocks)?;
                }
            }
            _ => {
                return Err(format!(
                    "'{name}' must be a Markdown text or a list of blocks"
                ))
            }
        }
        if layout.sheets.len() > MAX_PAGES {
            return Err(format!("more than {MAX_PAGES} pages"));
        }
    }
    // A page break at the very end.
    while layout.sheets.len() > 1
        && matches!(layout.sheets.last(), Some(Sheet::Own(marks)) if marks.is_empty())
    {
        layout.sheets.pop();
    }
    if layout.sheets.is_empty() {
        return Err("nothing to write: pass content, blocks or title".to_owned());
    }
    if args["page_numbers"].as_bool().unwrap_or(false) {
        number_pages(&mut layout);
    }

    let bytes = build(|document| {
        if !title.is_empty() {
            document.set_metadata(Metadata::new().title(title.to_owned()));
        }
        for sheet in &layout.sheets {
            let marks = match sheet {
                Sheet::Foreign(file, page) => {
                    document.embed_pdf_pages(&files[*file].1, &[*page]);
                    continue;
                }
                Sheet::Own(marks) => marks,
            };
            let size = Size::from_wh(width as f32, height as f32).ok_or("the page has no size")?;
            let mut page = document.start_page_with(PageSettings::new(size));
            let mut surface = page.surface();
            for mark in marks {
                match mark {
                    Mark::Text {
                        shaped,
                        at,
                        size,
                        color,
                        italic,
                    } => draw_shaped(&mut surface, shaped, *at, *size, *color, *italic),
                    Mark::Rect([x, y, w, h], color) => {
                        draw_rect(&mut surface, *x, *y, *w, *h, *color);
                    }
                    Mark::Picture(at, area) => {
                        draw_picture(&mut surface, &layout.pictures[*at], *area);
                    }
                }
            }
            surface.finish();
            page.finish();
        }
        Ok(())
    })?;
    save(&target, &bytes, layout.sheets.len())?;
    let mut result = json!({
        "path": out, "page_count": layout.sheets.len(), "blocks_written": written,
        "images_written": layout.pictures.len(),
    });
    let notes = layout.fonts.notes();
    if !notes.is_empty() {
        result["notes"] = json!(notes);
    }
    Ok(result)
}

fn add_pages(
    layout: &mut Layout,
    files: &mut Vec<(Vec<u8>, PdfDocument)>,
    data: Vec<u8>,
    pages: &Value,
) -> Result<(), String> {
    let count = crate::pdf_render::page_count(&data)
        .filter(|&count| count > 0)
        .ok_or("cannot read the PDF: it is damaged or needs a password")?;
    let wanted = page_numbers(pages, count)?.unwrap_or_else(|| (1..=count).collect());
    let file = match files.iter().position(|(known, _)| *known == data) {
        Some(file) => file,
        None => {
            let document = source(&data)?;
            files.push((data, document));
            files.len() - 1
        }
    };
    if matches!(layout.sheets.last(), Some(Sheet::Own(marks)) if marks.is_empty()) {
        layout.sheets.pop();
    }
    let sheets = wanted
        .into_iter()
        .map(|page| Sheet::Foreign(file, page - 1));
    layout.sheets.extend(sheets);
    Ok(())
}

fn number_pages(layout: &mut Layout) {
    let count = layout.sheets.len();
    for at in 0..count {
        let text = format!("{} / {count}", at + 1);
        let shaped = layout.fonts.shape(&text, Style::default());
        let x = (layout.width - shaped.width * 9.0) / 2.0;
        let y = layout.height - (layout.margin / 2.0).max(8.0);
        if let Sheet::Own(marks) = &mut layout.sheets[at] {
            marks.push(Mark::Text {
                shaped,
                at: (x, y),
                size: 9.0,
                color: GRAY,
                italic: false,
            });
        }
    }
}

fn layout_blocks(
    layout: &mut Layout,
    root: &Path,
    profile: Option<&Path>,
    blocks: &[DocBlock],
) -> Result<(), String> {
    let mut numbers: HashMap<usize, usize> = HashMap::new();
    for block in blocks {
        match block {
            DocBlock::Heading { level, text } => {
                let size = [17.0, 14.5, 12.5][usize::from(*level).clamp(1, 3) - 1];
                let look = Paragraph {
                    size,
                    bold: true,
                    color: BLUE,
                    before: size * 0.6,
                    after: size * 0.4,
                    keep: 3.0 * TEXT * LINE,
                    ..Paragraph::default()
                };
                layout.paragraph(&parse_inline_runs(text), &look);
            }
            DocBlock::Paragraph { runs, align } => {
                let look = Paragraph {
                    align: alignment(align.as_deref()).unwrap_or(0.0),
                    ..Paragraph::default()
                };
                layout.paragraph(runs, &look);
            }
            DocBlock::Bullet { level, text } => {
                let look = Paragraph {
                    indent: 18.0 + 16.0 * f64::from((*level).min(5)),
                    after: 3.0,
                    marker: Some(if *level == 0 { "•" } else { "–" }.to_owned()),
                    ..Paragraph::default()
                };
                layout.paragraph(&parse_inline_runs(text), &look);
            }
            DocBlock::Numbered {
                level,
                list_id,
                text,
            } => {
                let number = numbers.entry(*list_id).or_default();
                *number += 1;
                let look = Paragraph {
                    indent: 24.0 + 16.0 * f64::from((*level).min(5)),
                    after: 3.0,
                    marker: Some(format!("{number}.")),
                    ..Paragraph::default()
                };
                layout.paragraph(&parse_inline_runs(text), &look);
            }
            DocBlock::Quote { text } => {
                let look = Paragraph {
                    indent: 20.0,
                    italic: true,
                    color: GRAY,
                    ..Paragraph::default()
                };
                layout.paragraph(&parse_inline_runs(text), &look);
            }
            DocBlock::Code { code } => layout.code(code),
            DocBlock::Table(table) => layout.table(table),
            DocBlock::Image {
                path,
                caption,
                width_cm,
                align,
                ..
            } => {
                let picture = load_picture(root, profile, path)?;
                let align = alignment(align.as_deref()).unwrap_or(0.5);
                layout.picture(picture, caption, *width_cm, align);
            }
            DocBlock::Rule => {
                layout.need(14.0);
                let area = [layout.margin, layout.y + 5.0, layout.room(), 0.7];
                layout.mark(Mark::Rect(area, RULE));
                layout.y += 14.0;
            }
            DocBlock::PageBreak => {
                layout.need(0.0);
                layout.new_page();
            }
        }
    }
    Ok(())
}
