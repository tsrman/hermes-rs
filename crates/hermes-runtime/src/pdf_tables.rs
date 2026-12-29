//! `pdf_tables`: the tables of PDF pages as rows of texts. The cells come from the lines drawn
//! around them; a table without lines is found by its columns.

use std::path::Path;

use hayro::kurbo::{Point, Rect};
use serde_json::{json, Value};

use crate::excel_tools::with_status;
use crate::pdf_edit::{
    load, open, page_numbers, read_page_or_scan, round, PageText, Rule, MAX_SCANS,
};

/// How far lines may miss each other and still meet, in points.
const NEAR: f64 = 2.5;
const MAX_RULES: usize = 6_000;
const MAX_CELLS: usize = 40_000;

struct Text<'a> {
    text: &'a str,
    area: Rect,
    size: f64,
}

struct Cell {
    row: usize,
    column: usize,
    area: Rect,
}

struct Table {
    area: Rect,
    rows: Vec<Vec<String>>,
    /// Where the columns begin, and where the last one ends.
    columns: Vec<f64>,
    /// Cells whose text is drawn as outlines.
    drawn: Vec<Cell>,
    ruled: bool,
}

fn root(group: &mut [usize], mut at: usize) -> usize {
    while group[at] != at {
        group[at] = group[group[at]];
        at = group[at];
    }
    at
}

/// Pieces of one line, drawn cell by cell or twice, become one.
fn joined(rules: &[Rule], vertical: bool) -> Vec<Rule> {
    let mut rules: Vec<Rule> = rules
        .iter()
        .filter(|rule| rule.vertical == vertical)
        .copied()
        .collect();
    rules.sort_by(|a, b| a.at.total_cmp(&b.at));
    let mut out: Vec<Rule> = Vec::new();
    for group in rules.chunk_by_mut(|a, b| b.at - a.at < 0.8) {
        group.sort_by(|a, b| a.from.total_cmp(&b.from));
        let first = out.len();
        for rule in group.iter() {
            match out[first..].last_mut() {
                Some(last) if rule.from <= last.to + 1.5 => last.to = last.to.max(rule.to),
                _ => out.push(*rule),
            }
        }
    }
    out
}

fn distinct(mut values: Vec<f64>) -> Vec<f64> {
    values.sort_by(f64::total_cmp);
    let mut out: Vec<f64> = Vec::new();
    for value in values {
        if out.last().is_none_or(|last| value - last > NEAR) {
            out.push(value);
        }
    }
    out
}

fn text_of(mut texts: Vec<&Text>) -> String {
    texts.sort_by(|a, b| a.area.center().y.total_cmp(&b.area.center().y));
    for row in
        texts.chunk_by_mut(|a, b| b.area.center().y - a.area.center().y < 0.4 * a.size.min(b.size))
    {
        row.sort_by(|a, b| a.area.x0.total_cmp(&b.area.x0));
    }
    let texts: Vec<_> = texts.iter().map(|text| text.text).collect();
    texts.join(" ")
}

/// Without the rows and columns in which nothing stands.
fn trimmed(rows: &mut Vec<Vec<String>>, columns: &mut Vec<f64>, drawn: &mut [Cell]) {
    let width = rows.first().map_or(0, Vec::len);
    let has = |drawn: &[Cell], row: Option<usize>, column: Option<usize>| {
        drawn.iter().any(|cell| {
            row.is_none_or(|row| row == cell.row)
                && column.is_none_or(|column| column == cell.column)
        })
    };
    for column in (0..width).rev() {
        if rows.iter().all(|row| row[column].is_empty()) && !has(drawn, None, Some(column)) {
            for row in rows.iter_mut() {
                row.remove(column);
            }
            columns.remove(if column == 0 { 0 } else { column });
            for cell in drawn.iter_mut().filter(|cell| cell.column > column) {
                cell.column -= 1;
            }
        }
    }
    for row in (0..rows.len()).rev() {
        if rows[row].iter().all(String::is_empty) && !has(drawn, Some(row), None) {
            rows.remove(row);
            for cell in drawn.iter_mut().filter(|cell| cell.row > row) {
                cell.row -= 1;
            }
        }
    }
}

