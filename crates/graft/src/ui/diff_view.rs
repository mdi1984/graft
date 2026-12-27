//! The diff of the selected file in File status: hunks with Stage / Unstage /
//! Discard buttons, line numbers, word highlights, and per-line selection
//! ("N lines selected → Stage lines"). In Review, lines are picked to comment
//! on and comments show under the lines they are about. With wrapping on,
//! a long line takes as many rows as it needs instead of scrolling sideways.
//! Unchanged lines between hunks show as gap rows that open up on a click;
//! with "Whole file" every line shows.

use std::ops::Range;
use std::sync::Arc;

use egui::style::ScrollStyle;
use egui::text::{LayoutJob, TextFormat};
use egui::{
    Align, Align2, Color32, Frame, Galley, Key, Margin, Painter, Panel, Pos2, Rect, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
};
use graft_core::diff::{FileDiff, Gap, Hunk, Kind, Line, Source, Whitespace, display_width};
use graft_core::ops::LineOp;
use graft_core::syntax::{Spans, Token};

use super::can::{self, Can};
use super::file_row::paint_change_letter;
use super::icons::Icon;
use super::widgets::{
    ButtonKind, button, elided_path, empty_state, icon_button, paint_check, paint_galley_left,
    waiting,
};
use crate::keys::{self, Command};
use crate::project::comments::{LineComment, Pick, Placed, Side};
use crate::project::{Action, Confirm, DiffView, Project, Staging};
use crate::settings::Settings;
use crate::text::plural;
use crate::theme::{self, color};
use crate::ui::{Actions, AppAction};

const ROW: f32 = 20.0;
const GUTTER: f32 = 24.0;
const NUM: f32 = 42.0;
/// Unchanged lines a gap's ↑ / ↓ buttons show at a time.
const STEP: u32 = 20;

/// Lines longer than this (minified code) are cut on screen: laying out and
/// drawing a 300k-character line takes longer than a frame.
const MAX_SHOWN_CHARS: usize = 2_000;
/// Room for the "  … N more characters" a cut line ends in.
const CUT_NOTE_CHARS: usize = 30;

/// Where a line's text starts in its row: after the line numbers, and in
/// the unified view after the selection box and the +/− too.
fn text_x(split: bool) -> f32 {
    if split {
        NUM + 8.0
    } else {
        GUTTER + 2.0 * NUM + 16.0
    }
}

/// How wide a line's text may get before it wraps, in a row `row_width` wide.
fn wrap_width(row_width: f32, split: bool) -> f32 {
    (row_width - text_x(split) - 8.0).max(80.0)
}

/// The text to draw for a line, and how many of its bytes that keeps.
fn shown(mut text: String) -> (String, usize) {
    let Some((cut, _)) = text.char_indices().nth(MAX_SHOWN_CHARS) else {
        let len = text.len();
        return (text, len);
    };
    let more = text[cut..].chars().count();
    text.truncate(cut);
    text.push_str(&format!("  … {more} more characters"));
    (text, cut)
}

fn token_color(token: Token) -> Color32 {
    match token {
        Token::Keyword => color::syn_keyword(),
        Token::String => color::syn_string(),
        Token::Comment => color::syn_comment(),
        Token::Number | Token::Constant => color::syn_number(),
        Token::Function => color::syn_function(),
        Token::Type => color::syn_type(),
    }
}

/// A line of code with its syntax colors; text without a token is `plain`.
/// With `wrap`, the line breaks into rows no wider than that, each one
/// [`ROW`] tall.
fn code_galley(
    painter: &Painter,
    text: String,
    spans: Option<&Spans>,
    plain: Color32,
    wrap: Option<f32>,
) -> Arc<Galley> {
    let spans = spans.filter(|s| !s.is_empty());
    if spans.is_none() && wrap.is_none() {
        return painter.layout_no_wrap(text, theme::mono(), plain);
    }
    let format = |c| {
        let mut format = TextFormat::simple(theme::mono(), c);
        if wrap.is_some() {
            format.line_height = Some(ROW);
            format.valign = Align::Center;
        }
        format
    };
    let mut job = LayoutJob::default();
    if let Some(width) = wrap {
        job.wrap.max_width = width;
    }
    let mut pos = 0;
    for (range, token) in spans.into_iter().flatten() {
        let (Some(before), Some(part)) = (text.get(pos..range.start), text.get(range.clone()))
        else {
            continue;
        };
        job.append(before, 0.0, format(plain));
        job.append(part, 0.0, format(token_color(*token)));
        pos = range.end;
    }
    job.append(text.get(pos..).unwrap_or_default(), 0.0, format(plain));
    painter.layout_job(job)
}

/// The changed words of a line: a stronger tint behind them, on every row
/// they cover. `range` is in bytes of `text`.
fn paint_word(
    painter: &Painter,
    galley: &Galley,
    origin: Pos2,
    text: &str,
    range: std::ops::Range<usize>,
    tint: Color32,
) {
    let start = text[..range.start].chars().count();
    let end = text[..range.end].chars().count();
    let mut index = 0;
    for row in &galley.rows {
        let mut span: Option<(f32, f32)> = None;
        for glyph in &row.glyphs {
            if (start..end).contains(&index) {
                let (left, right) = (glyph.pos.x, glyph.pos.x + glyph.advance_width);
                span = Some(span.map_or((left, right), |(l, r)| (l.min(left), r.max(right))));
            }
            index += 1;
        }
        if let Some((left, right)) = span {
            let top = origin.y + row.pos.y + 1.0;
            let bottom = origin.y + row.pos.y + row.size.y - 1.0;
            let r = Rect::from_min_max(
                pos2(origin.x + row.pos.x + left, top),
                pos2(origin.x + row.pos.x + right, bottom),
            );
            painter.rect_filled(r, 2, color::app_bg().lerp_to_gamma(tint, 0.35));
        }
    }
}

