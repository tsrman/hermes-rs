//! Text and pictures on PDF pages: the built-in fonts, measuring, wrapping, drawing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use krilla::color::rgb;
use krilla::geom::{PathBuilder, Point, Rect, Size, Transform};
use krilla::image::Image;
use krilla::paint::Fill;
use krilla::surface::Surface;
use krilla::text::{Font, GlyphId, KrillaGlyph};

use crate::excel_tools::resolve_workspace_path;

/// Liberation Sans is as wide as Arial and has Latin, Cyrillic and Greek letters.
const REGULAR: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Regular.ttf");
const BOLD: &[u8] = include_bytes!("../assets/fonts/LiberationSans-Bold.ttf");
const MONO: &[u8] = include_bytes!("../assets/fonts/LiberationMono-Regular.ttf");

/// The part of the font size above and below the baseline.
pub(crate) const ASCENT: f64 = 0.905;
pub(crate) const DESCENT: f64 = 0.212;
pub(crate) const LINE: f64 = 1.2;

pub(crate) type Color = [u8; 3];
pub(crate) const BLACK: Color = [0, 0, 0];

struct Face {
    data: Arc<Vec<u8>>,
    font: Font,
}

impl Face {
    fn new(data: Vec<u8>) -> Option<Self> {
        let data = Arc::new(data);
        ttf_parser::Face::parse(&data, 0).ok()?;
        let font = Font::new(Arc::clone(&data).into(), 0)?;
        Some(Self { data, font })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Style {
    pub bold: bool,
    pub italic: bool,
    pub mono: bool,
}

pub(crate) struct Fonts {
    /// Of the user, asked first.
    own: Option<Face>,
    regular: Face,
    bold: Face,
    mono: Face,
    /// Letters that no font has.
    pub missing: BTreeSet<char>,
}

/// Glyphs of one font.
pub(crate) struct Run {
    font: Font,
    text: String,
    glyphs: Vec<KrillaGlyph>,
    width: f64,
}

/// A text ready to be drawn; the width is for the font size 1.
pub(crate) struct Shaped {
    runs: Vec<Run>,
    pub width: f64,
}

/// What the built-in fonts lack but people write.
fn substitute(c: char) -> Option<&'static str> {
    Some(match c {
        '⌀' | '∅' => "Ø",
        '₽' => "руб.",
        '✓' | '✔' => "√",
        '☐' => "□",
        '\u{2011}' => "-",
        '\u{202f}' | '\u{2009}' | '\u{2007}' => "\u{a0}",
        _ => return None,
    })
}

impl Fonts {
    pub fn load(root: &Path, profile: Option<&Path>, own: Option<&str>) -> Result<Self, String> {
        let builtin = |data: &[u8]| Face::new(data.to_vec()).ok_or("a built-in font is damaged");
        let own = match own.map(str::trim).filter(|path| !path.is_empty()) {
            Some(raw) => {
                let path = resolve_workspace_path(root, profile, raw, true)?;
                let data =
                    std::fs::read(&path).map_err(|e| format!("failed reading {raw}: {e}"))?;
                Some(Face::new(data).ok_or(format!("{raw} is not a TrueType or OpenType font"))?)
            }
            None => None,
        };
        Ok(Self {
            own,
            regular: builtin(REGULAR)?,
            bold: builtin(BOLD)?,
            mono: builtin(MONO)?,
            missing: BTreeSet::new(),
        })
    }

    pub fn shape(&mut self, text: &str, style: Style) -> Shaped {
        let mut readable = String::new();
        for c in text.chars() {
            match c {
                '\t' => readable.push_str("    "),
                // Marks without a picture of their own.
                c if c.is_control()
                    || matches!(c, '\u{ad}' | '\u{200b}'..='\u{200f}' | '\u{feff}') => {}
                c => readable.push(c),
            }
        }
        let built_in = match style {
            Style { mono: true, .. } => &self.mono,
            Style { bold: true, .. } => &self.bold,
            _ => &self.regular,
        };
        let faces: Vec<&Face> = if style.mono {
            [Some(built_in), Some(&self.regular), self.own.as_ref()]
        } else {
            [self.own.as_ref(), Some(built_in), None]
        }
        .into_iter()
        .flatten()
        .collect();
        let parsed: Vec<_> = faces
            .iter()
            .filter_map(|face| ttf_parser::Face::parse(&face.data, 0).ok())
            .collect();

        let find = |c: char| {
            parsed
                .iter()
                .enumerate()
                .find_map(|(at, face)| Some((at, face.glyph_index(c)?)))
        };
        let mut shaped = Shaped {
            runs: Vec::new(),
            width: 0.0,
        };
        let mut last = usize::MAX;
        let mut add = |c: char, (at, glyph): (usize, ttf_parser::GlyphId)| {
            let face = &parsed[at];
            let advance = f64::from(face.glyph_hor_advance(glyph).unwrap_or(0))
                / f64::from(face.units_per_em());
            if at != last {
                last = at;
                shaped.runs.push(Run {
                    font: faces[at].font.clone(),
                    text: String::new(),
                    glyphs: Vec::new(),
                    width: 0.0,
                });
            }
            if let Some(run) = shaped.runs.last_mut() {
                let start = run.text.len();
                run.text.push(c);
                run.glyphs.push(KrillaGlyph::new(
                    GlyphId::new(u32::from(glyph.0)),
                    advance as f32,
                    0.0,
                    0.0,
                    0.0,
                    start..run.text.len(),
                    None,
                ));
                run.width += advance;
            }
            shaped.width += advance;
        };
        for c in readable.chars() {
            if let Some(found) = find(c) {
                add(c, found);
            } else if let Some(other) = substitute(c) {
                for c in other.chars() {
                    if let Some(found) = find(c) {
                        add(c, found);
                    }
                }
            } else {
                self.missing.insert(c);
                if let Some(found) = find('?') {
                    add('?', found);
                }
            }
        }
        shaped
    }

