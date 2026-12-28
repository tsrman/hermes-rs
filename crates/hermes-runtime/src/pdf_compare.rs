//! `pdf_compare`: what is different between two versions of a PDF, by what is seen on the pages.

use std::path::Path;

use hayro::hayro_syntax::Pdf;
use hayro::kurbo::Rect;
use serde_json::{json, Value};

use crate::excel_tools::with_status;
use crate::pdf_edit::{load, open, read_page, round};
use crate::pdf_render::{page_sizes, part_pixels};

const DPI: f64 = 110.0;
/// A side of the squares the changes are collected in, in points.
const SQUARE: f64 = 6.0;
/// How different a pixel must be from those around the same place, of 255.
const DIFFERENT: i32 = 70;
/// How far a page may be moved, in pixels.
const SHIFT: i32 = 12;
const MAX_CHANGES: usize = 300;
const MAX_PAGES: usize = 300;
/// How unlike two pages may be and still be versions of one.
const UNLIKE: f64 = 0.7;

struct Picture {
    width: usize,
    height: usize,
    gray: Vec<u8>,
    scale: f64,
}

impl Picture {
    fn of(data: &[u8], page: usize, (width, height): (f64, f64), dpi: f64) -> Option<Self> {
        let (columns, rows, rgba, scale) = part_pixels(data, page, [0.0, 0.0, width, height], dpi)?;
        // The weights keep red, green and blue apart.
        let gray = rgba
            .as_chunks::<4>()
            .0
            .iter()
            .map(|p| ((u32::from(p[0]) * 3 + u32::from(p[1]) * 5 + u32::from(p[2]) * 2) / 10) as u8)
            .collect();
        Some(Self {
            width: columns,
            height: rows,
            gray,
            scale,
        })
    }

    fn get(&self, x: i32, y: i32) -> i32 {
        if x < 0 || y < 0 || x as usize >= self.width || y as usize >= self.height {
            return 255;
        }
        i32::from(self.gray[y as usize * self.width + x as usize])
    }

    /// How much is drawn in every column and in every row.
    fn profiles(&self) -> [Vec<i64>; 2] {
        let mut sums = [vec![0; self.width], vec![0; self.height]];
        for (at, gray) in self.gray.iter().enumerate() {
            let ink = i64::from(255 - gray);
            sums[0][at % self.width] += ink;
            sums[1][at / self.width] += ink;
        }
        sums
    }
}

/// How far the new page is moved against the old one, along one side.
fn shift(old: &[i64], new: &[i64]) -> i32 {
    let distance = |by: i32| -> i64 {
        (0..old.len() as i32)
            .map(|at| {
                let other = usize::try_from(at + by).ok().and_then(|at| new.get(at));
                (old[at as usize] - other.unwrap_or(&0)).abs()
            })
            .sum()
    };
    let best = (-SHIFT..=SHIFT)
        .min_by_key(|by| (distance(*by), by.abs()))
        .unwrap_or(0);
    // Changes of the page move the sums a little too.
    if distance(best) * 10 < distance(0) * 6 {
        best
    } else {
        0
    }
}

struct Change {
    /// In points of the new page.
    area: Rect,
    /// The pixels that are only in the old or only in the new page.
    gone: usize,
    came: usize,
}

