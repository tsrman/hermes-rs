use std::collections::{BTreeMap, HashMap};

use gpui::{
    div, prelude::*, px, rgb, ClipboardItem, Context, FontStyle, FontWeight, HighlightStyle,
    MouseButton, SharedString, StrikethroughStyle, StyledText, TextLayout, UnderlineStyle,
};

use crate::diagram::{parse_mermaid, render_diagram};
use crate::markdown::{
    highlight_code, parse_document, parse_inline_with_refs, InlineStyle, MdBlock, TableAlign,
};
use crate::math_render::render_math_formula;
use crate::HermesAppView;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(crate) struct FeedTextKey {
    pub(crate) row_idx: usize,
    pub(crate) block_idx: usize,
    pub(crate) sub_idx: usize,
}

#[derive(Clone)]
pub(crate) struct FeedLayoutSnapshot {
    pub(crate) text: String,
    pub(crate) layout: TextLayout,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct FeedCursor {
    pub(crate) key: FeedTextKey,
    pub(crate) offset: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FeedTextSelection {
    pub(crate) anchor: FeedCursor,
    pub(crate) focus: FeedCursor,
    pub(crate) dragging: bool,
}

impl FeedTextSelection {
    pub(crate) fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    pub(crate) fn ordered(&self) -> Option<(FeedCursor, FeedCursor)> {
        if self.anchor == self.focus {
            return None;
        }
        if self.anchor <= self.focus {
            Some((self.anchor, self.focus))
        } else {
            Some((self.focus, self.anchor))
        }
    }

    /// Selected byte range within a single selectable segment `key` of byte length `text_len`.
    pub(crate) fn range_for(
        &self,
        key: FeedTextKey,
        text_len: usize,
    ) -> Option<std::ops::Range<usize>> {
        let (start, end) = self.ordered()?;
        if key < start.key || key > end.key || text_len == 0 {
            return None;
        }
        let from = if key == start.key {
            start.offset.min(text_len)
        } else {
            0
        };
        let to = if key == end.key {
            end.offset.min(text_len)
        } else {
            text_len
        };
        (from < to).then_some(from..to)
    }

    /// True if any non-empty part of this selection falls inside feed row `row_idx`.
    pub(crate) fn touches_row(&self, row_idx: usize) -> bool {
        self.ordered()
            .is_some_and(|(start, end)| start.key.row_idx <= row_idx && row_idx <= end.key.row_idx)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FeedTextBox {
    pub(crate) key: FeedTextKey,
    pub(crate) left: f32,
    pub(crate) top: f32,
    pub(crate) right: f32,
    pub(crate) bottom: f32,
    pub(crate) text_len: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum DragHitTarget {
    /// Hit-test inside the layout of `key` using coordinates clamped safely inside its bounds.
    Inside { key: FeedTextKey, x: f32, y: f32 },
    /// Cursor is in a gap or outside all layouts; snap directly to this document cursor.
    Boundary(FeedCursor),
}

pub(crate) fn clamp_point_inside_box(
    x: f32,
    y: f32,
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
) -> (f32, f32) {
    let clamped_x = x.clamp(left, right);
    // Stay strictly above `bottom` when possible: GPUI's `WrappedLine::_index_for_position`
    // computes `(y / line_height) as usize`, which can overflow `wrap_boundaries` on the exact
    // bottom pixel and erroneously return `Err(0)`.
    let max_y = if bottom - top > 0.5 {
        bottom - 0.5
    } else {
        top
    };
    let clamped_y = y.clamp(top, max_y);
    (clamped_x, clamped_y)
}

/// Resolve a screen pointer position against all laid-out feed text boxes in document order so
/// mouse drag selection smoothly crosses paragraphs, bullets, code blocks, table cells, and rows.
pub(crate) fn resolve_drag_target_box(
    position_x: f32,
    position_y: f32,
    anchor: FeedCursor,
    boxes: &[FeedTextBox],
) -> Option<DragHitTarget> {
    if boxes.is_empty() {
        return None;
    }

    // 1. Direct containment inside a text box.
    if let Some(&b) = boxes.iter().find(|b| {
        position_x >= b.left
            && position_x <= b.right
            && position_y >= b.top
            && position_y <= b.bottom
    }) {
        let (x, y) =
            clamp_point_inside_box(position_x, position_y, b.left, b.top, b.right, b.bottom);
        return Some(DragHitTarget::Inside { key: b.key, x, y });
    }

    // 2. Horizontal band match (same vertical span as one or more blocks, e.g. margin or beside a
    //    table cell): pick the horizontally closest block.
    let mut best_band: Option<(f32, FeedTextBox)> = None;
    for &b in boxes {
        if position_y >= b.top && position_y <= b.bottom {
            let dx = if position_x < b.left {
                b.left - position_x
            } else if position_x > b.right {
                position_x - b.right
            } else {
                0.0
            };
            if best_band.is_none_or(|(best_dx, _)| dx < best_dx) {
                best_band = Some((dx, b));
            }
        }
    }
    if let Some((_, b)) = best_band {
        let (x, y) =
            clamp_point_inside_box(position_x, position_y, b.left, b.top, b.right, b.bottom);
        return Some(DragHitTarget::Inside { key: b.key, x, y });
    }

    // 3. Vertical gap between blocks or outside the top/bottom of the feed.
    let last_above = boxes
        .iter()
        .copied()
        .filter(|b| b.bottom < position_y)
        .max_by_key(|b| b.key);
    let first_below = boxes
        .iter()
        .copied()
        .filter(|b| b.top > position_y)
        .min_by_key(|b| b.key);

    match (last_above, first_below) {
        (None, Some(below)) => Some(DragHitTarget::Boundary(FeedCursor {
            key: below.key,
            offset: 0,
        })),
        (Some(above), None) => Some(DragHitTarget::Boundary(FeedCursor {
            key: above.key,
            offset: above.text_len,
        })),
        (Some(above), Some(below)) => {
            if anchor.key >= below.key {
                Some(DragHitTarget::Boundary(FeedCursor {
                    key: below.key,
                    offset: 0,
                }))
            } else {
                Some(DragHitTarget::Boundary(FeedCursor {
                    key: above.key,
                    offset: above.text_len,
                }))
            }
        }
        (None, None) => None,
    }
}

/// Concatenate the selected text across one or more ordered feed segments.
pub(crate) fn extract_selected_text_from_segments<'a>(
    selection: FeedTextSelection,
    segments: impl Iterator<Item = (FeedTextKey, &'a str)>,
) -> Option<String> {
    let (start, end) = selection.ordered()?;
    let mut out = String::new();
    let mut prev_key: Option<FeedTextKey> = None;

    for (key, text) in segments {
        if key < start.key {
            continue;
        }
        if key > end.key {
            break;
        }
        let Some(mut range) = selection.range_for(key, text.len()) else {
            continue;
        };
        while range.start > 0 && !text.is_char_boundary(range.start) {
            range.start -= 1;
        }
        while range.end > range.start && !text.is_char_boundary(range.end) {
            range.end -= 1;
        }
        let Some(slice) = text.get(range) else {
            continue;
        };
        if slice.is_empty() {
            continue;
        }
        if let Some(prev) = prev_key {
            if prev.row_idx != key.row_idx {
                out.push_str("\n\n");
            } else {
                out.push('\n');
            }
        }
        out.push_str(slice);
        prev_key = Some(key);
    }

    (!out.is_empty()).then_some(out)
}

fn inline_style_to_highlight(style: InlineStyle) -> HighlightStyle {
    match style {
        InlineStyle::Bold => HighlightStyle {
            color: Some(rgb(0xffffff).into()),
            font_weight: Some(FontWeight::BOLD),
            ..Default::default()
        },
        InlineStyle::Italic => HighlightStyle {
            font_style: Some(FontStyle::Italic),
            ..Default::default()
        },
        InlineStyle::BoldItalic => HighlightStyle {
            color: Some(rgb(0xffffff).into()),
            font_weight: Some(FontWeight::BOLD),
            font_style: Some(FontStyle::Italic),
            ..Default::default()
        },
        InlineStyle::Code => HighlightStyle {
            color: Some(rgb(0x93c5fd).into()),
            background_color: Some(rgb(0x10141c).into()),
            ..Default::default()
        },
        InlineStyle::Strikethrough => HighlightStyle {
            color: Some(rgb(0x8e9bb0).into()),
            strikethrough: Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(0x8e9bb0).into()),
            }),
            ..Default::default()
        },
        InlineStyle::Underline => HighlightStyle {
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(0xe6edf6).into()),
                wavy: false,
            }),
            ..Default::default()
        },
        InlineStyle::Link => HighlightStyle {
            color: Some(rgb(0x4ea1ff).into()),
            underline: Some(UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(0x4ea1ff).into()),
                wavy: false,
            }),
            ..Default::default()
        },
        InlineStyle::Footnote => HighlightStyle {
            color: Some(rgb(0x7dd3fc).into()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        },
        InlineStyle::Math => HighlightStyle {
            color: Some(rgb(0xfde68a).into()),
            font_style: Some(FontStyle::Italic),
            background_color: Some(rgb(0x10141c).into()),
            ..Default::default()
        },
        InlineStyle::CodeKeyword => HighlightStyle {
            color: Some(rgb(0xc084fc).into()),
            font_weight: Some(FontWeight::SEMIBOLD),
            ..Default::default()
        },
        InlineStyle::CodeString => HighlightStyle {
            color: Some(rgb(0x86efac).into()),
            ..Default::default()
        },
        InlineStyle::CodeComment => HighlightStyle {
            color: Some(rgb(0x64748b).into()),
            font_style: Some(FontStyle::Italic),
            ..Default::default()
        },
        InlineStyle::CodeNumber => HighlightStyle {
            color: Some(rgb(0xfbbf24).into()),
            ..Default::default()
        },
    }
}