/// Rows without lines between them: the texts of the columns stand at the same heights.
fn split_rows(cells: Vec<Vec<&Text>>) -> Vec<Vec<String>> {
    let mut heights: Vec<(f64, f64, usize)> = Vec::new();
    for texts in &cells {
        for text in texts {
            let middle = text.area.center().y;
            match heights
                .iter_mut()
                .find(|(y, ..)| (y - middle).abs() < 0.4 * text.size)
            {
                Some((.., count)) => *count += 1,
                None => heights.push((middle, text.size, 1)),
            }
        }
    }
    let filled = cells.iter().filter(|texts| !texts.is_empty()).count();
    let whole = heights
        .iter()
        .filter(|(.., count)| *count * 3 >= filled * 2);
    if filled < 2 || heights.len() < 3 || whole.count() * 5 < heights.len() * 4 {
        return vec![cells.into_iter().map(text_of).collect()];
    }
    heights.sort_by(|a, b| a.0.total_cmp(&b.0));
    heights
        .iter()
        .map(|(y, ..)| {
            let level = |text: &&&Text| (text.area.center().y - y).abs() < 0.4 * text.size;
            let of_row = |texts: &Vec<&Text>| {
                text_of(texts.iter().filter(level).copied().collect::<Vec<_>>())
            };
            cells.iter().map(of_row).collect()
        })
        .collect()
}

fn ruled(across: &[Rule], down: &[Rule], texts: &[Text], ink: &[Point]) -> Option<Table> {
    let ends = |rules: &[Rule]| {
        let from = rules.iter().map(|rule| rule.from).fold(f64::MAX, f64::min);
        let to = rules.iter().map(|rule| rule.to).fold(f64::MIN, f64::max);
        [from, to]
    };
    // A table may be open at its sides.
    let mut xs: Vec<f64> = down.iter().map(|rule| rule.at).collect();
    xs.extend(ends(across));
    let mut ys: Vec<f64> = across.iter().map(|rule| rule.at).collect();
    ys.extend(ends(down));
    let (xs, ys) = (distinct(xs), distinct(ys));
    let (width, height) = (xs.len().checked_sub(1)?, ys.len().checked_sub(1)?);
    if width < 2 || height < 1 || width * height > MAX_CELLS {
        return None;
    }
    let covers = |rules: &[Rule], at: f64, middle: f64| {
        let from = rules.partition_point(|rule| rule.at < at - NEAR);
        rules[from..]
            .iter()
            .take_while(|rule| rule.at <= at + NEAR)
            .any(|rule| rule.from <= middle && middle <= rule.to)
    };
    // Squares with no line between them are one cell.
    let mut group: Vec<usize> = (0..width * height).collect();
    for row in 0..height {
        for column in 0..width {
            let at = row * width + column;
            let x = (xs[column] + xs[column + 1]) / 2.0;
            let y = (ys[row] + ys[row + 1]) / 2.0;
            if column + 1 < width && !covers(down, xs[column + 1], y) {
                let (a, b) = (root(&mut group, at), root(&mut group, at + 1));
                group[a.max(b)] = a.min(b);
            }
            if row + 1 < height && !covers(across, ys[row + 1], x) {
                let (a, b) = (root(&mut group, at), root(&mut group, at + width));
                group[a.max(b)] = a.min(b);
            }
        }
    }
    let area = Rect::new(xs[0], ys[0], xs[width], ys[height]);
    let square = |at: usize| {
        let (row, column) = (at / width, at % width);
        Rect::new(xs[column], ys[row], xs[column + 1], ys[row + 1])
    };
    let mut cells: Vec<Option<(Rect, f64)>> = vec![None; width * height];
    for at in 0..width * height {
        let of = root(&mut group, at);
        let (whole, sum) = cells[of].unwrap_or((square(at), 0.0));
        cells[of] = Some((whole.union(square(at)), sum + square(at).area()));
    }
    // The sheet around a title block is not a cell, although its frame touches the block.
    let count = cells.iter().flatten().count();
    let is_cell = |(whole, sum): (Rect, f64)| {
        count < 4 || (sum < 0.4 * area.area() && sum > 0.9 * whole.area())
    };
    let place = |point: Point, group: &mut [usize]| {
        let column = xs.partition_point(|x| *x <= point.x).checked_sub(1)?;
        let row = ys.partition_point(|y| *y <= point.y).checked_sub(1)?;
        if row >= height || column >= width {
            return None;
        }
        let of = root(group, row * width + column);
        cells[of].is_some_and(is_cell).then_some(of)
    };
    let mut inside: Vec<Vec<&Text>> = vec![Vec::new(); width * height];
    for text in texts {
        if let Some(at) = place(text.area.center(), &mut group) {
            inside[at].push(text);
        }
    }
    let mut marks = vec![0; width * height];
    for point in ink {
        if let Some(at) = place(*point, &mut group) {
            marks[at] += 1;
        }
    }
    let filled = (0..width * height).filter(|&at| marks[at] > 0 || !inside[at].is_empty());
    // Without lines between the rows a few cells hold all the texts.
    let count = inside.iter().map(Vec::len).sum::<usize>();
    if filled.count() < 3 && count < 6 {
        return None;
    }
    let (mut rows, mut drawn) = (Vec::new(), Vec::new());
    for row in 0..height {
        let first = rows.len();
        let line: Vec<_> = (0..width)
            .map(|column| std::mem::take(&mut inside[row * width + column]))
            .collect();
        // A sign of a formula beside real text is not a drawn text.
        for (column, texts) in line.iter().enumerate() {
            let at = row * width + column;
            if let (true, true, Some((area, _))) = (texts.is_empty(), marks[at] > 0, cells[at]) {
                drawn.push(Cell {
                    row: first,
                    column,
                    area,
                });
            }
        }
        let is_whole = drawn.last().is_none_or(|cell| cell.row < first);
        if is_whole {
            rows.extend(split_rows(line));
        } else {
            rows.push(line.into_iter().map(text_of).collect());
        }
    }
    let mut columns = xs;
    trimmed(&mut rows, &mut columns, &mut drawn);
    let width = rows.first().map_or(0, Vec::len);
    (width > 1 && rows.len() > 1).then_some(Table {
        area,
        rows,
        columns,
        drawn,
        ruled: true,
    })
}

