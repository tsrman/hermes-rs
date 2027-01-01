use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Wrap};
use ratatui::Frame;

use hermes_runtime::turn::ApprovalAction;

use crate::approval;
use crate::ui::markdown::render_markdown_lines_with_width;
use crate::ui::{
    build_context_bar, format_context_length, format_duration_ms, format_running_elapsed,
    format_tokens_compact, short_model_label, FeedEntry, NoticeKind, ReplState, ToolStatus,
};

use super::{
    ActiveModal, FeedLines, FeedSnapshot, PaletteEntry, TuiApp, WrappedFeedLine, COPY_STATUS_TTL,
    SPINNER_FRAMES,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct EntryFingerprint {
    kind: u8,
    ptr_a: usize,
    len_a: usize,
    ptr_b: usize,
    len_b: usize,
    extra: u64,
    edge_hash: u64,
}

fn str_edge_hash(s: &str) -> u64 {
    let bytes = s.as_bytes();
    let mut h = DefaultHasher::new();
    bytes.len().hash(&mut h);
    if bytes.len() <= 64 {
        bytes.hash(&mut h);
    } else {
        bytes[..32].hash(&mut h);
        bytes[bytes.len() - 32..].hash(&mut h);
    }
    h.finish()
}

fn entry_fingerprint(entry: &FeedEntry) -> EntryFingerprint {
    match entry {
        FeedEntry::User(text) => EntryFingerprint {
            kind: 0,
            ptr_a: text.as_ptr() as usize,
            len_a: text.len(),
            ptr_b: 0,
            len_b: 0,
            extra: 0,
            edge_hash: str_edge_hash(text),
        },
        FeedEntry::Assistant(text) => EntryFingerprint {
            kind: 1,
            ptr_a: text.as_ptr() as usize,
            len_a: text.len(),
            ptr_b: 0,
            len_b: 0,
            extra: 0,
            edge_hash: str_edge_hash(text),
        },
        FeedEntry::Thought { text, open } => EntryFingerprint {
            kind: 4,
            ptr_a: text.as_ptr() as usize,
            len_a: text.len(),
            ptr_b: 0,
            len_b: 0,
            extra: u64::from(*open),
            edge_hash: str_edge_hash(text),
        },
        FeedEntry::Tool {
            name,
            detail,
            status,
            summary,
            elapsed_ms,
        } => {
            let status_bits = match status {
                ToolStatus::Running => 0u64,
                ToolStatus::Succeeded => 1u64,
                ToolStatus::Failed => 2u64,
            };
            let mut h = DefaultHasher::new();
            str_edge_hash(name).hash(&mut h);
            detail.as_deref().map(str_edge_hash).hash(&mut h);
            summary.as_deref().map(str_edge_hash).hash(&mut h);
            EntryFingerprint {
                kind: 2,
                ptr_a: name.as_ptr() as usize,
                len_a: name.len(),
                ptr_b: summary.as_deref().map_or(0, |s| s.as_ptr() as usize),
                len_b: summary.as_deref().map_or(0, str::len),
                extra: (status_bits << 56) | elapsed_ms.unwrap_or(u64::MAX >> 8),
                edge_hash: h.finish(),
            }
        }
        FeedEntry::Notice { kind, text } => {
            let kind_bits = match kind {
                NoticeKind::Info => 0u64,
                NoticeKind::Warn => 1u64,
                NoticeKind::Error => 2u64,
            };
            EntryFingerprint {
                kind: 3,
                ptr_a: text.as_ptr() as usize,
                len_a: text.len(),
                ptr_b: 0,
                len_b: 0,
                extra: kind_bits,
                edge_hash: str_edge_hash(text),
            }
        }
    }
}

struct CachedEntryMeta {
    fingerprint: EntryFingerprint,
    prev_ended_non_empty: bool,
    ends_non_empty: bool,
    line_end: usize,
}

#[derive(Default)]
pub(super) struct FeedRenderCache {
    width: usize,
    color: bool,
    meta: Vec<CachedEntryMeta>,
    static_lines: Arc<Vec<WrappedFeedLine>>,
    #[cfg(test)]
    pub(super) entry_renders: usize,
}

impl FeedRenderCache {
    fn first_dirty_index(&self, entries: &[FeedEntry], width: usize, color: bool) -> Option<usize> {
        if self.width != width || self.color != color {
            return Some(0);
        }
        let common = self.meta.len().min(entries.len());
        for (i, entry) in entries.iter().enumerate().take(common) {
            let expected_prev = i > 0 && self.meta[i - 1].ends_non_empty;
            if self.meta[i].fingerprint != entry_fingerprint(entry)
                || self.meta[i].prev_ended_non_empty != expected_prev
            {
                return Some(i);
            }
        }
        if entries.len() != self.meta.len() {
            return Some(common);
        }
        None
    }

    fn sync_static(
        &mut self,
        entries: &[FeedEntry],
        width: usize,
        color: bool,
        spinner_glyph: &'static str,
        app: &TuiApp,
    ) -> (Arc<Vec<WrappedFeedLine>>, bool) {
        let Some(first_dirty) = self.first_dirty_index(entries, width, color) else {
            let ends_non_empty = self.meta.last().is_some_and(|m| m.ends_non_empty);
            return (Arc::clone(&self.static_lines), ends_non_empty);
        };

        // Release `feed_snapshot`'s shared handle before `Arc::make_mut` so incremental appends
        // mutate the buffer in place with zero full-history clones.
        app.feed_snapshot.borrow_mut().lines.static_lines = Arc::new(Vec::new());

        if self.width != width || self.color != color {
            self.width = width;
            self.color = color;
            self.meta.clear();
            Arc::make_mut(&mut self.static_lines).clear();
        } else {
            let keep = first_dirty.min(entries.len());
            self.meta.truncate(keep);
            let keep_lines = self.meta.last().map_or(0, |m| m.line_end);
            Arc::make_mut(&mut self.static_lines).truncate(keep_lines);
        }

        let static_buf = Arc::make_mut(&mut self.static_lines);
        for entry in &entries[self.meta.len()..] {
            let prev_ended_non_empty = self.meta.last().is_some_and(|m| m.ends_non_empty);
            let mut entry_lines = Vec::new();
            render_feed_entry(
                entry,
                prev_ended_non_empty,
                width,
                color,
                spinner_glyph,
                app,
                &mut entry_lines,
            );
            let ends_non_empty = match entry_lines.last() {
                Some(last) => !last.spans.is_empty(),
                None => prev_ended_non_empty,
            };
            let wrapped = wrap_styled_lines(&entry_lines, width);
            static_buf.extend(wrapped);
            self.meta.push(CachedEntryMeta {
                fingerprint: entry_fingerprint(entry),
                prev_ended_non_empty,
                ends_non_empty,
                line_end: static_buf.len(),
            });
            #[cfg(test)]
            {
                self.entry_renders += 1;
            }
        }

        let ends_non_empty = self.meta.last().is_some_and(|m| m.ends_non_empty);
        (Arc::clone(&self.static_lines), ends_non_empty)
    }
}

// ── Pure Ratatui Frame Renderer (directly unit-testable with TestBackend) ───────────

pub(super) struct ComposerLayout<'a> {
    pub(super) lines: Vec<Line<'a>>,
    pub(super) cursor_row: usize,
    pub(super) cursor_col: usize,
}