/// Merge non-overlapping inline Markdown highlight spans with an optional active selection range
/// into strictly sorted, non-overlapping highlight runs safe for `StyledText::with_highlights`.
pub(crate) fn merge_highlights_with_selection(
    text_len: usize,
    base: &[(std::ops::Range<usize>, InlineStyle)],
    selection: Option<std::ops::Range<usize>>,
) -> Vec<(std::ops::Range<usize>, HighlightStyle)> {
    let mut points = Vec::with_capacity(base.len() * 2 + 4);
    for (r, _) in base {
        if r.start < r.end && r.end <= text_len {
            points.push(r.start);
            points.push(r.end);
        }
    }
    if let Some(ref sel) = selection {
        if sel.start < sel.end && sel.end <= text_len {
            points.push(sel.start);
            points.push(sel.end);
        }
    }
    if points.is_empty() {
        return Vec::new();
    }
    points.sort_unstable();
    points.dedup();

    let mut merged = Vec::new();
    for pair in points.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if a >= b {
            continue;
        }
        let base_style = base
            .iter()
            .find(|(r, _)| r.start <= a && b <= r.end)
            .map(|(_, s)| inline_style_to_highlight(*s));
        let in_sel = selection
            .as_ref()
            .is_some_and(|sel| sel.start <= a && b <= sel.end);
        match (base_style, in_sel) {
            (Some(mut hs), true) => {
                hs.color = Some(rgb(0xffffff).into());
                hs.background_color = Some(rgb(0x264f78).into());
                merged.push((a..b, hs));
            }
            (Some(hs), false) => merged.push((a..b, hs)),
            (None, true) => merged.push((
                a..b,
                HighlightStyle {
                    color: Some(rgb(0xffffff).into()),
                    background_color: Some(rgb(0x264f78).into()),
                    ..Default::default()
                },
            )),
            (None, false) => {}
        }
    }
    merged
}

