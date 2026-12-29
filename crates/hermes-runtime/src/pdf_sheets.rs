//! `pdf_sheets`: numbered cuts of the lines of a PDF, one under another and upright, as pictures.
//! A vision model reads them without searching a large drawing, or compares two versions of them.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::{json, Value};

use crate::excel_tools::with_status;
use crate::pdf_edit::load;
use crate::pdf_extract::encode_png_compressed;

const WIDTH: usize = 1400;
const HEIGHT: usize = 1500;
const GAP: usize = 14;
/// For the numbers.
const LEFT: usize = 110;
/// How tall a line of text becomes, in pixels.
const TEXT: f64 = 42.0;
const TALLEST: usize = 90;
/// Places of a drawing are shown larger than lines of text, when `tall` asks for it.
const TALLEST_PLACE: u64 = 700;
/// Points on a side of the squares a large page is drawn in.
const TILE: f64 = 700.0;
const MAX_ITEMS: usize = 3_000;
const RED: [u8; 3] = [208, 0, 0];

/// Rows of five pixels.
const DIGITS: [[u8; 7]; 10] = [
    [14, 17, 19, 21, 25, 17, 14],
    [4, 12, 4, 4, 4, 4, 14],
    [14, 17, 1, 2, 4, 8, 31],
    [31, 2, 4, 2, 1, 17, 14],
    [2, 6, 10, 18, 31, 2, 2],
    [31, 16, 30, 1, 1, 17, 14],
    [6, 8, 16, 30, 17, 17, 14],
    [31, 1, 2, 4, 8, 8, 8],
    [14, 17, 17, 14, 17, 17, 14],
    [14, 17, 17, 15, 1, 2, 12],
];

#[derive(Clone)]
struct Cut {
    width: usize,
    height: usize,
    rgb: Vec<u8>,
}

impl Cut {
    fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            rgb: vec![255; width * height * 3],
        }
    }

    fn get(&self, x: usize, y: usize) -> [u8; 3] {
        let at = (y * self.width + x) * 3;
        [self.rgb[at], self.rgb[at + 1], self.rgb[at + 2]]
    }

    fn set(&mut self, x: usize, y: usize, color: [u8; 3]) {
        if x < self.width && y < self.height {
            let at = (y * self.width + x) * 3;
            self.rgb[at..at + 3].copy_from_slice(&color);
        }
    }

    /// Make a text of this direction upright.
    fn upright(self, quarters: usize) -> Self {
        if quarters == 0 {
            return self;
        }
        let (width, height) = if quarters == 2 {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let mut out = Self::new(width, height);
        for y in 0..self.height {
            for x in 0..self.width {
                let (to_x, to_y) = match quarters {
                    // It reads upwards: its beginning is below.
                    1 => (self.height - 1 - y, x),
                    2 => (self.width - 1 - x, self.height - 1 - y),
                    _ => (y, self.width - 1 - x),
                };
                out.set(to_x, to_y, self.get(x, y));
            }
        }
        out
    }

    /// Smaller, every pixel the mean of those it stands for.
    fn within(self, width: usize, height: usize) -> Self {
        let scale = (width as f64 / self.width as f64).min(height as f64 / self.height as f64);
        if scale >= 1.0 {
            return self;
        }
        let size = |length: usize| ((length as f64 * scale) as usize).max(1);
        let mut out = Self::new(size(self.width), size(self.height));
        let range = |at: usize, count: usize, all: usize| {
            let from = at * all / count;
            from..((at + 1) * all).div_ceil(count).max(from + 1).min(all)
        };
        for y in 0..out.height {
            for x in 0..out.width {
                let (mut sum, mut count) = ([0_u32; 3], 0);
                for from_y in range(y, out.height, self.height) {
                    for from_x in range(x, out.width, self.width) {
                        let color = self.get(from_x, from_y);
                        for (all, part) in sum.iter_mut().zip(color) {
                            *all += u32::from(part);
                        }
                        count += 1;
                    }
                }
                out.set(x, y, sum.map(|all| (all / count) as u8));
            }
        }
        out
    }

    fn put(&mut self, other: &Self, left: usize, top: usize) {
        for y in 0..other.height {
            for x in 0..other.width {
                self.set(left + x, top + y, other.get(x, y));
            }
        }
    }

    fn number(&mut self, number: u64, right: usize, top: usize) {
        const DOT: usize = 4;
        let digits = number.to_string();
        let mut left = right.saturating_sub(digits.len() * 6 * DOT);
        for digit in digits.bytes() {
            for (row, bits) in DIGITS[usize::from(digit - b'0')].iter().enumerate() {
                for column in (0..5).filter(|column| bits >> (4 - column) & 1 == 1) {
                    for dot in 0..DOT * DOT {
                        let (x, y) = (column * DOT + dot % DOT, row * DOT + dot / DOT);
                        self.set(left + x, top + y, RED);
                    }
                }
            }
            left += 6 * DOT;
        }
    }
}

