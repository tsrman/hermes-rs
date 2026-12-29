//! Pages that are only a picture (scans, exported images): the letters and the straight lines are
//! found by their pixels, so that the rest of the PDF code treats them like outlined ones.

use hayro::hayro_syntax::page::Page;
use hayro::kurbo::Rect;

use crate::pdf_draw::{Color, BLACK};
use crate::pdf_edit::Rule;

const DPI: f64 = 200.0;
/// In points. Strokes of letters are shorter.
const SHORTEST_RULE: f64 = 30.0;
const THICKEST_RULE: f64 = 3.0;
/// Smaller spots are dust.
const DUST: f64 = 0.8;
/// Letters are smaller, frames and parts of the drawing larger.
const MAX_MARK: f64 = 60.0;
const MAX_MARKS: usize = 30_000;
/// Half of the side of the square whose mean brightness a pixel is compared with.
const AROUND: f64 = 12.0;

/// A small dark spot, perhaps a letter, and its color.
type Mark = (Rect, Color);

/// What is dark on a page.
struct Ink {
    width: usize,
    height: usize,
    dark: Vec<bool>,
}

impl Ink {
    /// Darker than the paper around it, also in a shadow or on a colored field.
    fn of(width: usize, height: usize, rgba: &[u8], around: usize) -> Self {
        let gray: Vec<u8> = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| ((u32::from(p[0]) * 3 + u32::from(p[1]) * 6 + u32::from(p[2])) / 10) as u8)
            .collect();
        let row = width + 1;
        let mut sums = vec![0_u64; row * (height + 1)];
        for y in 0..height {
            let mut sum = 0;
            for x in 0..width {
                sum += u64::from(gray[y * width + x]);
                sums[(y + 1) * row + x + 1] = sums[y * row + x + 1] + sum;
            }
        }
        let mut dark = vec![false; width * height];
        for y in 0..height {
            let (y0, y1) = (y.saturating_sub(around), (y + around + 1).min(height));
            for x in 0..width {
                let (x0, x1) = (x.saturating_sub(around), (x + around + 1).min(width));
                let sum = sums[y1 * row + x1] + sums[y0 * row + x0]
                    - sums[y0 * row + x1]
                    - sums[y1 * row + x0];
                let mean = sum / ((y1 - y0) * (x1 - x0)) as u64;
                let own = u64::from(gray[y * width + x]);
                dark[y * width + x] = own * 100 < mean * 78 && own + 24 < mean;
            }
        }
        Self {
            width,
            height,
            dark,
        }
    }

    fn at(&self, vertical: bool, line: usize, along: usize) -> usize {
        if vertical {
            along * self.width + line
        } else {
            line * self.width + along
        }
    }

    /// Take the long straight lines out and tell where they were.
    fn take_rules(&mut self, vertical: bool, scale: f64) -> Vec<Rule> {
        let (lines, length) = if vertical {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let shortest = (SHORTEST_RULE * scale) as usize;
        // First and last line, from and to.
        let mut open: Vec<[usize; 4]> = Vec::new();
        let mut done = Vec::new();
        for line in 0..lines {
            let mut start = None;
            for along in 0..=length {
                let is_dark = along < length && self.dark[self.at(vertical, line, along)];
                match (is_dark, start) {
                    (true, None) => start = Some(along),
                    (false, Some(from)) => {
                        start = None;
                        if along - from < shortest {
                            continue;
                        }
                        let same = open
                            .iter_mut()
                            .find(|r| r[1] + 1 >= line && r[2] < along && from < r[3]);
                        if let Some(rule) = same {
                            *rule = [rule[0], line, rule[2].min(from), rule[3].max(along)];
                        } else {
                            open.push([line, line, from, along]);
                        }
                    }
                    _ => {}
                }
            }
            let (still, ended) = open.into_iter().partition(|r| r[1] + 1 > line);
            open = still;
            done.extend::<Vec<_>>(ended);
        }
        done.extend(open);
        done.retain(|r| (r[1] - r[0] + 1) as f64 <= (THICKEST_RULE * scale).max(2.0));
        let mut rules = Vec::with_capacity(done.len());
        for [first, last, from, to] in done {
            self.erase(vertical, first, last, from..to);
            rules.push(Rule {
                vertical,
                at: (first + last + 1) as f64 / 2.0 / scale,
                from: from as f64 / scale,
                to: to as f64 / scale,
            });
        }
        rules
    }

    /// The soft edges go too, but not where a letter stands on the line.
    fn erase(&mut self, vertical: bool, first: usize, last: usize, range: std::ops::Range<usize>) {
        let lines = if vertical { self.width } else { self.height };
        for along in range {
            for line in first..=last {
                let at = self.at(vertical, line, along);
                self.dark[at] = false;
            }
            for (edge, beyond) in [
                (first.checked_sub(1), first.checked_sub(2)),
                (Some(last + 1), Some(last + 2)),
            ] {
                let Some(edge) = edge.filter(|&edge| edge < lines) else {
                    continue;
                };
                let goes_on =
                    beyond.is_some_and(|b| b < lines && self.dark[self.at(vertical, b, along)]);
                if !goes_on {
                    let at = self.at(vertical, edge, along);
                    self.dark[at] = false;
                }
            }
        }
    }

    /// Dark pixels that touch each other: the bounds of each group and its darkest pixel.
    fn marks(mut self, rgba: &[u8], scale: f64) -> Vec<Mark> {
        let (small, large) = ((DUST * scale) as usize, (MAX_MARK * scale) as usize);
        let mut found = Vec::new();
        let mut left = Vec::new();
        for first in 0..self.dark.len() {
            if !self.dark[first] {
                continue;
            }
            self.dark[first] = false;
            left.push(first);
            let (mut x0, mut x1, mut y0, mut y1) = (usize::MAX, 0, usize::MAX, 0);
            let mut darkest = (u32::MAX, BLACK);
            while let Some(at) = left.pop() {
                let (x, y) = (at % self.width, at / self.width);
                (x0, x1, y0, y1) = (x0.min(x), x1.max(x + 1), y0.min(y), y1.max(y + 1));
                if let Some(&[r, g, b]) = rgba.get(at * 4..).and_then(|p| p.first_chunk::<3>()) {
                    let sum = u32::from(r) + u32::from(g) + u32::from(b);
                    darkest = darkest.min((sum, [r, g, b]));
                }
                for y in y.saturating_sub(1)..(y + 2).min(self.height) {
                    for x in x.saturating_sub(1)..(x + 2).min(self.width) {
                        let next = y * self.width + x;
                        if std::mem::take(&mut self.dark[next]) {
                            left.push(next);
                        }
                    }
                }
            }
            let longest = (x1 - x0).max(y1 - y0);
            // What is left of a line that is not quite straight.
            let is_rest =
                longest as f64 > 15.0 * scale && ((x1 - x0).min(y1 - y0) as f64) < 2.2 * scale;
            if longest <= small || longest > large || is_rest {
                continue;
            }
            let [x0, y0, x1, y1] = [x0, y0, x1, y1].map(|side| side as f64 / scale);
            let color = darkest.1;
            let is_black = color.iter().all(|&part| part < 90)
                && color.iter().max().unwrap_or(&0) - color.iter().min().unwrap_or(&0) < 30;
            let color = if is_black { BLACK } else { color };
            found.push((Rect::new(x0, y0, x1, y1), color));
            if found.len() >= MAX_MARKS {
                break;
            }
        }
        found
    }
}