pub(crate) fn render_selectable_feed_text_styled(
    feed_layouts: &mut BTreeMap<FeedTextKey, FeedLayoutSnapshot>,
    active_selection: Option<FeedTextSelection>,
    key: FeedTextKey,
    text: String,
    inline_spans: &[(std::ops::Range<usize>, InlineStyle)],
    cx: &mut Context<HermesAppView>,
) -> gpui::AnyElement {
    let selection = active_selection
        .and_then(|sel| sel.range_for(key, text.len()))
        .filter(|r| {
            r.end <= text.len() && text.is_char_boundary(r.start) && text.is_char_boundary(r.end)
        });
    let highlights = merge_highlights_with_selection(text.len(), inline_spans, selection);
    let styled = if highlights.is_empty() {
        StyledText::new(text.clone())
    } else {
        StyledText::new(text.clone()).with_highlights(highlights)
    };
    feed_layouts.insert(
        key,
        FeedLayoutSnapshot {
            text,
            layout: styled.layout().clone(),
        },
    );
    div()
        .w_full()
        .min_w(px(0.0))
        .cursor_text()
        .child(styled)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |view, ev, window, cx| {
                cx.stop_propagation();
                view.handle_feed_mouse_down(key, ev, window, cx);
            }),
        )
        .into_any_element()
}

