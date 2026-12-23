//! Markdown + syntax highlighting renderer shared by both Inline REPL (streaming ANSI)
//! and Fullscreen TUI (`ratatui::text::Line` / `Span`).
//!
//! Design invariant: plain prose without Markdown markers passes through verbatim without
//! injecting stray ANSI sequences inside words (preserving exact text matching in PTY tests).

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const ITALIC: &str = "\x1b[3m";
const UNDERLINE: &str = "\x1b[4m";
const STRIKE: &str = "\x1b[9m";
const FG_CYAN: &str = "\x1b[36m";
const FG_BRIGHT_CYAN: &str = "\x1b[96m";
const FG_BLUE: &str = "\x1b[34m";
const FG_GREEN: &str = "\x1b[32m";
const FG_YELLOW: &str = "\x1b[33m";
const FG_MAGENTA: &str = "\x1b[35m";
const FG_GRAY: &str = "\x1b[90m";
const BG_CODE: &str = "\x1b[48;5;236m";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum InlineKind {
    Plain,
    Bold,
    Italic,
    BoldItalic,
    Strike,
    Code,
    LinkText,
    LinkUrl,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct InlineSegment {
    kind: InlineKind,
    text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SyntaxKind {
    Plain,
    Keyword,
    TypeName,
    StringLit,
    Comment,
    Number,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SyntaxToken {
    kind: SyntaxKind,
    text: String,
}

/// Streaming ANSI Markdown renderer for the Inline REPL.
///
/// Buffers only the current incomplete line when Markdown formatting is enabled, or flushes
/// plain lines immediately so token streaming remains snappy while headings, code blocks,
/// lists, tables, and inline spans render cleanly.
pub struct StreamMarkdown {
    color: bool,
    max_width: Option<usize>,
    in_code_fence: bool,
    code_lang: String,
    pending_line: String,
    /// Buffered contiguous Markdown table lines (header candidate, separator, body rows).
    table_lines: Vec<String>,
    /// Whether `pending_line` might contain Markdown syntax; if false and not in a code block,
    /// we can stream chunks immediately without waiting for `\n`!
    buffered_for_md: bool,
}

impl StreamMarkdown {
    pub fn new(color: bool) -> Self {
        let max_width = if color {
            crossterm::terminal::size()
                .ok()
                .map(|(w, _)| w as usize)
                .filter(|&w| w > 0)
        } else {
            None
        };
        Self::with_max_width(color, max_width)
    }

    pub fn with_max_width(color: bool, max_width: Option<usize>) -> Self {
        Self {
            color,
            max_width,
            in_code_fence: false,
            code_lang: String::new(),
            pending_line: String::new(),
            table_lines: Vec::new(),
            buffered_for_md: false,
        }
    }

    fn flush_table(&mut self, trailing_newline: bool, out: &mut String) {
        if self.table_lines.is_empty() {
            return;
        }
        let lines = std::mem::take(&mut self.table_lines);
        if lines.len() >= 2 && is_table_separator(lines[1].trim()) {
            out.push_str(&render_ansi_table(&lines, self.max_width));
            if trailing_newline {
                out.push('\n');
            }
        } else {
            for (idx, line) in lines.iter().enumerate() {
                out.push_str(&render_ansi_markdown_line(line));
                if trailing_newline || idx + 1 < lines.len() {
                    out.push('\n');
                }
            }
        }
    }

    /// Feed a streamed text delta and return ANSI-formatted output ready to write to stdout.
    pub fn push(&mut self, chunk: &str) -> String {
        if !self.color {
            return chunk.to_owned();
        }
        let mut out = String::new();
        for ch in chunk.chars() {
            if ch == '\n' {
                let line = std::mem::take(&mut self.pending_line);
                let was_md = self.buffered_for_md;
                self.buffered_for_md = false;
                let trimmed = line.trim_start();
                if self.in_code_fence || trimmed.starts_with("```") {
                    self.flush_table(true, &mut out);
                    out.push_str(&self.render_ansi_line(&line));
                    out.push('\n');
                } else if !self.table_lines.is_empty() {
                    let is_cont = if self.table_lines.len() == 1 {
                        is_table_separator(trimmed)
                    } else {
                        is_table_row_line(trimmed)
                    };
                    if is_cont {
                        self.table_lines.push(line);
                    } else {
                        self.flush_table(true, &mut out);
                        if is_table_header_candidate(trimmed) {
                            self.table_lines.push(line);
                        } else if was_md || line_needs_markdown(&line) {
                            out.push_str(&self.render_ansi_line(&line));
                            out.push('\n');
                        } else {
                            out.push_str(&line);
                            out.push('\n');
                        }
                    }
                } else if is_table_header_candidate(trimmed) {
                    self.table_lines.push(line);
                } else if was_md {
                    out.push_str(&self.render_ansi_line(&line));
                    out.push('\n');
                } else {
                    out.push_str(&line);
                    out.push('\n');
                }
            } else {
                self.pending_line.push(ch);
                if !self.buffered_for_md && !self.in_code_fence && self.table_lines.is_empty() {
                    if line_needs_markdown(&self.pending_line) {
                        self.buffered_for_md = true;
                    } else if self.pending_line.len() > 4
                        && !could_become_prefix(&self.pending_line)
                    {
                        // Safe plain prose: flush immediately for instant token streaming!
                        out.push_str(&std::mem::take(&mut self.pending_line));
                    }
                }
            }
        }
        out
    }

    /// Flush any remaining buffered line at the end of an assistant turn.
    pub fn finish(&mut self) -> String {
        if !self.color {
            return String::new();
        }
        let mut out = String::new();
        if !self.pending_line.is_empty() {
            let line = std::mem::take(&mut self.pending_line);
            let trimmed = line.trim_start();
            if !self.in_code_fence && !self.table_lines.is_empty() {
                let is_cont = if self.table_lines.len() == 1 {
                    is_table_separator(trimmed)
                } else {
                    is_table_row_line(trimmed)
                };
                if is_cont {
                    self.table_lines.push(line);
                    self.flush_table(false, &mut out);
                } else {
                    self.flush_table(true, &mut out);
                    if self.buffered_for_md || line_needs_markdown(&line) {
                        out.push_str(&self.render_ansi_line(&line));
                    } else {
                        out.push_str(&line);
                    }
                }
            } else {
                self.flush_table(true, &mut out);
                if self.buffered_for_md || self.in_code_fence || line_needs_markdown(&line) {
                    out.push_str(&self.render_ansi_line(&line));
                } else {
                    out.push_str(&line);
                }
            }
        } else if !self.table_lines.is_empty() {
            self.flush_table(true, &mut out);
        }
        if self.in_code_fence {
            out.push_str(RESET);
            self.in_code_fence = false;
            self.code_lang.clear();
        }
        self.buffered_for_md = false;
        out
    }

    fn render_ansi_line(&mut self, line: &str) -> String {
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if self.in_code_fence {
                self.in_code_fence = false;
                self.code_lang.clear();
                return format!("{FG_GRAY}└────────────────────────────────────────{RESET}");
            } else {
                self.in_code_fence = true;
                self.code_lang = rest.trim().to_ascii_lowercase();
                let label = if self.code_lang.is_empty() {
                    "code".to_owned()
                } else {
                    self.code_lang.clone()
                };
                return format!(
                    "{FG_GRAY}┌─ {FG_CYAN}{label}{FG_GRAY} ─────────────────────────────{RESET}"
                );
            }
        }
        if self.in_code_fence {
            let mut out = format!("{FG_GRAY}│ {RESET}");
            for tok in highlight_code_line(line, &self.code_lang) {
                out.push_str(&format_syntax_ansi(&tok));
            }
            return out;
        }
        render_ansi_markdown_line(line)
    }
}

fn could_become_prefix(s: &str) -> bool {
    let t = s.trim_start();
    t.is_empty()
        || t.starts_with('#')
        || t.starts_with('`')
        || t.starts_with('-')
        || t.starts_with('*')
        || t.starts_with('+')
        || t.starts_with('>')
        || t.starts_with('|')
        || t.chars().all(|c| c.is_ascii_digit() || c == '.')
}

fn line_needs_markdown(line: &str) -> bool {
    let t = line.trim_start();
    t.starts_with('#')
        || t.starts_with("```")
        || t.starts_with("> ")
        || t.starts_with("- ")
        || t.starts_with("* ")
        || t.starts_with("+ ")
        || t.starts_with('|')
        || is_horizontal_rule(t)
        || is_ordered_list_prefix(t).is_some()
        || line.contains("**")
        || line.contains('`')
        || line.contains("~~")
        || (line.contains('[') && line.contains("]("))
        || has_inline_italic(line)
}

fn has_inline_italic(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut stars = 0usize;
    for i in 0..bytes.len() {
        if bytes[i] == b'*' {
            let prev_star = i > 0 && bytes[i - 1] == b'*';
            let next_star = i + 1 < bytes.len() && bytes[i + 1] == b'*';
            if !prev_star && !next_star {
                stars += 1;
            }
        }
    }
    stars >= 2
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let clean: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    clean.len() >= 3
        && (clean.chars().all(|c| c == '-')
            || clean.chars().all(|c| c == '*')
            || clean.chars().all(|c| c == '_'))
}

fn is_ordered_list_prefix(trimmed: &str) -> Option<(&str, &str)> {
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let rest = &trimmed[digits..];
    if let Some(after) = rest.strip_prefix(". ") {
        Some((&trimmed[..digits + 1], after))
    } else if let Some(after) = rest.strip_prefix(") ") {
        Some((&trimmed[..digits + 1], after))
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TableAlign {
    Left,
    Center,
    Right,
}

fn char_display_width(ch: char) -> usize {
    if ch.is_control() {
        return 0;
    }
    let cp = ch as u32;
    if matches!(
        cp,
        0x0300..=0x036F
            | 0x1AB0..=0x1AFF
            | 0x1DC0..=0x1DFF
            | 0x200B..=0x200D
            | 0x20D0..=0x20FF
            | 0xFE00..=0xFE0F
            | 0xFE20..=0xFE2F
            | 0xFEFF
    ) {
        return 0;
    }
    if matches!(
        cp,
        0x1100..=0x115F
            | 0x2E80..=0x303E
            | 0x3041..=0x33FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE10..=0xFE19
            | 0xFE30..=0xFE6F
            | 0xFF01..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD
    ) {
        return 2;
    }
    1
}

fn str_display_width(text: &str) -> usize {
    text.chars().map(char_display_width).sum()
}

fn chars_display_width(chars: &[(char, InlineKind)]) -> usize {
    chars.iter().map(|(ch, _)| char_display_width(*ch)).sum()
}

fn is_table_separator(trimmed: &str) -> bool {
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    if !trimmed
        .chars()
        .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
    {
        return false;
    }
    let cells = split_table_cells(trimmed);
    !cells.is_empty()
        && cells.iter().all(|cell| {
            let core = cell.strip_prefix(':').unwrap_or(cell);
            let core = core.strip_suffix(':').unwrap_or(core);
            !core.is_empty() && core.chars().all(|c| c == '-')
        })
}

fn is_table_header_candidate(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.len() >= 2 && trimmed[1..].contains('|')
}

fn is_table_row_line(trimmed: &str) -> bool {
    !trimmed.is_empty() && !trimmed.starts_with("```") && trimmed.contains('|')
}

fn split_table_cells(trimmed: &str) -> Vec<String> {
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut in_code = false;
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if next == '|' {
                    cur.push('|');
                    chars.next();
                    continue;
                }
            }
            cur.push(ch);
        } else if ch == '`' {
            in_code = !in_code;
            cur.push(ch);
        } else if ch == '|' && !in_code {
            cells.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn parse_table_alignments(sep_trimmed: &str) -> Vec<TableAlign> {
    split_table_cells(sep_trimmed)
        .into_iter()
        .map(|cell| {
            let left = cell.starts_with(':');
            let right = cell.ends_with(':');
            match (left, right) {
                (true, true) => TableAlign::Center,
                (false, true) => TableAlign::Right,
                _ => TableAlign::Left,
            }
        })
        .collect()
}

fn styled_cell_chars(raw: &str) -> Vec<(char, InlineKind)> {
    let mut out = Vec::new();
    for seg in parse_inline_segments(raw) {
        let text = match seg.kind {
            InlineKind::Code => format!(" {} ", seg.text),
            InlineKind::LinkUrl => format!(" ({})", seg.text),
            _ => seg.text,
        };
        for ch in text.chars() {
            out.push((ch, seg.kind));
        }
    }
    out
}

fn trim_trailing_spaces(mut chars: Vec<(char, InlineKind)>) -> Vec<(char, InlineKind)> {
    while chars
        .last()
        .is_some_and(|(ch, kind)| ch.is_whitespace() && !matches!(kind, InlineKind::Code))
    {
        chars.pop();
    }
    chars
}

fn wrap_cell_chars(chars: &[(char, InlineKind)], col_width: usize) -> Vec<Vec<(char, InlineKind)>> {
    let max_w = col_width.max(1);
    if chars.is_empty() {
        return vec![Vec::new()];
    }
    let mut lines: Vec<Vec<(char, InlineKind)>> = Vec::new();
    let mut row: Vec<(char, InlineKind)> = Vec::new();
    let mut row_w = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].0.is_whitespace() && !matches!(chars[i].1, InlineKind::Code) {
            if !row.is_empty() {
                let cw = char_display_width(chars[i].0);
                if row_w + cw <= max_w {
                    row.push(chars[i]);
                    row_w += cw;
                } else {
                    lines.push(trim_trailing_spaces(std::mem::take(&mut row)));
                    row_w = 0;
                }
            }
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len()
            && !(chars[i].0.is_whitespace() && !matches!(chars[i].1, InlineKind::Code))
        {
            i += 1;
        }
        let word = &chars[start..i];
        let word_w = chars_display_width(word);
        if !row.is_empty() && row_w + word_w > max_w {
            lines.push(trim_trailing_spaces(std::mem::take(&mut row)));
            row_w = 0;
        }
        for &item in word {
            let cw = char_display_width(item.0);
            if !row.is_empty() && row_w + cw > max_w {
                lines.push(trim_trailing_spaces(std::mem::take(&mut row)));
                row_w = 0;
            }
            row.push(item);
            row_w += cw;
        }
    }
    if !row.is_empty() {
        lines.push(trim_trailing_spaces(row));
    }
    if lines.is_empty() {
        vec![Vec::new()]
    } else {
        lines
    }
}

fn compute_column_widths(
    natural: &[usize],
    indent_width: usize,
    max_width: Option<usize>,
) -> (Vec<usize>, usize) {
    let ncols = natural.len();
    if ncols == 0 {
        return (Vec::new(), 1);
    }
    let mut widths: Vec<usize> = natural.iter().map(|&w| w.max(1)).collect();
    let Some(max_w) = max_width else {
        return (widths, 1);
    };
    let avail = max_w.saturating_sub(indent_width);
    let padded_overhead = 3 * ncols + 1;
    let total: usize = widths.iter().sum();
    if total + padded_overhead <= avail {
        return (widths, 1);
    }
    let (cell_pad, overhead) = if avail > 4 * ncols {
        (1, padded_overhead)
    } else if avail > 2 * ncols {
        (0, ncols + 1)
    } else {
        return (vec![1; ncols], 0);
    };
    let budget = avail.saturating_sub(overhead);
    let mut cur_sum = total;
    while cur_sum > budget {
        let pick = widths
            .iter()
            .enumerate()
            .filter(|(_, &w)| w > 4)
            .max_by_key(|(_, &w)| w)
            .or_else(|| {
                widths
                    .iter()
                    .enumerate()
                    .filter(|(_, &w)| w > 1)
                    .max_by_key(|(_, &w)| w)
            })
            .map(|(idx, _)| idx);
        let Some(idx) = pick else {
            break;
        };
        widths[idx] -= 1;
        cur_sum -= 1;
    }
    (widths, cell_pad)
}

struct TableLayout {
    indent: String,
    col_widths: Vec<usize>,
    cell_pad: usize,
    aligns: Vec<TableAlign>,
    header: Vec<Vec<(char, InlineKind)>>,
    rows: Vec<Vec<Vec<(char, InlineKind)>>>,
}

fn build_table_layout(lines: &[&str], max_width: Option<usize>) -> Option<TableLayout> {
    if lines.len() < 2 {
        return None;
    }
    let first = lines[0];
    let indent_len = first.len() - first.trim_start().len();
    let indent = first[..indent_len].to_owned();
    let indent_width = str_display_width(&indent);

    let header_raw = split_table_cells(first[indent_len..].trim());
    let mut aligns = parse_table_alignments(lines[1].trim());
    let mut body_raw = Vec::new();
    let mut ncols = header_raw.len().max(aligns.len());
    for line in &lines[2..] {
        let cells = split_table_cells(line.trim());
        ncols = ncols.max(cells.len());
        body_raw.push(cells);
    }
    if ncols == 0 {
        return None;
    }
    aligns.resize(ncols, TableAlign::Left);

    let mut header = Vec::with_capacity(ncols);
    for c in 0..ncols {
        header.push(
            header_raw
                .get(c)
                .map(|s| styled_cell_chars(s))
                .unwrap_or_default(),
        );
    }
    let mut rows = Vec::with_capacity(body_raw.len());
    for raw_row in &body_raw {
        let mut row = Vec::with_capacity(ncols);
        for c in 0..ncols {
            row.push(
                raw_row
                    .get(c)
                    .map(|s| styled_cell_chars(s))
                    .unwrap_or_default(),
            );
        }
        rows.push(row);
    }

    let mut natural = vec![1usize; ncols];
    for (c, cell) in header.iter().enumerate() {
        natural[c] = natural[c].max(chars_display_width(cell));
    }
    for row in &rows {
        for (c, cell) in row.iter().enumerate() {
            natural[c] = natural[c].max(chars_display_width(cell));
        }
    }
    let (col_widths, cell_pad) = compute_column_widths(&natural, indent_width, max_width);
    Some(TableLayout {
        indent,
        col_widths,
        cell_pad,
        aligns,
        header,
        rows,
    })
}

fn table_border_line(
    indent: &str,
    col_widths: &[usize],
    cell_pad: usize,
    left: char,
    mid: char,
    right: char,
) -> String {
    let mut out = String::from(indent);
    out.push(left);
    for (idx, &w) in col_widths.iter().enumerate() {
        if idx > 0 {
            out.push(mid);
        }
        for _ in 0..(w + cell_pad * 2) {
            out.push('─');
        }
    }
    out.push(right);
    out
}

fn cell_alignment_pads(content_w: usize, col_w: usize, align: TableAlign) -> (usize, usize) {
    let rem = col_w.saturating_sub(content_w);
    match align {
        TableAlign::Left => (0, rem),
        TableAlign::Right => (rem, 0),
        TableAlign::Center => {
            let l = rem / 2;
            (l, rem - l)
        }
    }
}

fn group_styled_runs(chars: &[(char, InlineKind)]) -> Vec<(String, InlineKind)> {
    let mut runs: Vec<(String, InlineKind)> = Vec::new();
    for &(ch, kind) in chars {
        if let Some((buf, cur_kind)) = runs.last_mut() {
            if *cur_kind == kind {
                buf.push(ch);
                continue;
            }
        }
        let mut buf = String::new();
        buf.push(ch);
        runs.push((buf, kind));
    }
    runs
}

fn push_ansi_styled_run(out: &mut String, text: &str, kind: InlineKind, force_bold: bool) {
    match kind {
        InlineKind::Plain => {
            if force_bold {
                out.push_str(BOLD);
                out.push_str(text);
                out.push_str(RESET);
            } else {
                out.push_str(text);
            }
        }
        InlineKind::Bold => {
            out.push_str(BOLD);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::Italic => {
            if force_bold {
                out.push_str(BOLD);
            }
            out.push_str(ITALIC);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::BoldItalic => {
            out.push_str(BOLD);
            out.push_str(ITALIC);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::Strike => {
            if force_bold {
                out.push_str(BOLD);
            }
            out.push_str(STRIKE);
            out.push_str(DIM);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::Code => {
            if force_bold {
                out.push_str(BOLD);
            }
            out.push_str(BG_CODE);
            out.push_str(FG_YELLOW);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::LinkText => {
            if force_bold {
                out.push_str(BOLD);
            }
            out.push_str(UNDERLINE);
            out.push_str(FG_CYAN);
            out.push_str(text);
            out.push_str(RESET);
        }
        InlineKind::LinkUrl => {
            if force_bold {
                out.push_str(BOLD);
            }
            out.push_str(DIM);
            out.push_str(text);
            out.push_str(RESET);
        }
    }
}

fn push_ratatui_styled_run(
    out: &mut Vec<Span<'static>>,
    text: String,
    kind: InlineKind,
    base_mod: Modifier,
) {
    let base = Style::default().add_modifier(base_mod);
    let span = match kind {
        InlineKind::Plain => Span::styled(text, base),
        InlineKind::Bold => Span::styled(text, base.add_modifier(Modifier::BOLD)),
        InlineKind::Italic => Span::styled(text, base.add_modifier(Modifier::ITALIC)),
        InlineKind::BoldItalic => {
            Span::styled(text, base.add_modifier(Modifier::BOLD | Modifier::ITALIC))
        }
        InlineKind::Strike => Span::styled(
            text,
            base.fg(Color::DarkGray).add_modifier(Modifier::CROSSED_OUT),
        ),
        InlineKind::Code => Span::styled(
            text,
            Style::default()
                .fg(Color::Yellow)
                .bg(Color::DarkGray)
                .add_modifier(base_mod),
        ),
        InlineKind::LinkText => Span::styled(
            text,
            base.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
        ),
        InlineKind::LinkUrl => Span::styled(
            text,
            Style::default().fg(Color::DarkGray).add_modifier(base_mod),
        ),
    };
    out.push(span);
}

fn render_ansi_table_row(
    layout: &TableLayout,
    row: &[Vec<(char, InlineKind)>],
    force_bold: bool,
    out: &mut Vec<String>,
) {
    let wrapped: Vec<Vec<Vec<(char, InlineKind)>>> = row
        .iter()
        .enumerate()
        .map(|(c, cell)| wrap_cell_chars(cell, layout.col_widths[c]))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let pad_str = " ".repeat(layout.cell_pad);
    for sub in 0..height {
        let mut line = format!("{}{FG_GRAY}│{RESET}", layout.indent);
        for (c, col_lines) in wrapped.iter().enumerate() {
            let empty = Vec::new();
            let segs = col_lines.get(sub).unwrap_or(&empty);
            let content_w = chars_display_width(segs);
            let (left_pad, right_pad) =
                cell_alignment_pads(content_w, layout.col_widths[c], layout.aligns[c]);
            line.push_str(&pad_str);
            for _ in 0..left_pad {
                line.push(' ');
            }
            for (text, kind) in group_styled_runs(segs) {
                push_ansi_styled_run(&mut line, &text, kind, force_bold);
            }
            for _ in 0..right_pad {
                line.push(' ');
            }
            line.push_str(&pad_str);
            line.push_str(&format!("{FG_GRAY}│{RESET}"));
        }
        out.push(line);
    }
}

fn render_ansi_table(lines: &[String], max_width: Option<usize>) -> String {
    let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
    let Some(layout) = build_table_layout(&refs, max_width) else {
        return lines
            .iter()
            .map(|l| render_ansi_markdown_line(l))
            .collect::<Vec<_>>()
            .join("\n");
    };
    let mut out = Vec::with_capacity(layout.rows.len() + 4);
    out.push(format!(
        "{FG_GRAY}{}{RESET}",
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '┌',
            '┬',
            '┐'
        )
    ));
    render_ansi_table_row(&layout, &layout.header, true, &mut out);
    out.push(format!(
        "{FG_GRAY}{}{RESET}",
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '├',
            '┼',
            '┤'
        )
    ));
    for row in &layout.rows {
        render_ansi_table_row(&layout, row, false, &mut out);
    }
    out.push(format!(
        "{FG_GRAY}{}{RESET}",
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '└',
            '┴',
            '┘'
        )
    ));
    out.join("\n")
}

fn render_ratatui_table_row(
    layout: &TableLayout,
    row: &[Vec<(char, InlineKind)>],
    base_mod: Modifier,
    out: &mut Vec<Line<'static>>,
) {
    let wrapped: Vec<Vec<Vec<(char, InlineKind)>>> = row
        .iter()
        .enumerate()
        .map(|(c, cell)| wrap_cell_chars(cell, layout.col_widths[c]))
        .collect();
    let height = wrapped.iter().map(Vec::len).max().unwrap_or(1);
    let pad_str = " ".repeat(layout.cell_pad);
    let border_style = Style::default().fg(Color::DarkGray);
    for sub in 0..height {
        let mut spans = vec![
            Span::raw(layout.indent.clone()),
            Span::styled("│", border_style),
        ];
        for (c, col_lines) in wrapped.iter().enumerate() {
            let empty = Vec::new();
            let segs = col_lines.get(sub).unwrap_or(&empty);
            let content_w = chars_display_width(segs);
            let (left_pad, right_pad) =
                cell_alignment_pads(content_w, layout.col_widths[c], layout.aligns[c]);
            let lead = if left_pad > 0 || layout.cell_pad > 0 {
                " ".repeat(layout.cell_pad + left_pad)
            } else {
                String::new()
            };
            if !lead.is_empty() {
                spans.push(Span::raw(lead));
            }
            for (text, kind) in group_styled_runs(segs) {
                push_ratatui_styled_run(&mut spans, text, kind, base_mod);
            }
            let trail = if right_pad > 0 || layout.cell_pad > 0 {
                format!("{}{}", pad_str, " ".repeat(right_pad))
            } else {
                String::new()
            };
            if !trail.is_empty() {
                spans.push(Span::raw(trail));
            }
            spans.push(Span::styled("│", border_style));
        }
        out.push(Line::from(spans));
    }
}

fn render_ratatui_table(lines: &[&str], max_width: Option<usize>) -> Vec<Line<'static>> {
    let Some(layout) = build_table_layout(lines, max_width) else {
        return lines
            .iter()
            .map(|l| render_ratatui_markdown_line(l))
            .collect();
    };
    let border_style = Style::default().fg(Color::DarkGray);
    let mut out = Vec::with_capacity(layout.rows.len() + 4);
    out.push(Line::from(Span::styled(
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '┌',
            '┬',
            '┐',
        ),
        border_style,
    )));
    render_ratatui_table_row(&layout, &layout.header, Modifier::BOLD, &mut out);
    out.push(Line::from(Span::styled(
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '├',
            '┼',
            '┤',
        ),
        border_style,
    )));
    for row in &layout.rows {
        render_ratatui_table_row(&layout, row, Modifier::empty(), &mut out);
    }
    out.push(Line::from(Span::styled(
        table_border_line(
            &layout.indent,
            &layout.col_widths,
            layout.cell_pad,
            '└',
            '┴',
            '┘',
        ),
        border_style,
    )));
    out
}

fn render_ansi_markdown_line(line: &str) -> String {
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let trimmed = &line[indent_len..];

    if is_horizontal_rule(trimmed) {
        return format!("{FG_GRAY}────────────────────────────────────────{RESET}");
    }
    // Headings
    if let Some(level) = heading_level(trimmed) {
        let text = trimmed[level..].trim_start();
        let style = match level {
            1 => format!("{BOLD}{UNDERLINE}{FG_BRIGHT_CYAN}"),
            2 => format!("{BOLD}{FG_CYAN}"),
            3 => format!("{BOLD}{FG_BLUE}"),
            _ => format!("{BOLD}{FG_MAGENTA}"),
        };
        return format!("{style}{text}{RESET}");
    }
    // Blockquote
    if let Some(rest) = trimmed.strip_prefix("> ") {
        return format!(
            "{indent}{FG_GRAY}│ {ITALIC}{}{RESET}",
            render_inline_ansi(rest)
        );
    }
    // Markdown table
    if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 3 {
        if is_table_separator(trimmed) {
            return format!("{indent}{FG_GRAY}{}{RESET}", trimmed.replace('-', "─"));
        }
        let cells: Vec<&str> = trimmed
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect();
        let mut out = format!("{indent}{FG_GRAY}│{RESET}");
        for cell in cells {
            out.push(' ');
            out.push_str(&render_inline_ansi(cell));
            out.push_str(&format!(" {FG_GRAY}│{RESET}"));
        }
        return out;
    }
    // Unordered list
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        return format!("{indent}{FG_CYAN}•{RESET} {}", render_inline_ansi(rest));
    }
    // Ordered list
    if let Some((num, rest)) = is_ordered_list_prefix(trimmed) {
        return format!("{indent}{FG_CYAN}{num}{RESET} {}", render_inline_ansi(rest));
    }
    render_inline_ansi(line)
}

fn heading_level(trimmed: &str) -> Option<usize> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) && trimmed.as_bytes().get(hashes) == Some(&b' ') {
        Some(hashes)
    } else {
        None
    }
}