/// Lines that meet belong to one table.
fn ruled_tables(page: &PageText, texts: &[Text]) -> Vec<Table> {
    if page.rules.len() > MAX_RULES {
        return Vec::new();
    }
    let (across, down) = (joined(&page.rules, false), joined(&page.rules, true));
    let mut group: Vec<usize> = (0..across.len() + down.len()).collect();
    for (i, a) in across.iter().enumerate() {
        for (j, b) in down.iter().enumerate() {
            let meet = b.at > a.from - NEAR
                && b.at < a.to + NEAR
                && a.at > b.from - NEAR
                && a.at < b.to + NEAR;
            if meet {
                let (a, b) = (root(&mut group, i), root(&mut group, across.len() + j));
                group[a] = b;
            }
        }
    }
    let ink: Vec<Point> = page.shapes.iter().map(|area| area.center()).collect();
    let mut tables = Vec::new();
    for of in 0..group.len() {
        if root(&mut group, of) != of {
            continue;
        }
        let mut members = |rules: &[Rule], first: usize| -> Vec<Rule> {
            let is_member = |at: &usize| root(&mut group, first + at) == of;
            let members: Vec<usize> = (0..rules.len()).filter(is_member).collect();
            members.into_iter().map(|at| rules[at]).collect()
        };
        let (across, down) = (members(&across, 0), members(&down, across.len()));
        if across.len() > 1 && !down.is_empty() {
            tables.extend(ruled(&across, &down, texts, &ink));
        }
    }
    tables
}

