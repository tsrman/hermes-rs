//! `pdf_texts` and `pdf_edit`: the lines of a PDF page with their places, and new texts and
//! pictures over the pages. The pages themselves are taken over as they are, lines stay lines.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::Path;
use std::sync::Arc;

use hayro::hayro_interpret::font::{Glyph, GlyphRun};
use hayro::hayro_interpret::util::TransformExt;
use hayro::hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image,
    ImageDrawProps, InterpreterCache, InterpreterSettings, Paint, SoftMask,
};
use hayro::hayro_syntax::Pdf;
use hayro::kurbo::{Affine, BezPath, Point as Spot, Rect, Shape, Vec2};
use krilla::configure::{ConfigurationBuilder, PdfVersion};
use krilla::geom::{Size, Transform};
use krilla::page::PageSettings;
use krilla::pdf::PdfDocument;
use krilla::surface::Surface;
use krilla::{Document, SerializeSettings};
use serde_json::{json, Value};

use crate::excel_tools::{resolve_workspace_path, with_status, write_file_atomically};
use crate::pdf_draw::{
    draw_picture, draw_rect, draw_shaped, fitted, load_picture, Color, Fonts, Picture, Style,
    ASCENT, BLACK, DESCENT, LINE,
};

pub(crate) const MAX_FILE_BYTES: u64 = 200 * 1024 * 1024;
const MAX_GLYPHS: usize = 200_000;
const DEFAULT_ITEMS: usize = 1_000;
const LISTED: usize = 50;
/// Narrower letters are hard to read.
const MIN_WIDTH: f64 = 0.7;
const MIN_SIZE: f64 = 0.7;

/// One line of text; the place is in points from the top left corner of the page as it is seen.
#[derive(Clone, Debug)]
pub(crate) struct Line {
    pub text: String,
    /// Where the baseline starts.
    start: Spot,
    /// The direction of reading, and downwards.
    along: Vec2,
    length: f64,
    pub size: f64,
    color: Color,
    style: Style,
}

impl Line {
    fn down(&self) -> Vec2 {
        Vec2::new(-self.along.y, self.along.x)
    }

    /// Counterclockwise, as a person would say it: 90 reads from the bottom to the top.
    fn angle(&self) -> f64 {
        let degrees = (-self.along.y).atan2(self.along.x).to_degrees();
        (degrees.rem_euclid(360.0) * 10.0).round() / 10.0 % 360.0
    }

    pub(crate) fn bounds(&self) -> Rect {
        let top = self.start - self.down() * (self.size * ASCENT);
        let bottom = self.start + self.down() * (self.size * DESCENT);
        let end = self.along * self.length;
        Rect::from_points(top, bottom + end).union(Rect::from_points(top + end, bottom))
    }
}

/// A straight line along a side of the page.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rule {
    pub vertical: bool,
    pub at: f64,
    pub from: f64,
    pub to: f64,
}

const MAX_RULES: usize = 20_000;
/// Shorter lines are parts of letters.
const SHORTEST_RULE: f64 = 7.0;
/// Thicker ones are bars.
const THICKEST_RULE: f64 = 2.5;

/// A small shape, its color and its number in the order of drawing.
type Piece = (Rect, Color, usize);

struct Letter {
    text: String,
    start: Spot,
    along: Vec2,
    end: f64,
    size: f64,
    color: Color,
    style: Style,
}

#[derive(Default)]
struct Reader {
    letters: Vec<Letter>,
    unreadable: usize,
    /// Small shapes, which may be letters drawn as outlines.
    shapes: Vec<Piece>,
    rules: Vec<Rule>,
    /// How much of the page pictures cover, in square points.
    pictures: f64,
}

/// The gap between words, as a part of the height of the letters next to it.
const WORDS: f64 = 1.05;
const MAX_SHAPES: usize = 30_000;
/// In points. Letters of a drawing are smaller, its lines are longer.
const MAX_SHAPE: f64 = 60.0;
/// The height of capital letters and digits, as a part of the font size.
const CAPITAL: f64 = 0.73;

impl<'a> Device<'a> for Reader {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        let color = match &props.paint {
            Paint::Color(color) => {
                let [r, g, b, _] = color.to_rgba().to_rgba8();
                [r, g, b]
            }
            Paint::Pattern(_) => return,
        };
        if matches!(mode, DrawMode::Invisible) || color == [255; 3] {
            return;
        }
        // One path may hold a whole line of text.
        let mut part = BezPath::new();
        let mut parts = Vec::new();
        for element in path.elements() {
            if matches!(element, hayro::kurbo::PathEl::MoveTo(_)) && !part.elements().is_empty() {
                parts.push(std::mem::take(&mut part));
            }
            part.push(*element);
        }
        parts.push(part);
        let stroked = matches!(mode, DrawMode::Stroke(_));
        for part in &parts {
            self.add_rules(&(props.transform * part.clone()), stroked);
        }
        for part in parts {
            if self.shapes.len() >= MAX_SHAPES {
                return;
            }
            let area = (props.transform * part).bounding_box();
            let longest = area.width().max(area.height());
            if (0.5..=MAX_SHAPE).contains(&longest) {
                self.shapes.push((area, color, self.shapes.len()));
            }
        }
    }
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        let whole = Rect::new(0.0, 0.0, image.width().into(), image.height().into());
        self.pictures += props.transform.transform_rect_bbox(whole).area();
    }
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        use hayro::hayro_interpret::hayro_cmap::BfString;
        let color = match &props.paint {
            Paint::Color(color) => {
                let [r, g, b, _] = color.to_rgba().to_rgba8();
                [r, g, b]
            }
            Paint::Pattern(_) => BLACK,
        };
        // The letters of a run are of one font.
        let font = run.glyphs().first().and_then(|glyph| match &**glyph {
            Glyph::Outline(outline) => outline.font_data(),
            Glyph::Type3(_) => None,
        });
        let style = font.map_or_else(Style::default, |font| {
            let name = font.postscript_name.unwrap_or_default().to_lowercase();
            Style {
                bold: font.weight.is_some_and(|weight| weight >= 600) || name.contains("bold"),
                italic: font.is_italic || name.contains("italic") || name.contains("oblique"),
                mono: font.is_monospace,
            }
        });
        for glyph in run.glyphs() {
            if self.letters.len() >= MAX_GLYPHS {
                return;
            }
            // Outlines are 1000 units high.
            let place: Affine = props.transform * glyph.transform();
            let [a, b, c, d, x, y] = place.as_coeffs();
            let width = a.hypot(b);
            // Slanted letters are not taller.
            let height = (a * d - b * c).abs() / width.max(1e-9);
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let text = match glyph.as_unicode() {
                Some(BfString::Char(c)) => c.to_string(),
                Some(BfString::String(s)) => s,
                None => {
                    self.unreadable += 1;
                    continue;
                }
            };
            let right = match &**glyph {
                // Hieroglyphs fill a square; fonts that are not in the file have no outlines.
                Glyph::Outline(_) if text.chars().all(is_wide) => 1000.0,
                Glyph::Outline(outline) => match outline.outline().bounding_box().max_x() {
                    right if right > 0.0 => right,
                    _ => 500.0,
                },
                Glyph::Type3(own) => f64::from(own.advance_width().unwrap_or(500.0)),
            };
            self.letters.push(Letter {
                text,
                start: Spot::new(x, y),
                along: Vec2::new(a / width, b / width),
                end: right.max(0.0) * width,
                size: height * 1000.0,
                color,
                style,
            });
        }
    }
}

impl Reader {
    /// The straight lines of a path, or a thin filled rectangle, which looks like one.
    fn add_rules(&mut self, path: &BezPath, stroked: bool) {
        let mut add = |a: Spot, b: Spot| {
            let (wide, high) = ((a.x - b.x).abs(), (a.y - b.y).abs());
            if wide.min(high) > 0.3 || wide.max(high) < SHORTEST_RULE {
                return;
            }
            if self.rules.len() < MAX_RULES {
                self.rules.push(if wide > high {
                    Rule {
                        vertical: false,
                        at: (a.y + b.y) / 2.0,
                        from: a.x.min(b.x),
                        to: a.x.max(b.x),
                    }
                } else {
                    Rule {
                        vertical: true,
                        at: (a.x + b.x) / 2.0,
                        from: a.y.min(b.y),
                        to: a.y.max(b.y),
                    }
                });
            }
        };
        if stroked {
            for segment in path.segments() {
                if let hayro::kurbo::PathSeg::Line(line) = segment {
                    add(line.p0, line.p1);
                }
            }
            return;
        }
        let area = path.bounding_box();
        let middle = area.center();
        if area.height() <= THICKEST_RULE && area.width() > area.height() {
            add(Spot::new(area.x0, middle.y), Spot::new(area.x1, middle.y));
        } else if area.width() <= THICKEST_RULE {
            add(Spot::new(middle.x, area.y0), Spot::new(middle.x, area.y1));
        }
    }

    fn lines(self) -> Vec<Line> {
        // Texts of two cells may stand close to the line between them.
        let mut walls: Vec<Rule> = self.rules.iter().filter(|r| r.vertical).copied().collect();
        walls.sort_by(|a, b| a.at.total_cmp(&b.at));
        let walled = |line: &Line, letter: &Letter| {
            let end = line.start + line.along * line.length;
            let (from, to) = (end.x - 0.1 * line.size, letter.start.x + 0.1 * line.size);
            let middle = line.start.y - 0.35 * line.size;
            line.along.y == 0.0
                && walls[walls.partition_point(|wall| wall.at < from)..]
                    .iter()
                    .take_while(|wall| wall.at < to)
                    .any(|wall| wall.from < middle && middle < wall.to)
        };
        let mut lines: Vec<Line> = Vec::new();
        for letter in self.letters {
            let space = letter.text.trim().is_empty();
            if let Some(line) = lines
                .last_mut()
                .filter(|l| follows(l, &letter) && !walled(l, &letter))
            {
                let gap = (letter.start - line.start).dot(line.along) - line.length;
                if space {
                    if !line.text.ends_with(' ') {
                        line.text.push(' ');
                    }
                    continue;
                }
                if gap > 0.25 * line.size && !line.text.ends_with(' ') {
                    line.text.push(' ');
                }
                line.length =
                    ((letter.start - line.start).dot(line.along) + letter.end).max(line.length);
                line.text.push_str(&letter.text);
            } else if !space {
                lines.push(Line {
                    text: letter.text,
                    start: letter.start,
                    along: letter.along,
                    length: letter.end,
                    size: letter.size,
                    color: letter.color,
                    style: letter.style,
                });
            }
        }
        for line in &mut lines {
            line.text = line.text.trim().to_owned();
        }
        lines.retain(|line| !line.text.is_empty());
        lines
    }
}