pub(crate) fn render_selectable_feed_text(
    feed_layouts: &mut BTreeMap<FeedTextKey, FeedLayoutSnapshot>,
    active_selection: Option<FeedTextSelection>,
    key: FeedTextKey,
    text: String,
    cx: &mut Context<HermesAppView>,
) -> gpui::AnyElement {
    render_selectable_feed_text_styled(feed_layouts, active_selection, key, text, &[], cx)
}

pub(crate) fn render_selectable_markdown_inline(
    feed_layouts: &mut BTreeMap<FeedTextKey, FeedLayoutSnapshot>,
    active_selection: Option<FeedTextSelection>,
    key: FeedTextKey,
    raw: &str,
    link_refs: &HashMap<String, String>,
    cx: &mut Context<HermesAppView>,
) -> gpui::AnyElement {
    let parsed = parse_inline_with_refs(raw, link_refs);
    render_selectable_feed_text_styled(
        feed_layouts,
        active_selection,
        key,
        parsed.plain,
        &parsed.spans,
        cx,
    )
}

pub(crate) fn render_markdown_blocks(
    row_idx: usize,
    text: &str,
    feed_layouts: &mut BTreeMap<FeedTextKey, FeedLayoutSnapshot>,
    active_selection: Option<FeedTextSelection>,
    cx: &mut Context<HermesAppView>,
) -> Vec<gpui::AnyElement> {
    let text_main = rgb(0xe6edf6);
    let text_dim = rgb(0x8e9bb0);
    let accent = rgb(0x4ea1ff);
    let green = rgb(0x4ade80);
    let border = rgb(0x2b3446);
    let bg_code = rgb(0x10141c);
    let mono_font = if cfg!(target_os = "windows") {
        "Consolas"
    } else {
        "monospace"
    };

    let doc = parse_document(text);
    let refs = &doc.link_refs;

    doc.blocks
        .into_iter()
        .enumerate()
        .map(|(block_idx, block)| match block {
            MdBlock::Heading { level, text } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                let el = div().w_full().min_w(px(0.0)).text_color(accent).child(
                    render_selectable_markdown_inline(
                        feed_layouts,
                        active_selection,
                        key,
                        &text,
                        refs,
                        cx,
                    ),
                );
                if level <= 2 {
                    el.text_base()
                        .font_weight(FontWeight::SEMIBOLD)
                        .into_any_element()
                } else {
                    el.text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .into_any_element()
                }
            }
            MdBlock::Paragraph { text } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .text_sm()
                    .text_color(text_main)
                    .child(render_selectable_markdown_inline(
                        feed_layouts,
                        active_selection,
                        key,
                        &text,
                        refs,
                        cx,
                    ))
                    .into_any_element()
            }
            MdBlock::Bullet { indent, text } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .pl(px(f32::from(indent) * 14.0))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_sm()
                    .text_color(text_main)
                    .child(div().flex_shrink_0().text_color(accent).child("•"))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                key,
                                &text,
                                refs,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::TaskItem {
                indent,
                checked,
                text,
            } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .pl(px(f32::from(indent) * 14.0))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_sm()
                    .text_color(if checked { text_dim } else { text_main })
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(if checked { green } else { text_dim })
                            .child(if checked { "☑" } else { "☐" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                key,
                                &text,
                                refs,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::OrderedItem {
                indent,
                number,
                text,
            } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .pl(px(f32::from(indent) * 14.0))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_sm()
                    .text_color(text_main)
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(accent)
                            .child(SharedString::from(number)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                key,
                                &text,
                                refs,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::Definition { term, definition } => {
                let term_key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                let def_key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 1,
                };
                let mut container = div().w_full().min_w(px(0.0)).flex().flex_col().gap_1();
                if !term.is_empty() {
                    container = container.child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xffffff))
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                term_key,
                                &term,
                                refs,
                                cx,
                            )),
                    );
                }
                container
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .pl_4()
                            .border_l_2()
                            .border_color(border)
                            .text_sm()
                            .text_color(text_main)
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                def_key,
                                &definition,
                                refs,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::Quote { depth, text } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                let mut el = div()
                    .w_full()
                    .min_w(px(0.0))
                    .pl_3()
                    .border_l_2()
                    .border_color(accent)
                    .text_sm()
                    .text_color(text_dim)
                    .child(render_selectable_markdown_inline(
                        feed_layouts,
                        active_selection,
                        key,
                        &text,
                        refs,
                        cx,
                    ));
                for _ in 1..depth {
                    el = div()
                        .w_full()
                        .min_w(px(0.0))
                        .pl_3()
                        .border_l_2()
                        .border_color(border)
                        .child(el);
                }
                el.into_any_element()
            }
            MdBlock::MathBlock { raw } => {
                let copy_latex = raw.clone();
                let quote_latex = format!("$$\n{}\n$$", raw.trim());
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .my_1()
                    .rounded_md()
                    .bg(bg_code)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .border_b_1()
                            .border_color(border)
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().text_color(text_dim).child("Math"))
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap_2()
                                    .child(
                                        div()
                                            .px_2()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .bg(rgb(0x1d2432))
                                            .text_xs()
                                            .text_color(accent)
                                            .child("❝ Quote")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |view, _, window, cx| {
                                                    cx.stop_propagation();
                                                    view.quote_text_into_composer(
                                                        &quote_latex,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .px_2()
                                            .rounded_sm()
                                            .cursor_pointer()
                                            .bg(rgb(0x1d2432))
                                            .text_xs()
                                            .text_color(accent)
                                            .child("Copy LaTeX")
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |view, _, _, cx| {
                                                    cx.stop_propagation();
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            copy_latex.clone(),
                                                        ),
                                                    );
                                                    view.state.status_message =
                                                        "Copied LaTeX formula to clipboard".into();
                                                    cx.notify();
                                                }),
                                            ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .px_3()
                            .py_2()
                            .child(render_math_formula(&raw)),
                    )
                    .into_any_element()
            }
            MdBlock::FootnoteDef { id, text } => {
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .gap_2()
                    .text_xs()
                    .text_color(text_dim)
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(0x7dd3fc))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(SharedString::from(format!("[{id}]"))),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                key,
                                &text,
                                refs,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
            MdBlock::Rule => div()
                .w_full()
                .h(px(1.0))
                .my_1()
                .bg(border)
                .into_any_element(),
            MdBlock::Table {
                headers,
                alignments,
                rows,
            } => {
                let mut tsv_lines = Vec::with_capacity(rows.len() + 1);
                tsv_lines.push(
                    headers
                        .iter()
                        .map(|h| parse_inline_with_refs(h, refs).plain)
                        .collect::<Vec<_>>()
                        .join("\t"),
                );
                for r in &rows {
                    tsv_lines.push(
                        r.iter()
                            .map(|c| parse_inline_with_refs(c, refs).plain)
                            .collect::<Vec<_>>()
                            .join("\t"),
                    );
                }
                let tsv_copy = tsv_lines.join("\n");
                let col_count = headers.len().max(1);

                let header_cells: Vec<_> = headers
                    .into_iter()
                    .enumerate()
                    .map(|(col_idx, cell)| {
                        let key = FeedTextKey {
                            row_idx,
                            block_idx,
                            sub_idx: col_idx,
                        };
                        let align = alignments.get(col_idx).copied().unwrap_or(TableAlign::Left);
                        let mut cell_div = div()
                            .flex_1()
                            .min_w(px(0.0))
                            .px_2()
                            .py_1()
                            .flex()
                            .flex_row()
                            .text_xs()
                            .text_color(accent);
                        cell_div = match align {
                            TableAlign::Left => cell_div.justify_start(),
                            TableAlign::Center => cell_div.justify_center(),
                            TableAlign::Right => cell_div.justify_end(),
                        };
                        if col_idx > 0 {
                            cell_div = cell_div.border_l_1().border_color(border);
                        }
                        cell_div
                            .child(render_selectable_markdown_inline(
                                feed_layouts,
                                active_selection,
                                key,
                                &cell,
                                refs,
                                cx,
                            ))
                            .into_any_element()
                    })
                    .collect();

                let body_rows: Vec<_> = rows
                    .into_iter()
                    .enumerate()
                    .map(|(r_idx, row_cells)| {
                        let row_bg = if r_idx % 2 == 0 {
                            rgb(0x141923)
                        } else {
                            rgb(0x181f2c)
                        };
                        let cells_ui: Vec<_> = row_cells
                            .into_iter()
                            .enumerate()
                            .map(|(col_idx, cell)| {
                                let key = FeedTextKey {
                                    row_idx,
                                    block_idx,
                                    sub_idx: (r_idx + 1) * col_count + col_idx,
                                };
                                let align =
                                    alignments.get(col_idx).copied().unwrap_or(TableAlign::Left);
                                let mut cell_div = div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .px_2()
                                    .py_1()
                                    .flex()
                                    .flex_row()
                                    .text_xs()
                                    .text_color(text_main);
                                cell_div = match align {
                                    TableAlign::Left => cell_div.justify_start(),
                                    TableAlign::Center => cell_div.justify_center(),
                                    TableAlign::Right => cell_div.justify_end(),
                                };
                                if col_idx > 0 {
                                    cell_div = cell_div.border_l_1().border_color(border);
                                }
                                cell_div
                                    .child(render_selectable_markdown_inline(
                                        feed_layouts,
                                        active_selection,
                                        key,
                                        &cell,
                                        refs,
                                        cx,
                                    ))
                                    .into_any_element()
                            })
                            .collect();
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .bg(row_bg)
                            .border_t_1()
                            .border_color(border)
                            .flex()
                            .flex_row()
                            .children(cells_ui)
                            .into_any_element()
                    })
                    .collect();

                div()
                    .w_full()
                    .min_w(px(0.0))
                    .my_1()
                    .rounded_md()
                    .bg(rgb(0x141923))
                    .border_1()
                    .border_color(border)
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_2()
                            .py_1()
                            .bg(rgb(0x10141c))
                            .border_b_1()
                            .border_color(border)
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(div().text_xs().text_color(text_dim).child("Table"))
                            .child(
                                div()
                                    .px_2()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .bg(rgb(0x1d2432))
                                    .text_xs()
                                    .text_color(accent)
                                    .child("Copy TSV")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |view, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                tsv_copy.clone(),
                                            ));
                                            view.state.status_message =
                                                "Copied table to clipboard".into();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w(px(0.0))
                            .bg(rgb(0x1f2838))
                            .flex()
                            .flex_row()
                            .children(header_cells),
                    )
                    .children(body_rows)
                    .into_any_element()
            }
            MdBlock::CodeBlock { lang, code } => {
                if lang
                    .as_deref()
                    .is_some_and(|l| l.eq_ignore_ascii_case("mermaid"))
                {
                    if let Some(diagram) = parse_mermaid(&code) {
                        let copy_src = code.clone();
                        let quote_src = format!("```mermaid\n{}\n```", code.trim());
                        let header = format!("Mermaid · {}", diagram.kind_label());
                        return div()
                            .w_full()
                            .min_w(px(0.0))
                            .my_1()
                            .rounded_md()
                            .bg(bg_code)
                            .border_1()
                            .border_color(border)
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .px_3()
                                    .py_1()
                                    .border_b_1()
                                    .border_color(border)
                                    .flex()
                                    .flex_row()
                                    .justify_between()
                                    .items_center()
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(text_dim)
                                            .child(SharedString::from(header)),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .px_2()
                                                    .rounded_sm()
                                                    .cursor_pointer()
                                                    .bg(rgb(0x1d2432))
                                                    .text_xs()
                                                    .text_color(accent)
                                                    .child("❝ Quote")
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |view, _, window, cx| {
                                                            cx.stop_propagation();
                                                            view.quote_text_into_composer(
                                                                &quote_src, window, cx,
                                                            );
                                                        }),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .px_2()
                                                    .rounded_sm()
                                                    .cursor_pointer()
                                                    .bg(rgb(0x1d2432))
                                                    .text_xs()
                                                    .text_color(accent)
                                                    .child("Copy Mermaid")
                                                    .on_mouse_down(
                                                        MouseButton::Left,
                                                        cx.listener(move |view, _, _, cx| {
                                                            cx.stop_propagation();
                                                            cx.write_to_clipboard(
                                                                ClipboardItem::new_string(
                                                                    copy_src.clone(),
                                                                ),
                                                            );
                                                            view.state.status_message =
                                                                "Copied Mermaid source to clipboard"
                                                                    .into();
                                                            cx.notify();
                                                        }),
                                                    ),
                                            ),
                                    ),
                            )
                            .child(div().w_full().p_2().child(render_diagram(diagram)))
                            .into_any_element();
                    }
                }
                let copy_text = code.clone();
                let code_spans = highlight_code(lang.as_deref(), &code);
                let header_label = lang.unwrap_or_else(|| "code".into());
                let key = FeedTextKey {
                    row_idx,
                    block_idx,
                    sub_idx: 0,
                };
                div()
                    .w_full()
                    .min_w(px(0.0))
                    .my_1()
                    .rounded_md()
                    .bg(bg_code)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .border_b_1()
                            .border_color(border)
                            .flex()
                            .flex_row()
                            .justify_between()
                            .items_center()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(text_dim)
                                    .child(SharedString::from(header_label)),
                            )
                            .child(
                                div()
                                    .px_2()
                                    .rounded_sm()
                                    .cursor_pointer()
                                    .bg(rgb(0x1d2432))
                                    .text_xs()
                                    .text_color(accent)
                                    .child("Copy")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |view, _, _, cx| {
                                            cx.stop_propagation();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                copy_text.clone(),
                                            ));
                                            view.state.status_message =
                                                "Copied code block to clipboard".into();
                                            cx.notify();
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .font_family(mono_font)
                            .text_xs()
                            .text_color(rgb(0xcbd5e1))
                            .child(render_selectable_feed_text_styled(
                                feed_layouts,
                                active_selection,
                                key,
                                code,
                                &code_spans,
                                cx,
                            )),
                    )
                    .into_any_element()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k(row_idx: usize, block_idx: usize, sub_idx: usize) -> FeedTextKey {
        FeedTextKey {
            row_idx,
            block_idx,
            sub_idx,
        }
    }

    #[test]
    fn cross_block_and_cross_row_selection_works_forward_and_backward_with_utf8() {
        let mut segments = BTreeMap::new();
        segments.insert(k(1, 0, 0), "Первое предложение ответа.");
        segments.insert(k(1, 1, 0), "Второе предложение в следующем абзаце.");
        segments.insert(k(1, 2, 0), "Третий пункт списка.");
        segments.insert(k(2, 0, 0), "Следующее сообщение.");

        let start_offset = "Первое ".len();
        let end_offset = "Третий пункт".len();

        let forward = FeedTextSelection {
            anchor: FeedCursor {
                key: k(1, 0, 0),
                offset: start_offset,
            },
            focus: FeedCursor {
                key: k(1, 2, 0),
                offset: end_offset,
            },
            dragging: false,
        };
        assert_eq!(
            forward.range_for(k(1, 0, 0), segments[&k(1, 0, 0)].len()),
            Some(start_offset..segments[&k(1, 0, 0)].len())
        );
        assert_eq!(
            forward.range_for(k(1, 1, 0), segments[&k(1, 1, 0)].len()),
            Some(0..segments[&k(1, 1, 0)].len())
        );
        assert_eq!(
            forward.range_for(k(1, 2, 0), segments[&k(1, 2, 0)].len()),
            Some(0..end_offset)
        );
        assert_eq!(
            forward.range_for(k(2, 0, 0), segments[&k(2, 0, 0)].len()),
            None
        );
        assert!(forward.touches_row(1));
        assert!(!forward.touches_row(2));

        let extracted_fwd =
            extract_selected_text_from_segments(forward, segments.iter().map(|(&k, &v)| (k, v)));
        assert_eq!(
            extracted_fwd.as_deref(),
            Some("предложение ответа.\nВторое предложение в следующем абзаце.\nТретий пункт")
        );

        // Dragging upward (anchor > focus) yields the exact same extracted text.
        let backward = FeedTextSelection {
            anchor: forward.focus,
            focus: forward.anchor,
            dragging: false,
        };
        let extracted_bwd =
            extract_selected_text_from_segments(backward, segments.iter().map(|(&k, &v)| (k, v)));
        assert_eq!(extracted_bwd, extracted_fwd);

        // Crossing into the next feed row separates messages with a blank line.
        let cross_row = FeedTextSelection {
            anchor: FeedCursor {
                key: k(1, 2, 0),
                offset: 0,
            },
            focus: FeedCursor {
                key: k(2, 0, 0),
                offset: "Следующее".len(),
            },
            dragging: false,
        };
        assert!(cross_row.touches_row(1) && cross_row.touches_row(2));
        assert_eq!(
            extract_selected_text_from_segments(cross_row, segments.iter().map(|(&k, &v)| (k, v)))
                .as_deref(),
            Some("Третий пункт списка.\n\nСледующее")
        );
    }

    #[test]
    fn resolve_drag_target_handles_gaps_margins_bottom_edge_and_direction() {
        let boxes = vec![
            FeedTextBox {
                key: k(1, 0, 0),
                left: 20.0,
                top: 100.0,
                right: 400.0,
                bottom: 140.0,
                text_len: 25,
            },
            FeedTextBox {
                key: k(1, 1, 0),
                left: 20.0,
                top: 152.0,
                right: 400.0,
                bottom: 192.0,
                text_len: 40,
            },
            FeedTextBox {
                key: k(1, 2, 0),
                left: 20.0,
                top: 204.0,
                right: 200.0,
                bottom: 224.0,
                text_len: 12,
            },
            FeedTextBox {
                key: k(1, 2, 1),
                left: 210.0,
                top: 204.0,
                right: 400.0,
                bottom: 224.0,
                text_len: 15,
            },
        ];

        // Exact bottom pixel is clamped strictly above `bottom` to avoid GPUI `Err(0)` quirk.
        let anchor_top = FeedCursor {
            key: k(1, 0, 0),
            offset: 4,
        };
        assert_eq!(
            resolve_drag_target_box(120.0, 140.0, anchor_top, &boxes),
            Some(DragHitTarget::Inside {
                key: k(1, 0, 0),
                x: 120.0,
                y: 139.5,
            })
        );

        // Pointer in the right margin of block 1 clamps x to its right edge.
        assert_eq!(
            resolve_drag_target_box(520.0, 170.0, anchor_top, &boxes),
            Some(DragHitTarget::Inside {
                key: k(1, 1, 0),
                x: 400.0,
                y: 170.0,
            })
        );

        // Pointer between two table cells picks the closer cell horizontally.
        assert_eq!(
            resolve_drag_target_box(207.0, 214.0, anchor_top, &boxes),
            Some(DragHitTarget::Inside {
                key: k(1, 2, 1),
                x: 210.0,
                y: 214.0,
            })
        );

        // Vertical gap between block 0 and block 1: downward drag snaps to end of block 0,
        // upward drag from block 1 snaps to start of block 1 (no flicker).
        assert_eq!(
            resolve_drag_target_box(100.0, 146.0, anchor_top, &boxes),
            Some(DragHitTarget::Boundary(FeedCursor {
                key: k(1, 0, 0),
                offset: 25,
            }))
        );
        let anchor_mid = FeedCursor {
            key: k(1, 1, 0),
            offset: 10,
        };
        assert_eq!(
            resolve_drag_target_box(100.0, 146.0, anchor_mid, &boxes),
            Some(DragHitTarget::Boundary(FeedCursor {
                key: k(1, 1, 0),
                offset: 0,
            }))
        );

        // Above first block and below last block snap cleanly to document bounds.
        assert_eq!(
            resolve_drag_target_box(100.0, 40.0, anchor_mid, &boxes),
            Some(DragHitTarget::Boundary(FeedCursor {
                key: k(1, 0, 0),
                offset: 0,
            }))
        );
        assert_eq!(
            resolve_drag_target_box(100.0, 300.0, anchor_top, &boxes),
            Some(DragHitTarget::Boundary(FeedCursor {
                key: k(1, 2, 1),
                offset: 15,
            }))
        );
    }
}