fn render_inline_ansi(text: &str) -> String {
    let segments = parse_inline_segments(text);
    if segments.iter().all(|s| s.kind == InlineKind::Plain) {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 16);
    for seg in segments {
        match seg.kind {
            InlineKind::Plain => out.push_str(&seg.text),
            InlineKind::Bold => {
                out.push_str(BOLD);
                out.push_str(&seg.text);
                out.push_str(RESET);
            }
            InlineKind::Italic => {
                out.push_str(ITALIC);
                out.push_str(&seg.text);
                out.push_str(RESET);
            }
            InlineKind::BoldItalic => {
                out.push_str(BOLD);
                out.push_str(ITALIC);
                out.push_str(&seg.text);
                out.push_str(RESET);
            }
            InlineKind::Strike => {
                out.push_str(STRIKE);
                out.push_str(DIM);
                out.push_str(&seg.text);
                out.push_str(RESET);
            }
            InlineKind::Code => {
                out.push_str(BG_CODE);
                out.push_str(FG_YELLOW);
                out.push(' ');
                out.push_str(&seg.text);
                out.push(' ');
                out.push_str(RESET);
            }
            InlineKind::LinkText => {
                out.push_str(UNDERLINE);
                out.push_str(FG_CYAN);
                out.push_str(&seg.text);
                out.push_str(RESET);
            }
            InlineKind::LinkUrl => {
                out.push_str(DIM);
                out.push_str(" (");
                out.push_str(&seg.text);
                out.push(')');
                out.push_str(RESET);
            }
        }
    }
    out
}