/// How many characters wide the widest line shows, cut lines included.
fn longest_line(diff: &FileDiff) -> usize {
    diff.hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| display_width(&l.content).min(MAX_SHOWN_CHARS + CUT_NOTE_CHARS))
        .max()
        .unwrap_or(0)
}

/// How many rows a line takes when wrapped at `width` (one without wrapping).
fn line_rows(
    painter: &Painter,
    view: &DiffView,
    diff: &FileDiff,
    at: (usize, usize),
    width: Option<f32>,
    char_width: f32,
) -> usize {
    let Some(width) = width else {
        return 1;
    };
    let line = &diff.hunks[at.0].lines[at.1];
    // Anything shorter than the row fits for sure.
    if display_width(&line.content) as f32 * char_width <= width {
        return 1;
    }
    let (text, _) = shown(line.text());
    let spans = spans_at(view, at.0, at.1);
    code_galley(painter, text, spans, color::text(), Some(width))
        .rows
        .len()
        .max(1)
}

/// Diff scroll bars always show and take their own room, so they are easy
/// to find and dragging them never lands on a line.
fn diff_scroll_style(ui: &mut Ui) {
    ui.spacing_mut().scroll = ScrollStyle {
        bar_width: 8.0,
        ..ScrollStyle::solid()
    };
    // The handle uses the widget fills, which barely show on the background.
    let widgets = &mut ui.visuals_mut().widgets;
    widgets.inactive.bg_fill = color::text_faint().gamma_multiply(0.6);
    widgets.hovered.bg_fill = color::text_weak();
    widgets.active.bg_fill = color::text_weak();
}

fn char_width(ui: &Ui) -> f32 {
    ui.painter()
        .layout_no_wrap("M".to_owned(), theme::mono(), color::text())
        .size()
        .x
}

fn spans_at(view: &DiffView, h: usize, l: usize) -> Option<&Spans> {
    view.highlights.syntax.get(h).and_then(|s| s.get(l))
}

/// The Review tab's extras on a diff: lines picked to comment on, and
/// comments shown under the line they end on.
pub struct Marks<'a> {
    pub pick: Option<Pick>,
    pub placed: Vec<Placed<'a>>,
}

/// A comment laid out to sit under its line, `rows` rows tall.
struct Block<'a> {
    at: (usize, usize),
    comment: &'a LineComment,
    galley: Arc<Galley>,
    rows: usize,
}

const COMMENT_PAD: f32 = 8.0;
const COMMENT_HEADER: f32 = 18.0;
/// Room right of a comment block (scroll bar).
const COMMENT_RIGHT: f32 = 16.0;

fn blocks<'a>(ui: &Ui, marks: Option<&Marks<'a>>, width: f32) -> Vec<Block<'a>> {
    let Some(marks) = marks else {
        return Vec::new();
    };
    let wrap = (width - GUTTER - COMMENT_RIGHT - 2.0 * COMMENT_PAD - 3.0).max(120.0);
    marks
        .placed
        .iter()
        .map(|&(at, comment)| {
            let galley =
                ui.painter()
                    .layout(comment.text.clone(), theme::body(), color::text(), wrap);
            let height = COMMENT_HEADER + galley.size().y + 2.0 * COMMENT_PAD + 6.0;
            Block {
                at,
                comment,
                galley,
                rows: (height / ROW).ceil() as usize,
            }
        })
        .collect()
}

/// Row `part` of a comment block. Every row paints the whole block, clipped
/// to itself, so the block scrolls in and out smoothly.
fn comment_row(ui: &Ui, rect: Rect, block: &Block, part: usize, actions: &mut Actions) {
    let clip = ui.clip_rect();
    let left = clip.left().max(rect.left()) + GUTTER;
    let right = clip.right().min(rect.right()) - COMMENT_RIGHT;
    let top = rect.top() - part as f32 * ROW + 3.0;
    let bottom = top + block.rows as f32 * ROW - 6.0;
    let block_rect = Rect::from_min_max(pos2(left, top), pos2(right, bottom));
    let hovered = ui.rect_contains_pointer(block_rect.intersect(clip));
    let painter = ui.painter().with_clip_rect(rect.intersect(clip));
    painter.rect(
        block_rect,
        6,
        if hovered {
            color::control_hover_bg()
        } else {
            color::sidebar_bg()
        },
        Stroke::new(1.0, color::border()),
        StrokeKind::Inside,
    );
    painter.rect_filled(
        Rect::from_min_size(block_rect.min, vec2(3.0, block_rect.height())),
        egui::CornerRadius {
            nw: 6,
            sw: 6,
            ..Default::default()
        },
        color::accent(),
    );
    let x = left + 3.0 + COMMENT_PAD;
    painter.text(
        pos2(x, top + COMMENT_PAD),
        Align2::LEFT_TOP,
        block.comment.lines_label(),
        theme::small(),
        color::text_faint(),
    );
    if hovered {
        painter.text(
            pos2(right - COMMENT_PAD, top + COMMENT_PAD),
            Align2::RIGHT_TOP,
            "Click to edit or delete",
            theme::small(),
            color::text_faint(),
        );
    }
    painter.galley(
        pos2(x, top + COMMENT_PAD + COMMENT_HEADER),
        block.galley.clone(),
        color::text(),
    );
    let response = ui.interact(
        rect.intersect(block_rect),
        ui.scope_id().with(("comment", block.comment.id, part)),
        Sense::click(),
    );
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    if response.clicked() {
        actions.push(Action::EditComment(block.comment.id));
    }
}