fn is_wide(c: char) -> bool {
    matches!(c, '\u{2e80}'..='\u{9fff}' | '\u{ac00}'..='\u{d7a3}' | '\u{f900}'..='\u{faff}'
        | '\u{fe30}'..='\u{fe4f}' | '\u{ff00}'..='\u{ff60}' | '\u{20000}'..='\u{3ffff}')
}

/// Shapes that stand in a row like the letters of a line, from the left to the right.
fn rows_of(shapes: &[Piece], gap: f64) -> Vec<Vec<Piece>> {
    let mut order: Vec<usize> = (0..shapes.len()).collect();
    order.sort_by(|&a, &b| shapes[a].0.x0.total_cmp(&shapes[b].0.x0));
    let mut group: Vec<usize> = (0..shapes.len()).collect();
    fn root(group: &mut [usize], mut at: usize) -> usize {
        while group[at] != at {
            group[at] = group[group[at]];
            at = group[at];
        }
        at
    }
    for (n, &i) in order.iter().enumerate() {
        let a = shapes[i].0;
        for &j in &order[n + 1..] {
            let b = shapes[j].0;
            if b.x0 > a.x1 + gap * MAX_SHAPE {
                break;
            }
            let tall = a.height().max(b.height());
            let (short, long) = if a.height() < b.height() {
                (a, b)
            } else {
                (b, a)
            };
            let middle = short.center().y;
            // A dot, a comma or a part of a hieroglyph may stand a little outside. On which side
            // depends on the direction of the line, which is not known yet.
            let level = middle > long.y0 - 0.3 * tall && middle < long.y1 + 0.3 * tall;
            if level && b.x0 - a.x1 < gap * tall {
                let (a, b) = (root(&mut group, i), root(&mut group, j));
                group[a] = b;
            }
        }
    }
    let mut rows: BTreeMap<usize, Vec<Piece>> = BTreeMap::new();
    for i in order {
        let first = root(&mut group, i);
        rows.entry(first).or_default().push(shapes[i]);
    }
    rows.into_values().collect()
}

/// The cells of a table are lines of their own: a line across a row parts it.
fn parted(rows: Vec<Vec<Piece>>, rules: &[(f64, f64, f64)]) -> Vec<Vec<Piece>> {
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        let Some(area) = row.iter().map(|shape| shape.0).reduce(|a, b| a.union(b)) else {
            continue;
        };
        let mut cuts: Vec<f64> = rules
            .iter()
            .filter(|(at, from, to)| {
                *at > area.x0
                    && *at < area.x1
                    && *from <= area.y0
                    && *to >= area.y1
                    && to - from > 1.25 * area.height()
            })
            .map(|rule| rule.0)
            .collect();
        cuts.sort_by(|a, b| b.total_cmp(a));
        for cut in cuts {
            let (before, after): (Vec<Piece>, Vec<Piece>) =
                row.iter().partition(|shape| shape.0.center().x < cut);
            let crossed = row
                .iter()
                .any(|(r, ..)| r.x0 < cut - 1.0 && r.x1 > cut + 1.0);
            if !crossed && !before.is_empty() && !after.is_empty() {
                out.push(after);
                row = before;
            }
        }
        out.push(row);
    }
    out
}

/// In points. Smaller rows on a picture are the remains of its lines, not letters.
const SMALLEST_SEEN: f64 = 4.0;

/// Do most lines of a picture run up or down? Letters stand closer together along their line.
fn is_upright_text(shapes: &[Piece], turned: &[Piece]) -> bool {
    let sure = |shapes: &[Piece]| -> f64 {
        rows_of(shapes, 0.45)
            .iter()
            .filter_map(|row| drawn_line(row, Reading::Across, false))
            .filter(|line| line.size >= SMALLEST_SEEN)
            // One long row of something else must not decide for the whole page.
            .map(|line| (line.length / line.size).min(12.0).powi(2))
            .sum()
    };
    sure(turned) > sure(shapes)
}

/// Places that look like lines of text drawn as outlines or strokes. In a `picture` the shapes have
/// no order of drawing.
fn drawn_lines(shapes: Vec<Piece>, rules: &[Rule], picture: bool) -> Vec<Line> {
    let walls = |vertical: bool, sign: f64| -> Vec<(f64, f64, f64)> {
        let across = rules.iter().filter(|rule| rule.vertical == vertical);
        across.map(|r| (sign * r.at, r.from, r.to)).collect()
    };
    let (walls_across, walls_turned) = (walls(true, 1.0), walls(false, -1.0));
    let turn = |r: Rect| Rect::new(-r.y1, r.x0, -r.y0, r.x1);
    let over = |r: Rect| Rect::new(-r.x1, -r.y1, -r.x0, -r.y0);
    // With their shapes as they stand on the page, and whether they are hieroglyphs.
    let mut found_lines: Vec<(Line, Vec<Piece>, bool)> = Vec::new();
    let mut left = shapes;
    let upright = picture.then(|| {
        let turned: Vec<_> = left.iter().map(|&(r, c, n)| (turn(r), c, n)).collect();
        is_upright_text(&left, &turned)
    });
    let is_seen = |line: &Line| !picture || line.size >= SMALLEST_SEEN;
    let worth = |line: &Line, row: &[Piece], vertical: bool| match upright {
        Some(upright) => line.length / line.size * if upright == vertical { 1.0 } else { 0.4 },
        None => worth(line, row, vertical),
    };
    // The parts of one hieroglyph of a vertical line stand side by side like a short line, and the
    // letters of a paragraph one under another. So every shape goes to the best line it can be in.
    for _ in 0..8 {
        let rows = parted(rows_of(&left, WORDS), &walls_across);
        let across = rows.into_iter().filter_map(|row| {
            let line = drawn_line(&row, Reading::Across, false).filter(is_seen)?;
            Some((worth(&line, &row, false), line, row))
        });
        let turned: Vec<_> = left.iter().map(|&(r, c, n)| (turn(r), c, n)).collect();
        let rows = parted(rows_of(&turned, WORDS), &walls_turned);
        let vertical = rows.into_iter().filter_map(|mut row| {
            // Pixels have no order of drawing.
            let reading = if !picture && is_backwards(&row) {
                row = row.iter().rev().map(|&(r, c, n)| (over(r), c, n)).collect();
                Reading::Down
            } else {
                Reading::Up
            };
            let line = drawn_line(&row, reading, false).filter(is_seen)?;
            Some((worth(&line, &row, true), line, row))
        });
        let mut found: Vec<_> = across.chain(vertical).collect();
        found.sort_by(|a, b| b.0.total_cmp(&a.0));
        let mut used = HashSet::new();
        let mut taken = HashSet::new();
        for (_, line, row) in found {
            let free = row.iter().all(|shape| !used.contains(&shape.2));
            used.extend(row.iter().map(|shape| shape.2));
            if free {
                let numbers: HashSet<usize> = row.iter().map(|shape| shape.2).collect();
                let pieces = left.iter().filter(|shape| numbers.contains(&shape.2));
                found_lines.push((line, pieces.copied().collect(), is_hieroglyphs(&row)));
                taken.extend(numbers);
            }
        }
        left.retain(|shape| !taken.contains(&shape.2));
        if taken.is_empty() {
            break;
        }
    }
    let mut lines = one_size(found_lines, &left, upright);
    lines.sort_by(|a, b| a.bounds().center().y.total_cmp(&b.bounds().center().y));
    // From the left to the right within a row.
    for row in lines.chunk_by_mut(|a, b| {
        let middle = |line: &Line| line.bounds().center().y;
        middle(b) - middle(a) < 0.3 * a.size.min(b.size)
    }) {
        row.sort_by(|a, b| a.start.x.total_cmp(&b.start.x));
    }
    lines
}

/// Few hieroglyphs in a line, or one alone, look like letters or like a turned line. They are known
/// by the size of the other hieroglyphs of the page.
/// On a `picture` it is turned like most lines: upright text or not.
fn one_size(
    found: Vec<(Line, Vec<Piece>, bool)>,
    left: &[Piece],
    picture: Option<bool>,
) -> Vec<Line> {
    let bounds = |row: &[Piece]| row.iter().map(|shape| shape.0).reduce(|a, b| a.union(b));
    let sizes: Vec<f64> = found
        .iter()
        .filter(|(line, _, hieroglyphs)| *hieroglyphs && line.length > 1.5 * line.size)
        .map(|(line, ..)| line.size)
        .collect();
    let own_size = |height: f64| {
        let size = height / 0.95;
        let is_near = |other: &f64| (0.85..1.12).contains(&(size / other));
        sizes.iter().any(is_near).then_some(size)
    };
    let is_sign = |area: Rect| {
        let (short, long) = (
            area.width().min(area.height()),
            area.width().max(area.height()),
        );
        short > 0.6 * long && own_size(long).is_some()
    };
    let mut signs = Vec::new();
    let mut lines: Vec<Line> = Vec::new();
    for (line, row, hieroglyphs) in found {
        let Some(area) = bounds(&row) else { continue };
        let across = line.along.y == 0.0;
        if is_sign(area) {
            signs.push(row);
        } else if hieroglyphs {
            lines.push(line);
        } else if let Some(size) = own_size(if across { area.height() } else { area.width() }) {
            let foot = if line.along.y < 0.0 {
                area.x1 - 0.08 * size
            } else {
                area.x0 + 0.08 * size
            };
            let start = if across {
                Spot::new(line.start.x, area.y1 - 0.08 * size)
            } else {
                Spot::new(foot, line.start.y)
            };
            lines.push(Line {
                size,
                start,
                ..line
            });
        } else {
            lines.push(line);
        }
    }
    // The strokes of a sign lie closer together than signs do.
    signs.extend(rows_of(left, 0.12).into_iter().filter(|row| {
        // On a picture the strokes of a sign may touch each other.
        (row.len() > 1 || picture.is_some()) && bounds(row).is_some_and(is_sign)
    }));
    lines.extend(signs.iter().filter_map(|row| {
        if picture != Some(true) {
            return drawn_line(row, Reading::Across, true);
        }
        let turn = |r: Rect| Rect::new(-r.y1, r.x0, -r.y0, r.x1);
        let row: Vec<Piece> = row.iter().map(|&(r, c, n)| (turn(r), c, n)).collect();
        drawn_line(&row, Reading::Up, true)
    }));
    // What is left of a sign may look like a short line of its own.
    let areas: Vec<Rect> = lines.iter().map(Line::bounds).collect();
    let mut at = 0;
    lines.retain(|_| {
        at += 1;
        let area = areas[at - 1];
        areas.iter().enumerate().all(|(n, other)| {
            n == at - 1
                || other.area() <= 1.5 * area.area()
                || other.intersect(area).area() < 0.6 * area.area()
        })
    });
    lines
}