fn changes(old: &Picture, new: &Picture, (dx, dy): (i32, i32)) -> Vec<Change> {
    let side = (SQUARE * new.scale).max(3.0) as usize;
    let width = old.width.max(new.width).div_ceil(side);
    let height = old.height.max(new.height).div_ceil(side);
    let mut squares = vec![(0_usize, 0_usize); width * height];
    // Is the pixel unlike all those around the same place of the other picture?
    let differs = |a: i32, other: &Picture, x: i32, y: i32| {
        (a - other.get(x, y)).abs() > DIFFERENT
            && (-1..=1).all(|j| (-1..=1).all(|i| (a - other.get(x + i, y + j)).abs() > DIFFERENT))
    };
    for y in 0..(height * side) as i32 {
        for x in 0..(width * side) as i32 {
            let square = y as usize / side * width + x as usize / side;
            let (was, is) = (old.get(x - dx, y - dy), new.get(x, y));
            if was == is {
                continue;
            }
            if differs(is, old, x - dx, y - dy) {
                if is < was {
                    squares[square].1 += 1;
                } else {
                    squares[square].0 += 1;
                }
            } else if differs(was, new, x, y) {
                if was < is {
                    squares[square].0 += 1;
                } else {
                    squares[square].1 += 1;
                }
            }
        }
    }
    // Squares that touch, or have one empty square between them, are one change.
    let mut seen = vec![false; squares.len()];
    let mut found: Vec<Change> = Vec::new();
    for start in 0..squares.len() {
        if seen[start] || squares[start].0 + squares[start].1 < 2 {
            continue;
        }
        seen[start] = true;
        let mut open = vec![start];
        let (mut gone, mut came) = (0, 0);
        let mut area: Option<Rect> = None;
        while let Some(at) = open.pop() {
            let (x, y) = (at % width, at / width);
            gone += squares[at].0;
            came += squares[at].1;
            let own = Rect::new(x as f64, y as f64, x as f64 + 1.0, y as f64 + 1.0);
            area = Some(area.map_or(own, |area| area.union(own)));
            for near_y in y.saturating_sub(2)..(y + 3).min(height) {
                for near_x in x.saturating_sub(2)..(x + 3).min(width) {
                    let near = near_y * width + near_x;
                    if !seen[near] && squares[near].0 + squares[near].1 > 1 {
                        seen[near] = true;
                        open.push(near);
                    }
                }
            }
        }
        if let Some(area) = area.filter(|_| gone + came > 5) {
            let points = side as f64 / new.scale;
            found.push(Change {
                area: area.scale_from_origin(points),
                gone,
                came,
            });
        }
    }
    // Frames around other frames.
    let mut at = 0;
    while at < found.len() {
        let area = found[at].area;
        let other =
            (0..found.len()).find(|&n| n != at && found[n].area.intersect(area).area() > 0.0);
        let Some(other) = other else {
            at += 1;
            continue;
        };
        let Change { area, gone, came } = found.swap_remove(at.max(other));
        let kept = &mut found[at.min(other)];
        kept.area = kept.area.union(area);
        kept.gone += gone;
        kept.came += came;
        at = 0;
    }
    found.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
    found
}

/// How much is drawn in the parts of a page, to find its other version.
fn look(data: &[u8], page: usize, size: (f64, f64)) -> Vec<f64> {
    const PARTS: usize = 40;
    let mut parts = vec![0.0; PARTS * PARTS];
    if let Some(picture) = Picture::of(data, page, size, 30.0) {
        for (at, gray) in picture.gray.iter().enumerate() {
            let x = at % picture.width * PARTS / picture.width;
            let y = at / picture.width * PARTS / picture.height;
            parts[y * PARTS + x] += f64::from(255 - gray);
        }
    }
    parts
}