/// Render a full Markdown document into `ratatui` styled `Line<'static>`s for the Fullscreen TUI.
#[cfg(test)]
pub fn render_markdown_lines(text: &str, color: bool) -> Vec<Line<'static>> {
    render_markdown_lines_with_width(text, color, None)
}

/// Render a full Markdown document into `ratatui` styled `Line<'static>`s, wrapping and sizing
/// Markdown tables to fit `max_width` terminal columns when provided.
pub fn render_markdown_lines_with_width(
    text: &str,
    color: bool,
    max_width: Option<usize>,
) -> Vec<Line<'static>> {
    if !color {
        return text.lines().map(|l| Line::from(l.to_owned())).collect();
    }
    let raw_lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut in_code = false;
    let mut lang = String::new();
    let mut i = 0usize;
    while i < raw_lines.len() {
        let line = raw_lines[i];
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if in_code {
                in_code = false;
                lang.clear();
                out.push(Line::from(Span::styled(
                    "└────────────────────────────────────────",
                    Style::default().fg(Color::DarkGray),
                )));
            } else {
                in_code = true;
                lang = rest.trim().to_ascii_lowercase();
                let label = if lang.is_empty() {
                    "code".to_owned()
                } else {
                    lang.clone()
                };
                out.push(Line::from(vec![
                    Span::styled("┌─ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        label,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        " ─────────────────────────────",
                        Style::default().fg(Color::DarkGray),
                    ),
                ]));
            }
            i += 1;
            continue;
        }
        if in_code {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(Color::DarkGray))];
            for tok in highlight_code_line(line, &lang) {
                spans.push(syntax_token_to_span(tok));
            }
            out.push(Line::from(spans));
            i += 1;
            continue;
        }
        if i + 1 < raw_lines.len()
            && is_table_row_line(trimmed)
            && is_table_separator(raw_lines[i + 1].trim())
        {
            let mut end = i + 2;
            while end < raw_lines.len() && is_table_row_line(raw_lines[end].trim_start()) {
                end += 1;
            }
            out.extend(render_ratatui_table(&raw_lines[i..end], max_width));
            i = end;
            continue;
        }
        out.push(render_ratatui_markdown_line(line));
        i += 1;
    }
    if text.is_empty() {
        out.push(Line::from(""));
    }
    out
}