/// Deterministically wrap composer input on explicit newlines and `inner_width` columns so
/// box height, rendered rows, vertical scrolling, selection highlights, and visible cursor
/// coordinates always agree. Borrows directly from `input` with zero per-row `String` clones.
pub(super) fn wrap_composer_lines<'a>(
    input: &'a str,
    cursor: usize,
    selection: Option<std::ops::Range<usize>>,
    inner_width: usize,
) -> ComposerLayout<'a> {
    let width = inner_width.max(1);
    let clamped_cursor = cursor.min(input.len());
    let sel_style = Style::default().bg(Color::Blue).fg(Color::White);
    let mut lines: Vec<Line<'a>> = Vec::new();
    let mut row_spans: Vec<Span<'a>> = Vec::new();
    let mut seg_start: Option<usize> = None;
    let mut cur_selected = false;
    let mut col: usize = 0;
    let mut cursor_row: usize = 0;
    let mut cursor_col: usize = 0;
    let mut cursor_found = false;

    let flush_seg = |row_spans: &mut Vec<Span<'a>>,
                     seg_start: &mut Option<usize>,
                     seg_end: usize,
                     cur_selected: bool| {
        if let Some(start) = seg_start.take() {
            if start < seg_end {
                let text = &input[start..seg_end];
                row_spans.push(if cur_selected {
                    Span::styled(text, sel_style)
                } else {
                    Span::raw(text)
                });
            }
        }
    };

    let flush_row = |lines: &mut Vec<Line<'a>>,
                     row_spans: &mut Vec<Span<'a>>,
                     seg_start: &mut Option<usize>,
                     seg_end: usize,
                     cur_selected: bool| {
        flush_seg(row_spans, seg_start, seg_end, cur_selected);
        lines.push(Line::from(std::mem::take(row_spans)));
    };

    for (byte_idx, ch) in input.char_indices() {
        if !cursor_found && byte_idx >= clamped_cursor {
            cursor_row = lines.len();
            cursor_col = col;
            cursor_found = true;
        }
        if ch == '\n' {
            flush_row(
                &mut lines,
                &mut row_spans,
                &mut seg_start,
                byte_idx,
                cur_selected,
            );
            col = 0;
            continue;
        }
        if col >= width {
            flush_row(
                &mut lines,
                &mut row_spans,
                &mut seg_start,
                byte_idx,
                cur_selected,
            );
            col = 0;
            if byte_idx == clamped_cursor {
                cursor_row = lines.len();
                cursor_col = 0;
            }
        }
        let is_sel = selection
            .as_ref()
            .is_some_and(|r| byte_idx >= r.start && byte_idx < r.end);
        if is_sel != cur_selected && seg_start.is_some() {
            flush_seg(&mut row_spans, &mut seg_start, byte_idx, cur_selected);
        }
        if seg_start.is_none() {
            seg_start = Some(byte_idx);
        }
        cur_selected = is_sel;
        col += 1;
    }

    if !cursor_found {
        if col >= width {
            flush_row(
                &mut lines,
                &mut row_spans,
                &mut seg_start,
                input.len(),
                cur_selected,
            );
            col = 0;
        }
        cursor_row = lines.len();
        cursor_col = col;
    }
    flush_row(
        &mut lines,
        &mut row_spans,
        &mut seg_start,
        input.len(),
        cur_selected,
    );

    ComposerLayout {
        lines,
        cursor_row,
        cursor_col,
    }
}

pub fn render_frame(frame: &mut Frame<'_>, app: &TuiApp, state: &ReplState) {
    let area = frame.area();
    let inner_width = area.width.saturating_sub(2).max(1) as usize;
    let max_composer_lines = (area.height / 3).clamp(3, 8);
    let layout = wrap_composer_lines(&app.input, app.cursor, app.input_selection(), inner_width);
    let composer_lines = (layout.lines.len().max(1) as u16).clamp(1, max_composer_lines);
    let composer_height = composer_lines + 2;

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(4),
            Constraint::Length(composer_height),
            Constraint::Length(1),
        ])
        .split(area);

    render_header(frame, chunks[0], state);
    render_feed(frame, chunks[1], app, state);
    render_composer(frame, chunks[2], app, layout);
    render_footer(frame, chunks[3], app);

    // Floating slash-command / `@` context palette above the composer
    if let Some((title, palette)) = app.completion_palette() {
        render_palette(frame, chunks[1], title, &palette, app.palette_index);
    }

    // Centered modal for Approval, Clarify, or SessionPicker
    if let Some(modal) = &app.modal {
        render_modal(frame, area, modal, state.session.as_deref());
    }
}