/// Picked lines: a light accent wash and a bar at the left edge.
fn paint_picked(ui: &Ui, rect: Rect) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    painter.rect_filled(rect, 0, color::accent().gamma_multiply(0.14));
    painter.rect_filled(
        Rect::from_min_size(rect.min, vec2(3.0, rect.height())),
        0,
        color::accent(),
    );
}

/// Mouse state for picking lines: pressed this frame, held, shift.
#[derive(Clone, Copy)]
struct Pointer {
    pressed: bool,
    down: bool,
    shift: bool,
}

/// Call inside the scroll area: a press that started outside its lines
/// (on a scroll bar, say) neither picks nor extends.
fn pointer(ui: &Ui) -> Pointer {
    let lines = ui.clip_rect();
    ui.input(|i| {
        let on_lines = i.pointer.press_origin().is_some_and(|p| lines.contains(p));
        Pointer {
            pressed: i.pointer.primary_pressed() && on_lines,
            down: i.pointer.primary_down() && on_lines,
            shift: i.modifiers.shift,
        }
    })
}

/// Click picks a line, Shift-click or dragging extends the pick.
fn pick_on_hover(
    ui: &Ui,
    marks: &Marks,
    at: (usize, usize),
    side: Option<Side>,
    p: Pointer,
    actions: &mut Actions,
) {
    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    let same_side = marks.pick.is_some_and(|pick| pick.side == side);
    if p.pressed {
        actions.push(Action::PickLine {
            at,
            side,
            extend: p.shift && same_side,
        });
    } else if p.down && same_side && marks.pick.is_some_and(|pick| pick.cursor != at) {
        actions.push(Action::PickLine {
            at,
            side,
            extend: true,
        });
    }
}

pub fn show(ui: &mut Ui, project: &Project, actions: &mut Actions) {
    let Some(view) = &project.diff_view else {
        empty_state(
            ui,
            "No file selected",
            "Pick a file on the left to see its changes.",
        );
        return;
    };
    show_view(
        ui,
        view,
        &can::act(project, ""),
        project.settings(),
        actions,
    );
}

/// Any file diff: File status (with staging) or a commit or stash (read-only,
/// with a close button).
pub fn show_view(
    ui: &mut Ui,
    view: &DiffView,
    can: &Can,
    settings: &Settings,
    actions: &mut Actions,
) {
    if view.owner.closes() && keys::plain_key(ui.ctx(), Key::Escape) {
        actions.push(Action::CloseDiff(view.owner));
    }
    header(ui, view, can, settings, actions);
    if !view.selection.is_empty() {
        selection_bar(ui, view, can, actions);
    }
    body(ui, view, can, false, settings.wrap_lines, None, actions);
}

/// The diff without its header: unified, or side by side with `split`;
/// long lines wrap with `wrap`. With `marks` (Review), clicking lines picks
/// them to comment on.
pub fn body(
    ui: &mut Ui,
    view: &DiffView,
    can: &Can,
    split: bool,
    wrap: bool,
    marks: Option<&Marks>,
    actions: &mut Actions,
) {
    let Some(diff) = &view.diff else {
        if let Some(error) = &view.error {
            empty_state(ui, "Could not load the diff", error);
        } else {
            waiting(ui);
        }
        return;
    };
    if diff.binary {
        empty_state(
            ui,
            "Binary file",
            "There is no text diff to show for this file.",
        );
        return;
    }
    if let Some(moved) = diff.moved_unchanged() {
        // "Content unchanged" is not known while whitespace is hidden.
        let moved = match &diff.renamed_from {
            Some(old) if view.whitespace == Whitespace::Ignore => format!(
                "Moved from {old}. Anything else that changed is only whitespace, \
                 which is hidden. Show whitespace to see every change."
            ),
            _ => moved,
        };
        empty_state(ui, "Moved", &moved);
        return;
    }
    if diff.hunks.is_empty() {
        let detail = if view.key.source == Source::Unstaged && diff.is_combined() {
            "This file has a merge conflict."
        } else if view.whitespace == Whitespace::Ignore {
            "Only whitespace or the file mode changed, or the file is empty. \
             Show whitespace to see every change."
        } else {
            "Only the file mode or whitespace changed, or the file is empty."
        };
        empty_state(ui, "No line changes", detail);
        return;
    }
    if !view.selection.is_empty() && keys::plain_key(ui.ctx(), Key::Escape) {
        actions.push(Action::ClearLines);
    }
    diff_scroll_style(ui);
    if split {
        side_by_side(ui, view, diff, wrap, marks, actions);
    } else {
        lines(ui, view, diff, can, wrap, marks, actions);
    }
}

type At = (usize, usize);

/// A row of the diff. In the side-by-side view a line row has the old line
/// on the left and the new one on the right; in the unified view both are
/// the same line.
#[derive(Clone, Copy)]
enum Row {
    /// Hidden unchanged lines: gap `.0` of the view.
    Gap(usize),
    Hunk(usize),
    /// Row `.2` of an old and a new line (more than one when they wrap).
    Lines(Option<At>, Option<At>, usize),
    /// Row `.1` of comment block `.0`.
    Comment(usize, usize),
}

/// Where the gap rows and hunk headers go: the gap above each hunk, the gap
/// after the last one, and whether a hunk gets a header row. A hunk that
/// carries on right where the lines above it end needs none, unless it
/// has buttons (`editable`).
struct Layout {
    gap_above: Vec<Option<usize>>,
    gap_after: Option<usize>,
    header: Vec<bool>,
}