fn render_ratatui_markdown_line(line: &str) -> Line<'static> {
    let indent_len = line.len() - line.trim_start().len();
    let indent = line[..indent_len].to_owned();
    let trimmed = &line[indent_len..];

    if is_horizontal_rule(trimmed) {
        return Line::from(Span::styled(
            "────────────────────────────────────────",
            Style::default().fg(Color::DarkGray),
        ));
    }
    if let Some(level) = heading_level(trimmed) {
        let text = trimmed[level..].trim_start().to_owned();
        let style = match level {
            1 => Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            2 => Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            3 => Style::default()
                .fg(Color::LightBlue)
                .add_modifier(Modifier::BOLD),
            _ => Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        };
        return Line::from(Span::styled(text, style));
    }
    if let Some(rest) = trimmed.strip_prefix("> ") {
        let mut spans = vec![
            Span::raw(indent),
            Span::styled("│ ", Style::default().fg(Color::DarkGray)),
        ];
        for seg in parse_inline_segments(rest) {
            spans.push(inline_segment_to_span(seg, Modifier::ITALIC));
        }
        return Line::from(spans);
    }
    if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 3 {
        if is_table_separator(trimmed) {
            return Line::from(Span::styled(
                format!("{indent}{}", trimmed.replace('-', "─")),
                Style::default().fg(Color::DarkGray),
            ));
        }
        let mut spans = vec![
            Span::raw(indent),
            Span::styled("│", Style::default().fg(Color::DarkGray)),
        ];
        for cell in trimmed.trim_matches('|').split('|').map(str::trim) {
            spans.push(Span::raw(" "));
            for seg in parse_inline_segments(cell) {
                spans.push(inline_segment_to_span(seg, Modifier::empty()));
            }
            spans.push(Span::styled(" │", Style::default().fg(Color::DarkGray)));
        }
        return Line::from(spans);
    }
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
    {
        let mut spans = vec![
            Span::raw(indent),
            Span::styled("• ", Style::default().fg(Color::Cyan)),
        ];
        for seg in parse_inline_segments(rest) {
            spans.push(inline_segment_to_span(seg, Modifier::empty()));
        }
        return Line::from(spans);
    }
    if let Some((num, rest)) = is_ordered_list_prefix(trimmed) {
        let mut spans = vec![
            Span::raw(indent),
            Span::styled(format!("{num} "), Style::default().fg(Color::Cyan)),
        ];
        for seg in parse_inline_segments(rest) {
            spans.push(inline_segment_to_span(seg, Modifier::empty()));
        }
        return Line::from(spans);
    }
    let spans: Vec<Span<'static>> = parse_inline_segments(line)
        .into_iter()
        .map(|seg| inline_segment_to_span(seg, Modifier::empty()))
        .collect();
    Line::from(spans)
}