/// Pages of the old and of the new file that belong together, in their order.
fn pairs(old: &[Vec<f64>], new: &[Vec<f64>]) -> Vec<(Option<usize>, Option<usize>)> {
    let unlike = |a: &[f64], b: &[f64]| {
        let both: f64 = a.iter().zip(b).map(|(a, b)| a + b).sum();
        let apart: f64 = a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum();
        if both > 0.0 {
            apart / both
        } else {
            0.0
        }
    };
    let (n, m) = (old.len(), new.len());
    let mut cost = vec![vec![0.0; m + 1]; n + 1];
    for i in (0..=n).rev() {
        for j in (0..=m).rev() {
            let alone = UNLIKE / 2.0;
            cost[i][j] = match (i < n, j < m) {
                (false, false) => 0.0,
                (true, false) => cost[i + 1][j] + alone,
                (false, true) => cost[i][j + 1] + alone,
                _ => (cost[i + 1][j + 1] + unlike(&old[i], &new[j]))
                    .min(cost[i + 1][j] + alone)
                    .min(cost[i][j + 1] + alone),
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < n || j < m {
        let alone = cost[i][j] - UNLIKE / 2.0;
        if i < n && (alone - cost[i + 1][j]).abs() < 1e-9 {
            out.push((Some(i + 1), None));
            i += 1;
        } else if j < m && (alone - cost[i][j + 1]).abs() < 1e-9 {
            out.push((None, Some(j + 1)));
            j += 1;
        } else {
            out.push((Some(i + 1), Some(j + 1)));
            i += 1;
            j += 1;
        }
    }
    out
}

/// The texts of a page and their places; those of outlined ones are empty.
fn texts(pdf: &Pdf, page: usize) -> Vec<(String, Rect)> {
    read_page(pdf, page - 1).map_or_else(Vec::new, |page| {
        let lines = page.lines.iter().chain(&page.drawn);
        lines
            .map(|line| (line.text.clone(), line.bounds()))
            .collect()
    })
}

/// A change of one letter is shown with the whole word drawn as outlines.
fn with_words(area: Rect, words: &[(String, Rect)], by: (f64, f64)) -> Rect {
    words
        .iter()
        .filter(|(text, _)| text.is_empty())
        .map(|(_, place)| *place + hayro::kurbo::Vec2::new(by.0, by.1))
        // A large change with a word in it is not one of the word.
        .filter(|place| {
            let shared = place.intersect(area).area();
            shared > 0.1 * place.area() && shared > 0.4 * area.area()
        })
        .fold(area, |all, place| all.union(place))
}

pub(crate) fn pdf_compare(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(compare(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn compare(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let file = |name: &str| -> Result<_, String> {
        let raw = args[name].as_str().ok_or(format!("{name} is required"))?;
        let data = load(root, profile, raw)?;
        let pdf = open(&data, raw)?;
        let sizes = page_sizes(&data).ok_or(format!("cannot read {raw}"))?;
        if sizes.len() > MAX_PAGES {
            return Err(format!("{raw} has more than {MAX_PAGES} pages: compare parts of it, pdf_edit(pages=...) makes them"));
        }
        Ok((data, pdf, sizes))
    };
    let (old, old_pdf, old_sizes) = file("old")?;
    let (new, new_pdf, new_sizes) = file("new")?;
    let together = if old_sizes.len() == 1 && new_sizes.len() == 1 {
        vec![(Some(1), Some(1))]
    } else {
        let looks = |data: &[u8], sizes: &[(f64, f64)]| -> Vec<Vec<f64>> {
            let of_page = |(at, size): (usize, &(f64, f64))| look(data, at + 1, *size);
            sizes.iter().enumerate().map(of_page).collect()
        };
        pairs(&looks(&old, &old_sizes), &looks(&new, &new_sizes))
    };
    let (mut found, mut pages) = (Vec::new(), Vec::new());
    let (mut removed, mut added, mut same) = (Vec::new(), Vec::new(), 0);
    let mut truncated = false;
    for pair in together {
        let (was, is) = match pair {
            (Some(was), Some(is)) => (was, is),
            (Some(was), None) => {
                removed.push(was);
                continue;
            }
            (None, is) => {
                added.extend(is);
                continue;
            }
        };
        let (old_size, size) = (old_sizes[was - 1], new_sizes[is - 1]);
        let scaled = |side: f64| (side - 1.0).abs() > 0.01;
        if scaled(size.0 / old_size.0) || scaled(size.1 / old_size.1) {
            pages.push(json!({"old": was, "new": is, "note": "the pages have different sizes, so everything that has moved is reported"}));
        } else if was != is {
            pages.push(json!({"old": was, "new": is}));
        }
        // Both in the scale of the larger one.
        let largest = (size.0.max(old_size.0), size.1.max(old_size.1));
        let (Some(before), Some(after)) = (
            Picture::of(&old, was, largest, DPI),
            Picture::of(&new, is, largest, DPI),
        ) else {
            return Err(format!("page {is} cannot be drawn"));
        };
        let (a, b) = (before.profiles(), after.profiles());
        let moved = (shift(&a[0], &b[0]), shift(&a[1], &b[1]));
        let differences = changes(&before, &after, moved);
        if differences.is_empty() {
            same += 1;
            continue;
        }
        let back = (
            f64::from(moved.0) / before.scale,
            f64::from(moved.1) / before.scale,
        );
        let (old_texts, new_texts) = (texts(&old_pdf, was), texts(&new_pdf, is));
        for change in differences {
            if found.len() >= MAX_CHANGES {
                truncated = true;
                break;
            }
            let area = change.area.inflate(1.0, 1.0);
            let area =
                with_words(area, &old_texts, back).union(with_words(area, &new_texts, (0.0, 0.0)));
            let touched = |texts: &[(String, Rect)], by: (f64, f64)| -> Vec<String> {
                texts
                    .iter()
                    .filter(|(text, place)| {
                        if text.is_empty() {
                            return false;
                        }
                        // Letters are lower than the place that is kept for them.
                        let place = place.inflate(-0.5, -0.15 * place.height());
                        let place = place + hayro::kurbo::Vec2::new(by.0, by.1);
                        place.intersect(area).area() > 0.0
                    })
                    .map(|(text, _)| text.clone())
                    .collect()
            };
            let (mut gone, mut came) = (touched(&old_texts, back), touched(&new_texts, (0.0, 0.0)));
            // Neighbours that are the same in both.
            gone.retain(|text| match came.iter().position(|other| other == text) {
                Some(at) => {
                    came.remove(at);
                    false
                }
                None => true,
            });
            let place = |x0: f64, y0: f64, (width, height): (f64, f64)| {
                let part = |value: f64, all: f64| round((value / all).clamp(0.0, 1.0));
                [
                    part(x0, width),
                    part(y0, height),
                    part(x0 + area.width(), width),
                    part(y0 + area.height(), height),
                ]
            };
            let mut item = json!({
                "id": found.len() + 1, "page": is, "box": place(area.x0, area.y0, size),
                "kind": match (change.gone * 20 > change.came, change.came * 20 > change.gone) {
                    (true, true) => "changed",
                    (true, false) => "removed",
                    _ => "added",
                },
            });
            if was != is || moved != (0, 0) || size != old_size {
                item["old_page"] = json!(was);
                item["old_box"] = json!(place(area.x0 - back.0, area.y0 - back.1, old_size));
            }
            if !gone.is_empty() {
                item["was"] = json!(gone.join(" "));
            }
            if !came.is_empty() {
                item["now"] = json!(came.join(" "));
            }
            found.push(item);
        }
    }
    let mut out = json!({
        "old_pages": old_sizes.len(), "new_pages": new_sizes.len(),
        "changes": found, "same_pages": same,
    });
    for (name, list) in [("removed_pages", removed), ("added_pages", added)] {
        if !list.is_empty() {
            out[name] = json!(list);
        }
    }
    if !pages.is_empty() {
        out["pages"] = json!(pages);
    }
    if truncated {
        out["truncated"] = json!(true);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf_edit::{pdf_edit, pdf_texts};

    #[test]
    fn changes_added_pages_and_frames_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let write = |path: &str, texts: &[&str]| {
            let blocks: Vec<Value> = texts
                .iter()
                .enumerate()
                .flat_map(|(at, text)| {
                    let new_page = (at > 0).then(|| json!({"type": "page_break"}));
                    let text = json!({"type": "paragraph", "text": text});
                    new_page.into_iter().chain([text])
                })
                .collect();
            let made = crate::office_tools::pdf_write(
                root,
                None,
                &json!({"path": path, "blocks": blocks}),
            );
            assert_eq!(made["status"], "ok", "{made}");
        };
        let long = "Many words that fill the whole second page. ".repeat(60);
        write("a.pdf", &["The price is 100", &long]);
        write("b.pdf", &["The price is 250", "Short new page", &long]);
        let same = pdf_compare(root, None, &json!({"old": "a.pdf", "new": "a.pdf"}));
        assert_eq!(
            (&same["changes"], &same["same_pages"]),
            (&json!([]), &json!(2))
        );

        let out = pdf_compare(root, None, &json!({"old": "a.pdf", "new": "b.pdf"}));
        assert_eq!(out["added_pages"], json!([2]), "{out}");
        assert_eq!(out["same_pages"], 1, "{out}");
        let changes = out["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1, "{out}");
        assert_eq!(changes[0]["was"], "The price is 100");
        assert_eq!(changes[0]["now"], "The price is 250");
        assert_eq!(changes[0]["kind"], "changed");

        let frames = json!([{"page": 1, "box": changes[0]["box"], "name": "7"}]);
        let framed = pdf_edit(
            root,
            None,
            &json!({"path": "b.pdf", "out_path": "c.pdf", "frames": frames}),
        );
        assert_eq!(framed["status"], "ok", "{framed}");
        let texts = pdf_texts(root, None, &json!({"path": "c.pdf"}));
        assert!(
            texts["texts"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["text"] == "7"),
            "{texts}"
        );
        let marked = pdf_compare(root, None, &json!({"old": "b.pdf", "new": "c.pdf"}));
        assert_eq!(marked["changes"][0]["kind"], "added", "{marked}");
    }

    #[test]
    fn a_moved_page_is_put_back() {
        let old: Vec<i64> = (0..200).map(|n| i64::from(n % 17 == 0) * 100).collect();
        let mut new = vec![0; 5];
        new.extend(&old[..195]);
        assert_eq!(shift(&old, &new), 5);
        assert_eq!(shift(&old, &old), 0);
    }
}