/// The small marks of a page, from the bottom to the top, and its straight lines, in points.
pub(crate) fn scan(page: &Page<'_>) -> Option<(Vec<Mark>, Vec<Rule>)> {
    let (width, height, rgba, scale) = crate::pdf_render::whole_pixels(page, DPI)?;
    let mut ink = Ink::of(width, height, &rgba, (AROUND * scale) as usize);
    let mut rules = ink.take_rules(false, scale);
    rules.extend(ink.take_rules(true, scale));
    let mut marks = ink.marks(&rgba, scale);
    marks.sort_by(|a, b| b.0.y0.total_cmp(&a.0.y0));
    Some((marks, rules))
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use crate::pdf_edit::{pdf_edit, pdf_texts};
    use crate::pdf_render::{render_pages, tests::vector_pdf};
    use crate::pdf_tables::pdf_tables;

    /// A page with these texts and lines as one picture.
    fn scanned(dir: &std::path::Path, size: (u32, u32), lines: &str, texts: Value) {
        std::fs::write(dir.join("lines.pdf"), vector_pdf(size.0, size.1, &[lines])).unwrap();
        std::fs::write(dir.join("empty.pdf"), vector_pdf(size.0, size.1, &[""])).unwrap();
        let args = json!({"path": "lines.pdf", "out_path": "text.pdf", "texts": texts});
        assert_eq!(pdf_edit(dir, None, &args)["status"], "ok");
        let data = std::fs::read(dir.join("text.pdf")).unwrap();
        let picture = render_pages(&data, &[1], 150.0, None).pages.remove(0).png;
        std::fs::write(dir.join("page.png"), picture).unwrap();
        let images = json!([{"page": 1, "box": [0, 0, 1, 1], "path": "page.png"}]);
        let args = json!({"path": "empty.pdf", "out_path": "scan.pdf", "images": images});
        assert_eq!(pdf_edit(dir, None, &args)["status"], "ok");
    }

    #[test]
    fn lines_of_a_scanned_page_are_found_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        // A sheet that lies on its side, with a table.
        let mut texts = Vec::new();
        for row in 0..3 {
            for column in 0..2 {
                let (x, y) = (0.2 + 0.1 * f64::from(row), 0.7 - 0.3 * f64::from(column));
                texts.push(
                    json!({"page": 1, "box": [x, y - 0.18, x + 0.05, y], "angle": 90,
                    "text": "Корпус насоса", "size": 11, "align": "left"}),
                );
            }
        }
        // The border between the two columns, close to the end of the first one.
        let lines = "1 w 60 300 m 260 300 l S 60 40 m 60 560 l S";
        scanned(&dir, (420, 600), lines, json!(texts));
        let read = pdf_texts(&dir, None, &json!({"path": "scan.pdf"}));
        let drawn = read["drawn"].as_array().unwrap_or_else(|| panic!("{read}"));
        assert_eq!(drawn.len(), 6, "{read}");
        for line in drawn {
            assert_eq!(line["angle"], 90.0, "{read}");
            assert_eq!(line["scan"], true);
            let size = line["size"].as_f64().unwrap();
            assert!((9.5..12.5).contains(&size), "{read}");
        }
        let texts: Vec<Value> = drawn
            .iter()
            .map(|line| {
                let mut line = line.clone();
                line["text"] = json!("");
                line
            })
            .collect();
        let args = json!({"path": "scan.pdf", "out_path": "clean.pdf", "texts": texts});
        let done = pdf_edit(&dir, None, &args);
        assert_eq!(done["status"], "ok", "{done}");
        // Nothing is left of the old letters.
        let read = pdf_texts(&dir, None, &json!({"path": "clean.pdf"}));
        assert!(read.get("drawn").is_none(), "{read}");
    }

    #[test]
    fn a_scanned_table_has_its_cells() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path().canonicalize().unwrap();
        let mut texts = Vec::new();
        for row in 0..3 {
            for column in 0..3 {
                let (x, y) = (0.1 + 0.25 * f64::from(column), 0.1 + 0.1 * f64::from(row));
                texts.push(
                    json!({"page": 1, "box": [x + 0.01, y + 0.02, x + 0.24, y + 0.08],
                    "text": "Вал 25", "size": 11}),
                );
            }
        }
        let mut lines = String::from("0.8 w ");
        for n in 0..4 {
            let (x, y) = (40 + 100 * n, 360 - 40 * n);
            lines += &format!("{x} 240 m {x} 360 l S 40 {y} m 340 {y} l S ");
        }
        scanned(&dir, (400, 400), &lines, json!(texts));
        let read = pdf_tables(&dir, None, &json!({"path": "scan.pdf"}));
        let table = &read["tables"][0];
        assert_eq!(table["rows"].as_array().unwrap().len(), 3, "{read}");
        assert_eq!(table["columns"].as_array().unwrap().len(), 4, "{read}");
        assert_eq!(table["drawn"].as_array().unwrap().len(), 9, "{read}");
    }
}