fn inline_segment_to_span(seg: InlineSegment, extra_mod: Modifier) -> Span<'static> {
    let base = Style::default().add_modifier(extra_mod);
    match seg.kind {
        InlineKind::Plain => Span::styled(seg.text, base),
        InlineKind::Bold => Span::styled(seg.text, base.add_modifier(Modifier::BOLD)),
        InlineKind::Italic => Span::styled(seg.text, base.add_modifier(Modifier::ITALIC)),
        InlineKind::BoldItalic => Span::styled(
            seg.text,
            base.add_modifier(Modifier::BOLD | Modifier::ITALIC),
        ),
        InlineKind::Strike => Span::styled(
            seg.text,
            base.fg(Color::DarkGray).add_modifier(Modifier::CROSSED_OUT),
        ),
        InlineKind::Code => Span::styled(
            format!(" {} ", seg.text),
            Style::default().fg(Color::Yellow).bg(Color::DarkGray),
        ),
        InlineKind::LinkText => Span::styled(
            seg.text,
            base.fg(Color::Cyan).add_modifier(Modifier::UNDERLINED),
        ),
        InlineKind::LinkUrl => Span::styled(
            format!(" ({})", seg.text),
            Style::default().fg(Color::DarkGray),
        ),
    }
}

/// Parse inline Markdown spans: `` `code` ``, `***bold italic***`, `**bold**`, `*italic*`,
/// `~~strike~~`, and `[label](url)`.
fn parse_inline_segments(text: &str) -> Vec<InlineSegment> {
    let mut out = Vec::new();
    let mut plain = String::new();
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mut i = 0;

    let flush_plain = |plain: &mut String, out: &mut Vec<InlineSegment>| {
        if !plain.is_empty() {
            out.push(InlineSegment {
                kind: InlineKind::Plain,
                text: std::mem::take(plain),
            });
        }
    };

    while i < n {
        // Inline code: `...`
        if chars[i] == '`' {
            if let Some(end) = ((i + 1)..n).find(|&j| chars[j] == '`') {
                if end > i + 1 {
                    flush_plain(&mut plain, &mut out);
                    let code: String = chars[i + 1..end].iter().collect();
                    out.push(InlineSegment {
                        kind: InlineKind::Code,
                        text: code,
                    });
                    i = end + 1;
                    continue;
                }
            }
        }
        // Bold+Italic: ***...***
        if i + 2 < n && chars[i] == '*' && chars[i + 1] == '*' && chars[i + 2] == '*' {
            if let Some(end) = find_delimiter(&chars, i + 3, "***") {
                if end > i + 3 {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSegment {
                        kind: InlineKind::BoldItalic,
                        text: chars[i + 3..end].iter().collect(),
                    });
                    i = end + 3;
                    continue;
                }
            }
        }
        // Bold: **...**
        if i + 1 < n && chars[i] == '*' && chars[i + 1] == '*' {
            if let Some(end) = find_delimiter(&chars, i + 2, "**") {
                if end > i + 2 {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSegment {
                        kind: InlineKind::Bold,
                        text: chars[i + 2..end].iter().collect(),
                    });
                    i = end + 2;
                    continue;
                }
            }
        }
        // Strikethrough: ~~...~~
        if i + 1 < n && chars[i] == '~' && chars[i + 1] == '~' {
            if let Some(end) = find_delimiter(&chars, i + 2, "~~") {
                if end > i + 2 {
                    flush_plain(&mut plain, &mut out);
                    out.push(InlineSegment {
                        kind: InlineKind::Strike,
                        text: chars[i + 2..end].iter().collect(),
                    });
                    i = end + 2;
                    continue;
                }
            }
        }
        // Italic: *...* (not adjacent to spaces at opening)
        if chars[i] == '*' && i + 1 < n && !chars[i + 1].is_whitespace() && chars[i + 1] != '*' {
            if let Some(end) =
                ((i + 1)..n).find(|&j| chars[j] == '*' && !chars[j - 1].is_whitespace())
            {
                flush_plain(&mut plain, &mut out);
                out.push(InlineSegment {
                    kind: InlineKind::Italic,
                    text: chars[i + 1..end].iter().collect(),
                });
                i = end + 1;
                continue;
            }
        }
        // Link: [label](url)
        if chars[i] == '[' {
            if let Some(close_br) = ((i + 1)..n).find(|&j| chars[j] == ']') {
                if close_br + 1 < n && chars[close_br + 1] == '(' {
                    if let Some(close_par) = ((close_br + 2)..n).find(|&j| chars[j] == ')') {
                        flush_plain(&mut plain, &mut out);
                        out.push(InlineSegment {
                            kind: InlineKind::LinkText,
                            text: chars[i + 1..close_br].iter().collect(),
                        });
                        out.push(InlineSegment {
                            kind: InlineKind::LinkUrl,
                            text: chars[close_br + 2..close_par].iter().collect(),
                        });
                        i = close_par + 1;
                        continue;
                    }
                }
            }
        }
        plain.push(chars[i]);
        i += 1;
    }
    flush_plain(&mut plain, &mut out);
    out
}