fn layout(diff: &FileDiff, gaps: Option<&[Gap]>, editable: bool) -> Layout {
    let gap_above: Vec<Option<usize>> = (0..diff.hunks.len())
        .map(|h| gaps?.iter().position(|g| g.before == Some(h)))
        .collect();
    // Without gaps (`None`) nothing says whether lines are hidden.
    let header = gap_above
        .iter()
        .map(|above| editable || gaps.is_none() || above.is_some())
        .collect();
    Layout {
        gap_above,
        gap_after: gaps.and_then(|gaps| gaps.iter().position(Gap::at_end)),
        header,
    }
}

/// The rows of the diff, side by side with `split`; `rows_of` says how many
/// rows a line takes.
fn rows(
    diff: &FileDiff,
    layout: &Layout,
    blocks: &[Block],
    split: bool,
    rows_of: impl Fn(At) -> usize,
) -> Vec<Row> {
    let mut rows = Vec::new();
    let push = |rows: &mut Vec<Row>, left: Option<At>, right: Option<At>| {
        let parts = [left, right].into_iter().flatten().map(&rows_of).max();
        rows.extend((0..parts.unwrap_or(1)).map(|part| Row::Lines(left, right, part)));
        for (b, block) in blocks.iter().enumerate() {
            if left == Some(block.at) || right == Some(block.at) {
                rows.extend((0..block.rows).map(|part| Row::Comment(b, part)));
            }
        }
    };
    for (h, hunk) in diff.hunks.iter().enumerate() {
        if let Some(g) = layout.gap_above[h] {
            rows.push(Row::Gap(g));
        }
        if layout.header[h] {
            rows.push(Row::Hunk(h));
        }
        let mut l = 0;
        while l < hunk.lines.len() {
            if !split || hunk.lines[l].kind == Kind::Context {
                push(&mut rows, Some((h, l)), Some((h, l)));
                l += 1;
                continue;
            }
            // A change block: removed lines, then added lines, side by side.
            let mut removed = Vec::new();
            let mut added = Vec::new();
            while l < hunk.lines.len() && hunk.lines[l].kind != Kind::Context {
                match hunk.lines[l].kind {
                    Kind::Removed => removed.push((h, l)),
                    _ => added.push((h, l)),
                }
                l += 1;
            }
            for i in 0..removed.len().max(added.len()) {
                push(&mut rows, removed.get(i).copied(), added.get(i).copied());
            }
        }
    }
    if let Some(g) = layout.gap_after {
        rows.push(Row::Gap(g));
    }
    rows
}

fn side_by_side(
    ui: &mut Ui,
    view: &DiffView,
    diff: &FileDiff,
    wrap: bool,
    marks: Option<&Marks>,
    actions: &mut Actions,
) {
    let width = ui.available_width() - ui.spacing().scroll.allocated_width();
    let blocks = blocks(ui, marks, width);
    // Each half has its line numbers, then the text up to the middle line.
    let wrap_width = wrap.then_some(wrap_width(width / 2.0 - 1.0, true));
    let char_width = char_width(ui);
    let painter = ui.painter().clone();
    let layout = layout(diff, view.gaps.as_deref(), view.line_staging().is_some());
    let rows = rows(diff, &layout, &blocks, true, |at| {
        line_rows(&painter, view, diff, at, wrap_width, char_width)
    });
    ui.spacing_mut().item_spacing.y = 0.0;
    ScrollArea::vertical()
        .id_salt(("diff-split-scroll", &view.key.path))
        .auto_shrink([false, false])
        .show_rows(ui, ROW, rows.len(), |ui, range| {
            let p = pointer(ui);
            for row in &rows[range] {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
                match *row {
                    Row::Gap(g) => gap_row(ui, rect, view, g, actions),
                    Row::Hunk(h) => paint_hunk_header(ui, rect, &diff.hunks[h], 8.0),
                    Row::Lines(left, right, part) => {
                        let mid = rect.center().x;
                        let left_rect = Rect::from_min_max(rect.min, pos2(mid - 1.0, rect.max.y));
                        let right_rect = Rect::from_min_max(pos2(mid + 1.0, rect.min.y), rect.max);
                        for (r, at, old) in [(left_rect, left, true), (right_rect, right, false)] {
                            half(ui, r, view, diff, at, old, part, wrap_width);
                            let (Some(marks), Some(at)) = (marks, at) else {
                                continue;
                            };
                            let side = if old { Side::Old } else { Side::New };
                            let kind = diff.hunks[at.0].lines[at.1].kind;
                            if marks.pick.is_some_and(|p| p.contains_in(side, at, kind)) {
                                paint_picked(ui, r);
                            }
                            if ui.rect_contains_pointer(r) {
                                pick_on_hover(ui, marks, at, Some(side), p, actions);
                            }
                        }
                        ui.painter().line_segment(
                            [pos2(mid, rect.top()), pos2(mid, rect.bottom())],
                            Stroke::new(1.0, color::border()),
                        );
                    }
                    Row::Comment(b, part) => comment_row(ui, rect, &blocks[b], part, actions),
                }
            }
        });
}