/// How sure it is that this is a line: a long one, whose shapes were drawn one after another.
fn worth(line: &Line, row: &[Piece], vertical: bool) -> f64 {
    let numbers = || row.iter().map(|shape| shape.2);
    let span = numbers().max().unwrap_or(0) - numbers().min().unwrap_or(0) + 1;
    let sure = match (span <= row.len() * 3 / 2 + 1, vertical) {
        (true, _) => 1.0,
        (false, false) => 0.7,
        (false, true) => 0.2,
    };
    line.length / line.size * sure
}

enum Reading {
    Across,
    Up,
    Down,
}

/// The outlines of a vertical line do not say where it begins, but programs draw its letters in
/// the order of reading. The row is sorted as if it read upwards.
fn is_backwards(row: &[Piece]) -> bool {
    let count = row.len() as f64;
    let mut drawn: Vec<usize> = row.iter().map(|shape| shape.2).collect();
    drawn.sort_unstable();
    let middle = (count - 1.0) / 2.0;
    let (mut together, mut whole) = (0.0, 0.0);
    for (at, shape) in row.iter().enumerate() {
        let order = drawn.partition_point(|&n| n < shape.2) as f64;
        together += (at as f64 - middle) * (order - middle);
        whole += (at as f64 - middle).powi(2);
    }
    // The pieces of one letter come in any order.
    together < -0.5 * whole
}

/// Hieroglyphs consist of more pieces than letters do.
fn is_hieroglyphs(row: &[Piece]) -> bool {
    let (mut signs, mut end) = (0, f64::MIN);
    for (area, ..) in row {
        if area.x0 > end {
            signs += 1;
        }
        end = end.max(area.x1);
    }
    row.len() * 10 > signs * 23
}

fn drawn_line(row: &[Piece], reading: Reading, is_sign: bool) -> Option<Line> {
    let area = row.iter().map(|(r, ..)| *r).reduce(|a, b| a.union(b))?;
    // Commas and dots do not tell the height.
    let tall: Vec<Rect> = row
        .iter()
        .map(|(r, ..)| *r)
        .filter(|r| r.height() > 0.45 * area.height())
        .collect();
    // Holes of letters such as "o" do not count. One letter alone may be of a turned line.
    let inside = |a: &Rect, b: &Rect| a != b && a.union(*b) == *b;
    let letters = tall
        .iter()
        .filter(|a| !tall.iter().any(|b| inside(a, b)))
        .count();
    let is_line = letters > 1 && area.width() >= 0.9 * area.height();
    if area.height() < 1.5 || !(is_line || is_sign) {
        return None;
    }
    let mut bottoms: Vec<f64> = tall.iter().map(|r| r.y1).collect();
    bottoms.sort_by(f64::total_cmp);
    let baseline = bottoms[(bottoms.len() - 1) / 2];
    // Capital letters and "b", "d", "l" reach the top, most of the others do not.
    let height = tall.iter().map(|r| baseline - r.y0).fold(0.0, f64::max);
    let (size, baseline) = if is_sign || is_hieroglyphs(row) {
        let size = area.height() / 0.95;
        (size, area.y1 - 0.08 * size)
    } else {
        (height / CAPITAL, baseline)
    };
    if !(2.0..=MAX_SHAPE).contains(&size) {
        return None;
    }
    let color = row[row.len() / 2].1;
    let (start, along) = match reading {
        Reading::Across => (Spot::new(area.x0, baseline), Vec2::new(1.0, 0.0)),
        Reading::Up => (Spot::new(baseline, -area.x0), Vec2::new(0.0, -1.0)),
        Reading::Down => (Spot::new(-baseline, area.x0), Vec2::new(0.0, 1.0)),
    };
    Some(Line {
        text: String::new(),
        start,
        along,
        length: area.width(),
        size,
        color,
        style: Style::default(),
    })
}

/// Is the letter the next one of the line? The columns of a table are lines of their own.
fn follows(line: &Line, letter: &Letter) -> bool {
    let offset = letter.start - line.start;
    let gap = offset.dot(line.along) - line.length;
    let allowed = if line.text.ends_with(' ') { 1.2 } else { 0.8 };
    letter.along.dot(line.along) > 0.999
        && (letter.size / line.size - 1.0).abs() < 0.25
        && offset.dot(line.down()).abs() < 0.35 * line.size
        && gap > -0.6 * line.size
        && gap < allowed * line.size
}

/// Outlined lines beside real text. A few may be signs or marks and not text.
fn outlined(mut drawn: Vec<Line>, texts: &[Line]) -> Vec<Line> {
    if texts.is_empty() {
        return drawn;
    }
    drawn.retain(|line| {
        let area = line.bounds();
        texts
            .iter()
            .all(|text| text.bounds().intersect(area).area() < 0.2 * area.area())
    });
    if drawn.len() < 3 {
        drawn.clear();
    }
    drawn
}

pub(crate) struct PageText {
    pub lines: Vec<Line>,
    pub drawn: Vec<Line>,
    /// The small shapes.
    pub shapes: Vec<Rect>,
    pub rules: Vec<Rule>,
    pub width: f64,
    pub height: f64,
    pub unreadable: usize,
    /// The page is a picture; its drawn lines were found by their pixels.
    pub picture: bool,
}

/// A stamp or a page number may be real text on a scan.
const FEW_LINES: usize = 5;

/// Looking through the pixels of a page takes about a quarter of a second.
pub(crate) const MAX_SCANS: usize = 100;

pub(crate) fn read_page(pdf: &Pdf, index: usize) -> Option<PageText> {
    read_page_or_scan(pdf, index, true)
}

/// Without `look` a page that is only a picture has no lines.
pub(crate) fn read_page_or_scan(pdf: &Pdf, index: usize, look: bool) -> Option<PageText> {
    catch_unwind(AssertUnwindSafe(|| {
        let page = pdf.pages().get(index)?;
        let (width, height) = page.render_dimensions();
        let (width, height) = (f64::from(width), f64::from(height));
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            page.initial_transform(true).to_kurbo(),
            Rect::new(0.0, 0.0, width, height),
            &cache,
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut reader = Reader::default();
        interpret_page(page, &mut context, &mut reader);
        let (unreadable, mut shapes) = (reader.unreadable, std::mem::take(&mut reader.shapes));
        let mut rules = reader.rules.clone();
        let covered = reader.pictures > 0.3 * width * height;
        let lines = reader.lines();
        let mut picture = false;
        if look && covered && lines.len() <= FEW_LINES {
            if let Some((marks, seen)) = crate::pdf_scan::scan(page) {
                picture = true;
                rules = seen;
                shapes = marks
                    .into_iter()
                    .enumerate()
                    .map(|(n, (area, color))| (area, color, n))
                    .collect();
            }
        }
        Some(PageText {
            unreadable,
            picture,
            shapes: shapes.iter().map(|shape| shape.0).collect(),
            drawn: outlined(drawn_lines(shapes, &rules, picture), &lines),
            rules,
            lines,
            width,
            height,
        })
    }))
    .ok()
    .flatten()
}

pub(crate) fn load(root: &Path, profile: Option<&Path>, raw: &str) -> Result<Vec<u8>, String> {
    let path = resolve_workspace_path(root, profile, raw, true)?;
    let size = std::fs::metadata(&path)
        .map_err(|e| format!("failed inspecting {raw}: {e}"))?
        .len();
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "{raw} is too large ({size} bytes, the limit is {MAX_FILE_BYTES})"
        ));
    }
    std::fs::read(&path).map_err(|e| format!("failed reading {raw}: {e}"))
}

pub(crate) fn open(data: &[u8], raw: &str) -> Result<Pdf, String> {
    catch_unwind(|| Pdf::new(data.to_vec()).ok())
        .ok()
        .flatten()
        .filter(|pdf| !pdf.pages().is_empty())
        .ok_or(format!(
            "cannot read {raw}: it is damaged, needs a password or is not a PDF"
        ))
}

pub(crate) fn round(value: f64) -> f64 {
    (value * 10_000.0).round() / 10_000.0
}