fn find_delimiter(chars: &[char], start: usize, delim: &str) -> Option<usize> {
    let pat: Vec<char> = delim.chars().collect();
    let k = pat.len();
    if start + k > chars.len() {
        return None;
    }
    (start..=chars.len() - k).find(|&idx| chars[idx..idx + k] == pat[..])
}

// ── Zero-dep Syntax Highlighting for Fenced Code Blocks ─────────────────────────────

fn language_keywords(lang: &str) -> (&'static [&'static str], &'static str) {
    match lang {
        "rust" | "rs" => (
            &[
                "fn", "let", "mut", "pub", "struct", "enum", "impl", "trait", "for", "while",
                "loop", "if", "else", "match", "return", "use", "mod", "async", "await", "const",
                "static", "type", "where", "crate", "self", "Self", "true", "false", "as", "in",
                "ref", "move", "unsafe",
            ],
            "//",
        ),
        "python" | "py" => (
            &[
                "def", "class", "import", "from", "return", "if", "elif", "else", "for", "while",
                "in", "not", "and", "or", "with", "as", "try", "except", "finally", "raise",
                "yield", "async", "await", "pass", "break", "continue", "lambda", "True", "False",
                "None", "self",
            ],
            "#",
        ),
        "js" | "javascript" | "ts" | "typescript" | "jsx" | "tsx" => (
            &[
                "function",
                "const",
                "let",
                "var",
                "return",
                "if",
                "else",
                "for",
                "while",
                "switch",
                "case",
                "break",
                "continue",
                "import",
                "export",
                "from",
                "default",
                "class",
                "extends",
                "new",
                "async",
                "await",
                "try",
                "catch",
                "finally",
                "throw",
                "type",
                "interface",
                "enum",
                "true",
                "false",
                "null",
                "undefined",
                "this",
            ],
            "//",
        ),
        "bash" | "sh" | "zsh" | "shell" => (
            &[
                "if", "then", "else", "elif", "fi", "for", "in", "do", "done", "while", "case",
                "esac", "function", "export", "local", "return", "exit", "set", "echo", "cd",
            ],
            "#",
        ),
        "json" | "jsonc" => (&["true", "false", "null"], "//"),
        "yaml" | "yml" | "toml" => (&["true", "false", "null", "yes", "no"], "#"),
        "sql" => (
            &[
                "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE",
                "CREATE", "TABLE", "INDEX", "JOIN", "LEFT", "INNER", "ON", "ORDER", "BY", "GROUP",
                "LIMIT", "AND", "OR", "NOT", "NULL", "AS", "select", "from", "where", "insert",
                "update", "delete", "create", "table", "join", "order", "by", "limit",
            ],
            "--",
        ),
        "go" | "golang" => (
            &[
                "func",
                "package",
                "import",
                "var",
                "const",
                "type",
                "struct",
                "interface",
                "if",
                "else",
                "for",
                "range",
                "return",
                "go",
                "defer",
                "select",
                "case",
                "switch",
                "chan",
                "map",
                "true",
                "false",
                "nil",
            ],
            "//",
        ),
        "c" | "cpp" | "c++" | "h" | "hpp" => (
            &[
                "int", "char", "void", "bool", "float", "double", "const", "static", "struct",
                "enum", "class", "public", "private", "return", "if", "else", "for", "while",
                "switch", "case", "break", "continue", "sizeof", "typedef", "auto", "nullptr",
                "true", "false",
            ],
            "//",
        ),
        _ => (&[], "//"),
    }
}