/// Row `part` of one side of a side-by-side row. A missing line is a
/// hatched gap; a wrapped line paints all of its text, clipped to this row.
#[allow(clippy::too_many_arguments)]
fn half(
    ui: &Ui,
    rect: Rect,
    view: &DiffView,
    diff: &FileDiff,
    at: Option<(usize, usize)>,
    old: bool,
    part: usize,
    wrap: Option<f32>,
) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    let Some((h, l)) = at else {
        painter.rect_filled(rect, 0, color::muted_bg());
        return;
    };
    let line = &diff.hunks[h].lines[l];
    if let Some(tint) = tint(line.kind) {
        painter.rect_filled(rect, 0, color::app_bg().lerp_to_gamma(tint, 0.09));
    }
    let y = rect.center().y;
    let number = if old { line.old_no } else { line.new_no };
    if let Some(n) = number
        && part == 0
    {
        painter.text(
            pos2(rect.left() + NUM - 6.0, y),
            Align2::RIGHT_CENTER,
            n.to_string(),
            theme::mono(),
            color::text_faint(),
        );
    }
    let code = paint_code(&painter, rect, text_x(true), view, line, (h, l), part, wrap);
    let too_wide = wrap.is_none() && code.end.x > rect.right();
    if too_wide && ui.rect_contains_pointer(rect) {
        egui::Tooltip::always_open(
            ui.ctx().clone(),
            ui.layer_id(),
            ui.scope_id().with(("line-tip", h, l, old)),
            egui::PopupAnchor::Pointer,
        )
        .show(|ui| ui.label(RichText::new(&code.text).font(theme::mono())));
    }
}

/// The background tint of a changed line.
fn tint(kind: Kind) -> Option<Color32> {
    match kind {
        Kind::Added => Some(color::added()),
        Kind::Removed => Some(color::removed()),
        Kind::Context => None,
    }
}

fn word_at(view: &DiffView, (h, l): At) -> Option<Range<usize>> {
    view.highlights.words.get(h)?.get(l)?.clone()
}

/// What [`paint_code`] drew.
struct Code {
    text: String,
    /// The end of its last row.
    end: Pos2,
}

/// The text of the line at `at`, from `x` in `rect`: its syntax colors and
/// changed words. Row `part` of it when it wraps at `wrap`; a wrapped line
/// paints all of its text, clipped to this row.
#[allow(clippy::too_many_arguments)]
fn paint_code(
    painter: &Painter,
    rect: Rect,
    x: f32,
    view: &DiffView,
    line: &Line,
    at: At,
    part: usize,
    wrap: Option<f32>,
) -> Code {
    let (text, kept) = shown(line.text());
    let text_color = if line.is_change() {
        color::text()
    } else {
        color::text_mid()
    };
    let galley = code_galley(
        painter,
        text.clone(),
        spans_at(view, at.0, at.1),
        text_color,
        wrap,
    );
    let origin = match wrap {
        Some(_) => pos2(rect.left() + x, rect.top() - part as f32 * ROW),
        None => pos2(rect.left() + x, rect.center().y - galley.size().y / 2.0),
    };
    if let (Some(range), Some(tint)) = (word_at(view, at), tint(line.kind))
        && !range.is_empty()
        && range.end <= kept
    {
        paint_word(painter, &galley, origin, &text, range, tint);
    }
    let end = galley
        .rows
        .last()
        .map_or(pos2(0.0, galley.size().y / 2.0), |row| {
            row.rect().right_center()
        });
    painter.galley(origin, galley, text_color);
    Code {
        text,
        end: origin + end.to_vec2(),
    }
}

fn header(ui: &mut Ui, view: &DiffView, can: &Can, settings: &Settings, actions: &mut Actions) {
    Panel::top("diff-header")
        .frame(
            Frame::new()
                .fill(color::bar_bg())
                .inner_margin(Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let path = view.key.path.clone();
                let (stats, letter) = match &view.diff {
                    Some(d) => (
                        format!("+{}  −{}", d.added(), d.removed()),
                        d.change(&view.key.source),
                    ),
                    None => (String::new(), view.key.source.change()),
                };
                let side = match view.key.source {
                    Source::Staged => "Staged",
                    Source::Unstaged => "Unstaged",
                    Source::Untracked => "Untracked",
                    Source::Commit(_) => "Commit",
                    Source::Base(_) | Source::Viewed(_) => "Review",
                };
                // The buttons first, from the right; the path gets the rest.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let paths = vec![path.clone()];
                    match view.staging {
                        Some(Staging::Staged) => {
                            if can
                                .why_not(button(ui, "Unstage file", ButtonKind::Secondary, can.ok))
                                .clicked()
                            {
                                actions.push(Action::UnstageFiles(paths));
                            }
                        }
                        Some(Staging::Unstaged) => {
                            if can
                                .why_not(button(ui, "Stage file", ButtonKind::Secondary, can.ok))
                                .clicked()
                            {
                                actions.push(Action::StageFiles(paths));
                            }
                            if can
                                .why_not(button(ui, "Discard…", ButtonKind::Secondary, can.ok))
                                .clicked()
                            {
                                actions.push(Action::discard_file(
                                    &view.worktree,
                                    &view.key.source,
                                    path.clone(),
                                ));
                            }
                        }
                        None => {
                            if icon_button(ui, Icon::Close, 26.0)
                                .on_hover_text("Close the diff (Esc)")
                                .clicked()
                            {
                                actions.push(Action::CloseDiff(view.owner));
                            }
                        }
                    }
                    whole_file_button(ui, view, settings, actions);
                    whitespace_button(ui, view, settings, actions);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let (rect, _) = ui.allocate_exact_size(vec2(18.0, 30.0), Sense::hover());
                        paint_change_letter(ui, rect.left(), rect.center().y, letter);
                        let small = |text: &str, fg| {
                            ui.painter()
                                .layout_no_wrap(text.to_owned(), theme::small(), fg)
                        };
                        let side = small(side, color::text_faint());
                        let stats = small(&stats, color::text_weak());
                        let gap = ui.spacing().item_spacing.x;
                        let room =
                            ui.available_width() - side.size().x - stats.size().x - 3.0 * gap;
                        let path = elided_path(
                            ui,
                            &path,
                            theme::semibold(theme::BODY_SIZE),
                            color::text(),
                            room.max(80.0),
                        );
                        ui.label(path);
                        ui.label(side);
                        ui.label(stats);
                    });
                });
            });
        });
}