struct Item {
    id: u64,
    page: usize,
    area: [f64; 4],
    /// How long the new text may be, in points.
    length: f64,
    /// Quarters of a turn counterclockwise.
    quarters: usize,
}

fn items_of(args: &Value) -> Result<Vec<Item>, String> {
    let list = args["items"].as_array().ok_or("items is required")?;
    list.iter()
        .take(MAX_ITEMS)
        .map(|item| {
            let sides: Vec<f64> = item["box"]
                .as_array()
                .map(|sides| sides.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default();
            let (Some(id), Some(page), &[x0, y0, x1, y1]) =
                (item["id"].as_u64(), item["page"].as_u64(), &sides[..])
            else {
                return Err("every item needs id, page and box".to_owned());
            };
            let angle = item["angle"].as_f64().unwrap_or(0.0).rem_euclid(360.0);
            Ok(Item {
                id,
                page: page as usize,
                area: [x0, y0, x1, y1],
                length: item["length"].as_f64().unwrap_or(0.0),
                quarters: (angle / 90.0).round() as usize % 4,
            })
        })
        .collect()
}

/// The places of the items cut out of their pages.
fn cuts(
    data: &[u8],
    items: &[Item],
    margin: f64,
    fixed: Option<f64>,
) -> Result<Vec<Option<Cut>>, String> {
    let sizes = crate::pdf_render::page_sizes(data).ok_or("cannot read the PDF")?;
    let mut tiles: BTreeMap<(usize, usize, usize), Vec<usize>> = BTreeMap::new();
    let mut places = Vec::with_capacity(items.len());
    for (at, item) in items.iter().enumerate() {
        let Some(&(width, height)) = item.page.checked_sub(1).and_then(|n| sizes.get(n)) else {
            return Err(format!("there is no page {}", item.page));
        };
        let [x0, y0, x1, y1] = item.area;
        let (mut x0, mut x1, mut y0, mut y1) = (x0 * width, x1 * width, y0 * height, y1 * height);
        let text = if item.quarters % 2 == 1 {
            x1 - x0
        } else {
            y1 - y0
        }
        .max(1.0);
        match item.quarters {
            0 => x1 = x1.max(x0 + item.length),
            1 => y0 = y0.min(y1 - item.length),
            2 => x0 = x0.min(x1 - item.length),
            _ => y1 = y1.max(y0 + item.length),
        }
        let more = text * margin;
        let place = [
            (x0 - more).max(0.0),
            (y0 - more).max(0.0),
            (x1 + more).min(width),
            (y1 + more).min(height),
        ];
        let tile = |from: f64, to: f64| ((from + to) / 2.0 / TILE).max(0.0) as usize;
        tiles
            .entry((item.page, tile(x0, x1), tile(y0, y1)))
            .or_default()
            .push(at);
        places.push((place, text));
    }
    let mut found: Vec<Option<Cut>> = items.iter().map(|_| None).collect();
    for ((page, ..), group) in tiles {
        let area = group.iter().map(|&at| places[at].0).fold(
            [f64::MAX, f64::MAX, f64::MIN, f64::MIN],
            |a, b| {
                [
                    a[0].min(b[0]),
                    a[1].min(b[1]),
                    a[2].max(b[2]),
                    a[3].max(b[3]),
                ]
            },
        );
        let smallest = group
            .iter()
            .map(|&at| places[at].1)
            .fold(f64::MAX, f64::min);
        let dpi = fixed.unwrap_or((TEXT / smallest * 72.0).clamp(100.0, 500.0));
        let Some((width, height, rgba, scale)) =
            crate::pdf_render::part_pixels(data, page, area, dpi)
        else {
            continue;
        };
        for at in group {
            let place = places[at].0;
            let pixel = |value: f64, start: f64, max: usize| {
                (((value - start) * scale).round().max(0.0) as usize).min(max)
            };
            let (left, right) = (
                pixel(place[0], area[0], width),
                pixel(place[2], area[0], width),
            );
            let (top, bottom) = (
                pixel(place[1], area[1], height),
                pixel(place[3], area[1], height),
            );
            if right <= left || bottom <= top {
                continue;
            }
            let mut cut = Cut::new(right - left, bottom - top);
            for y in top..bottom {
                for x in left..right {
                    let from = (y * width + x) * 4;
                    cut.set(
                        x - left,
                        y - top,
                        [rgba[from], rgba[from + 1], rgba[from + 2]],
                    );
                }
            }
            found[at] = Some(cut.upright(items[at].quarters));
        }
    }
    Ok(found)
}

struct Sheet {
    ids: Vec<u64>,
    picture: Cut,
    used: usize,
}

/// One column, or two when the cuts are short; before and after stand side by side.
fn compose(
    items: &[Item],
    before: Vec<Option<Cut>>,
    after: Option<Vec<Option<Cut>>>,
    tallest: usize,
) -> Vec<Sheet> {
    let half = (WIDTH - 2 * LEFT) / 2 - GAP;
    let mut sheets: Vec<Sheet> = Vec::new();
    // Where the next cut of the left half would stand beside the last one.
    let mut free: Option<(usize, usize)> = None;
    let mut after = after.map(Vec::into_iter);
    for (item, cut) in items.iter().zip(before) {
        let other = after.as_mut().and_then(Iterator::next).flatten();
        let Some(cut) = cut else { continue };
        let pair = after.is_some();
        let wide = if pair {
            half + LEFT / 2
        } else {
            WIDTH - LEFT - GAP
        };
        let cut = cut.within(wide, tallest);
        let other = other.map(|cut| cut.within(wide, tallest));
        let height = cut
            .height
            .max(other.as_ref().map_or(0, |cut| cut.height))
            .max(28);
        let short = !pair && cut.width <= half;
        if let (true, Some((top, room))) = (short && free.is_some_and(|(_, h)| height <= h), free) {
            if let Some(sheet) = sheets.last_mut() {
                let left = WIDTH / 2 + LEFT;
                sheet
                    .picture
                    .number(item.id, left - 12, top + (room - 28) / 2);
                sheet.picture.put(&cut, left, top + (room - cut.height) / 2);
                sheet.ids.push(item.id);
            }
            free = None;
            continue;
        }
        if sheets
            .last()
            .is_none_or(|sheet| sheet.used + height + GAP > HEIGHT)
        {
            sheets.push(Sheet {
                ids: Vec::new(),
                picture: Cut::new(WIDTH, HEIGHT),
                used: GAP,
            });
        }
        let Some(sheet) = sheets.last_mut() else {
            continue;
        };
        let top = sheet.used;
        sheet
            .picture
            .number(item.id, LEFT - 12, top + (height - 28) / 2);
        sheet
            .picture
            .put(&cut, LEFT, top + (height - cut.height) / 2);
        if let Some(other) = other {
            let left = LEFT + wide + GAP;
            sheet
                .picture
                .put(&other, left, top + (height - other.height) / 2);
            for y in top..top + height {
                sheet.picture.set(left - GAP / 2, y, RED);
            }
        }
        sheet.ids.push(item.id);
        sheet.used += height + GAP;
        for x in 0..WIDTH {
            sheet.picture.set(x, sheet.used - GAP / 2, [215; 3]);
        }
        free = short.then_some((top, height));
    }
    sheets
}

pub(crate) fn pdf_sheets(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(sheets(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn sheets(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let items = items_of(args)?;
    let data = load(root, profile, raw)?;
    let after = args["after"].as_str();
    // The surroundings show what is left of the old text or lies under the new one.
    let margin = if after.is_some() { 0.35 } else { 0.12 };
    let tall = args["tall"]
        .as_u64()
        .map(|tall| tall.clamp(40, TALLEST_PLACE));
    let fixed = tall.map(|_| 170.0);
    // The same places of an older page may lie elsewhere.
    let old_items = match args["old_items"].as_array() {
        Some(_) => items_of(&json!({"items": args["old_items"]}))?,
        None => items_of(args)?,
    };
    if old_items.len() != items.len() {
        return Err("items and old_items must have the same length".to_owned());
    }
    let before = cuts(&data, &old_items, margin, fixed)?;
    let mut name = crate::sha256_hex(&data)[..16].to_owned();
    let other = match after {
        Some(after) => {
            let data = load(root, profile, after)?;
            name = format!("{name}_{}", &crate::sha256_hex(&data)[..8]);
            Some(cuts(&data, &items, margin, fixed)?)
        }
        None => None,
    };
    let folder = profile
        .ok_or("there is no profile folder for the pictures")?
        .join("cache/images")
        .join(format!("pdf_sheets_{name}"));
    std::fs::create_dir_all(&folder).map_err(|e| format!("cannot make a folder: {e}"))?;
    let mut written = Vec::new();
    for sheet in compose(
        &items,
        before,
        other,
        tall.map_or(TALLEST, |tall| tall as usize),
    ) {
        let rgb = &sheet.picture.rgb[..WIDTH * sheet.used * 3];
        let png = encode_png_compressed(
            WIDTH as u32,
            sheet.used as u32,
            8,
            2,
            rgb,
            WIDTH * 3,
            usize::MAX,
        )
        .ok_or("cannot write a picture")?;
        let ids = (sheet.ids.first(), sheet.ids.last());
        let path = folder.join(format!(
            "{}-{}.png",
            ids.0.unwrap_or(&0),
            ids.1.unwrap_or(&0)
        ));
        std::fs::write(&path, png).map_err(|e| format!("cannot write a picture: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        written.push(json!({"path": path.to_string_lossy(), "ids": sheet.ids}));
    }
    Ok(json!({"sheets": written}))
}