fn highlight_code_line(line: &str, lang: &str) -> Vec<SyntaxToken> {
    let (keywords, comment_prefix) = language_keywords(lang);
    let mut tokens = Vec::new();
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0;

    while i < n {
        // Line comment
        if !comment_prefix.is_empty() && line_starts_with_at(&chars, i, comment_prefix) {
            tokens.push(SyntaxToken {
                kind: SyntaxKind::Comment,
                text: chars[i..].iter().collect(),
            });
            break;
        }
        // Quoted string literal
        if chars[i] == '"' || chars[i] == '\'' {
            let quote = chars[i];
            let start = i;
            i += 1;
            while i < n {
                if chars[i] == '\\' && i + 1 < n {
                    i += 2;
                    continue;
                }
                let ch = chars[i];
                i += 1;
                if ch == quote {
                    break;
                }
            }
            tokens.push(SyntaxToken {
                kind: SyntaxKind::StringLit,
                text: chars[start..i].iter().collect(),
            });
            continue;
        }
        // Number literal
        if chars[i].is_ascii_digit()
            && (i == 0 || !(chars[i - 1].is_ascii_alphanumeric() || chars[i - 1] == '_'))
        {
            let start = i;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '.' || chars[i] == '_')
            {
                i += 1;
            }
            tokens.push(SyntaxToken {
                kind: SyntaxKind::Number,
                text: chars[start..i].iter().collect(),
            });
            continue;
        }
        // Identifier / keyword / PascalCase type
        if chars[i].is_ascii_alphabetic() || chars[i] == '_' {
            let start = i;
            while i < n && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            let kind = if keywords.contains(&word.as_str()) {
                SyntaxKind::Keyword
            } else if word.len() >= 2
                && word.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                && word.chars().any(|c| c.is_ascii_lowercase())
            {
                SyntaxKind::TypeName
            } else {
                SyntaxKind::Plain
            };
            tokens.push(SyntaxToken { kind, text: word });
            continue;
        }
        // Other punctuation/whitespace
        let start = i;
        i += 1;
        while i < n
            && !chars[i].is_ascii_alphanumeric()
            && chars[i] != '_'
            && chars[i] != '"'
            && chars[i] != '\''
            && (comment_prefix.is_empty() || !line_starts_with_at(&chars, i, comment_prefix))
        {
            i += 1;
        }
        tokens.push(SyntaxToken {
            kind: SyntaxKind::Plain,
            text: chars[start..i].iter().collect(),
        });
    }
    tokens
}

fn line_starts_with_at(chars: &[char], idx: usize, prefix: &str) -> bool {
    let pat: Vec<char> = prefix.chars().collect();
    idx + pat.len() <= chars.len() && chars[idx..idx + pat.len()] == pat[..]
}

fn format_syntax_ansi(tok: &SyntaxToken) -> String {
    match tok.kind {
        SyntaxKind::Plain => tok.text.clone(),
        SyntaxKind::Keyword => format!("{BOLD}{FG_MAGENTA}{}{RESET}", tok.text),
        SyntaxKind::TypeName => format!("{FG_CYAN}{}{RESET}", tok.text),
        SyntaxKind::StringLit => format!("{FG_GREEN}{}{RESET}", tok.text),
        SyntaxKind::Comment => format!("{FG_GRAY}{ITALIC}{}{RESET}", tok.text),
        SyntaxKind::Number => format!("{FG_YELLOW}{}{RESET}", tok.text),
    }
}