/// "Whole file" / "Changes only", for diffs that have unchanged lines to
/// show.
pub fn whole_file_button(ui: &mut Ui, view: &DiffView, settings: &Settings, actions: &mut Actions) {
    if view.gaps.is_none() {
        return;
    }
    let (label, tip) = if settings.whole_file {
        (
            "Changes only",
            "Show only the changes and a few lines around them",
        )
    } else {
        ("Whole file", "Show every line of the file")
    };
    if button(ui, label, ButtonKind::Secondary, true)
        .on_hover_text(settings.keys.tip(tip, Command::WholeFile))
        .clicked()
    {
        actions.app(AppAction::ToggleWholeFile);
    }
}

/// "Hide whitespace" / "Show whitespace", for text diffs. It follows the
/// setting, not the shown diff, so it reads right while a diff reloads.
pub fn whitespace_button(ui: &mut Ui, view: &DiffView, settings: &Settings, actions: &mut Actions) {
    if view.diff.as_ref().is_some_and(|d| d.binary) {
        return;
    }
    let hidden = settings.ignore_whitespace;
    let (label, tip) = if hidden {
        let tip = if view.staging.is_some() {
            "Show changes that only touch spaces, tabs or indentation. \
             Single lines and hunks can be staged again then."
        } else {
            "Show changes that only touch spaces, tabs or indentation"
        };
        ("Show whitespace", tip)
    } else {
        let tip = if view.staging.is_some() {
            "Hide changes that only touch spaces, tabs or indentation. \
             Until you show them again, only whole files can be staged."
        } else {
            "Hide changes that only touch spaces, tabs or indentation"
        };
        ("Hide whitespace", tip)
    };
    if button(ui, label, ButtonKind::Secondary, true)
        .on_hover_text(tip)
        .clicked()
    {
        actions.app(AppAction::ToggleIgnoreWhitespace);
    }
}

fn selection_bar(ui: &mut Ui, view: &DiffView, can: &Can, actions: &mut Actions) {
    Panel::bottom("diff-selection")
        .frame(
            Frame::new()
                .fill(color::selected_row_bg())
                .inner_margin(Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let n = view.selection.len();
                ui.label(
                    RichText::new(format!("{} selected", plural(n, "line", "lines")))
                        .font(theme::semibold(theme::BODY_SIZE))
                        .color(color::text()),
                );
                ui.label(
                    RichText::new("Shift-click or drag to select more · Esc clears")
                        .color(color::text_faint())
                        .size(theme::SMALL_SIZE),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    match view.line_staging() {
                        Some(Staging::Staged) => {
                            if can
                                .why_not(button(ui, "Unstage lines", ButtonKind::Primary, can.ok))
                                .clicked()
                            {
                                actions.extend(view.change_lines(LineOp::Unstage, None));
                            }
                        }
                        Some(Staging::Unstaged) => {
                            if can
                                .why_not(button(ui, "Stage lines", ButtonKind::Primary, can.ok))
                                .clicked()
                            {
                                actions.extend(view.change_lines(LineOp::Stage, None));
                            }
                            if can
                                .why_not(button(
                                    ui,
                                    "Discard lines…",
                                    ButtonKind::Secondary,
                                    can.ok,
                                ))
                                .clicked()
                                && let Some(action) = view.change_lines(LineOp::Discard, None)
                            {
                                actions.push(Action::Ask(Box::new(Confirm {
                                    title: "Discard the selected lines?".to_owned(),
                                    body: format!(
                                        "{} in {} will be reverted. This cannot be undone.",
                                        plural(n, "selected line", "selected lines"),
                                        view.key.path
                                    ),
                                    confirm_label: "Discard lines".to_owned(),
                                    action,
                                })));
                            }
                        }
                        // Read-only diffs select no lines.
                        None => {}
                    }
                    if button(ui, "Clear", ButtonKind::Secondary, true).clicked() {
                        actions.push(Action::ClearLines);
                    }
                });
            });
        });
}

fn lines(
    ui: &mut Ui,
    view: &DiffView,
    diff: &FileDiff,
    can: &Can,
    wrap: bool,
    marks: Option<&Marks>,
    actions: &mut Actions,
) {
    let width = ui.available_width() - ui.spacing().scroll.allocated_width();
    let blocks = blocks(ui, marks, width);
    let text_x = text_x(false);
    let wrap_width = wrap.then_some(wrap_width(width, false));
    let char_width = char_width(ui);
    let painter = ui.painter().clone();
    let layout = layout(diff, view.gaps.as_deref(), view.line_staging().is_some());
    let rows = rows(diff, &layout, &blocks, false, |at| {
        line_rows(&painter, view, diff, at, wrap_width, char_width)
    });
    let content_width = if wrap {
        width
    } else {
        (text_x + longest_line(diff) as f32 * char_width + 40.0).max(width)
    };

    ui.spacing_mut().item_spacing.y = 0.0;
    let scroll = if wrap {
        ScrollArea::vertical()
    } else {
        ScrollArea::both()
    };
    scroll
        .id_salt(("diff-scroll", &view.key.path))
        .auto_shrink([false, false])
        .show_rows(ui, ROW, rows.len(), |ui, range| {
            let p = pointer(ui);
            for row in &rows[range] {
                let (rect, _) = ui.allocate_exact_size(vec2(content_width, ROW), Sense::hover());
                match *row {
                    Row::Gap(g) => gap_row(ui, rect, view, g, actions),
                    Row::Hunk(h) => hunk_row(ui, rect, view, diff, h, can, actions),
                    Row::Comment(b, part) => comment_row(ui, rect, &blocks[b], part, actions),
                    Row::Lines(None, None, _) => {}
                    Row::Lines(left, right, part) => {
                        let at = left.or(right).expect("one side");
                        let line = &diff.hunks[at.0].lines[at.1];
                        // Review picks lines to comment on; File status
                        // selects them to stage.
                        let editable = marks.is_none() && view.line_staging().is_some();
                        let selected = editable && view.selection.contains(&at);
                        paint_line(
                            ui, rect, view, line, at, part, text_x, wrap_width, selected, editable,
                        );
                        let hovered = ui.rect_contains_pointer(rect) && ui.is_rect_visible(rect);
                        if let Some(marks) = marks {
                            if marks.pick.is_some_and(|p| p.contains(at, line.kind)) {
                                paint_picked(ui, rect);
                            }
                            if hovered {
                                pick_on_hover(ui, marks, at, None, p, actions);
                            }
                        } else if editable && line.is_change() && hovered {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            if p.pressed {
                                actions.push(Action::ClickLine {
                                    hunk: at.0,
                                    line: at.1,
                                    shift: p.shift,
                                });
                            } else if p.down && view.anchor.is_some_and(|a| a != at) {
                                actions.push(Action::DragLine {
                                    hunk: at.0,
                                    line: at.1,
                                });
                            }
                        }
                    }
                }
            }
        });
}