pub(crate) fn pdf_texts(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(texts(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn texts(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let data = load(root, profile, raw)?;
    let pdf = open(&data, raw)?;
    let count = pdf.pages().len();
    let wanted = page_numbers(&args["pages"], count)?.unwrap_or_else(|| (1..=count).collect());
    let limit = args["max_items"]
        .as_u64()
        .map_or(DEFAULT_ITEMS, |n| n.clamp(1, 20_000) as usize);
    let (mut pages, mut found, mut empty) = (Vec::new(), Vec::new(), Vec::new());
    let mut drawn = Vec::new();
    let mut truncated = false;
    let (mut unreadable, mut scans) = (0, 0);
    for number in wanted {
        let Some(page) = read_page_or_scan(&pdf, number - 1, scans < MAX_SCANS) else {
            empty.push(number);
            continue;
        };
        unreadable += page.unreadable;
        scans += usize::from(page.picture);
        if page.lines.is_empty() {
            empty.push(number);
        }
        pages.push(
            json!({"page": number, "width": page.width.round(), "height": page.height.round()}),
        );
        let place = |line: &Line| {
            let area = line.bounds();
            let mut item = json!({
                "page": number,
                "box": [round(area.x0 / page.width), round(area.y0 / page.height),
                        round(area.x1 / page.width), round(area.y1 / page.height)],
                "size": (line.size * 10.0).round() / 10.0,
            });
            if line.angle() != 0.0 {
                item["angle"] = json!(line.angle());
            }
            item
        };
        for line in &page.drawn {
            if drawn.len() >= limit {
                truncated = true;
                break;
            }
            let mut item = place(line);
            item["line"] = json!(true);
            if page.picture {
                item["scan"] = json!(true);
            }
            if line.color != BLACK {
                let [r, g, b] = line.color;
                item["color"] = json!(format!("#{r:02x}{g:02x}{b:02x}"));
            }
            drawn.push(item);
        }
        for line in &page.lines {
            if found.len() >= limit {
                truncated = true;
                break;
            }
            let mut item = place(line);
            item["text"] = json!(line.text);
            found.push(item);
        }
        if truncated {
            break;
        }
    }
    let mut out = json!({
        "path": raw, "page_count": count, "pages": pages, "texts": &found, "truncated": truncated,
        "version": &crate::sha256_hex(&data)[..16],
    });
    if scans >= MAX_SCANS {
        out["warning"] = json!(format!("only the first {MAX_SCANS} scanned pages were searched for text: split the file with pdf_edit(path, out_path, pages='101-200') and work on the parts"));
    }
    if !empty.is_empty() {
        out["pages_without_text"] = json!(empty);
        let clean = "the text of these pages is a picture: read it with pdf_extract_images(render=True) and vision_analyze, then pass texts=[{'page', 'box', 'text', 'background': 'auto'}] to pdf_edit";
        out["note"] = json!(clean);
    }
    if !drawn.is_empty() {
        out["drawn"] = json!(drawn);
        let whose = if found.is_empty() {
            "the text of these pages is"
        } else {
            "some text of these pages is not in 'texts', because it is"
        };
        let how = " drawn as lines or is a picture. To translate or replace it, use pdf_labels(path), which reads and numbers it, and then pdf_translate(path, out_path, {id: new text}); do not parse the PDF or draw marks yourself. 'drawn' gives the exact places of these lines (some may be small parts of the drawing): in texts of pdf_edit keep their box, size and angle as they are. angle 90 reads from the bottom to the top, 270 from the top to the bottom";
        out["note"] = json!(format!("{whose}{how}"));
    } else if empty.is_empty() && unreadable > 0 {
        out["note"] = json!(format!(
            "{unreadable} letters cannot be read: their font does not say which letters they are"
        ));
    }
    Ok(out)
}

/// `[1, 3]`, `"1-3,7"` or nothing for all pages.
pub(crate) fn page_numbers(value: &Value, count: usize) -> Result<Option<Vec<usize>>, String> {
    let mut pages = Vec::new();
    let wrong = || {
        format!("pages must be a list such as [1, 3] or a text such as '1-3,7', from 1 to {count}")
    };
    match value {
        Value::Null => return Ok(None),
        Value::Number(n) => pages.push(n.as_u64().ok_or_else(wrong)? as usize),
        Value::Array(list) => {
            for item in list {
                pages.push(item.as_u64().ok_or_else(wrong)? as usize);
            }
        }
        Value::String(text) => {
            for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
                let (from, to) = part.split_once('-').unwrap_or((part, part));
                let number = |s: &str| s.trim().parse::<usize>().map_err(|_| wrong());
                let (from, to) = (number(from)?, number(to)?);
                if to > count {
                    return Err(wrong());
                }
                pages.extend(from..=to);
            }
        }
        _ => return Err(wrong()),
    }
    if pages.is_empty() || pages.iter().any(|&page| page == 0 || page > count) {
        return Err(wrong());
    }
    Ok(Some(pages))
}

pub(crate) fn parse_color(value: &Value) -> Result<Option<Color>, String> {
    let raw = match value {
        Value::Null | Value::Bool(false) => return Ok(None),
        Value::String(raw) if raw.trim().is_empty() => return Ok(None),
        Value::String(raw) => raw.trim(),
        // [255, 255, 255] or [1.0, 1.0, 1.0]
        other => {
            let parts: Vec<f64> = other
                .as_array()
                .map(|list| list.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let [r, g, b] = parts[..] else {
                return Err(format!("{other} is not a color such as '#cc0000'"));
            };
            if [r, g, b].iter().any(|part| !(0.0..=255.0).contains(part)) {
                return Err(format!("{other} is not a color such as '#cc0000'"));
            }
            let scale = if r.max(g).max(b) <= 1.0 { 255.0 } else { 1.0 };
            return Ok(Some([r, g, b].map(|part| (part * scale).round() as u8)));
        }
    };
    let named = match raw.to_ascii_lowercase().as_str() {
        "black" => Some(BLACK),
        "white" => Some([255; 3]),
        "red" => Some([220, 0, 0]),
        "blue" => Some([0, 60, 200]),
        "green" => Some([0, 130, 40]),
        "gray" | "grey" => Some([120; 3]),
        "yellow" => Some([255, 235, 0]),
        _ => None,
    };
    let hex = raw.trim_start_matches('#');
    let parsed = (hex.len() == 6)
        .then(|| u32::from_str_radix(hex, 16).ok())
        .flatten()
        .map(|n| [(n >> 16) as u8, (n >> 8) as u8, n as u8]);
    named
        .or(parsed)
        .map(Some)
        .ok_or(format!("'{raw}' is not a color such as '#cc0000'"))
}

/// What is drawn over a page.
enum Over {
    Text(Box<Label>),
    /// Paint over a part of an old text.
    Cover {
        area: Rect,
        color: Color,
    },
    Picture {
        picture: usize,
        area: [f64; 4],
    },
    Frame {
        place: Rect,
        color: Color,
        unit: f64,
        name: String,
    },
}

/// Lines of text around a point, turned.
struct Label {
    center: Spot,
    width: f64,
    height: f64,
    /// Counterclockwise, in degrees.
    angle: f64,
    background: Option<Color>,
    color: Color,
    size: f64,
    /// Letters made narrower.
    condensed: f64,
    lines: Vec<String>,
    style: Style,
    align: f64,
    /// The start and the baseline of a line that takes the place of another one.
    start: Option<(f64, f64)>,
}

impl Label {
    fn turn(&self, surface: &mut Surface<'_>) {
        let (x, y) = (self.center.x as f32, self.center.y as f32);
        surface.push_transform(&Transform::from_translate(x, y));
        surface.push_transform(&Transform::from_rotate(-self.angle as f32));
    }

    fn draw_background(&self, surface: &mut Surface<'_>) {
        let Some(color) = self.background else { return };
        self.turn(surface);
        let (left, top) = (-self.width / 2.0, -self.height / 2.0);
        draw_rect(surface, left, top, self.width, self.height, color);
        surface.pop();
        surface.pop();
    }

    /// Where the letters of a line that takes the place of another one stand.
    fn letters(&self, fonts: &mut Fonts) -> Option<Rect> {
        let (edge, down) = self.start?;
        let line = self.lines.first().filter(|line| !line.trim().is_empty())?;
        let width = fonts.width(line, self.style) * self.size * self.condensed;
        let left = edge - self.width / 2.0;
        let foot = down - self.height / 2.0;
        let area = Rect::new(left, foot - 0.6 * self.size, left + width, foot);
        let turned =
            Affine::translate(self.center.to_vec2()) * Affine::rotate(-self.angle.to_radians());
        Some(turned.transform_rect_bbox(area))
    }

    fn draw(&self, surface: &mut Surface<'_>, fonts: &mut Fonts) {
        self.turn(surface);
        let (left, top) = (-self.width / 2.0, -self.height / 2.0);
        let step = self.size * LINE;
        let used = step * self.lines.len() as f64;
        let first = self.start.map_or_else(
            || {
                top + (self.height - used).max(0.0) / 2.0
                    + (step - self.size) / 2.0
                    + self.size * 0.85
            },
            |(_, down)| top + down,
        );
        for (at, line) in self.lines.iter().enumerate() {
            let shaped = fonts.shape(line, self.style);
            let width = shaped.width * self.size * self.condensed;
            let edge = self.start.map_or(0.0, |(edge, _)| edge);
            let x = left + edge + (self.width - width) * self.align;
            surface.push_transform(&Transform::from_translate(
                x as f32,
                (first + step * at as f64) as f32,
            ));
            surface.push_transform(&Transform::from_scale(self.condensed as f32, 1.0));
            let zero = (0.0, 0.0);
            draw_shaped(
                surface,
                &shaped,
                zero,
                self.size,
                self.color,
                self.style.italic,
            );
            surface.pop();
            surface.pop();
        }
        surface.pop();
        surface.pop();
    }
}

/// A frame, and its name over the upper left corner.
fn draw_frame(
    surface: &mut Surface<'_>,
    fonts: &mut Fonts,
    (x, y, w, h): (f64, f64, f64, f64),
    (color, unit): (Color, f64),
    name: &str,
) {
    draw_rect(surface, x - unit, y - unit, w + 2.0 * unit, unit, color);
    draw_rect(surface, x - unit, y + h, w + 2.0 * unit, unit, color);
    draw_rect(surface, x - unit, y, unit, h, color);
    draw_rect(surface, x + w, y, unit, h, color);
    if name.is_empty() {
        return;
    }
    let style = Style {
        bold: true,
        ..Style::default()
    };
    let shaped = fonts.shape(name, style);
    let size = 7.0 * unit;
    let top = if y > size * 1.3 { y - unit - size } else { y };
    let width = shaped.width * size + 2.0 * unit;
    draw_rect(surface, x - unit, top, width, size, color);
    let start = (x, top + 0.85 * size);
    draw_shaped(surface, &shaped, start, size, [255; 3], false);
}

/// The most frequent color inside an area of the page, to paint over a text unnoticed.
struct Backgrounds {
    pages: HashMap<usize, Option<(usize, usize, Vec<u8>)>>,
}

impl Backgrounds {
    fn page(&mut self, data: &[u8], number: usize) -> &Option<(usize, usize, Vec<u8>)> {
        self.pages
            .entry(number)
            .or_insert_with(|| crate::pdf_render::page_pixels(data, number, 100.0))
    }

    /// How long a line may be before it meets something else on the page.
    fn room(
        &mut self,
        data: &[u8],
        number: usize,
        line: &Line,
        (color, wanted): (Color, f64),
        page: (f64, f64),
    ) -> f64 {
        let Some((width, height, rgba)) = self.page(data, number) else {
            return line.length;
        };
        let scale = (*width as f64 / page.0, *height as f64 / page.1);
        let is_free = |spot: Spot| {
            let (x, y) = (spot.x * scale.0, spot.y * scale.1);
            if x < 0.0 || y < 0.0 || x >= *width as f64 || y >= *height as f64 {
                return false;
            }
            let at = (y as usize * *width + x as usize) * 4;
            rgba.get(at..at + 3)
                .is_some_and(|p| p.iter().zip(color).all(|(a, b)| a.abs_diff(b) < 24))
        };
        // Some distance to the next thing, and past the soft edge of the last letter.
        let gap = 0.4 * line.size;
        let mut reached = line.length + 0.1 * line.size;
        while reached < wanted + gap {
            let start = line.start + line.along * reached;
            let steps = (line.size * 2.0).ceil().max(4.0) as usize;
            let free = (0..=steps).all(|step| {
                let down = (step as f64 / steps as f64) * (ASCENT + DESCENT) - ASCENT;
                is_free(start + line.down() * (down * line.size))
            });
            if !free {
                break;
            }
            reached += 0.5;
        }
        (reached - gap).max(line.length)
    }

    /// Is there nothing in this place but one color?
    fn is_plain(&mut self, data: &[u8], number: usize, area: Rect, page: (f64, f64)) -> bool {
        let color = self.color(data, number, (area, None), page);
        let Some((width, height, rgba)) = self.page(data, number) else {
            return true;
        };
        let (sx, sy) = (*width as f64 / page.0, *height as f64 / page.1);
        let range = |from: f64, to: f64, max: usize| {
            (from.ceil().max(0.0) as usize).min(max)..(to.floor().max(0.0) as usize).min(max)
        };
        let columns = range(area.x0 * sx, area.x1 * sx, *width);
        let (mut all, mut other) = (0, 0);
        for y in range(area.y0 * sy, area.y1 * sy, *height) {
            for x in columns.clone() {
                let at = (y * *width + x) * 4;
                all += 1;
                other += usize::from(
                    rgba.get(at..at + 3)
                        .is_some_and(|p| p.iter().zip(color).any(|(a, b)| a.abs_diff(b) > 60)),
                );
            }
        }
        // A line of the drawing may touch the box.
        other * 50 <= all
    }

    /// `ink` is the color of the letters that stand there: bold ones may cover most of the area.
    fn color(
        &mut self,
        data: &[u8],
        number: usize,
        (area, ink): (Rect, Option<Color>),
        page: (f64, f64),
    ) -> Color {
        let pixels = self.page(data, number);
        let Some((width, height, rgba)) = pixels else {
            return [255; 3];
        };
        let (sx, sy) = (*width as f64 / page.0, *height as f64 / page.1);
        let clamp = |v: f64, max: usize| (v.round().max(0.0) as usize).min(max);
        let (x0, x1) = (clamp(area.x0 * sx, *width), clamp(area.x1 * sx, *width));
        let (y0, y1) = (clamp(area.y0 * sy, *height), clamp(area.y1 * sy, *height));
        let mut counts: HashMap<Color, usize> = HashMap::new();
        for y in y0..y1 {
            for x in x0..x1 {
                let at = (y * *width + x) * 4;
                if let Some(&[r, g, b]) = rgba.get(at..at + 3).and_then(|p| p.first_chunk::<3>()) {
                    *counts.entry([r, g, b]).or_default() += 1;
                }
            }
        }
        let is_ink = |color: &Color| {
            ink.is_some_and(|ink| ink.iter().zip(color).all(|(a, b)| a.abs_diff(*b) < 48))
        };
        counts
            .into_iter()
            .filter(|(color, _)| !is_ink(color))
            .max_by_key(|&(_, count)| count)
            .map_or([255; 3], |(color, _)| color)
    }
}

pub(crate) fn pdf_edit(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(edit(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn fraction_box(value: &Value, what: &str) -> Result<[f64; 4], String> {
    let numbers: Vec<f64> = value
        .as_array()
        .map(|list| list.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    match numbers[..] {
        [l, t, r, b]
            if (-0.001..=1.001).contains(&l)
                && t >= -0.001
                && r <= 1.001
                && b <= 1.001
                && l < r
                && t < b =>
        {
            Ok([l, t, r, b])
        }
        _ => Err(format!(
            "{what}: box must be [left, top, right, bottom] in fractions of the page from 0 to 1"
        )),
    }
}

const TEXT_FIELDS: [&str; 11] = [
    "scan",
    "page",
    "box",
    "text",
    "size",
    "align",
    "angle",
    "color",
    "background",
    "bold",
    "line",
];

/// The direction of a text: 90 reads upwards, 270 or -90 downwards.
fn angle_of(item: &Value, what: &str) -> Result<Option<f64>, String> {
    let help = "'angle' in degrees counterclockwise: 90 reads from the bottom to the top, 270 from the top to the bottom";
    if let Some(name) = ["rotate", "rotation", "rot", "direction", "orientation"]
        .into_iter()
        .find(|name| !item[*name].is_null())
    {
        return Err(format!("{what}: there is no '{name}', use {help}"));
    }
    match &item["angle"] {
        Value::Null => Ok(None),
        value => match value.as_f64().filter(|angle| angle.is_finite()) {
            Some(angle) => Ok(Some(angle.rem_euclid(360.0))),
            None => Err(format!("{what}: angle must be a number: {help}")),
        },
    }
}

fn key(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn edit(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let out = args["out_path"].as_str().ok_or("out_path is required")?;
    if !out.to_ascii_lowercase().ends_with(".pdf") {
        return Err("out_path must end with .pdf".to_owned());
    }
    let target = resolve_workspace_path(root, profile, out, false)?;
    let data = load(root, profile, raw)?;
    let pdf = open(&data, raw)?;
    let count = pdf.pages().len();
    let kept = page_numbers(&args["pages"], count)?;
    let mut fonts = Fonts::load(root, profile, args["font"].as_str())?;
    let mut over: BTreeMap<usize, Vec<Over>> = BTreeMap::new();
    let mut backgrounds = Backgrounds {
        pages: HashMap::new(),
    };
    let sizes: Vec<(f64, f64)> = pdf
        .pages()
        .iter()
        .map(|page| {
            let (width, height) = page.render_dimensions();
            (f64::from(width), f64::from(height))
        })
        .collect();
    let page_of = |item: &Value, what: &str| {
        let page = item["page"].as_u64().unwrap_or(1) as usize;
        if (1..=count).contains(&page) {
            Ok(page)
        } else {
            Err(format!("{what}: page must be from 1 to {count}"))
        }
    };

    let (mut replaced, mut condensed) = (0, 0);
    let mut too_long: BTreeSet<String> = BTreeSet::new();
    let mut missing: Vec<String> = Vec::new();
    if let Some(replace) = args["replace"].as_object().filter(|map| !map.is_empty()) {
        let mut wanted = HashMap::new();
        for (old, new) in replace {
            let new = new.as_str().ok_or("replace: both sides must be texts")?;
            wanted.insert(key(old), new);
        }
        let mut used = BTreeSet::new();
        for number in 1..=count {
            if kept.as_ref().is_some_and(|kept| !kept.contains(&number)) {
                continue;
            }
            let Some(page) = read_page(&pdf, number - 1) else {
                continue;
            };
            for line in &page.lines {
                let old = key(&line.text);
                let Some(new) = wanted.get(&old) else {
                    continue;
                };
                used.insert(old);
                if key(new) == key(&line.text) {
                    continue;
                }
                let size = (page.width, page.height);
                let background =
                    backgrounds.color(&data, number, (line.bounds(), Some(line.color)), size);
                let wanted = fonts.width(&key(new), line.style) * line.size;
                let look = (background, wanted);
                let room = backgrounds.room(&data, number, line, look, size);
                let (label, fits) = in_place(line, new, room, background, &mut fonts);
                condensed += usize::from(label.condensed < 0.999 || label.size < line.size * 0.999);
                if !fits {
                    too_long.insert((*new).to_owned());
                }
                replaced += 1;
                over.entry(number)
                    .or_default()
                    .push(Over::Text(Box::new(label)));
            }
        }
        missing = replace
            .keys()
            .filter(|old| !used.contains(&key(old)))
            .cloned()
            .collect();
    }

    let no_items = Vec::new();
    let texts = args["texts"].as_array().unwrap_or(&no_items);
    let mut drawn: HashMap<usize, (Vec<Line>, Vec<Rect>)> = HashMap::new();
    let mut ignored = BTreeSet::new();
    let mut uncovered = Vec::new();
    for (at, item) in texts.iter().enumerate() {
        let what = format!("texts[{at}]");
        let number = page_of(item, &what)?;
        let area = fraction_box(&item["box"], &what)?;
        let text = item["text"]
            .as_str()
            .ok_or(format!("{what}: text is required"))?;
        let angle = angle_of(item, &what)?;
        ignored.extend(
            item.as_object()
                .into_iter()
                .flat_map(|item| item.keys())
                .filter(|name| !TEXT_FIELDS.contains(&name.as_str()))
                .cloned(),
        );
        let (width, height) = sizes[number - 1];
        let place = Rect::new(
            area[0] * width,
            area[1] * height,
            area[2] * width,
            area[3] * height,
        );
        let auto = item["background"] == true
            || item["background"]
                .as_str()
                .is_some_and(|name| name.trim().eq_ignore_ascii_case("auto"));
        let background = if auto {
            Some(backgrounds.color(&data, number, (place, None), (width, height)))
        } else {
            parse_color(&item["background"]).map_err(|e| format!("{what}: {e}"))?
        };
        let color = parse_color(&item["color"]).map_err(|e| format!("{what}: {e}"))?;
        // The box of a line that `pdf_texts` has found, even when only the box was copied.
        let (lines, shapes) = drawn.entry(number).or_insert_with(|| {
            read_page(&pdf, number - 1).map_or_else(Default::default, |p| (p.drawn, p.shapes))
        });
        let known = lines
            .iter()
            .find(|line| {
                let known = line.bounds();
                let sides = [
                    known.x0 / width,
                    known.y0 / height,
                    known.x1 / width,
                    known.y1 / height,
                ];
                sides.iter().zip(area).all(|(a, b)| (a - b).abs() < 0.001)
            })
            .map(Line::angle);
        if known.is_some() || item["line"].as_bool() == Some(true) {
            let angle = angle.or(known).unwrap_or(0.0);
            let line = line_of_box(place, angle, color.unwrap_or(BLACK));
            let bounds = line.bounds();
            let outside: Vec<Rect> = shapes
                .iter()
                .filter(|shape| {
                    shape.width().max(shape.height()) < 1.3 * line.size
                        && bounds.contains(shape.center())
                        && bounds.union(**shape) != bounds
                })
                .map(|shape| shape.inflate(0.4, 0.4))
                .collect();
            let style = Style::default();
            let wanted = fonts.width(&key(text), style) * line.size;
            let size = (width, height);
            let background =
                backgrounds.color(&data, number, (line.bounds(), Some(line.color)), size);
            // Parts of letters that reach out of the line.
            let color = background;
            let covers = outside.into_iter().map(|area| Over::Cover { area, color });
            over.entry(number).or_default().extend(covers);
            let room = backgrounds.room(&data, number, &line, (background, wanted), size);
            let (label, fits) = in_place(&line, text, room, background, &mut fonts);
            if !fits {
                too_long.insert(text.to_owned());
            }
            over.entry(number)
                .or_default()
                .push(Over::Text(Box::new(label)));
            continue;
        }
        if background.is_none() && !backgrounds.is_plain(&data, number, place, (width, height)) {
            uncovered.push(at);
        }
        let (label, fits) = in_box(
            item,
            text,
            angle.unwrap_or(0.0),
            place,
            &mut fonts,
            background,
            color.unwrap_or(BLACK),
        );
        if !fits {
            too_long.insert(text.to_owned());
        }
        over.entry(number)
            .or_default()
            .push(Over::Text(Box::new(label)));
    }

    let mut pictures: Vec<Picture> = Vec::new();
    let images = args["images"].as_array().unwrap_or(&no_items);
    for (at, item) in images.iter().enumerate() {
        let what = format!("images[{at}]");
        let number = page_of(item, &what)?;
        let area = fraction_box(&item["box"], &what)?;
        let path = item["path"]
            .as_str()
            .ok_or(format!("{what}: path is required"))?;
        let picture = load_picture(root, profile, path)?;
        let (width, height) = sizes[number - 1];
        let [l, t, r, b] = area;
        let place = [l * width, t * height, (r - l) * width, (b - t) * height];
        over.entry(number).or_default().push(Over::Picture {
            area: fitted(&picture, place),
            picture: pictures.len(),
        });
        pictures.push(picture);
    }

    let frames = args["frames"].as_array().unwrap_or(&no_items);
    for (at, item) in frames.iter().enumerate() {
        let what = format!("frames[{at}]");
        let number = page_of(item, &what)?;
        let area = fraction_box(&item["box"], &what)?;
        let color = parse_color(&item["color"]).map_err(|e| format!("{what}: {e}"))?;
        let (width, height) = sizes[number - 1];
        let place = Rect::new(
            area[0] * width,
            area[1] * height,
            area[2] * width,
            area[3] * height,
        );
        over.entry(number).or_default().push(Over::Frame {
            place: place.inflate(1.5, 1.5),
            color: color.unwrap_or([220, 0, 0]),
            // On a large sheet a thin line and a small number are not seen.
            unit: (width.max(height) / 1000.0).clamp(0.8, 4.0),
            name: item["name"].as_str().unwrap_or_default().to_owned(),
        });
    }

    if over.is_empty() && kept.is_none() {
        return Err(if missing.is_empty() {
            "nothing to do: pass replace, texts, images, frames or pages".to_owned()
        } else {
            "none of the texts was found: take them from pdf_texts exactly".to_owned()
        });
    }

    let mut overlaps = Vec::new();
    for items in over.values() {
        let mut places: Vec<(Rect, &str)> = Vec::new();
        for item in items {
            let Over::Text(label) = item else { continue };
            let Some(area) = label.letters(&mut fonts) else {
                continue;
            };
            for (other, text) in &places {
                let shared = other.intersect(area).area();
                if shared > 0.03 * area.area().min(other.area()) && overlaps.len() < LISTED {
                    overlaps.push(json!([text, label.lines[0]]));
                }
            }
            places.push((area, &label.lines[0]));
        }
    }

    let order = kept.unwrap_or_else(|| (1..=count).collect());
    let bytes = build(|document| {
        let source = source(&data)?;
        for &number in &order {
            let Some(items) = over.get(&number) else {
                document.embed_pdf_pages(&source, &[number - 1]);
                continue;
            };
            let (width, height) = sizes[number - 1];
            let (width, height) = (width as f32, height as f32);
            let settings = PageSettings::from_wh(width, height).ok_or("a page has no size")?;
            let size = Size::from_wh(width, height).ok_or("a page has no size")?;
            let mut page = document.start_page_with(settings);
            let mut surface = page.surface();
            surface.draw_pdf_page(&source, size, number - 1);
            // First all backgrounds: none of them may cover a new text beside it.
            for item in items {
                match item {
                    Over::Text(label) => label.draw_background(&mut surface),
                    Over::Cover { area, color } => {
                        let (x, y, w, h) = (area.x0, area.y0, area.width(), area.height());
                        draw_rect(&mut surface, x, y, w, h, *color);
                    }
                    _ => {}
                }
            }
            for item in items {
                match item {
                    Over::Cover { .. } => {}
                    Over::Text(label) => label.draw(&mut surface, &mut fonts),
                    Over::Picture { picture, area } => {
                        draw_picture(&mut surface, &pictures[*picture], *area);
                    }
                    Over::Frame {
                        place,
                        color,
                        unit,
                        name,
                    } => {
                        let (x, y, w, h) = (place.x0, place.y0, place.width(), place.height());
                        let look = (*color, *unit);
                        draw_frame(&mut surface, &mut fonts, (x, y, w, h), look, name);
                    }
                }
            }
            surface.finish();
            page.finish();
        }
        Ok(())
    })?;
    save(&target, &bytes, order.len())?;

    let mut result = json!({
        "path": out, "page_count": order.len(), "replaced": replaced,
        "added": texts.len() + images.len() + frames.len(),
        "not_found": missing.iter().take(LISTED).collect::<Vec<_>>(),
        "condensed": condensed,
        "too_long": too_long.iter().take(LISTED).collect::<Vec<_>>(),
    });
    if !overlaps.is_empty() {
        result["overlaps"] = json!(overlaps);
    }
    if missing.len() > LISTED {
        result["not_found_count"] = json!(missing.len());
    }
    if too_long.len() > LISTED {
        result["too_long_count"] = json!(too_long.len());
    }
    let mut notes = fonts.notes();
    if replaced > 0 {
        notes.push("the old texts are painted over, not removed: pdf_read and pdf_texts still find them, a person does not see them. Do not use this to hide secrets".to_owned());
    }
    if !uncovered.is_empty() {
        let shown: Vec<_> = uncovered
            .iter()
            .take(LISTED)
            .map(usize::to_string)
            .collect();
        notes.push(format!(
            "{} of texts have no background and stand over something that is already there, which stays visible: texts {}. To cover it, pass 'background': 'auto'",
            uncovered.len(),
            shown.join(", ")
        ));
    }
    if !ignored.is_empty() {
        let names: Vec<_> = ignored.into_iter().take(LISTED).collect();
        notes.push(format!(
            "these fields of texts are unknown and were ignored: {}. Known are: {}",
            names.join(", "),
            TEXT_FIELDS.join(", ")
        ));
    }
    if !notes.is_empty() {
        result["notes"] = json!(notes);
    }
    Ok(result)
}

/// The line that `pdf_texts` has described with this box.
fn line_of_box(place: Rect, angle: f64, color: Color) -> Line {
    let angle = -angle.to_radians();
    let along = Vec2::new(angle.cos(), angle.sin());
    let down = Vec2::new(-along.y, along.x);
    let turned = along.y.abs() > along.x.abs();
    let (length, height) = if turned {
        (place.height(), place.width())
    } else {
        (place.width(), place.height())
    };
    let size = height / (ASCENT + DESCENT);
    Line {
        text: String::new(),
        start: place.center() - along * (length / 2.0) + down * (height / 2.0 - size * DESCENT),
        along,
        length,
        size,
        color,
        style: Style::default(),
    }
}

/// The new text where the old line is, no longer than there is room.
fn in_place(
    line: &Line,
    new: &str,
    room: f64,
    background: Color,
    fonts: &mut Fonts,
) -> (Label, bool) {
    let new = key(new);
    let style = line.style;
    let width = fonts.width(&new, style) * line.size;
    let wanted = (room / width.max(1e-6)).min(1.0);
    let condensed = wanted.max(MIN_WIDTH);
    let smaller = (wanted / condensed).max(MIN_SIZE);
    let size = line.size * smaller;
    // A little room for the edges of the old letters.
    let edge = line.size * 0.06;
    // Only the old text is painted over, not what stands behind it.
    let length = line.length + 2.0 * edge;
    // The tails of some fonts are longer than those of ours.
    let descent = DESCENT + 0.05;
    let height = line.size * (ASCENT + descent);
    let center = line.start
        + line.along * (length / 2.0 - edge)
        + line.down() * (line.size * (descent - ASCENT) / 2.0);
    let label = Label {
        center,
        width: length,
        height,
        angle: line.angle(),
        background: Some(background),
        color: if line.color == background {
            BLACK
        } else {
            line.color
        },
        size,
        condensed,
        lines: vec![new],
        style,
        align: 0.0,
        start: Some((edge, line.size * ASCENT)),
    };
    (label, wanted >= MIN_WIDTH * MIN_SIZE * 0.999)
}

/// A text inside a box, broken into lines, as large as asked for or as fits.
fn in_box(
    item: &Value,
    text: &str,
    angle: f64,
    place: Rect,
    fonts: &mut Fonts,
    background: Option<Color>,
    color: Color,
) -> (Label, bool) {
    let turned = (45.0..135.0).contains(&(angle % 180.0));
    let (width, height) = if turned {
        (place.height(), place.width())
    } else {
        (place.width(), place.height())
    };
    let style = Style {
        bold: item["bold"].as_bool().unwrap_or(false),
        ..Style::default()
    };
    let asked = item["size"].as_f64().filter(|size| *size > 0.0);
    let mut size = asked
        .unwrap_or_else(|| (height / LINE).min(14.0))
        .clamp(1.0, 500.0);
    let smallest = if asked.is_some() {
        size * MIN_SIZE
    } else {
        4.0_f64.min(size)
    };
    let (lines, fits) = loop {
        let lines = fonts.wrap(text, style, width / size);
        // One line may use the height of the box to the full.
        let used = if lines.len() == 1 {
            size
        } else {
            lines.len() as f64 * size * LINE
        };
        if used <= height + 0.01 {
            break (lines, true);
        }
        if size * 0.95 < smallest {
            break (lines, false);
        }
        size *= 0.95;
    };
    let align = match item["align"].as_str() {
        Some("center") => 0.5,
        Some("right") => 1.0,
        _ => 0.0,
    };
    let label = Label {
        center: place.center(),
        width,
        height,
        angle,
        background,
        color,
        size,
        condensed: 1.0,
        lines,
        style,
        align,
        start: None,
    };
    (label, fits)
}

/// The pages of another file, for a new one.
pub(crate) fn source(data: &[u8]) -> Result<PdfDocument, String> {
    krilla::pdf::Pdf::new(data.to_vec())
        .map(|pdf| PdfDocument::new(Arc::new(pdf)))
        .map_err(|_| "cannot read the PDF: it is damaged or needs a password".to_owned())
}

/// Write a PDF 1.7, or 2.0 when pages of such a file are taken over.
pub(crate) fn build(
    mut contents: impl FnMut(&mut Document) -> Result<(), String>,
) -> Result<Vec<u8>, String> {
    let mut problem = String::new();
    for version in [PdfVersion::Pdf17, PdfVersion::Pdf20] {
        let written = catch_unwind(AssertUnwindSafe(|| {
            let configuration = ConfigurationBuilder::new()
                .with_version(version)
                .finish()
                .map_err(|e| format!("{e:?}"))?;
            let mut document = Document::new_with(SerializeSettings {
                configuration,
                ..SerializeSettings::default()
            });
            contents(&mut document)?;
            document.finish().map_err(|e| format!("{e:?}"))
        }));
        match written {
            Ok(Ok(bytes)) => return Ok(bytes),
            Ok(Err(error)) => problem = error,
            Err(_) => problem = "the file has contents that cannot be written".to_owned(),
        }
    }
    Err(format!("cannot write the PDF: {problem}"))
}

/// Read the result again before it takes the place of another file.
pub(crate) fn save(target: &Path, bytes: &[u8], pages: usize) -> Result<(), String> {
    if crate::pdf_render::page_count(bytes) != Some(pages) {
        return Err("the written PDF cannot be read again, nothing was saved".to_owned());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create the folder: {e}"))?;
    }
    write_file_atomically(target, |file| {
        std::io::Write::write_all(file, bytes).map_err(|e| e.to_string())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office_tools::pdf_write;

    fn png(path: &Path, color: [u8; 3]) {
        let pixels = color.repeat(8);
        let data = crate::pdf_extract::encode_png_compressed(4, 2, 8, 2, &pixels, 12, 4096);
        std::fs::write(path, data.unwrap()).unwrap();
    }

    /// Two pages, the first with a colored table head.
    fn folder() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        png(&dir.path().join("red.png"), [255, 0, 0]);
        let blocks = json!([
            {"type": "heading", "text": "Technical requirements"},
            "Hardness **HRC 45** and a long line that needs more than one row of the page because it goes on and on.",
            {"type": "table", "headers": ["Part name", "Qty"], "rows": [["Steel shaft", 4], ["Гайка", 12]]},
            {"type": "image", "path": "red.png", "caption": "Рис. 1", "width_cm": 4},
            {"type": "page_break"},
            {"type": "numbered", "items": ["first", "second"]},
            {"type": "code", "code": "let x = 1;\n  indented"},
            {"type": "quote", "text": "quoted"},
            {"type": "rule"},
        ]);
        let args =
            json!({"path": "a.pdf", "title": "Чертёж", "blocks": blocks, "page_numbers": true});
        let done = pdf_write(dir.path(), None, &args);
        assert_eq!(done["status"], "ok", "{done}");
        assert_eq!(
            (&done["page_count"], &done["images_written"]),
            (&json!(2), &json!(1))
        );
        assert!(done.get("notes").is_none(), "{done}");
        dir
    }

    fn lines(dir: &Path, path: &str) -> Vec<Value> {
        let read = pdf_texts(dir, None, &json!({"path": path}));
        assert_eq!(read["status"], "ok", "{read}");
        read["texts"].as_array().unwrap().clone()
    }

    fn find<'a>(lines: &'a [Value], text: &str) -> &'a Value {
        let found = lines.iter().find(|line| line["text"] == text);
        found.unwrap_or_else(|| panic!("no {text} in {lines:?}"))
    }

    /// The color in the middle of a box and the share of pixels that differ from it.
    fn look(dir: &Path, path: &str, page: usize, area: &Value) -> (Color, f64) {
        let data = std::fs::read(dir.join(path)).unwrap();
        let (w, h, pixels) = crate::pdf_render::page_pixels(&data, page, 144.0).unwrap();
        let at = |n: usize, size: usize| (area[n].as_f64().unwrap() * size as f64) as usize;
        let mut counts: HashMap<Color, usize> = HashMap::new();
        let mut all = 0;
        for y in at(1, h)..at(3, h) {
            for x in at(0, w)..at(2, w) {
                let i = (y * w + x) * 4;
                *counts
                    .entry([pixels[i], pixels[i + 1], pixels[i + 2]])
                    .or_default() += 1;
                all += 1;
            }
        }
        let (color, count) = counts.into_iter().max_by_key(|c| c.1).unwrap();
        (color, 1.0 - count as f64 / f64::from(all))
    }

    #[test]
    fn written_pages_have_their_texts_and_pictures() {
        let dir = folder();
        let found = lines(dir.path(), "a.pdf");
        assert_eq!(find(&found, "Чертёж")["size"], 20.0);
        find(&found, "Hardness HRC 45 and a long line that needs more than one row of the page because it goes on");
        assert_eq!(find(&found, "Гайка")["page"], 1);
        assert_eq!(find(&found, "1 / 2")["page"], 1);
        assert_eq!(find(&found, "2. second")["page"], 2);
        let head = look(dir.path(), "a.pdf", 1, &find(&found, "Part name")["box"]);
        assert_eq!(head.0, [234, 239, 246]);
        let caption = &find(&found, "Рис. 1")["box"];
        let (y, x) = (caption[1].as_f64().unwrap() - 0.03, 0.5);
        let red = look(
            dir.path(),
            "a.pdf",
            1,
            &json!([x - 0.02, y - 0.01, x + 0.02, y]),
        );
        assert_eq!(red, ([255, 0, 0], 0.0));
        // The reader of the runtime finds the letters too.
        let data = std::fs::read(dir.path().join("a.pdf")).unwrap();
        let text = crate::doc_extract::extract_document_bytes(&data, Path::new("a.pdf"), "a.pdf");
        assert!(text.unwrap().contains("Гайка"));
    }

    #[test]
    fn lines_are_replaced_in_their_place() {
        let dir = folder();
        let args = json!({"path": "a.pdf", "out_path": "b.pdf", "replace": {
            "Technical  requirements": "Технические требования к изделию",
            "Part name": "Деталь",
            "Steel shaft": "Очень длинное наименование стального вала",
            "nothing": "x",
        }});
        let done = pdf_edit(dir.path(), None, &args);
        assert_eq!(done["status"], "ok", "{done}");
        assert_eq!(
            (&done["replaced"], &done["condensed"]),
            (&json!(3), &json!(1))
        );
        assert_eq!(done["not_found"], json!(["nothing"]));
        assert_eq!(
            done["too_long"],
            json!(["Очень длинное наименование стального вала"])
        );
        let (before, after) = (lines(dir.path(), "a.pdf"), lines(dir.path(), "b.pdf"));
        let (old, new) = (find(&before, "Part name"), find(&after, "Деталь"));
        for side in 0..2 {
            let gap = old["box"][side].as_f64().unwrap() - new["box"][side].as_f64().unwrap();
            assert!(gap.abs() < 0.002, "{old} {new}");
        }
        // The old letters are painted over with the color of the table head.
        let area = &old["box"];
        let (left, right) = (area[0].as_f64().unwrap(), area[2].as_f64().unwrap());
        let tail = json!([left + (right - left) * 0.85, area[1], right, area[3]]);
        assert_eq!(look(dir.path(), "b.pdf", 1, &tail), ([234, 239, 246], 0.0));
        assert_eq!(find(&after, "2. second")["page"], 2);
        let data = std::fs::read(dir.path().join("b.pdf")).unwrap();
        let page = read_page(&open(&data, "b.pdf").unwrap(), 0).unwrap();
        let bold = |text: &str| {
            page.lines
                .iter()
                .find(|l| l.text == text)
                .unwrap()
                .style
                .bold
        };
        assert!(bold("Деталь") && bold("Технические требования к изделию") && !bold("Гайка"));
    }

    #[test]
    fn texts_and_pictures_are_put_into_boxes_and_pages_are_chosen() {
        let dir = folder();
        let text = "Длинный текст, который не помещается в одну строку";
        let args = json!({"path": "a.pdf", "out_path": "out/b.pdf", "pages": "2,1", "texts": [
            {"page": 1, "box": [0.1, 0.8, 0.3, 0.9], "text": text, "background": "#00ff00"},
            {"page": 1, "box": [0.9, 0.5, 0.95, 0.8], "text": "СНИЗУ ВВЕРХ", "angle": 90, "size": 12, "note": 1},
            {"page": 1, "box": [0.9, 0.1, 0.95, 0.4], "text": "СВЕРХУ ВНИЗ", "angle": -90, "size": 12},
        ], "images": [{"page": 2, "box": [0.5, 0.5, 0.7, 0.9], "path": "red.png"}]});
        let done = pdf_edit(dir.path(), None, &args);
        assert_eq!(done["status"], "ok", "{done}");
        assert_eq!(
            (&done["added"], &done["page_count"]),
            (&json!(4), &json!(2))
        );
        let found = lines(dir.path(), "out/b.pdf");
        assert_eq!(find(&found, "2. second")["page"], 1);
        let turned = find(&found, "СНИЗУ ВВЕРХ");
        assert_eq!(
            (&turned["angle"], &turned["page"]),
            (&json!(90.0), &json!(2))
        );
        assert_eq!(find(&found, "СВЕРХУ ВНИЗ")["angle"], 270.0);
        assert!(
            done["notes"].to_string().contains("ignored: note."),
            "{done}"
        );
        for wrong in [json!({"rotate": 90}), json!({"angle": "up"})] {
            let mut item = json!({"box": [0.1, 0.1, 0.2, 0.2], "text": "x"});
            item.as_object_mut()
                .unwrap()
                .extend(wrong.as_object().unwrap().clone());
            let args = json!({"path": "a.pdf", "out_path": "c.pdf", "texts": [item]});
            let refused = pdf_edit(dir.path(), None, &args);
            assert!(
                refused["error"]
                    .to_string()
                    .contains("90 reads from the bottom"),
                "{refused}"
            );
        }
        let area: Vec<f64> = (0..4).map(|n| turned["box"][n].as_f64().unwrap()).collect();
        assert!(
            area[0] > 0.9 && area[2] < 0.95 && area[3] < 0.801,
            "{turned}"
        );
        assert!(area[3] - area[1] > area[2] - area[0]);
        find(&found, "Длинный текст,");
        assert_eq!(
            look(dir.path(), "out/b.pdf", 2, &json!([0.1, 0.8, 0.3, 0.9])).0,
            [0, 255, 0]
        );
        assert_eq!(
            look(dir.path(), "out/b.pdf", 1, &json!([0.55, 0.69, 0.65, 0.71])).0,
            [255, 0, 0]
        );
    }

    #[test]
    fn turned_pages_keep_their_look() {
        let dir = tempfile::tempdir().unwrap();
        let turned = crate::pdf_render::tests::vector_pdf(200, 100, &["0 0 1 rg 0 0 60 40 re f"]);
        let turned = String::from_utf8(turned).unwrap().replacen(
            "/MediaBox [0 0 200 100]",
            "/Rotate 90 /MediaBox [0 0 200 100]",
            1,
        );
        std::fs::write(dir.path().join("r.pdf"), turned).unwrap();
        let args = json!({"path": "r.pdf", "out_path": "s.pdf", "texts": [
            {"box": [0.5, 0.8, 1.0, 0.9], "text": "Да"}]});
        let done = pdf_edit(dir.path(), None, &args);
        assert_eq!(done["status"], "ok", "{done}");
        // The lower left corner is now the upper left one.
        for path in ["r.pdf", "s.pdf"] {
            let corner = look(dir.path(), path, 1, &json!([0.05, 0.05, 0.3, 0.2]));
            assert_eq!(corner, ([0, 0, 255], 0.0), "{path}");
        }
        let line = &lines(dir.path(), "s.pdf")[0];
        assert!(
            line.get("angle").is_none() && line["box"][0].as_f64().unwrap() >= 0.499,
            "{line}"
        );
    }

    #[test]
    fn lines_of_outlined_letters_are_found_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        // "Letters" 10 points high: two lines, a dot, one line upwards, and the lines of a drawing.
        let mut page = String::from("0 0 0 rg 20 20 360 160 re S ");
        for n in 0..6 {
            page += &format!("{} 150 6 10 re f ", 40 + n * 8);
            page += &format!("{} 130 m {} 140 l S ", 40 + n * 8, 45 + n * 8);
            page += &format!("300 {} 10 6 re f ", 50 + n * 8);
        }
        // The same, drawn from the top to the bottom.
        for n in 0..6 {
            page += &format!("340 {} 10 6 re f ", 90 - n * 8);
        }
        page += "88 150 1.5 1.5 re f";
        let data = crate::pdf_render::tests::vector_pdf(400, 200, &[&page]);
        std::fs::write(dir.path().join("o.pdf"), data).unwrap();
        let read = pdf_texts(dir.path(), None, &json!({"path": "o.pdf"}));
        let drawn = read["drawn"].as_array().unwrap_or_else(|| panic!("{read}"));
        assert_eq!(drawn.len(), 4, "{read}");
        assert!(read["note"].as_str().unwrap().contains("pdf_labels"));
        let size = drawn[0]["size"].as_f64().unwrap();
        assert!(
            (12.0..15.0).contains(&size) && drawn[0].get("angle").is_none(),
            "{read}"
        );
        let left = drawn[0]["box"][0].as_f64().unwrap() * 400.0;
        assert!((39.0..41.0).contains(&left), "{read}");
        let turned = drawn.iter().find(|line| line["angle"] == 90.0).unwrap();

        let mut texts = vec![drawn[0].clone(), turned.clone()];
        let down = drawn.iter().find(|line| line["angle"] == 270.0).unwrap();
        texts.push(json!({"box": down["box"], "text": "ВНИЗ"}));
        texts[0]["text"] = json!("Перевод длиннее");
        texts[1]["text"] = json!("ВВ");
        // A model may copy only what it understands.
        texts[0].as_object_mut().unwrap().remove("line");
        let args = json!({"path": "o.pdf", "out_path": "p.pdf", "texts": texts});
        let done = pdf_edit(dir.path(), None, &args);
        assert_eq!(
            (&done["status"], &done["too_long"]),
            (&json!("ok"), &json!([])),
            "{done}"
        );
        let found = lines(dir.path(), "p.pdf");
        let new = find(&found, "Перевод длиннее");
        assert!((new["size"].as_f64().unwrap() - size).abs() < 0.2, "{new}");
        // The box alone is enough to keep the direction.
        assert_eq!(find(&found, "ВНИЗ")["angle"], 270.0);
        let up = &find(&found, "ВВ")["box"];
        assert!(
            up[0].as_f64().unwrap() > 0.72 && up[3].as_f64().unwrap() < 0.76,
            "{up}"
        );
        // Nothing of the old letters is left behind the shorter text.
        let end = [
            turned["box"][1].as_f64().unwrap(),
            up[1].as_f64().unwrap() - 0.01,
        ];
        assert!(end[0] < end[1], "{end:?}");
        let rest = look(dir.path(), "p.pdf", 1, &json!([0.74, end[0], 0.78, end[1]]));
        assert_eq!(rest, ([255; 3], 0.0));
    }

    #[test]
    fn vertical_hieroglyphs_and_paragraphs_are_not_mixed_up() {
        // Three pieces side by side and one above them, as in a hieroglyph 10 points large.
        let glyph = |x: f64, y: f64| {
            [
                [0.0, 0.0, 2.5, 7.0],
                [3.5, 0.0, 6.0, 7.0],
                [7.0, 0.0, 10.0, 7.0],
                [0.0, 8.0, 10.0, 10.0],
            ]
            .map(|[a, b, c, d]| Rect::new(x + a, y + b, x + c, y + d))
        };
        let quarter = |r: Rect| Rect::new(300.0 - r.y1, r.x0, 300.0 - r.y0, r.x1);
        let mut areas = Vec::new();
        // A paragraph with little space between its short lines.
        for row in 0..9 {
            for n in 0..4 {
                areas.extend(glyph(
                    20.0 + 11.0 * f64::from(n),
                    20.0 + 14.0 * f64::from(row),
                ));
            }
        }
        // Down and up, beside each other.
        for n in 0..4 {
            areas.extend(glyph(200.0 + 11.0 * f64::from(n), 50.0).map(quarter));
        }
        for n in (0..4).rev() {
            areas.extend(glyph(200.0 + 11.0 * f64::from(n), 100.0).map(quarter));
        }
        let shapes = areas
            .into_iter()
            .enumerate()
            .map(|(n, area)| (area, BLACK, n))
            .collect();
        let lines = drawn_lines(shapes, &[], false);
        let count = |angle: f64| lines.iter().filter(|line| line.angle() == angle).count();
        assert_eq!(
            (count(0.0), count(90.0), count(270.0)),
            (9, 1, 1),
            "{lines:?}"
        );
        assert!(lines.iter().all(|line| (40.0..48.0).contains(&line.length)));

        // One sign alone, whose strokes stand like a vertical line.
        let mut areas: Vec<Rect> = (0..4)
            .flat_map(|n| glyph(20.0 + 11.0 * f64::from(n), 20.0))
            .collect();
        areas.extend(glyph(150.0, 20.0).map(|r| {
            Rect::new(
                170.0 - (r.y1 - 20.0),
                r.x0 - 130.0,
                170.0 - (r.y0 - 20.0),
                r.x1 - 130.0,
            )
        }));
        let shapes = areas
            .into_iter()
            .enumerate()
            .map(|(n, area)| (area, BLACK, n))
            .collect();
        let lines = drawn_lines(shapes, &[], false);
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines.iter().all(|line| line.angle() == 0.0), "{lines:?}");
        assert!((lines[0].size - lines[1].size).abs() < 0.01, "{lines:?}");
    }

    #[test]
    fn outlined_letters_beside_text_are_found_and_covered() {
        let dir = tempfile::tempdir().unwrap();
        let mut page = String::from("0 0 0 rg ");
        for row in 0..3 {
            for n in 0..6 {
                page += &format!("{} {} 6 10 re f ", 40 + n * 8, 150 - row * 40);
            }
        }
        let data = crate::pdf_render::tests::vector_pdf(400, 200, &[&page]);
        std::fs::write(dir.path().join("o.pdf"), data).unwrap();
        let area = json!([0.7, 0.2, 0.95, 0.3]);
        let args = json!({"path": "o.pdf", "out_path": "m.pdf", "texts": [{"box": area, "text": "Real text"}]});
        let done = pdf_edit(dir.path(), None, &args);
        assert!(done.get("notes").is_none(), "{done}");
        let read = pdf_texts(dir.path(), None, &json!({"path": "m.pdf"}));
        assert_eq!(read["texts"][0]["text"], "Real text", "{read}");
        assert_eq!(read["drawn"].as_array().unwrap().len(), 3, "{read}");
        assert!(
            read["note"].as_str().unwrap().starts_with("some text"),
            "{read}"
        );

        // A box from a picture is never exact; every way to name a color covers the letters.
        let place = json!([0.09, 0.18, 0.24, 0.27]);
        let put = |background: Value| {
            let texts = json!([{"box": place, "text": "I", "size": 5, "background": background}]);
            let args = json!({"path": "m.pdf", "out_path": "n.pdf", "texts": texts});
            pdf_edit(dir.path(), None, &args)
        };
        let right = json!([0.16, 0.2, 0.23, 0.25]);
        for color in [
            json!("auto"),
            json!("Auto"),
            json!(true),
            json!("white"),
            json!("#ffffff"),
            json!([255, 255, 255]),
            json!([1, 1, 1]),
            json!([1.0, 1.0, 1.0]),
        ] {
            let done = put(color.clone());
            assert!(done.get("notes").is_none(), "{color} {done}");
            assert_eq!(
                look(dir.path(), "n.pdf", 1, &right),
                ([255; 3], 0.0),
                "{color}"
            );
        }
        let done = put(Value::Null);
        assert!(
            done["notes"].to_string().contains("'background': 'auto'"),
            "{done}"
        );
        for wrong in [
            json!([300, 0, 0]),
            json!({"r": 1}),
            json!(255),
            json!([0, 0]),
        ] {
            assert!(
                put(wrong.clone())["error"].to_string().contains("color"),
                "{wrong}"
            );
        }
    }

    #[test]
    fn files_are_joined_and_mistakes_are_explained() {
        let dir = folder();
        let run = |args: Value| pdf_write(dir.path(), None, &args);
        let done = run(json!({"path": "j.pdf", "blocks": [
            "Обложка", {"type": "pdf", "path": "a.pdf"}, {"type": "pdf", "path": "a.pdf", "pages": [2]}, "Конец ✓ 中"]}));
        assert_eq!(
            (&done["status"], &done["page_count"]),
            (&json!("ok"), &json!(5)),
            "{done}"
        );
        assert!(
            done["notes"][0]
                .as_str()
                .unwrap()
                .starts_with("no letters for 中"),
            "{done}"
        );
        let found = lines(dir.path(), "j.pdf");
        assert_eq!(find(&found, "Обложка")["page"], 1);
        assert_eq!(find(&found, "Конец √ ?")["page"], 5);
        assert_eq!(
            found
                .iter()
                .filter(|line| line["text"] == "2. second")
                .count(),
            2
        );

        let rows: Vec<Value> = (0..200).map(|n| json!([n, "слово ".repeat(30)])).collect();
        let long = "очень ".repeat(3000);
        let done = run(json!({"path": "t.pdf", "landscape": true, "blocks": [
            {"type": "table", "headers": ["№", "Текст"], "rows": rows},
            {"type": "table", "rows": [[long, "x"]]}]}));
        assert_eq!(done["status"], "ok", "{done}");
        let found = lines(dir.path(), "t.pdf");
        let heads = found.iter().filter(|line| line["text"] == "Текст").count();
        assert!(
            heads > 3 && done["page_count"].as_u64().unwrap() >= heads as u64,
            "{heads} {done}"
        );
        assert!(found
            .iter()
            .all(|line| line["box"][3].as_f64().unwrap() < 0.95));

        std::fs::write(dir.path().join("bad.pdf"), "%PDF-1.4 nothing").unwrap();
        for args in [
            json!({"path": "x.pdf"}),
            json!({"path": "x.txt", "content": "a"}),
            json!({"path": "x.pdf", "blocks": [{"type": "pdf", "path": "bad.pdf"}]}),
            json!({"path": "x.pdf", "blocks": [{"type": "image", "path": "a.pdf"}]}),
        ] {
            assert_eq!(run(args)["status"], "error");
        }
        for args in [
            json!({}),
            json!({"replace": {"no": "x"}}),
            json!({"pages": [3]}),
            json!({"texts": [{"box": [0, 0, 5, 5], "text": "x"}]}),
            json!({"path": "bad.pdf", "pages": [1]}),
        ] {
            let mut all = json!({"path": "a.pdf", "out_path": "x.pdf"});
            all.as_object_mut()
                .unwrap()
                .extend(args.as_object().unwrap().clone());
            let done = pdf_edit(dir.path(), None, &all);
            assert_eq!(done["status"], "error", "{done}");
        }
        assert!(!dir.path().join("x.pdf").exists());
    }
}