fn syntax_token_to_span(tok: SyntaxToken) -> Span<'static> {
    match tok.kind {
        SyntaxKind::Plain => Span::raw(tok.text),
        SyntaxKind::Keyword => Span::styled(
            tok.text,
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        SyntaxKind::TypeName => Span::styled(tok.text, Style::default().fg(Color::Cyan)),
        SyntaxKind::StringLit => Span::styled(tok.text, Style::default().fg(Color::Green)),
        SyntaxKind::Comment => Span::styled(
            tok.text,
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::ITALIC),
        ),
        SyntaxKind::Number => Span::styled(tok.text, Style::default().fg(Color::Yellow)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_prose_passes_through_without_ansi_noise() {
        let mut md = StreamMarkdown::new(true);
        let mut out = md.push("Ответ ");
        out.push_str(&md.push("модели"));
        out.push_str(&md.finish());
        assert_eq!(out, "Ответ модели");
        assert!(!out.contains('\x1b'));
    }

    #[test]
    fn streams_headings_bold_inline_code_and_fenced_rust_highlighting() {
        let mut md = StreamMarkdown::new(true);
        let input = "# Title\n\nUse **bold** and `cargo test`.\n```rust\nfn main() { let x = 42; // hi\n}\n```\n";
        let mut out = String::new();
        for chunk in input.as_bytes().chunks(7) {
            out.push_str(&md.push(std::str::from_utf8(chunk).unwrap()));
        }
        out.push_str(&md.finish());
        assert!(out.contains(&format!("{BOLD}{UNDERLINE}{FG_BRIGHT_CYAN}Title{RESET}")));
        assert!(!out.contains("# Title"));
        assert!(out.contains(BOLD));
        assert!(out.contains("cargo test"));
        assert!(out.contains("┌─ "));
        assert!(out.contains("rust"));
        assert!(out.contains(&format!("{BOLD}{FG_MAGENTA}fn{RESET}")));
        assert!(out.contains(&format!("{FG_YELLOW}42{RESET}")));
        assert!(out.contains(&format!("{FG_GRAY}{ITALIC}// hi{RESET}")));
        assert!(out.contains("└──"));
    }

    #[test]
    fn disabled_color_returns_raw_markdown() {
        let mut md = StreamMarkdown::new(false);
        let out = format!("{}{}", md.push("# Hi **x**"), md.finish());
        assert_eq!(out, "# Hi **x**");
    }

    #[test]
    fn ratatui_markdown_renders_headings_lists_tables_and_code() {
        let doc = "## Plan\n- First **item**\n| A | B |\n|---|---|\n| 1 | `x` |\n```python\ndef f(): return \"ok\"\n```";
        let lines = render_markdown_lines(doc, true);
        assert!(lines.len() >= 7);
        let text: String = lines
            .iter()
            .map(|l| {
                l.spans
                    .iter()
                    .map(|s| s.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("Plan"));
        assert!(!text.contains("## Plan"));
        assert!(text.contains("• First item"));
        assert!(text.contains("python"));
        assert!(text.contains("def f(): return \"ok\""));
    }

    fn strip_ansi(input: &str) -> String {
        let mut out = String::new();
        let mut chars = input.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn border_positions(line: &str) -> Vec<usize> {
        let mut pos = Vec::new();
        let mut col = 0usize;
        for ch in line.chars() {
            if matches!(
                ch,
                '┌' | '┬' | '┐' | '├' | '┼' | '┤' | '└' | '┴' | '┘' | '│'
            ) {
                pos.push(col);
            }
            col += char_display_width(ch);
        }
        pos
    }

    #[test]
    fn ratatui_table_aligns_cyrillic_symbols_bold_and_wraps_narrow_viewports() {
        let table = "\
| сценарий | Проектный | Капекс | АУП | Операционный | Σ частей | Итог H02 | Δ |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | :---: |
| факт | 2,138 | 1,721 | 2,827 | 14,502 | 21,188 | **21,185453** | +0,003 |
| план | 1,981 | 1,536 | 2,827 | 14,352 | 20,696 | 20,696118 | −0,0001 |
| факт_пред | 1,509 | 1,269 | 2,621 | 13,371 | 18,769 | 18,769290 | +0,0007 |";

        let wide: Vec<String> = render_markdown_lines_with_width(table, true, Some(120))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(wide.len() == 7, "unexpected row count: {wide:#?}");
        assert!(wide[0].starts_with('┌') && wide[0].ends_with('┐'));
        assert!(wide[2].starts_with('├') && wide[2].ends_with('┤'));
        assert!(wide[6].starts_with('└') && wide[6].ends_with('┘'));
        let expected_borders = border_positions(&wide[0]);
        let expected_w = str_display_width(&wide[0]);
        assert!(expected_w <= 120, "width {expected_w} > 120");
        for line in &wide {
            assert_eq!(str_display_width(line), expected_w, "{wide:#?}");
            assert_eq!(border_positions(line), expected_borders, "{wide:#?}");
        }
        // Right-aligned column pads on the left; left-aligned pads on the right.
        assert!(wide[3].contains("│ факт      │"), "{}", wide[3]);
        assert!(wide[3].contains("│     2,138 │"), "{}", wide[3]);

        // Narrow terminal wraps cells inside borders instead of breaking alignment.
        let narrow: Vec<String> = render_markdown_lines_with_width(table, true, Some(60))
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect();
        assert!(narrow.len() > 7, "expected wrapped rows: {narrow:#?}");
        let narrow_borders = border_positions(&narrow[0]);
        let narrow_w = str_display_width(&narrow[0]);
        assert!(
            narrow_w <= 60,
            "narrow width {narrow_w} > 60:\n{}",
            narrow.join("\n")
        );
        for line in &narrow {
            assert_eq!(str_display_width(line), narrow_w, "{narrow:#?}");
            assert_eq!(border_positions(line), narrow_borders, "{narrow:#?}");
        }
    }

    #[test]
    fn stream_markdown_renders_aligned_tables_across_chunk_boundaries() {
        let input = "\
Intro line.
| сценарий | сейчас | должно стать |
| --- | ---: | ---: |
| факт | 14,155 | **14,111666666667** |
| факт_пред | 13,371471268123 | 13,371463219736 |
After table.";
        let mut md = StreamMarkdown::with_max_width(true, Some(80));
        let mut raw = String::new();
        // Split strictly on char boundaries while simulating small streaming chunks.
        let chars: Vec<char> = input.chars().collect();
        for chunk in chars.chunks(7) {
            let s: String = chunk.iter().collect();
            raw.push_str(&md.push(&s));
        }
        raw.push_str(&md.finish());
        let plain = strip_ansi(&raw);
        let lines: Vec<&str> = plain.lines().collect();
        assert_eq!(lines[0], "Intro line.");
        assert_eq!(*lines.last().unwrap(), "After table.");
        let tbl = &lines[1..lines.len() - 1];
        assert!(tbl[0].starts_with('┌') && tbl[0].ends_with('┐'), "{plain}");
        assert!(tbl[2].starts_with('├') && tbl[2].ends_with('┤'), "{plain}");
        assert!(
            tbl.last().unwrap().starts_with('└') && tbl.last().unwrap().ends_with('┘'),
            "{plain}"
        );
        let expected_borders = border_positions(tbl[0]);
        let expected_w = str_display_width(tbl[0]);
        assert!(expected_w <= 80, "{plain}");
        for line in tbl {
            assert_eq!(str_display_width(line), expected_w, "{plain}");
            assert_eq!(border_positions(line), expected_borders, "{plain}");
        }

        // Table at EOF without trailing newline must not add a stray newline.
        let eof_table = "| A | B |\n| --- | --- |\n| 1 | 2 |";
        let mut md2 = StreamMarkdown::with_max_width(true, Some(40));
        let out2 = strip_ansi(&format!("{}{}", md2.push(eof_table), md2.finish()));
        assert!(!out2.ends_with('\n'), "{out2:?}");
        assert!(out2.contains('└') && out2.contains('┴') && out2.contains('┘'));

        // Standalone pipe line not followed by a separator flushes cleanly before prose.
        let mut md3 = StreamMarkdown::with_max_width(true, Some(40));
        let out3 = strip_ansi(&format!(
            "{}{}",
            md3.push("| not a table |\nPlain text follows."),
            md3.finish()
        ));
        assert!(out3.contains("not a table"), "{out3:?}");
        assert!(out3.contains("Plain text follows."), "{out3:?}");
        assert!(!out3.contains('┌'), "{out3:?}");
    }
}