fn hunk_row(
    ui: &mut Ui,
    rect: Rect,
    view: &DiffView,
    diff: &FileDiff,
    h: usize,
    can: &Can,
    actions: &mut Actions,
) {
    paint_hunk_header(ui, rect, &diff.hunks[h], GUTTER);

    let Some(staging) = view.line_staging() else {
        return;
    };
    // Buttons stick to the visible right edge, not the scrolled content.
    let right = ui.clip_rect().right().min(rect.right()) - 8.0;
    let mut x = right;
    let mut small = |label: &str, op: LineOp| {
        let text = small_galley(ui, label);
        let w = text.size().x + 16.0;
        x -= w;
        let r = Rect::from_min_size(pos2(x, rect.top() + 2.0), vec2(w, ROW - 4.0));
        x -= 6.0;
        let id = ui.scope_id().with(("hunk-btn", h, label));
        let discard = op == LineOp::Discard;
        let response = small_button(ui, r, id, text, can.ok, discard);
        if can.why_not(response).clicked()
            && can.ok
            && let Some(action) = view.change_lines(op, Some(h))
        {
            actions.push(if discard {
                Action::Ask(Box::new(Confirm {
                    title: "Discard this hunk?".to_owned(),
                    body: format!(
                        "The changes in this hunk of {} will be reverted. This cannot be undone.",
                        view.key.path
                    ),
                    confirm_label: "Discard hunk".to_owned(),
                    action,
                }))
            } else {
                action
            });
        }
    };
    match staging {
        Staging::Staged => small("Unstage hunk", LineOp::Unstage),
        Staging::Unstaged => {
            small("Stage hunk", LineOp::Stage);
            small("Discard hunk", LineOp::Discard);
        }
    }
}

/// "@@ -1,4 +1,5 @@ fn main", at `x` in `rect`.
fn paint_hunk_header(ui: &Ui, rect: Rect, hunk: &Hunk, x: f32) {
    let painter = ui.painter();
    painter.rect_filled(rect, 0, color::sidebar_bg());
    let header = format!(
        "@@ -{},{} +{},{} @@ {}",
        hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count, hunk.section
    );
    let galley = painter.layout_no_wrap(header, theme::mono(), color::text_faint());
    paint_galley_left(painter, rect.left() + x, rect.center().y, galley);
}

/// A label for [`small_button`], which picks its color.
fn small_galley(ui: &Ui, label: &str) -> Arc<Galley> {
    ui.painter()
        .layout_no_wrap(label.to_owned(), theme::small(), Color32::PLACEHOLDER)
}