pub(super) fn context_usage_style(percent: u8) -> Style {
    if percent >= 95 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else if percent > 80 {
        Style::default().fg(Color::LightRed)
    } else if percent >= 50 {
        Style::default().fg(Color::Yellow)
    } else {
        Style::default().fg(Color::Green)
    }
}

pub(super) fn render_header(frame: &mut Frame<'_>, area: Rect, state: &ReplState) {
    let model_raw = state.request.model().unwrap_or("(unset)");
    let model = short_model_label(model_raw);
    let sess = state
        .session
        .as_deref()
        .map(|s| s.chars().take(10).collect::<String>())
        .unwrap_or_else(|| "new".to_owned());
    let yolo = hermes_runtime::approval_policy::installed().is_some_and(|p| p.approves_all());

    let (ctx_len, _is_fallback) = state.request.display_context_length();
    let ctx_used = state.context_tokens.min(ctx_len);
    let pct = ((ctx_used as f64 / ctx_len.max(1) as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as u8;
    let mark = if state.context_estimated && ctx_used > 0 {
        "~"
    } else {
        ""
    };
    let ctx_style = context_usage_style(pct);
    let pct_label = format!("{mark}{pct}%");
    let wide = area.width >= 76;
    let narrow = area.width < 52;
    let sep = if wide { " │ " } else { " · " };

    let mut spans = vec![
        Span::styled(
            " HERMES ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled("☤ ", Style::default().fg(Color::Cyan)),
        Span::styled(
            model,
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    if wide {
        let ctx_detail = format!(
            "{mark}{}/{}",
            format_tokens_compact(ctx_used),
            format_context_length(ctx_len)
        );
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(ctx_detail, Style::default().fg(Color::Gray)));
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(build_context_bar(pct, 10), ctx_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(pct_label, ctx_style));
    } else if !narrow {
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(build_context_bar(pct, 10), ctx_style));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(pct_label, ctx_style));
    } else {
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(pct_label, ctx_style));
    }

    if state.compressions > 0 && !narrow {
        let comp_style = if state.compressions >= 10 {
            Style::default().fg(Color::LightRed)
        } else if state.compressions >= 5 {
            Style::default().fg(Color::Yellow)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            format!("🗜 {}", state.compressions),
            comp_style,
        ));
    }

    if wide {
        if let Some((badge, remaining)) = state.prompt_cache_badge() {
            let cache_style = if remaining == 0 {
                Style::default().fg(Color::DarkGray)
            } else if remaining < 60 {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Green)
            };
            spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
            spans.push(Span::styled(badge, cache_style));
        }
    }

    if yolo {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            " YOLO ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if wide {
        spans.push(Span::styled(sep, Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            &state.profile_label,
            Style::default().fg(Color::Cyan),
        ));
        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            format!("sess:{sess}"),
            Style::default().fg(Color::DarkGray),
        ));
    }

    let header = Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Black));
    frame.render_widget(header, area);
}