    pub fn width(&mut self, text: &str, style: Style) -> f64 {
        self.shape(text, style).width
    }

    pub fn notes(&self) -> Vec<String> {
        if self.missing.is_empty() {
            return Vec::new();
        }
        let letters: String = self.missing.iter().take(40).collect();
        vec![format!(
            "no letters for {letters}: '?' is written instead. The built-in font has Latin, Cyrillic and Greek; for other scripts pass font='file.ttf'"
        )]
    }

    /// Break a text into lines of at most `width` (for the font size 1).
    pub fn wrap(&mut self, text: &str, style: Style, width: f64) -> Vec<String> {
        let mut lines = Vec::new();
        for paragraph in text.lines() {
            let mut line = String::new();
            for word in paragraph.split_inclusive(' ') {
                let joined = format!("{line}{word}");
                if self.width(joined.trim_end(), style) <= width {
                    line = joined;
                    continue;
                }
                if !line.trim().is_empty() {
                    lines.push(line.trim_end().to_owned());
                }
                line = String::new();
                if self.width(word.trim_end(), style) <= width {
                    line.push_str(word);
                    continue;
                }
                // A word wider than the line, such as a path.
                for c in word.chars() {
                    line.push(c);
                    if self.width(&line, style) > width && line.chars().count() > 1 {
                        line.pop();
                        lines.push(std::mem::take(&mut line));
                        line.push(c);
                    }
                }
            }
            lines.push(line.trim_end().to_owned());
        }
        if lines.is_empty() {
            lines.push(String::new());
        }
        lines
    }
}

pub(crate) fn fill(color: Color) -> Fill {
    Fill {
        paint: rgb::Color::new(color[0], color[1], color[2]).into(),
        ..Fill::default()
    }
}

pub(crate) fn draw_rect(surface: &mut Surface<'_>, x: f64, y: f64, w: f64, h: f64, color: Color) {
    let Some(rect) = Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) else {
        return;
    };
    let mut path = PathBuilder::new();
    path.push_rect(rect);
    if let Some(path) = path.finish() {
        surface.set_stroke(None);
        surface.set_fill(Some(fill(color)));
        surface.draw_path(&path);
    }
}

/// Draw with the baseline starting at the point.
pub(crate) fn draw_shaped(
    surface: &mut Surface<'_>,
    shaped: &Shaped,
    (x, y): (f64, f64),
    size: f64,
    color: Color,
    italic: bool,
) {
    surface.set_stroke(None);
    surface.set_fill(Some(fill(color)));
    let mut at = 0.0;
    for run in &shaped.runs {
        let start = Transform::from_translate((x + at) as f32, y as f32);
        surface.push_transform(&start);
        if italic {
            surface.push_transform(&Transform::from_skew(-0.2, 0.0));
        }
        let zero = Point::from_xy(0.0, 0.0);
        let font = run.font.clone();
        surface.draw_glyphs(zero, &run.glyphs, font, &run.text, size as f32, false);
        if italic {
            surface.pop();
        }
        surface.pop();
        at += run.width * size;
    }
}

pub(crate) struct Picture {
    image: Image,
    pub width: f64,
    pub height: f64,
}

/// A PNG, JPEG, GIF or WebP file of the workspace or of the picture cache.
pub(crate) fn load_picture(
    root: &Path,
    profile: Option<&Path>,
    raw: &str,
) -> Result<Picture, String> {
    let path: PathBuf = crate::office_tools::resolve_image_path(root, profile, raw)?;
    let data = std::fs::read(&path).map_err(|e| format!("failed reading {raw}: {e}"))?;
    let kind = data.get(..12).unwrap_or_default().to_vec();
    let data = krilla::Data::from(data);
    let image = if kind.starts_with(b"\x89PNG") {
        Image::from_png(data, true)
    } else if kind.starts_with(b"\xff\xd8\xff") {
        Image::from_jpeg(data, true)
    } else if kind.starts_with(b"GIF8") {
        Image::from_gif(data, true)
    } else if kind.starts_with(b"RIFF") && kind.ends_with(b"WEBP") {
        Image::from_webp(data, true)
    } else {
        Err("not a PNG, JPEG, GIF or WebP picture".to_owned())
    }
    .map_err(|e| format!("picture {raw}: {e}"))?;
    let (width, height) = image.size();
    if width == 0 || height == 0 {
        return Err(format!("picture {raw} is empty"));
    }
    Ok(Picture {
        image,
        width: f64::from(width),
        height: f64::from(height),
    })
}

pub(crate) fn draw_picture(surface: &mut Surface<'_>, picture: &Picture, area: [f64; 4]) {
    let [x, y, w, h] = area;
    let Some(size) = Size::from_wh(w as f32, h as f32) else {
        return;
    };
    surface.push_transform(&Transform::from_translate(x as f32, y as f32));
    surface.draw_image(picture.image.clone(), size);
    surface.pop();
}

/// A picture of this shape inside the area, in the middle and in proportion.
pub(crate) fn fitted(picture: &Picture, [x, y, w, h]: [f64; 4]) -> [f64; 4] {
    let scale = (w / picture.width).min(h / picture.height);
    let (width, height) = (picture.width * scale, picture.height * scale);
    [x + (w - width) / 2.0, y + (h - height) / 2.0, width, height]
}