/// Rows of texts that stand under each other.
fn plain_tables(texts: &[Text], taken: &[Rect]) -> Vec<Table> {
    let mut texts: Vec<&Text> = texts
        .iter()
        .filter(|text| !taken.iter().any(|area| area.contains(text.area.center())))
        .collect();
    texts.sort_by(|a, b| a.area.center().y.total_cmp(&b.area.center().y));
    let level =
        |a: &&Text, b: &&Text| b.area.center().y - a.area.center().y < 0.4 * a.size.min(b.size);
    let rows: Vec<Vec<&Text>> = texts.chunk_by(level).map(<[_]>::to_vec).collect();
    let mut tables = Vec::new();
    let mut from = 0;
    while from < rows.len() {
        let mut to = from;
        while to < rows.len()
            && rows[to].len() > 1
            && (to == from
                || rows[to][0].area.y0 - rows[to - 1][0].area.y1 < 2.5 * rows[to][0].size)
        {
            to += 1;
        }
        let block = &rows[from..to];
        from = to.max(from + 1);
        if block.len() < 3 {
            continue;
        }
        let mut spans: Vec<(f64, f64)> = block
            .iter()
            .flatten()
            .map(|text| (text.area.x0, text.area.x1))
            .collect();
        spans.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut columns: Vec<(f64, f64)> = Vec::new();
        for (x0, x1) in spans {
            match columns.last_mut() {
                Some(last) if x0 < last.1 + 1.0 => last.1 = last.1.max(x1),
                _ => columns.push((x0, x1)),
            }
        }
        let long = block
            .iter()
            .flatten()
            .filter(|t| t.text.chars().count() > 45);
        let count = block.iter().map(Vec::len).sum::<usize>();
        // Two columns of an article are no table.
        if columns.len() < 2
            || long.count() * 3 > count
            || count * 5 < block.len() * columns.len() * 3
        {
            continue;
        }
        let table = block
            .iter()
            .map(|row| {
                let of_column = |(x0, x1): &(f64, f64)| {
                    let inside = |text: &&&Text| (*x0..=*x1).contains(&text.area.center().x);
                    text_of(row.iter().filter(inside).copied().collect())
                };
                columns.iter().map(of_column).collect()
            })
            .collect();
        let area = block.iter().flatten().map(|text| text.area);
        let Some(area) = area.reduce(|a, b| a.union(b)) else {
            continue;
        };
        let mut edges: Vec<f64> = columns.iter().map(|column| column.0).collect();
        edges.push(area.x1);
        tables.push(Table {
            area,
            rows: table,
            columns: edges,
            drawn: Vec::new(),
            ruled: false,
        });
    }
    tables
}

pub(crate) fn pdf_tables(root: &Path, profile: Option<&Path>, args: &Value) -> Value {
    with_status(tables(root, profile, args).unwrap_or_else(|error| json!({"error": error})))
}