/// A small button inside a diff row.
fn small_button(
    ui: &mut Ui,
    r: Rect,
    id: egui::Id,
    text: Arc<Galley>,
    enabled: bool,
    danger: bool,
) -> egui::Response {
    let response = ui.interact(r, id, Sense::click());
    let fill = if response.hovered() && enabled {
        color::control_hover_bg()
    } else {
        color::control_bg()
    };
    let fg = match (enabled, danger) {
        (false, _) => color::text_faint(),
        (true, true) => color::removed(),
        (true, false) => color::text(),
    };
    ui.painter().rect(
        r,
        4,
        fill,
        Stroke::new(1.0, color::control_border()),
        StrokeKind::Inside,
    );
    ui.painter()
        .galley(r.center() - text.size() / 2.0, text, fg);
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

/// Hidden unchanged lines: "42 unchanged lines" with buttons that show
/// 20 more below the hunk above (↓), 20 more above the hunk below (↑), or
/// all of them. The label and buttons stay at the visible left edge.
fn gap_row(ui: &mut Ui, rect: Rect, view: &DiffView, g: usize, actions: &mut Actions) {
    let Some(gap) = view.gaps.as_ref().and_then(|gaps| gaps.get(g)) else {
        return;
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 0, color::muted_bg());
    let n = gap.len();
    let label = plural(n as usize, "unchanged line", "unchanged lines");
    let galley = painter.layout_no_wrap(label, theme::small(), color::text_faint());
    let left = ui.clip_rect().left().max(rect.left()) + GUTTER;
    let mut x = left + galley.size().x + 12.0;
    paint_galley_left(painter, left, rect.center().y, galley);

    let lines = gap.lines.clone();
    let mut buttons = Vec::new();
    if n > STEP {
        if !gap.at_start() {
            buttons.push((
                format!("↓ {STEP}"),
                lines.start..lines.start + STEP,
                "Show more lines below the change above",
            ));
        }
        if !gap.at_end() {
            buttons.push((
                format!("↑ {STEP}"),
                lines.end - STEP..lines.end,
                "Show more lines above the change below",
            ));
        }
    }
    let all = if n > STEP {
        format!("Show all {n}")
    } else {
        "Show".to_owned()
    };
    buttons.push((all, lines, "Show all hidden lines here"));
    for (label, lines, tip) in buttons {
        let text = small_galley(ui, &label);
        let w = text.size().x + 16.0;
        let r = Rect::from_min_size(pos2(x, rect.top() + 2.0), vec2(w, ROW - 4.0));
        x += w + 6.0;
        let id = ui.scope_id().with(("gap-btn", g, &label));
        if small_button(ui, r, id, text, true, false)
            .on_hover_text(tip)
            .clicked()
        {
            actions.push(Action::ShowLines {
                owner: view.owner,
                key: view.key.clone(),
                new: gap.in_new(&lines),
                old: lines,
            });
        }
    }
}

/// Row `part` of the line at `at` in the unified view, its text at `text_x`.
/// The gutter shows on its first row only.
#[allow(clippy::too_many_arguments)]
fn paint_line(
    ui: &Ui,
    rect: Rect,
    view: &DiffView,
    line: &Line,
    at: At,
    part: usize,
    text_x: f32,
    wrap: Option<f32>,
    selected: bool,
    selectable: bool,
) {
    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    if let Some(tint) = tint(line.kind) {
        let strength = if selected { 0.22 } else { 0.09 };
        painter.rect_filled(rect, 0, color::app_bg().lerp_to_gamma(tint, strength));
    }
    let y = rect.center().y;
    let first = part == 0;

    // Selection box in the gutter.
    if line.is_change() && selectable && first {
        let b = Rect::from_center_size(pos2(rect.left() + GUTTER / 2.0, y), vec2(12.0, 12.0));
        paint_check(&painter, b, selected, ui.rect_contains_pointer(rect));
    }

    let num = |n: Option<u32>, right: f32| {
        if let Some(n) = n {
            painter.text(
                pos2(right, y),
                Align2::RIGHT_CENTER,
                n.to_string(),
                theme::mono(),
                color::text_faint(),
            );
        }
    };
    let (marker, fg) = match line.kind {
        Kind::Added => ("+", color::added()),
        Kind::Removed => ("−", color::removed()),
        Kind::Context => ("", color::text_faint()),
    };
    if first {
        num(line.old_no, rect.left() + GUTTER + NUM - 6.0);
        num(line.new_no, rect.left() + GUTTER + 2.0 * NUM - 6.0);
        painter.text(
            pos2(rect.left() + GUTTER + 2.0 * NUM + 4.0, y),
            Align2::LEFT_CENTER,
            marker,
            theme::mono(),
            fg,
        );
    }

    let code = paint_code(&painter, rect, text_x, view, line, at, part, wrap);
    if line.no_newline {
        painter.text(
            code.end + vec2(8.0, 0.0),
            Align2::LEFT_CENTER,
            "no newline at end of file",
            theme::small(),
            color::text_faint(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tab_indented_lines_get_room_for_their_tabs() {
        let diff = FileDiff {
            hunks: vec![graft_core::diff::Hunk {
                lines: vec![graft_core::diff::Line {
                    kind: Kind::Added,
                    old_no: None,
                    new_no: Some(1),
                    content: b"\t\t\tx".to_vec(),
                    no_newline: false,
                }],
                old_start: 0,
                old_count: 0,
                new_start: 1,
                new_count: 1,
                section: String::new(),
            }],
            ..Default::default()
        };
        assert_eq!(longest_line(&diff), 13, "three tabs of four, then x");
    }

    #[test]
    fn a_wrapped_pair_takes_the_rows_of_its_longer_side() {
        let line = |kind, text: &str| graft_core::diff::Line {
            kind,
            old_no: None,
            new_no: None,
            content: text.as_bytes().to_vec(),
            no_newline: false,
        };
        let diff = FileDiff {
            hunks: vec![graft_core::diff::Hunk {
                old_start: 1,
                old_count: 2,
                new_start: 1,
                new_count: 2,
                section: String::new(),
                lines: vec![
                    line(Kind::Context, "same"),
                    line(Kind::Removed, "a long old line"),
                    line(Kind::Added, "new"),
                ],
            }],
            ..Default::default()
        };
        let layout = layout(&diff, None, false);
        let rows = rows(
            &diff,
            &layout,
            &[],
            true,
            |(_, l)| if l == 1 { 3 } else { 1 },
        );
        let shape: Vec<String> = rows
            .iter()
            .map(|row| match row {
                Row::Gap(g) => format!("gap {g}"),
                Row::Hunk(h) => format!("hunk {h}"),
                Row::Lines(old, new, part) => format!("{old:?} {new:?} {part}"),
                Row::Comment(b, part) => format!("comment {b} {part}"),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "hunk 0",
                "Some((0, 0)) Some((0, 0)) 0",
                "Some((0, 1)) Some((0, 2)) 0",
                "Some((0, 1)) Some((0, 2)) 1",
                "Some((0, 1)) Some((0, 2)) 2",
            ]
        );
    }

    #[test]
    fn long_lines_are_cut_for_display() {
        assert_eq!(shown("short".into()), ("short".to_owned(), 5));
        let long = "é".repeat(MAX_SHOWN_CHARS + 5);
        let (text, kept) = shown(long);
        assert_eq!(kept, MAX_SHOWN_CHARS * 2);
        assert!(text.ends_with("… 5 more characters"), "{text}");
    }
}