fn render_feed_entry(
    entry: &FeedEntry,
    prev_ended_non_empty: bool,
    width: usize,
    color: bool,
    spinner_glyph: &'static str,
    app: &TuiApp,
    lines: &mut Vec<Line<'static>>,
) {
    match entry {
        FeedEntry::User(text) => {
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(Color::Cyan)),
                Span::styled(
                    "You",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]));
            for l in text.lines() {
                lines.push(Line::from(vec![
                    Span::styled("│ ", Style::default().fg(Color::Cyan)),
                    Span::raw(l.to_owned()),
                ]));
            }
            lines.push(Line::from(""));
        }
        FeedEntry::Assistant(text) => {
            if prev_ended_non_empty {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(Span::styled(
                "Hermes",
                Style::default()
                    .fg(Color::LightMagenta)
                    .add_modifier(Modifier::BOLD),
            )));
            let cleaned = text.trim_start_matches(['\r', '\n']);
            lines.extend(render_markdown_lines_with_width(
                cleaned,
                color,
                Some(width),
            ));
            lines.push(Line::from(""));
        }
        FeedEntry::Thought { text, open } => {
            let thought = open.then(|| crate::ui::thought_lines(text));
            for line in thought.into_iter().flatten() {
                lines.push(Line::from(vec![
                    Span::styled("  ┆ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        line,
                        Style::default()
                            .fg(Color::DarkGray)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
        }
        FeedEntry::Tool {
            name,
            detail,
            status,
            summary,
            elapsed_ms,
        } => {
            let (icon, icon_color) = match status {
                ToolStatus::Running => (spinner_glyph, Color::Cyan),
                ToolStatus::Succeeded => ("✓", Color::Green),
                ToolStatus::Failed => ("✗", Color::Red),
            };
            let clean_detail = detail
                .as_deref()
                .map(approval::sanitize_terminal_text)
                .filter(|s| !s.is_empty());
            let clean_summary = summary
                .as_deref()
                .map(approval::sanitize_terminal_text)
                .filter(|s| !s.is_empty());
            // Split `exit <code> · <err>` so the header stays compact and any error message
            // sits cleanly on a secondary indented line underneath the card.
            let (inline_status, sub_note) = match (status, clean_summary) {
                (ToolStatus::Running, _) => (Some("running…".to_owned()), None),
                (ToolStatus::Failed, Some(s)) => {
                    if let Some((head, tail)) = s.split_once(" · ") {
                        (Some(head.to_owned()), Some(tail.to_owned()))
                    } else if s.starts_with("exit ") {
                        (Some(s), None)
                    } else {
                        (Some("failed".to_owned()), Some(s))
                    }
                }
                (ToolStatus::Failed, None) => (Some("failed".to_owned()), None),
                (ToolStatus::Succeeded, Some(s)) => (Some(s), None),
                (ToolStatus::Succeeded, None) => (None, None),
            };
            let dur = match status {
                ToolStatus::Running => app
                    .active_tools
                    .get(name)
                    .map(|started| format_running_elapsed(started.elapsed())),
                _ => elapsed_ms.map(format_duration_ms),
            };
            let meta = match (inline_status, dur) {
                (Some(st), Some(d)) => format!("{st} · {d}"),
                (Some(st), None) => st,
                (None, Some(d)) => d,
                (None, None) => "ok".to_owned(),
            };
            let mut card_spans = vec![
                Span::styled("  │ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    icon,
                    Style::default().fg(icon_color).add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(
                    name.clone(),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                ),
            ];
            if let Some(d) = clean_detail {
                card_spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
                card_spans.push(Span::styled(d, Style::default().fg(Color::Gray)));
            }
            card_spans.push(Span::styled(
                format!(" ({meta})"),
                Style::default().fg(if matches!(status, ToolStatus::Failed) {
                    Color::LightRed
                } else {
                    Color::DarkGray
                }),
            ));
            lines.push(Line::from(card_spans));
            if let Some(note) = sub_note {
                lines.push(Line::from(vec![
                    Span::styled("  │   ↳ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(note, Style::default().fg(Color::Red)),
                ]));
            }
            if matches!(status, ToolStatus::Running) {
                if let Some((buf_lines, partial)) = app.active_tool_output.get(name) {
                    for preview_line in crate::ui::preview_tail_lines(buf_lines, partial, 3) {
                        lines.push(Line::from(vec![
                            Span::styled("  │   ┆ ", Style::default().fg(Color::DarkGray)),
                            Span::styled(preview_line, Style::default().fg(Color::Gray)),
                        ]));
                    }
                }
            }
        }
        FeedEntry::Notice { kind, text } => {
            let (prefix, style) = match kind {
                NoticeKind::Info => ("· ", Style::default().fg(Color::DarkGray)),
                NoticeKind::Warn => ("⚠ ", Style::default().fg(Color::Yellow)),
                NoticeKind::Error => ("✗ ", Style::default().fg(Color::Red)),
            };
            for (i, l) in text.lines().enumerate() {
                lines.push(Line::from(Span::styled(
                    format!("{}{l}", if i == 0 { prefix } else { "  " }),
                    style,
                )));
            }
        }
    }
}

pub(super) fn render_feed(frame: &mut Frame<'_>, area: Rect, app: &TuiApp, state: &ReplState) {
    let inner = Rect {
        x: area.x.saturating_add(1),
        y: area.y.saturating_add(1),
        width: area.width.saturating_sub(2),
        height: area.height.saturating_sub(2),
    };
    let inner_height = inner.height as usize;
    let inner_width = inner.width.max(1) as usize;
    let spinner_glyph = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];

    // All completed entries before the first live Running tool card are incrementally cached per
    // entry so typing in the composer (and streaming ticks) never re-parses or re-wraps past turns.
    // When idle with no active tools, the entire feed stays cached even if a stale Running card
    // somehow remained in history.
    let stable_prefix_len = if app.is_busy() || !app.active_tools.is_empty() {
        state
            .feed_entries
            .iter()
            .position(|e| {
                matches!(
                    e,
                    FeedEntry::Tool {
                        status: ToolStatus::Running,
                        ..
                    }
                )
            })
            .unwrap_or(state.feed_entries.len())
    } else {
        state.feed_entries.len()
    };

    let (static_lines, mut prev_ended_non_empty) = app.feed_cache.borrow_mut().sync_static(
        &state.feed_entries[..stable_prefix_len],
        inner_width,
        state.color,
        spinner_glyph,
        app,
    );

    let has_dynamic_entries = stable_prefix_len < state.feed_entries.len();
    let has_streaming = !app.streaming_assistant.is_empty();
    let has_thinking = app.is_busy() && app.active_tools.is_empty();

    let tail_lines = if has_dynamic_entries || has_streaming || has_thinking {
        let mut dynamic_lines: Vec<Line<'static>> = Vec::new();
        for entry in &state.feed_entries[stable_prefix_len..] {
            render_feed_entry(
                entry,
                prev_ended_non_empty,
                inner_width,
                state.color,
                spinner_glyph,
                app,
                &mut dynamic_lines,
            );
            if let Some(last) = dynamic_lines.last() {
                prev_ended_non_empty = !last.spans.is_empty();
            }
        }

        let (inline_think_lines, visible_stream) = if has_streaming {
            crate::ui::split_streaming_think(&app.streaming_assistant, 3)
        } else {
            (Vec::new(), "")
        };
        let reasoning_preview = if !inline_think_lines.is_empty() {
            inline_think_lines
        } else {
            crate::ui::preview_tail_lines(
                &app.streaming_reasoning_lines,
                &app.streaming_reasoning_partial,
                3,
            )
        };

        let preparing_label = app.preparing_tool.as_ref().map(|(name, bytes)| {
            if *bytes >= 1024 * 1024 {
                format!(
                    "Preparing {name}… ({:.1} MB)",
                    *bytes as f64 / (1024.0 * 1024.0)
                )
            } else if *bytes >= 1024 {
                format!("Preparing {name}… ({:.1} KB)", *bytes as f64 / 1024.0)
            } else if *bytes > 0 {
                format!("Preparing {name}… ({bytes} B)")
            } else {
                format!("Preparing {name}…")
            }
        });

        if !visible_stream.is_empty() {
            if prev_ended_non_empty {
                dynamic_lines.push(Line::from(""));
            }
            dynamic_lines.push(Line::from(vec![
                Span::styled(
                    "Hermes ",
                    Style::default()
                        .fg(Color::LightMagenta)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(spinner_glyph, Style::default().fg(Color::Cyan)),
            ]));
            let cleaned = visible_stream.trim_start_matches(['\r', '\n']);
            dynamic_lines.extend(render_markdown_lines_with_width(
                cleaned,
                state.color,
                Some(inner_width),
            ));
            if let Some(prep) = preparing_label {
                dynamic_lines.push(Line::from(vec![
                    Span::styled(spinner_glyph, Style::default().fg(Color::Cyan)),
                    Span::styled(format!(" {prep}"), Style::default().fg(Color::DarkGray)),
                ]));
            }
        } else if has_thinking {
            if prev_ended_non_empty {
                dynamic_lines.push(Line::from(""));
            }
            let busy_label = app
                .background_status
                .as_deref()
                .or(preparing_label.as_deref())
                .unwrap_or("Thinking…");
            dynamic_lines.push(Line::from(vec![
                Span::styled(spinner_glyph, Style::default().fg(Color::Cyan)),
                Span::styled(
                    format!(" {busy_label}"),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
            for thought_line in reasoning_preview {
                dynamic_lines.push(Line::from(vec![
                    Span::styled("  ┆ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        thought_line,
                        Style::default()
                            .fg(Color::Gray)
                            .add_modifier(Modifier::ITALIC),
                    ),
                ]));
            }
        }

        wrap_styled_lines(&dynamic_lines, inner_width)
    } else {
        Vec::new()
    };

    let wrapped = FeedLines {
        static_lines,
        tail_lines,
    };
    let total_visual_lines = wrapped.len();
    let max_scroll = total_visual_lines.saturating_sub(inner_height);
    app.last_max_scroll.set(max_scroll);
    let clamped_from_bottom = app.scroll_from_bottom.min(max_scroll);
    let scroll_y = max_scroll.saturating_sub(clamped_from_bottom);

    let title = if clamped_from_bottom > 0 {
        " Conversation [scrolled · Wheel/PgDn or Ctrl+End ↓] "
    } else {
        " Conversation "
    };

    let visible_end = (scroll_y + inner_height).min(total_visual_lines);
    let visible_lines: Vec<Line<'_>> = (scroll_y..visible_end)
        .filter_map(|idx| {
            wrapped.get(idx).map(|row| {
                let spans: Vec<Span<'_>> = row
                    .line
                    .spans
                    .iter()
                    .map(|s| Span::styled(s.content.as_ref(), s.style))
                    .collect();
                Line::from(spans)
            })
        })
        .collect();

    let feed = Paragraph::new(visible_lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(title, Style::default().fg(Color::Cyan))),
    );
    frame.render_widget(feed, area);

    if let Some(sel) = app.selection {
        if !(sel.dragging && sel.anchor == sel.focus) && inner.width > 0 && inner.height > 0 {
            let (start, end) = sel.ordered();
            let buf = frame.buffer_mut();
            let sel_style = if state.color {
                Style::default().bg(Color::Blue).fg(Color::White)
            } else {
                Style::default().add_modifier(Modifier::REVERSED)
            };
            for vis_row in 0..inner.height as usize {
                let abs_line = scroll_y + vis_row;
                if abs_line < start.line || abs_line > end.line || abs_line >= total_visual_lines {
                    continue;
                }
                let line_len = wrapped[abs_line].plain.chars().count();
                let max_col = (inner.width as usize).saturating_sub(1);
                let c_start = if abs_line == start.line {
                    start.col.min(max_col)
                } else {
                    0
                };
                let c_end = if abs_line == end.line {
                    end.col.min(max_col)
                } else {
                    line_len.max(1).saturating_sub(1).min(max_col)
                };
                if c_start > c_end {
                    continue;
                }
                let y = inner.y + vis_row as u16;
                for c in c_start..=c_end {
                    let x = inner.x + c as u16;
                    if let Some(cell) = buf.cell_mut((x, y)) {
                        cell.set_style(sel_style);
                    }
                }
            }
        }
    }

    *app.feed_snapshot.borrow_mut() = FeedSnapshot {
        inner_area: inner,
        scroll_y,
        lines: wrapped,
    };
}

fn build_wrapped_row(chars: &[(char, Style)], soft_wrapped: bool) -> WrappedFeedLine {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::with_capacity(chars.len());
    let mut cur_style: Option<Style> = None;
    let mut buf = String::new();
    for &(ch, style) in chars {
        plain.push(ch);
        if cur_style == Some(style) {
            buf.push(ch);
        } else {
            if !buf.is_empty() {
                spans.push(Span::styled(
                    std::mem::take(&mut buf),
                    cur_style.unwrap_or_default(),
                ));
            }
            cur_style = Some(style);
            buf.push(ch);
        }
    }
    if !buf.is_empty() {
        spans.push(Span::styled(buf, cur_style.unwrap_or_default()));
    }
    WrappedFeedLine {
        line: Line::from(spans),
        plain,
        soft_wrapped,
    }
}

pub(super) fn wrap_styled_lines(lines: &[Line<'static>], width: usize) -> Vec<WrappedFeedLine> {
    let max_w = width.max(1);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        let mut flat: Vec<(char, Style)> = Vec::new();
        for span in &line.spans {
            let style = span.style;
            for ch in span.content.chars() {
                flat.push((ch, style));
            }
        }
        if flat.is_empty() {
            out.push(WrappedFeedLine {
                line: Line::from(""),
                plain: String::new(),
                soft_wrapped: false,
            });
            continue;
        }
        let mut row: Vec<(char, Style)> = Vec::new();
        let mut soft = false;
        let mut i = 0usize;
        while i < flat.len() {
            if flat[i].0.is_whitespace() {
                let item = flat[i];
                i += 1;
                if row.len() >= max_w {
                    out.push(build_wrapped_row(&row, soft));
                    row.clear();
                    soft = true;
                }
                row.push(item);
            } else {
                let start = i;
                while i < flat.len() && !flat[i].0.is_whitespace() {
                    i += 1;
                }
                let word = &flat[start..i];
                if !row.is_empty() && row.len() + word.len() > max_w {
                    out.push(build_wrapped_row(&row, soft));
                    row.clear();
                    soft = true;
                }
                for &item in word {
                    if row.len() >= max_w {
                        out.push(build_wrapped_row(&row, soft));
                        row.clear();
                        soft = true;
                    }
                    row.push(item);
                }
            }
        }
        if !row.is_empty() {
            out.push(build_wrapped_row(&row, soft));
        }
    }
    out
}

pub(super) fn render_composer<'a>(
    frame: &mut Frame<'_>,
    area: Rect,
    app: &TuiApp,
    layout: ComposerLayout<'a>,
) {
    let title = if let Some(started) = app.turn_started {
        let glyph = SPINNER_FRAMES[app.spinner_tick % SPINNER_FRAMES.len()];
        let secs = started.elapsed().as_secs_f64();
        Span::styled(
            match app.user_queue.lock().map_or(0, |queue| queue.len()) {
                0 => format!(" {glyph} Running ({secs:.1}s) · Ctrl-C to stop "),
                waiting => format!(
                    " {glyph} Running ({secs:.1}s) · Ctrl-C to stop · {waiting} waiting for the next step "
                ),
            },
            Style::default().fg(Color::Yellow),
        )
    } else if !app.pending_images.is_empty() {
        let total_bytes: usize = app.pending_images.iter().map(|i| i.size_bytes).sum();
        let size = crate::ui::pasted_media::format_human_size(total_bytes);
        let label = if app.pending_images.len() == 1 {
            format!(
                " › Message · 📎 {} ({size}) · /detach ",
                app.pending_images[0].display_name
            )
        } else {
            format!(
                " › Message · 📎 {} images ({size}) · /detach ",
                app.pending_images.len()
            )
        };
        Span::styled(label, Style::default().fg(Color::Green))
    } else {
        Span::styled(
            " › Message (/ for commands) ",
            Style::default().fg(Color::Cyan),
        )
    };

    let title = if app.in_background == 0 {
        Line::from(title)
    } else {
        Line::from(vec![
            title,
            Span::styled(
                format!("· {} in background ", app.in_background),
                Style::default().fg(Color::Magenta),
            ),
        ])
    };

    let border_color = if app.is_busy() {
        Color::Yellow
    } else {
        Color::Cyan
    };

    let visible_rows = area.height.saturating_sub(2).max(1) as usize;
    let total_rows = layout.lines.len().max(1);
    let scroll_y = if layout.cursor_row >= visible_rows {
        (layout.cursor_row + 1 - visible_rows).min(total_rows.saturating_sub(visible_rows))
    } else {
        0
    };

    let composer = if app.input.is_empty() && app.takes_input() {
        let hint = if app.is_busy() {
            "Write to the model while it works…"
        } else if app.pending_images.is_empty() {
            "Type a request or /help…"
        } else {
            "Add a message for attached image(s), or Enter to send…"
        };
        Paragraph::new(Line::from(Span::styled(
            hint,
            Style::default().fg(Color::DarkGray),
        )))
    } else {
        let visible_lines: Vec<Line<'a>> = layout
            .lines
            .into_iter()
            .skip(scroll_y)
            .take(visible_rows)
            .collect();
        Paragraph::new(visible_lines)
    }
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
            .title(title),
    );
    frame.render_widget(composer, area);

    // Position visible terminal cursor inside the composer when it takes input and no modal is active.
    if app.takes_input() && app.modal.is_none() {
        let max_col = area.width.saturating_sub(3);
        let max_row = area.height.saturating_sub(3);
        let cx = area.x + 1 + (layout.cursor_col as u16).min(max_col);
        let cy = area.y + 1 + (layout.cursor_row.saturating_sub(scroll_y) as u16).min(max_row);
        frame.set_cursor_position((cx, cy));
    }
}

pub(super) fn render_footer(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    if let Some((when, is_err, msg)) = &app.copy_status {
        if when.elapsed() < COPY_STATUS_TTL {
            let style = if *is_err {
                Style::default().fg(Color::Yellow)
            } else {
                Style::default().fg(Color::Green)
            };
            let footer = Paragraph::new(Span::styled(format!(" {msg}"), style));
            frame.render_widget(footer, area);
            return;
        }
    }
    let text = match &app.modal {
        Some(ActiveModal::SessionPicker { .. }) => {
            " ↑/↓ select session · Enter resume · Esc cancel"
        }
        Some(ActiveModal::PromptRewind { .. }) => {
            " ↑/↓ select prompt · Enter load into composer · Esc cancel"
        }
        Some(_) => " Modal active · follow on-screen keys · Ctrl-C cancel turn",
        None if app.selection.is_some() => {
            " Selection active (copied) · Ctrl-C / Right-click copy · Esc or click clears"
        }
        None if !app.mouse_capture => {
            " Native terminal mouse active · PgUp/PgDn scroll · Alt+M restore wheel · /copy"
        }
        None if app.is_busy() => " Enter send to the running turn · Ctrl-C stop turn · Drag select & copy · PgUp/PgDn scroll",
        None => {
            " Enter send · Shift+Enter newline · Drag copy · /copy · Wheel/PgUp scroll · Alt+M mouse · Ctrl-D quit"
        }
    };
    let footer = Paragraph::new(Span::styled(text, Style::default().fg(Color::DarkGray)));
    frame.render_widget(footer, area);
}

pub(super) fn render_palette(
    frame: &mut Frame<'_>,
    feed_area: Rect,
    title: &str,
    palette: &[PaletteEntry],
    selected: usize,
) {
    if palette.is_empty() {
        return;
    }
    let visible_len = palette.len().min(8);
    let sel = selected.min(palette.len() - 1);
    let start = sel.saturating_add(1).saturating_sub(visible_len);
    let end = (start + visible_len).min(palette.len());
    let height = visible_len as u16 + 2;
    let width = feed_area.width.min(68);
    let rect = Rect {
        x: feed_area.x + 1,
        y: feed_area.y + feed_area.height.saturating_sub(height),
        width,
        height,
    };
    frame.render_widget(Clear, rect);
    let lines: Vec<Line<'static>> = palette[start..end]
        .iter()
        .enumerate()
        .map(|(offset, cmd)| {
            let is_sel = start + offset == sel;
            let style = if is_sel {
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Cyan)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            Line::from(Span::styled(
                format!(" {:<22} {}", cmd.usage, cmd.description),
                style,
            ))
        })
        .collect();
    let header_title = if palette.len() > visible_len {
        format!("{} ({}/{}) ", title.trim_end(), sel + 1, palette.len())
    } else {
        title.to_owned()
    };
    let popup = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan))
            .title(Span::styled(header_title, Style::default().fg(Color::Cyan))),
    );
    frame.render_widget(popup, rect);
}

pub(super) fn render_modal(
    frame: &mut Frame<'_>,
    area: Rect,
    modal: &ActiveModal,
    active_session: Option<&str>,
) {
    let rect = centered_rect(82, 72, area);
    frame.render_widget(Clear, rect);

    match modal {
        ActiveModal::Approval {
            request,
            reason,
            scroll,
            ..
        } => {
            let action = match request.action {
                ApprovalAction::CreateFile => "Create file",
                ApprovalAction::ReplaceFile => "Replace file",
                ApprovalAction::RunCommand => "Run command",
                ApprovalAction::RunCode => "Run Python code",
                ApprovalAction::ManageSkills => "Change skills",
                ApprovalAction::McpCall => "Run MCP tool",
                ApprovalAction::Clarify => "Clarify",
            };
            let is_command = matches!(request.action, ApprovalAction::RunCommand);
            let keys_hint = if is_command {
                "[y] Approve once   [s] Session   [a] Always (allowlist)   [n / Esc] Deny"
            } else {
                "[y] Approve once   [s] Session   [a] Always (config.yaml)   [n / Esc] Deny"
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::Yellow))
                .title(Span::styled(
                    " Approval Required (↑/↓ scroll) ",
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(rect);
            frame.render_widget(block, rect);

            let mut header_lines = vec![
                Line::from(vec![
                    Span::styled("Action: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        action,
                        Style::default()
                            .fg(Color::Yellow)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]),
                Line::from(vec![
                    Span::styled("Target: ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        approval::sanitize_terminal_text(&request.target),
                        Style::default().fg(Color::Cyan),
                    ),
                ]),
            ];
            if let Some(why) = reason {
                header_lines.push(Line::from(vec![
                    Span::styled("Flagged: ", Style::default().fg(Color::Red)),
                    Span::styled(
                        approval::sanitize_terminal_text(why),
                        Style::default().fg(Color::Yellow),
                    ),
                ]));
            }
            header_lines.push(Line::from(Span::styled(
                keys_hint,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )));
            header_lines.push(Line::from(Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(Color::DarkGray),
            )));
            let header_height = (header_lines.len() as u16).min(inner.height);
            let sections = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Length(header_height), Constraint::Min(0)])
                .split(inner);

            let header = Paragraph::new(header_lines).wrap(Wrap { trim: false });
            frame.render_widget(header, sections[0]);

            let preview = approval::sanitize_terminal_text(&request.content);
            let preview_lines: Vec<Line<'static>> = preview
                .lines()
                .take(200)
                .map(|l| {
                    Line::from(Span::styled(
                        format!("  {l}"),
                        Style::default().fg(Color::White),
                    ))
                })
                .collect();
            let body = Paragraph::new(preview_lines)
                .wrap(Wrap { trim: false })
                .scroll((*scroll, 0));
            frame.render_widget(body, sections[1]);
        }
        ActiveModal::Clarify {
            questions,
            current,
            cursor,
            selected,
            custom,
            ..
        } => {
            let q = &questions[*current];
            let mut lines = vec![
                Line::from(Span::styled(
                    format!("Question {} of {}", current + 1, questions.len()),
                    Style::default().fg(Color::DarkGray),
                )),
                Line::from(""),
                Line::from(Span::styled(
                    q.prompt.clone(),
                    Style::default()
                        .fg(Color::White)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
            ];
            for (idx, choice) in q.choices.iter().enumerate() {
                let is_cur = idx == *cursor;
                let mark = if q.multi_select {
                    if selected.contains(&idx) {
                        "[x]"
                    } else {
                        "[ ]"
                    }
                } else if is_cur {
                    "▸"
                } else {
                    " "
                };
                let style = if is_cur {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(Span::styled(
                    format!(" {mark} {}) {choice}", idx + 1),
                    style,
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("Custom answer: ", Style::default().fg(Color::DarkGray)),
                Span::styled(custom.clone(), Style::default().fg(Color::Yellow)),
            ]));
            lines.push(Line::from(""));
            let hint = if q.multi_select {
                "↑/↓ move · Space toggle · type custom · Enter submit · Esc cancel"
            } else {
                "↑/↓ choose · type custom · Enter submit · Esc cancel"
            };
            lines.push(Line::from(Span::styled(
                hint,
                Style::default().fg(Color::Cyan),
            )));

            let widget = Paragraph::new(lines)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .border_style(Style::default().fg(Color::Cyan))
                        .title(Span::styled(
                            " Clarification ",
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        )),
                )
                .wrap(Wrap { trim: false });
            frame.render_widget(widget, rect);
        }
        ActiveModal::SessionPicker {
            sessions,
            cursor,
            scroll,
            show_all,
            project_label,
        } => {
            let visible_rows = rect.height.saturating_sub(5).max(1) as usize;
            let eff_scroll = if *cursor < *scroll {
                *cursor
            } else if *cursor >= *scroll + visible_rows {
                *cursor + 1 - visible_rows
            } else {
                *scroll
            };
            let max_preview = rect.width.saturating_sub(36) as usize;
            let scope_header = if *show_all {
                format!(
                    "All projects ({} of {}):",
                    cursor.saturating_add(1).min(sessions.len()),
                    sessions.len()
                )
            } else {
                format!(
                    "Project '{}' ({} of {}):",
                    project_label,
                    cursor.saturating_add(1).min(sessions.len()),
                    sessions.len()
                )
            };
            let mut lines = vec![Line::from(Span::styled(
                scope_header,
                Style::default().fg(Color::DarkGray),
            ))];
            if sessions.is_empty() {
                lines.push(Line::from(Span::styled(
                    format!(
                        "  No saved sessions in '{project_label}' yet. Press 'a' or Tab for all projects."
                    ),
                    Style::default().fg(Color::Yellow),
                )));
            }
            for (idx, sess) in sessions
                .iter()
                .enumerate()
                .skip(eff_scroll)
                .take(visible_rows)
            {
                let is_cur = idx == *cursor;
                let mark = if is_cur { "▸" } else { " " };
                let active_tag = if active_session == Some(sess.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                let short_id: String = sess.id.chars().take(16).collect();
                let raw_preview = sess
                    .title
                    .as_deref()
                    .or(sess.preview.as_deref())
                    .unwrap_or("");
                let project_prefix = if *show_all {
                    sess.cwd
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .map(|p| {
                            format!(
                                "[{}] ",
                                hermes_runtime::paths::short_project_label(std::path::Path::new(p))
                            )
                        })
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let clean = format!(
                    "{project_prefix}{}",
                    approval::sanitize_terminal_text(raw_preview).replace('\n', " ")
                );
                let preview: String = if max_preview > 3 && clean.chars().count() > max_preview {
                    let mut p: String = clean.chars().take(max_preview - 3).collect();
                    p.push_str("...");
                    p
                } else {
                    clean
                };
                let style = if is_cur {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(Span::styled(
                    format!(
                        " {mark}{active_tag}{:>2}. {:<16} {:>4}m  {}",
                        idx + 1,
                        short_id,
                        sess.message_count,
                        preview
                    ),
                    style,
                )));
            }
            lines.push(Line::from(""));
            let toggle_hint = if *show_all {
                "a/Tab this project"
            } else {
                "a/Tab all projects"
            };
            lines.push(Line::from(Span::styled(
                format!(" ↑/↓ or j/k select · Enter resume · {toggle_hint} · Esc/q cancel"),
                Style::default().fg(Color::Cyan),
            )));

            let title = if *show_all {
                " Sessions (All Projects) "
            } else {
                " Sessions (Current Project) "
            };
            let widget = Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(Span::styled(
                        title,
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
            );
            frame.render_widget(widget, rect);
        }
        ActiveModal::PromptRewind {
            prompts,
            cursor,
            scroll,
        } => {
            let visible_rows = rect.height.saturating_sub(5).max(1) as usize;
            let eff_scroll = if *cursor < *scroll {
                *cursor
            } else if *cursor >= *scroll + visible_rows {
                *cursor + 1 - visible_rows
            } else {
                *scroll
            };
            let max_preview = rect.width.saturating_sub(12) as usize;
            let mut lines = vec![Line::from(Span::styled(
                format!(
                    "Recall a previous prompt ({} of {} — newest first):",
                    cursor.saturating_add(1).min(prompts.len()),
                    prompts.len()
                ),
                Style::default().fg(Color::DarkGray),
            ))];
            for (idx, prompt) in prompts
                .iter()
                .enumerate()
                .skip(eff_scroll)
                .take(visible_rows)
            {
                let is_cur = idx == *cursor;
                let mark = if is_cur { "▸" } else { " " };
                let clean = approval::sanitize_terminal_text(prompt).replace('\n', " ↵ ");
                let preview: String = if max_preview > 3 && clean.chars().count() > max_preview {
                    let mut p: String = clean.chars().take(max_preview - 3).collect();
                    p.push_str("...");
                    p
                } else {
                    clean
                };
                let style = if is_cur {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::White)
                };
                lines.push(Line::from(Span::styled(
                    format!(" {mark} {:>2}. {}", idx + 1, preview),
                    style,
                )));
            }
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                " ↑/↓ or j/k select · Enter edit in composer · Esc/q cancel",
                Style::default().fg(Color::Cyan),
            )));

            let widget = Paragraph::new(lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::Cyan))
                    .title(Span::styled(
                        " Rewind / Recall Prompt (Esc Esc) ",
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
            );
            frame.render_widget(widget, rect);
        }
    }
}

pub(super) fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let vert = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vert[1])[1]
}