fn tables(root: &Path, profile: Option<&Path>, args: &Value) -> Result<Value, String> {
    let raw = args["path"].as_str().ok_or("path is required")?;
    let pdf = open(&load(root, profile, raw)?, raw)?;
    let count = pdf.pages().len();
    let wanted = page_numbers(&args["pages"], count)?.unwrap_or_else(|| (1..=count).collect());
    let (mut found, mut empty, mut scans) = (Vec::new(), Vec::new(), 0);
    for number in wanted {
        let Some(page) = read_page_or_scan(&pdf, number - 1, scans < MAX_SCANS) else {
            empty.push(number);
            continue;
        };
        scans += usize::from(page.picture);
        if page.lines.is_empty() && page.shapes.is_empty() {
            empty.push(number);
        }
        let texts: Vec<Text> = page
            .lines
            .iter()
            .map(|line| Text {
                text: &line.text,
                area: line.bounds(),
                size: line.size,
            })
            .collect();
        let mut tables = ruled_tables(&page, &texts);
        let taken: Vec<Rect> = tables.iter().map(|table| table.area).collect();
        tables.extend(plain_tables(&texts, &taken));
        tables.sort_by(|a, b| a.area.y0.total_cmp(&b.area.y0));
        let place = |area: Rect| {
            [
                round(area.x0 / page.width),
                round(area.y0 / page.height),
                round(area.x1 / page.width),
                round(area.y1 / page.height),
            ]
        };
        for table in tables {
            let drawn: Vec<Value> = table
                .drawn
                .iter()
                .map(
                    |cell| json!({"row": cell.row, "column": cell.column, "box": place(cell.area)}),
                )
                .collect();
            let columns: Vec<f64> = table
                .columns
                .iter()
                .map(|x| round(x / page.width))
                .collect();
            found.push(json!({
                "page": number, "box": place(table.area), "rows": table.rows,
                "columns": columns, "drawn": drawn, "ruled": table.ruled,
            }));
        }
    }
    let mut out = json!({"path": raw, "page_count": count, "tables": found});
    if !empty.is_empty() {
        out["pages_without_text"] = json!(empty);
    }
    Ok(out)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn rule(vertical: bool, at: f64, from: f64, to: f64) -> Rule {
        Rule {
            vertical,
            at,
            from,
            to,
        }
    }

    fn text(text: &str, x: f64, y: f64) -> Text<'_> {
        Text {
            text,
            area: Rect::new(x, y, x + 20.0, y + 10.0),
            size: 10.0,
        }
    }

    fn page(rules: Vec<Rule>, shapes: Vec<Rect>) -> PageText {
        PageText {
            lines: Vec::new(),
            drawn: Vec::new(),
            shapes,
            rules,
            width: 600.0,
            height: 800.0,
            unreadable: 0,
            picture: false,
        }
    }

    #[test]
    fn cells_come_from_the_lines_around_them() {
        // Two columns under a merged heading, inside the frame of a sheet that touches the table.
        let rules = vec![
            rule(false, 10.0, 10.0, 590.0),
            rule(false, 790.0, 10.0, 590.0),
            rule(true, 10.0, 10.0, 790.0),
            rule(true, 590.0, 10.0, 790.0),
            rule(false, 730.0, 400.0, 590.0),
            rule(false, 750.0, 400.0, 590.0),
            rule(false, 770.0, 400.0, 590.0),
            rule(true, 400.0, 730.0, 790.0),
            rule(true, 500.0, 750.0, 790.0),
        ];
        let texts = [
            text("far", 100.0, 100.0),
            text("head", 480.0, 735.0),
            text("a", 410.0, 755.0),
            text("b", 510.0, 755.0),
            text("c", 410.0, 775.0),
        ];
        let drawn = vec![Rect::new(520.0, 776.0, 526.0, 784.0)];
        let tables = ruled_tables(&page(rules, drawn), &texts);
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].rows, [["head", ""], ["a", "b"], ["c", ""]]);
        let cells: Vec<_> = tables[0].drawn.iter().map(|c| (c.row, c.column)).collect();
        assert_eq!(cells, [(2, 1)]);
    }

    #[test]
    fn rows_without_lines_and_tables_without_lines_are_found() {
        let rules = vec![
            rule(false, 100.0, 50.0, 250.0),
            rule(false, 200.0, 50.0, 250.0),
            rule(true, 50.0, 100.0, 200.0),
            rule(true, 150.0, 100.0, 200.0),
            rule(true, 250.0, 100.0, 200.0),
        ];
        let names = ["a", "b", "c", "d"];
        let mut texts = Vec::new();
        for (n, name) in names.iter().enumerate() {
            let y = 110.0 + 20.0 * n as f64;
            texts.push(text(name, 60.0, y));
            texts.push(text("1", 160.0, y));
        }
        let tables = ruled_tables(&page(rules, Vec::new()), &texts);
        assert_eq!(
            tables[0].rows,
            [["a", "1"], ["b", "1"], ["c", "1"], ["d", "1"]]
        );

        let plain = plain_tables(&texts, &[]);
        assert_eq!(plain.len(), 1);
        assert!(!plain[0].ruled);
        assert_eq!(plain[0].rows, tables[0].rows);
        assert!(plain_tables(&texts, &[tables[0].area]).is_empty());
        // One column of lines is a text.
        let lines: Vec<_> = (0..9)
            .map(|n| text("line", 60.0, 20.0 * f64::from(n)))
            .collect();
        assert!(plain_tables(&lines, &[]).is_empty());
    }
}
