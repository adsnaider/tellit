//! Unified and split text diff viewer with context expansion, word highlighting, and inline review threads.

extern crate alloc;

pub(crate) mod expanded;
pub(crate) mod split;
pub(crate) mod word_highlight;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;
use std::collections::{HashMap, HashSet};

use leptos::prelude::*;
use leptos::task::spawn_local;
use tellit_types::{
    CommentSide, DiffFile, DiffLineKind, FileStatus, JjCommentThread, LineRangeSpec,
};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::JsFuture;

use crate::components::comments::{
    CommentComposer, CommentReplyEvent, CommentSubmitEvent, CommentThreadCard,
};
use crate::components::file_list::status_badge_class;
use crate::components::image_diff::ImageDiffBody;
use crate::components::is_plain_primary_click;
use crate::components::markdown_diff::scroll_anchor::{
    TabScrollAnchor, clear_chunk_content_visibility_overrides, finish_code_scroll_restore,
    force_chunks_content_visibility_visible, required_window_limit_for_line,
    restore_tab_scroll_anchor, switch_markdown_tab,
};
use crate::components::markdown_diff::{MarkdownPreviewBody, MarkdownTab};
use crate::state::{self, AutoCollapseReason, DiffViewMode};

use expanded::{
    DEFAULT_EXPAND_COUNT, ExpandEdge, ExpandedLinesMap, FileExpandedState, GapBounds, GapSlice,
    HiddenGap, MergedChunk, compute_auto_expand_plan, has_hidden_context, matches_surviving_gap,
    merge_chunks_for_file, supports_expansion,
};
use split::{SideBySideRow, pair_side_by_side_rows};
use word_highlight::render_code_line;

const COMMIT_MESSAGE_PATH: &str = "Commit Message";

/// Total merged line count above which an expanded file renders progressively in chunks.
pub const LARGE_FILE_WINDOW_THRESHOLD: usize = 500;
/// Initial line budget and incremental step size when progressively rendering a large file.
pub const CHUNK_WINDOW_STEP_LINES: usize = 150;

/// Progressive rendering budget across merged chunks of a large file diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkWindowPlan {
    /// Maximum number of rows/lines to render from each merged chunk (`0` skips the chunk).
    pub chunk_limits: Vec<usize>,
    /// Total renderable rows/lines across all chunks in the file.
    pub total_lines: usize,
    /// Number of rows/lines rendered in the current window.
    pub shown_lines: usize,
    /// Remaining unrendered rows/lines deferred behind `"Show more"` / `"Show all"`.
    pub remaining_lines: usize,
}

/// Computes per-chunk render limits for `chunk_row_counts` under `visible_limit`, gating
/// progressive windowing on `total_merged_lines > LARGE_FILE_WINDOW_THRESHOLD`.
///
/// Split view pairs delete and add runs into fewer rows than source lines, so gating on
/// `total_merged_lines` avoids bypassing progressive rendering on large replacement hunks.
#[must_use]
pub fn compute_chunk_window(
    chunk_row_counts: &[usize],
    total_merged_lines: usize,
    visible_limit: usize,
) -> ChunkWindowPlan {
    let total_rows: usize = chunk_row_counts.iter().copied().sum();
    if total_merged_lines <= LARGE_FILE_WINDOW_THRESHOLD || visible_limit >= total_rows {
        return ChunkWindowPlan {
            chunk_limits: chunk_row_counts.to_vec(),
            total_lines: total_rows,
            shown_lines: total_rows,
            remaining_lines: 0,
        };
    }

    let mut budget = visible_limit;
    let mut chunk_limits = Vec::with_capacity(chunk_row_counts.len());
    let mut shown_lines = 0usize;
    for &count in chunk_row_counts {
        let take = count.min(budget);
        chunk_limits.push(take);
        budget = budget.saturating_sub(take);
        shown_lines = shown_lines.saturating_add(take);
    }

    ChunkWindowPlan {
        chunk_limits,
        total_lines: total_rows,
        shown_lines,
        remaining_lines: total_rows.saturating_sub(shown_lines),
    }
}

/// Event emitted when the user submits a new inline or file-level review comment.
#[derive(Clone)]
pub struct CreateThreadEvent {
    /// Repository-relative file path (or `"Commit Message"`).
    pub file_path: String,
    /// Diff side (`Old` or `New`) where the line range was selected.
    pub side: CommentSide,
    /// Inclusive 1-based line range, or `None` for whole-file comments.
    pub line_range: Option<LineRangeSpec>,
    /// Comment Markdown content.
    pub body: String,
    /// Completion callback passed back from [`CommentComposer`].
    pub on_done: Callback<Result<(), String>>,
}

/// Specific hidden-context expansion or collapse operation requested for a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpandAction {
    /// Manually reveal a concrete gap slice from an `ExpandBar` button click.
    RevealGapSlice {
        /// Gap slice to mark revealed in [`FileExpandedState`].
        slice: GapSlice,
        /// Inclusive 1-based target-file line range needed to render `slice`.
        new_line_range: (u32, u32),
        /// Inclusive 1-based base-file line range needed as fallback.
        old_line_range: (u32, u32),
    },
    /// Automatically reveal context around unresolved inline comments outside visible diff hunks.
    AutoCommentContext {
        /// Coalesced gap slices covering unresolved comments and surrounding context.
        slices: Vec<GapSlice>,
        /// Bounding inclusive 1-based target-file line range needed across `slices`.
        new_line_range: (u32, u32),
        /// Bounding inclusive 1-based base-file line range needed across `slices`.
        old_line_range: (u32, u32),
        /// Unresolved thread keys `(side, start, end)` recorded as attempted to prevent duplicate fetches.
        attempt_keys: Vec<(CommentSide, u32, u32)>,
    },
    /// Reveal every hidden context gap in the file in a single highlighted fetch.
    ExpandEntireFile,
    /// Collapse all manually expanded context back to diff hunks (preserving auto-expanded comments).
    CollapseManualContext,
}

/// Request emitted to expand or collapse hidden context lines on a diff file.
#[derive(Clone)]
pub struct ExpandLinesEvent {
    /// Diff file descriptor needing context changes.
    pub file: Arc<DiffFile>,
    /// Expansion or collapse operation to apply.
    pub action: ExpandAction,
}

/// Active line-range drag state for one diff card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineSelectionDrag {
    /// Diff side (`Old` or `New`) anchored by the drag start.
    pub side: CommentSide,
    /// 1-based line number where dragging began.
    pub anchor_line: u32,
    /// 1-based line number currently under the pointer.
    pub current_line: u32,
}

/// Active inline comment composer anchored to a line range inside one diff card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveComposer {
    /// Diff side (`Old` or `New`) where the comment attaches.
    pub side: CommentSide,
    /// Inclusive 1-based line range covered by the comment.
    pub range: LineRangeSpec,
    /// Extracted source code lines shown as context inside the composer.
    pub code_snippet: String,
}

/// Parses a `data-gutter-side` DOM attribute value (`"old"` / `"new"`).
#[must_use]
pub fn parse_comment_side(raw: &str) -> Option<CommentSide> {
    match raw {
        "old" => Some(CommentSide::Old),
        "new" => Some(CommentSide::New),
        _ => None,
    }
}

/// Returns `true` when `raw` is a hex commit OID or a legacy hex prefix of at least 6 characters.
fn is_hex_commit_ref(raw: &str) -> bool {
    (6..=64).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Returns `true` when two hex commit IDs refer to the same commit, rejecting non-hex refs.
///
/// Matches exact 40- or 64-character OIDs case-insensitively and allows legacy short hex prefixes
/// (at least 6 characters) stored under `.tellit/<change_id>/<commit_id>/`.
fn commit_oid_matches(a: &str, b: &str) -> bool {
    if !is_hex_commit_ref(a) || !is_hex_commit_ref(b) {
        return false;
    }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    longer
        .get(..shorter.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(shorter))
}

/// Returns `true` when `thread` should appear inline for a diff between `base_commit` and `target_commit`.
///
/// Unresolved threads are always shown inline. Resolved threads appear inline only when
/// `show_resolved_inline` is enabled and the thread was written on `base_commit` or `target_commit`.
#[must_use]
pub fn is_thread_visible_inline(
    thread: &JjCommentThread,
    show_resolved_inline: bool,
    base_commit: &str,
    target_commit: &str,
) -> bool {
    if !thread.resolved {
        return true;
    }
    if !show_resolved_inline {
        return false;
    }
    commit_oid_matches(&thread.commit_id, base_commit)
        || commit_oid_matches(&thread.commit_id, target_commit)
}

/// Extracts the newline-joined source snippet for `range` on `side` across `file` and its expanded lines.
#[must_use]
pub fn extract_snippet_for_file(
    file: &Arc<DiffFile>,
    exp_state: Option<&FileExpandedState>,
    side: CommentSide,
    range: LineRangeSpec,
) -> String {
    let merged = merge_chunks_for_file(file, exp_state);
    extract_snippet_across_merged(&merged, side, range)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandBarPosition {
    Top,
    Middle,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreRafKind {
    MarkdownTab,
    ExpandBar,
}

/// Scroll anchor captured from a clicked `ExpandBar` before a partial context expansion.
#[derive(Debug, Clone, Copy, PartialEq)]
struct ExpandBarScrollAnchor {
    /// Expected inclusive 1-based line bounds of the surviving hidden gap after expansion.
    expected_gap: GapBounds,
    /// Edge from which lines were revealed, used as a fallback selector if the far end splits.
    edge: ExpandEdge,
    /// Target vertical offset of the `ExpandBar` top edge relative to `.diff-main`'s top edge.
    viewport_offset: f64,
}

/// Computes the clamped viewport offset of a clicked `ExpandBar` relative to `.diff-main`'s top.
///
/// Preserves the exact clicked position whenever the bar's top edge lies below `.diff-card__header`
/// and inside `.diff-main`, clamps below the sticky header if tucked behind it, and brings a
/// bar completely below `.diff-main` into view. Returns `None` when `bar_height <= 0.0`.
#[must_use]
fn compute_expand_bar_viewport_offset(
    bar_top: f64,
    bar_height: f64,
    main_top: f64,
    main_bottom: f64,
    header_bottom: f64,
) -> Option<f64> {
    if bar_height <= 0.0 {
        return None;
    }
    let visible_top = main_top.max(header_bottom);
    let clamped_top = if bar_top < visible_top {
        visible_top
    } else if bar_top >= main_bottom {
        (main_bottom - bar_height).max(visible_top)
    } else {
        bar_top
    };
    Some(clamped_top - main_top)
}

/// Computes the updated `.diff-main.scroll_top` that returns `bar_top` to
/// `main_top + viewport_offset`, or `None` when already within `tolerance_px`.
#[must_use]
fn compute_expand_bar_target_scroll_top(
    current_scroll_top: f64,
    bar_top: f64,
    main_top: f64,
    viewport_offset: f64,
    tolerance_px: f64,
) -> Option<f64> {
    let desired_top = main_top + viewport_offset;
    let delta = bar_top - desired_top;
    if delta.abs() <= tolerance_px {
        return None;
    }
    Some((current_scroll_top + delta).max(0.0))
}

fn merged_chunks_has_surviving_gap(
    merged_chunks: &[MergedChunk],
    use_old: bool,
    anchor: ExpandBarScrollAnchor,
) -> bool {
    merged_chunks.iter().any(|mc| {
        mc.before_gap
            .and_then(|g| g.line_bounds(use_old))
            .is_some_and(|b| matches_surviving_gap(b, anchor.expected_gap, anchor.edge))
            || mc
                .after_gap
                .and_then(|g| g.line_bounds(use_old))
                .is_some_and(|b| matches_surviving_gap(b, anchor.expected_gap, anchor.edge))
    })
}

fn capture_expand_bar_scroll_anchor(
    card_el: &web_sys::Element,
    bar_el: &web_sys::Element,
    expected_gap: GapBounds,
    edge: ExpandEdge,
) -> Option<ExpandBarScrollAnchor> {
    let main_el = card_el.closest(".diff-main").ok().flatten()?;
    let main_rect = main_el.get_bounding_client_rect();
    let bar_rect = bar_el.get_bounding_client_rect();
    let header_bottom = card_el
        .query_selector(".diff-card__header")
        .ok()
        .flatten()
        .map_or(main_rect.top(), |h| h.get_bounding_client_rect().bottom());
    let viewport_offset = compute_expand_bar_viewport_offset(
        bar_rect.top(),
        bar_rect.height(),
        main_rect.top(),
        main_rect.bottom(),
        header_bottom,
    )?;
    Some(ExpandBarScrollAnchor {
        expected_gap,
        edge,
        viewport_offset,
    })
}

fn find_surviving_expand_bar(
    card_el: &web_sys::Element,
    anchor: ExpandBarScrollAnchor,
) -> Option<web_sys::Element> {
    let exact_selector = alloc::format!(
        ".expand-bar[data-gap-start=\"{}\"][data-gap-end=\"{}\"]",
        anchor.expected_gap.start,
        anchor.expected_gap.end,
    );
    if let Ok(Some(el)) = card_el.query_selector(&exact_selector) {
        return Some(el);
    }
    let fallback_selector = match anchor.edge {
        ExpandEdge::FromStart => {
            alloc::format!(
                ".expand-bar[data-gap-start=\"{}\"]",
                anchor.expected_gap.start
            )
        }
        ExpandEdge::FromEnd => {
            alloc::format!(".expand-bar[data-gap-end=\"{}\"]", anchor.expected_gap.end)
        }
    };
    card_el.query_selector(&fallback_selector).ok().flatten()
}

fn align_expand_bar(
    main_el: &web_sys::Element,
    bar_el: &web_sys::Element,
    anchor: ExpandBarScrollAnchor,
) {
    if !bar_el.is_connected() {
        return;
    }
    let bar_rect = bar_el.get_bounding_client_rect();
    if bar_rect.height() <= 0.0 {
        return;
    }
    let main_top = main_el.get_bounding_client_rect().top();
    if let Some(target) = compute_expand_bar_target_scroll_top(
        f64::from(main_el.scroll_top()),
        bar_rect.top(),
        main_top,
        anchor.viewport_offset,
        0.5,
    ) {
        main_el.set_scroll_top(target.round() as i32);
    }
}

/// Restores `.diff-main.scroll_top` so the surviving `ExpandBar` matching `anchor` stays pinned
/// at its pre-click offset.
///
/// Returns `true` when `.diff-chunk-wrapper` elements had `content-visibility: auto` temporarily
/// overridden so the caller can release the override and run a 1-frame residual correction pass.
fn restore_expand_bar_scroll(card_el: &web_sys::Element, anchor: ExpandBarScrollAnchor) -> bool {
    let forced_chunks = force_chunks_content_visibility_visible(card_el);
    let Ok(Some(main_el)) = card_el.closest(".diff-main") else {
        if forced_chunks {
            clear_chunk_content_visibility_overrides(card_el);
        }
        return false;
    };
    let Some(bar_el) = find_surviving_expand_bar(card_el, anchor) else {
        if forced_chunks {
            clear_chunk_content_visibility_overrides(card_el);
        }
        return false;
    };

    align_expand_bar(&main_el, &bar_el, anchor);
    // Re-check immediately in case setting `scroll_top` changed scrollbar/layout metrics.
    align_expand_bar(&main_el, &bar_el, anchor);

    forced_chunks
}

/// Releases temporary `.diff-chunk-wrapper` `content-visibility` overrides after the restore
/// frame paints and corrects any residual `ExpandBar` drift.
fn finish_expand_bar_scroll_restore(card_el: &web_sys::Element, anchor: ExpandBarScrollAnchor) {
    clear_chunk_content_visibility_overrides(card_el);
    let Ok(Some(main_el)) = card_el.closest(".diff-main") else {
        return;
    };
    if let Some(bar_el) = find_surviving_expand_bar(card_el, anchor) {
        align_expand_bar(&main_el, &bar_el, anchor);
    }
}

/// Tracks an active two-frame scroll restoration `requestAnimationFrame` chain on a diff card,
/// ensuring temporary `content-visibility: visible` overrides are always released on completion,
/// cancellation, or unmount.
#[derive(Clone, Copy)]
struct ScrollRestoreState {
    card_ref: NodeRef<leptos::html::Article>,
    raf_id: StoredValue<Option<i32>, LocalStorage>,
    raf_kind: StoredValue<Option<RestoreRafKind>, LocalStorage>,
    raf_cb: StoredValue<Option<Closure<dyn FnMut()>>, LocalStorage>,
    chunks_cv_overridden: StoredValue<bool, LocalStorage>,
}

impl ScrollRestoreState {
    fn new(card_ref: NodeRef<leptos::html::Article>) -> Self {
        Self {
            card_ref,
            raf_id: StoredValue::new_local(None),
            raf_kind: StoredValue::new_local(None),
            raf_cb: StoredValue::new_local(None),
            chunks_cv_overridden: StoredValue::new_local(false),
        }
    }

    fn cancel(self) {
        let mut prev_id = None;
        let _ = self.raf_id.try_update_value(|slot| {
            prev_id = slot.take();
        });
        let _ = self.raf_kind.try_set_value(None);
        if let Some(id) = prev_id
            && let Some(window) = web_sys::window()
        {
            let _ = window.cancel_animation_frame(id);
        }
        let _ = self.raf_cb.try_set_value(None);
        if self.chunks_cv_overridden.try_get_value().unwrap_or(false) {
            let _ = self.chunks_cv_overridden.try_set_value(false);
            if let Some(article) = self.card_ref.try_get_untracked().flatten() {
                let el: &web_sys::Element = article.as_ref();
                if el.is_connected() {
                    clear_chunk_content_visibility_overrides(el);
                }
            }
        }
    }

    fn cancel_if(self, kind: RestoreRafKind) {
        if self.raf_kind.try_get_value().flatten() == Some(kind) {
            self.cancel();
        }
    }

    fn schedule<T: 'static>(
        self,
        kind: RestoreRafKind,
        restore: impl FnOnce(&web_sys::Element) -> Option<T> + 'static,
        finish: impl FnOnce(&web_sys::Element, T) + 'static,
    ) {
        self.cancel();
        let Some(window) = web_sys::window() else {
            return;
        };
        let mut restore_slot = Some(restore);
        let mut finish_slot = Some(finish);
        let cb = Closure::<dyn FnMut()>::new(move || {
            let _ = self.raf_id.try_set_value(None);
            let _ = self.raf_kind.try_set_value(None);
            let _current_cb = self.raf_cb.try_update_value(Option::take);
            let Some(restore_fn) = restore_slot.take() else {
                return;
            };
            let Some(article) = self.card_ref.try_get_untracked().flatten() else {
                return;
            };
            let el: &web_sys::Element = article.as_ref();
            if !el.is_connected() {
                return;
            }
            let Some(follow_up) = restore_fn(el) else {
                return;
            };
            let _ = self.chunks_cv_overridden.try_set_value(true);
            let Some(win) = web_sys::window() else {
                let _ = self.chunks_cv_overridden.try_set_value(false);
                clear_chunk_content_visibility_overrides(el);
                return;
            };
            let mut finish_fn_slot = finish_slot.take();
            let mut follow_up_slot = Some(follow_up);
            let finish_cb = Closure::<dyn FnMut()>::new(move || {
                let _ = self.raf_id.try_set_value(None);
                let _ = self.raf_kind.try_set_value(None);
                let _finish_self = self.raf_cb.try_update_value(Option::take);
                let _ = self.chunks_cv_overridden.try_set_value(false);
                if let (Some(finish_fn), Some(state), Some(art)) = (
                    finish_fn_slot.take(),
                    follow_up_slot.take(),
                    self.card_ref.try_get_untracked().flatten(),
                ) {
                    let card: &web_sys::Element = art.as_ref();
                    if card.is_connected() {
                        finish_fn(card, state);
                    }
                }
            });
            if let Ok(follow_id) = win.request_animation_frame(finish_cb.as_ref().unchecked_ref()) {
                let _ = self.raf_id.try_set_value(Some(follow_id));
                let _ = self.raf_kind.try_set_value(Some(kind));
                let _ = self.raf_cb.try_set_value(Some(finish_cb));
            } else {
                let _ = self.chunks_cv_overridden.try_set_value(false);
                clear_chunk_content_visibility_overrides(el);
            }
        });
        if let Ok(id) = window.request_animation_frame(cb.as_ref().unchecked_ref()) {
            self.raf_id.set_value(Some(id));
            self.raf_kind.set_value(Some(kind));
            self.raf_cb.set_value(Some(cb));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpandFileButtonState {
    Hidden,
    ExpandFile,
    CollapseContext,
}

const MAX_AUTO_EXPAND_WINDOW_LIMIT: usize = 2_000;

fn required_window_limit_for_side_line(
    merged_chunks: &[MergedChunk],
    mode: DiffViewMode,
    current_limit: usize,
    side: CommentSide,
    target_line: u32,
) -> Option<usize> {
    let total_merged_lines: usize = merged_chunks.iter().map(|mc| mc.lines.len()).sum();
    if total_merged_lines <= LARGE_FILE_WINDOW_THRESHOLD {
        return None;
    }

    let mut rows_before = 0usize;
    for mc in merged_chunks {
        match mode {
            DiffViewMode::Unified => {
                for (idx, line) in mc.iter_lines().enumerate() {
                    let matches = match side {
                        CommentSide::Old => {
                            line.kind != DiffLineKind::Add
                                && line.old_line_number == Some(target_line)
                        }
                        CommentSide::New => {
                            line.kind != DiffLineKind::Delete
                                && line.new_line_number == Some(target_line)
                        }
                    };
                    if matches {
                        let needed = rows_before.saturating_add(idx + 1);
                        return (needed > current_limit)
                            .then(|| needed.saturating_add(CHUNK_WINDOW_STEP_LINES));
                    }
                }
                rows_before = rows_before.saturating_add(mc.lines.len());
            }
            DiffViewMode::Split => {
                let rows = pair_side_by_side_rows(mc);
                for (idx, row) in rows.iter().enumerate() {
                    let matches = match side {
                        CommentSide::Old => {
                            row.old_line_idx
                                .and_then(|i| mc.line(i))
                                .and_then(|l| l.old_line_number)
                                == Some(target_line)
                        }
                        CommentSide::New => {
                            row.new_line_idx
                                .and_then(|i| mc.line(i))
                                .and_then(|l| l.new_line_number)
                                == Some(target_line)
                        }
                    };
                    if matches {
                        let needed = rows_before.saturating_add(idx + 1);
                        return (needed > current_limit)
                            .then(|| needed.saturating_add(CHUNK_WINDOW_STEP_LINES));
                    }
                }
                rows_before = rows_before.saturating_add(rows.len());
            }
        }
    }
    None
}

fn auto_window_floor_for_threads(
    merged_chunks: &[MergedChunk],
    mode: DiffViewMode,
    threads: &[JjCommentThread],
) -> usize {
    let total_merged_lines: usize = merged_chunks.iter().map(|mc| mc.lines.len()).sum();
    if total_merged_lines <= LARGE_FILE_WINDOW_THRESHOLD {
        return CHUNK_WINDOW_STEP_LINES;
    }
    let mut floor = CHUNK_WINDOW_STEP_LINES;
    for thread in threads {
        if thread.resolved {
            continue;
        }
        let Some(lr) = thread.line_range else {
            continue;
        };
        if let Some(needed) =
            required_window_limit_for_side_line(merged_chunks, mode, floor, thread.side, lr.end)
            && needed <= MAX_AUTO_EXPAND_WINDOW_LIMIT
        {
            floor = floor.max(needed);
        }
    }
    floor
}

fn next_window_limit_after_gap_expand(
    prev_total_merged: usize,
    prev_shown_rows: usize,
    current_limit: usize,
    revealed_count: usize,
) -> Option<usize> {
    let next_total_merged = prev_total_merged.saturating_add(revealed_count);
    if next_total_merged <= LARGE_FILE_WINDOW_THRESHOLD {
        return None;
    }
    let min_limit = prev_shown_rows.saturating_add(revealed_count);
    (min_limit > current_limit).then_some(min_limit)
}

fn compute_expand_file_button_state(
    file: &DiffFile,
    merged_chunks: &[MergedChunk],
    exp_state: Option<&FileExpandedState>,
    mode: DiffViewMode,
    current_window_limit: usize,
    auto_window_floor: usize,
) -> ExpandFileButtonState {
    if !file.chunks_loaded {
        return ExpandFileButtonState::Hidden;
    }
    let total_merged_lines: usize = merged_chunks.iter().map(|mc| mc.lines.len()).sum();
    let total_rows = if total_merged_lines <= LARGE_FILE_WINDOW_THRESHOLD {
        total_merged_lines
    } else if mode == DiffViewMode::Split {
        merged_chunks
            .iter()
            .map(|mc| pair_side_by_side_rows(mc).len())
            .sum()
    } else {
        total_merged_lines
    };
    let is_window_truncated =
        total_merged_lines > LARGE_FILE_WINDOW_THRESHOLD && current_window_limit < total_rows;
    let has_hidden_gaps =
        supports_expansion(file) && has_hidden_context(file, merged_chunks, exp_state);
    if has_hidden_gaps || is_window_truncated {
        return ExpandFileButtonState::ExpandFile;
    }
    let has_manual_gaps = exp_state.is_some_and(FileExpandedState::has_manual_expansion);
    let has_manual_window = total_merged_lines > LARGE_FILE_WINDOW_THRESHOLD
        && current_window_limit > auto_window_floor;
    if has_manual_gaps || has_manual_window {
        ExpandFileButtonState::CollapseContext
    } else {
        ExpandFileButtonState::Hidden
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitAlign {
    Left,
    Right,
    Full,
}

/// Pre-indexed inline review threads for `O(1)` per-row placement lookup.
#[derive(Debug, Default, PartialEq, Eq)]
struct ThreadIndex {
    by_side_and_end_line: HashMap<(CommentSide, u32), Vec<JjCommentThread>>,
}

impl ThreadIndex {
    fn from_threads(threads: &[JjCommentThread]) -> Self {
        let mut by_side_and_end_line: HashMap<(CommentSide, u32), Vec<JjCommentThread>> =
            HashMap::new();
        for thread in threads {
            if let Some(range) = thread.line_range {
                by_side_and_end_line
                    .entry((thread.side, range.end))
                    .or_default()
                    .push(thread.clone());
            }
        }
        Self {
            by_side_and_end_line,
        }
    }

    fn is_empty(&self) -> bool {
        self.by_side_and_end_line.is_empty()
    }

    fn at(&self, side: CommentSide, end_line: u32) -> &[JjCommentThread] {
        self.by_side_and_end_line
            .get(&(side, end_line))
            .map_or(&[], Vec::as_slice)
    }

    /// Returns all `(side, end_line)` keys whose thread lists differ between `self` and `other`.
    fn diff_keys(&self, other: &Self) -> Vec<(CommentSide, u32)> {
        let mut changed = Vec::new();
        for (key, threads) in &self.by_side_and_end_line {
            if other.by_side_and_end_line.get(key) != Some(threads) {
                changed.push(*key);
            }
        }
        for key in other.by_side_and_end_line.keys() {
            if !self.by_side_and_end_line.contains_key(key) {
                changed.push(*key);
            }
        }
        changed
    }

    fn unified_line_threads_for(
        &self,
        kind: DiffLineKind,
        old_line_number: Option<u32>,
        new_line_number: Option<u32>,
    ) -> Vec<JjCommentThread> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut matched = Vec::new();
        let mut seen_ids: HashSet<&str> = HashSet::new();

        let (primary_num, primary_side) = if kind == DiffLineKind::Delete {
            (old_line_number, CommentSide::Old)
        } else {
            (new_line_number, CommentSide::New)
        };

        if let Some(num) = primary_num {
            for thread in self.at(primary_side, num) {
                if seen_ids.insert(thread.id.as_str()) {
                    matched.push(thread.clone());
                }
            }
        }

        if kind == DiffLineKind::Context
            && let Some(old_num) = old_line_number
        {
            for thread in self.at(CommentSide::Old, old_num) {
                if seen_ids.insert(thread.id.as_str()) {
                    matched.push(thread.clone());
                }
            }
        }

        matched
    }
}

/// Per-`(side, end_line)` reactive notifier that wakes only inline thread slots whose threads changed.
#[derive(Default)]
struct ThreadSlotNotifier {
    triggers: HashMap<(CommentSide, u32), ArcTrigger>,
}

impl ThreadSlotNotifier {
    fn track(&mut self, side: CommentSide, line: u32) {
        let trigger = self.triggers.entry((side, line)).or_default();
        trigger.track();
    }

    fn notify_changed(&self, changed: &[(CommentSide, u32)]) {
        for key in changed {
            if let Some(trigger) = self.triggers.get(key) {
                trigger.notify();
            }
        }
    }

    fn clear(&mut self) {
        self.triggers.clear();
    }
}

#[derive(Clone, Copy)]
struct ChunkRenderCtx {
    is_commit_msg: bool,
    composer_selector: StoredValue<Selector<Option<(CommentSide, u32)>>, LocalStorage>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    thread_index: Memo<Arc<ThreadIndex>>,
    thread_notifier: StoredValue<ThreadSlotNotifier, LocalStorage>,
    merged_chunks: Memo<Arc<Vec<MergedChunk>>>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
}

/// Navigation controls merged into [`TextDiffCard`]'s sticky header in single-file view.
#[derive(Clone, Copy)]
pub struct SingleFileHeaderProps {
    /// Target URL for returning to the change overview (`/c/<change_id>`).
    pub overview_url: Signal<String>,
    /// Human-readable file position counter such as `"3 / 330"`.
    pub position_label: Signal<String>,
    /// Path of the previous file in diff order, if any.
    pub prev_path: Signal<Option<String>>,
    /// Path of the next file in diff order, if any.
    pub next_path: Signal<Option<String>>,
    /// Navigates back to the change overview via SPA routing.
    pub on_back_to_overview: Callback<()>,
    /// Opens a sibling file path via SPA routing.
    pub on_open_file: Callback<String>,
    /// Marks the active file viewed and advances to the next unviewed file.
    pub on_viewed_and_next: Callback<String>,
}

/// Interactive diff card supporting Text, Markdown, Image views, expansion, drag selection, and threads.
#[component]
pub fn TextDiffCard(
    path: String,
    #[prop(into)] file: Signal<Arc<DiffFile>>,
    #[prop(into)] file_index: Signal<usize>,
    #[prop(into)] commits: Signal<(String, String)>,
    drag_state: RwSignal<Option<LineSelectionDrag>>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    md_tab: RwSignal<MarkdownTab>,
    pending_md_scroll: RwSignal<Option<TabScrollAnchor>>,
    #[prop(into)] is_near_viewport: Signal<bool>,
    #[prop(into)] loading_chunks: Signal<bool>,
    #[prop(into)] load_error: Signal<Option<String>>,
    visible_line_limit: RwSignal<usize>,
    #[prop(into)] all_threads: Signal<Vec<JjCommentThread>>,
    #[prop(into)] reviewed_files: Signal<HashSet<String>>,
    #[prop(into)] collapsed_files: Signal<HashSet<String>>,
    #[prop(into)] diff_mode: Signal<DiffViewMode>,
    #[prop(into)] show_resolved_inline: Signal<bool>,
    #[prop(into)] expanded_lines: Signal<ExpandedLinesMap>,
    #[prop(into)] expand_loading: Signal<bool>,
    #[prop(default = true)] show_collapse_toggle: bool,
    #[prop(optional)] single_file_header: Option<SingleFileHeaderProps>,
    on_register_card: Callback<(String, web_sys::Element)>,
    on_unregister_card: Callback<web_sys::Element>,
    on_request_file_diff: Callback<String>,
    on_window_expanded: Callback<()>,
    on_toggle_viewed: Callback<String>,
    on_toggle_collapse: Callback<String>,
    on_open_in_editor: Callback<(String, usize)>,
    on_prefetch_line_count: Callback<Arc<DiffFile>>,
    on_expand_lines: Callback<ExpandLinesEvent>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
) -> impl IntoView {
    let is_commit_msg = path == COMMIT_MESSAGE_PATH;
    let is_md = !is_commit_msg && state::is_markdown_file(&path);
    let is_img = !is_commit_msg && state::is_image_file(&path);
    let is_single_file = single_file_header.is_some();
    let path_for_id = state::file_element_id(&path);
    let path_attr = path.clone();
    let path_toggle_collapse = path.clone();
    let path_toggle_viewed = path.clone();
    let path_viewed_and_next = path.clone();
    let path_for_viewed = path.clone();
    let path_for_collapsed = path.clone();
    let path_for_threads = path.clone();
    let path_for_title = path.clone();
    let path_for_edit = path.clone();
    let path_for_exp = path.clone();
    let path_for_body = path.clone();
    let path_for_observe = path.clone();
    let path_for_lazy = path.clone();
    let path_for_retry = path.clone();

    let is_viewed_sig =
        Memo::new(move |_| reviewed_files.with(|set| set.contains(&path_for_viewed)));
    let is_collapsed_sig =
        Memo::new(move |_| collapsed_files.with(|set| set.contains(&path_for_collapsed)));

    let whole_file_composing = RwSignal::new(false);
    let md_full_ready = RwSignal::new(false);
    let pending_expand_scroll = RwSignal::new(Option::<ExpandBarScrollAnchor>::None);
    let card_ref = NodeRef::<leptos::html::Article>::new();
    let observed_el = StoredValue::new_local(Option::<web_sys::Element>::None);
    let marked_selection_els = StoredValue::new_local(Vec::<web_sys::Element>::new());
    let selection_sync_pending = StoredValue::new_local(false);
    let scroll_restore = ScrollRestoreState::new(card_ref);
    let last_commits = StoredValue::new_local(Option::<(String, String)>::None);

    Effect::new(move |_| {
        if let Some(article) = card_ref.get()
            && observed_el.with_value(Option::is_none)
        {
            let el: web_sys::Element = article.into();
            observed_el.set_value(Some(el.clone()));
            on_register_card.run((path_for_observe.clone(), el));
        }
    });
    on_cleanup(move || {
        scroll_restore.cancel();
        let _ = pending_md_scroll.try_set(None);
        let _ = pending_expand_scroll.try_set(None);
        let mut prev = None;
        let _ = observed_el.try_update_value(|slot| {
            prev = slot.take();
        });
        if let Some(el) = prev {
            on_unregister_card.run(el);
        }
    });

    // Hydrate summary-only files lazily once the card is both uncollapsed and near the viewport.
    Effect::new(move |_| {
        if is_collapsed_sig.get() || !is_near_viewport.get() {
            return;
        }
        let needs_load = file.with(|f| !f.chunks_loaded);
        if needs_load && !loading_chunks.get() && load_error.with(Option::is_none) {
            on_request_file_diff.run(path_for_lazy.clone());
        }
    });

    let visible_threads = Memo::new(move |_| {
        let show_resolved = show_resolved_inline.get();
        let (base_commit, target_commit) = commits.get();
        all_threads.with(|list| {
            list.iter()
                .filter(|t| {
                    t.file_path == path_for_threads
                        && is_thread_visible_inline(t, show_resolved, &base_commit, &target_commit)
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let total_thread_count = Memo::new(move |_| visible_threads.with(Vec::len));

    let file_exp_memo =
        Memo::new(move |_| expanded_lines.with(|map| map.get(&path_for_exp).cloned()));
    let merged_chunks_memo = Memo::new(move |_| {
        Arc::new(file.with(|f| file_exp_memo.with(|exp| merge_chunks_for_file(f, exp.as_ref()))))
    });

    let composer_selector = StoredValue::new_local(Selector::new(move || {
        active_composer.with(|c| c.as_ref().map(|c| (c.side, c.range.end)))
    }));
    let thread_index_memo = Memo::new(move |_| {
        visible_threads.with(|active_threads| Arc::new(ThreadIndex::from_threads(active_threads)))
    });
    let thread_notifier = StoredValue::new_local(ThreadSlotNotifier::default());
    let prev_thread_index = StoredValue::new_local(thread_index_memo.get_untracked());

    // Wake only the specific `(side, end_line)` inline slots whose threads changed so resolving,
    // reopening, replying, or adding comments never remounts `.diff-chunk-wrapper` tables.
    Effect::new(move |_| {
        let next_index = thread_index_memo.get();
        let changed = prev_thread_index.with_value(|prev| prev.diff_keys(&next_index));
        prev_thread_index.set_value(next_index);
        if !changed.is_empty() {
            thread_notifier.with_value(|n| n.notify_changed(&changed));
        }
    });

    // Defer `/api/line-count` until the card is uncollapsed, near the viewport, and hydrated.
    Effect::new(move |_| {
        if is_collapsed_sig.get() || (!is_single_file && !is_near_viewport.get()) {
            return;
        }
        let can_expand =
            file.with(|f| !is_commit_msg && !is_img && f.chunks_loaded && supports_expansion(f));
        let has_line_counts = file_exp_memo.with(|exp| {
            exp.as_ref()
                .is_some_and(|e| e.old_total_lines.is_some() || e.new_total_lines.is_some())
        });
        if can_expand && !has_line_counts {
            on_prefetch_line_count.run(file.get_untracked());
        }
    });

    // Apply drag/composer highlight classes directly to matching rows/cells on this card,
    // avoiding per-row reactive closures across thousands of diff lines.
    Effect::new(move |_| {
        let drag = drag_state.get();
        let comp = active_composer.get();

        if drag.is_none() && comp.is_none() {
            marked_selection_els.update_value(|els| {
                for el in els.drain(..) {
                    let list = el.class_list();
                    let _ = list.remove_2("line-row--drag-selected", "line-row--comment-selected");
                }
            });
            return;
        }

        // Only subscribe to layout/table re-renders while a drag or composer is active on this card.
        if is_collapsed_sig.get() {
            marked_selection_els.update_value(|els| {
                for el in els.drain(..) {
                    let list = el.class_list();
                    let _ = list.remove_2("line-row--drag-selected", "line-row--comment-selected");
                }
            });
            return;
        }
        diff_mode.track();
        merged_chunks_memo.track();
        visible_line_limit.track();

        if selection_sync_pending.get_value() {
            return;
        }
        selection_sync_pending.set_value(true);
        spawn_local(async move {
            let _ = JsFuture::from(js_sys::Promise::resolve(&JsValue::UNDEFINED)).await;
            let _ = selection_sync_pending.try_set_value(false);

            let _ = marked_selection_els.try_update_value(|els| {
                for el in els.drain(..) {
                    let list = el.class_list();
                    let _ = list.remove_2("line-row--drag-selected", "line-row--comment-selected");
                }
            });

            let drag_now = drag_state.try_get_untracked().flatten();
            let comp_now = active_composer.try_get_untracked().flatten();
            if drag_now.is_none() && comp_now.is_none() {
                return;
            }
            if is_collapsed_sig.try_get_untracked().unwrap_or(true) {
                return;
            }
            let Some(mode_now) = diff_mode.try_get_untracked() else {
                return;
            };
            let Some(article) = card_ref.get_untracked() else {
                return;
            };
            let article_el: &web_sys::Element = article.as_ref();
            let mut newly_marked = Vec::new();
            apply_selection_classes_to_card(
                article_el,
                mode_now,
                drag_now,
                comp_now.as_ref(),
                &mut newly_marked,
            );
            let _ = marked_selection_els.try_set_value(newly_marked);
        });
    });

    let chunk_ctx = ChunkRenderCtx {
        is_commit_msg,
        composer_selector,
        active_composer,
        thread_index: thread_index_memo,
        thread_notifier,
        merged_chunks: merged_chunks_memo,
        on_create_thread,
        on_reply,
        on_toggle_resolve,
    };

    let show_code = Memo::new(move |_| !is_md || md_tab.get() == MarkdownTab::Code);

    // Clear stale scroll anchors whenever the compared commits change.
    Effect::new(move |_| {
        let cur_commits = commits.get();
        let changed = last_commits.with_value(|prev| {
            prev.as_ref()
                .is_some_and(|prev_pair| *prev_pair != cur_commits)
        });
        last_commits.set_value(Some(cur_commits));
        if changed {
            scroll_restore.cancel();
            let _ = pending_md_scroll.try_set(None);
            let _ = pending_expand_scroll.try_set(None);
        }
    });

    // Auto-expand surrounding context for unresolved inline comments outside visible diff hunks
    // (both Old and New sides) and widen progressive windows for unresolved inline threads once
    // the card is uncollapsed, near viewport (or active in single-file view), and hydrated.
    Effect::new(move |_| {
        if is_commit_msg || is_img || is_collapsed_sig.get() {
            return;
        }
        if !is_single_file && !is_near_viewport.get() {
            return;
        }
        let file_arc = file.get();
        if !file_arc.chunks_loaded {
            return;
        }
        let merged = merged_chunks_memo.get();
        if supports_expansion(&file_arc) {
            let plan = visible_threads.with(|threads| {
                file_exp_memo
                    .with(|exp| compute_auto_expand_plan(&file_arc, &merged, exp.as_ref(), threads))
            });
            if let Some(plan) = plan {
                on_expand_lines.run(ExpandLinesEvent {
                    file: file_arc,
                    action: ExpandAction::AutoCommentContext {
                        slices: plan.slices,
                        new_line_range: plan.new_line_range,
                        old_line_range: plan.old_line_range,
                        attempt_keys: plan.attempt_keys,
                    },
                });
                return;
            }
        }

        // If any unresolved inline comment (in-hunk or auto-expanded) falls past the progressive
        // window on a moderately large file, widen the window enough so it renders inline.
        let total_merged_lines: usize = merged.iter().map(|mc| mc.lines.len()).sum();
        if total_merged_lines > LARGE_FILE_WINDOW_THRESHOLD {
            let mode = diff_mode.get();
            let current_limit = visible_line_limit.get();
            let target_limit = visible_threads
                .with(|threads| auto_window_floor_for_threads(&merged, mode, threads));
            if target_limit > current_limit {
                visible_line_limit.set(target_limit);
                on_window_expanded.run(());
            }
        }
    });

    // Restore viewport scroll position once the destination Markdown tab mounts and lays out.
    Effect::new(move |_| {
        if !is_md {
            return;
        }
        let Some(anchor) = pending_md_scroll.get() else {
            return;
        };
        let current_tab = md_tab.get();
        if current_tab != anchor.target_tab || is_collapsed_sig.get() {
            scroll_restore.cancel_if(RestoreRafKind::MarkdownTab);
            pending_md_scroll.set(None);
            return;
        }

        match current_tab {
            MarkdownTab::Code => {
                let chunks_loaded = file.with(|f| f.chunks_loaded);
                if !chunks_loaded {
                    if load_error.with(Option::is_some) {
                        pending_md_scroll.set(None);
                    }
                    return;
                }
                let merged_chunks = merged_chunks_memo.get();
                let mode = diff_mode.get();
                if let Some(target_line) = anchor.source_line {
                    let current_limit = visible_line_limit.get();
                    if let Some(next_limit) = required_window_limit_for_line(
                        &merged_chunks,
                        mode,
                        current_limit,
                        target_line,
                    ) {
                        visible_line_limit.set(next_limit);
                        on_window_expanded.run(());
                        return;
                    }
                }
            }
            MarkdownTab::Full => {
                if !is_near_viewport.get() || !md_full_ready.get() {
                    return;
                }
            }
            MarkdownTab::Preview => {
                if !is_near_viewport.get() {
                    return;
                }
                if !file.with(|f| f.chunks_loaded) {
                    if load_error.with(Option::is_some) {
                        pending_md_scroll.set(None);
                    }
                    return;
                }
            }
        }

        pending_md_scroll.set(None);
        scroll_restore.schedule(
            RestoreRafKind::MarkdownTab,
            move |el| restore_tab_scroll_anchor(el, anchor),
            move |card, follow_up| finish_code_scroll_restore(card, &follow_up),
        );
    });

    // Pin the viewport to the surviving `ExpandBar` once a partial context expansion lands in
    // `merged_chunks_memo` (handling both synchronous cache hits and async `/api/lines` fetches).
    Effect::new(move |_| {
        let Some(anchor) = pending_expand_scroll.get() else {
            return;
        };
        if is_collapsed_sig.get() || !show_code.get() {
            scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
            pending_expand_scroll.set(None);
            return;
        }
        let use_old = file.with(|f| f.status == FileStatus::Deleted);
        let has_target = merged_chunks_memo
            .with(|chunks| merged_chunks_has_surviving_gap(chunks, use_old, anchor));
        if !has_target {
            if !expand_loading.get() {
                // Request finished without producing the expected gap (for example a fetch error).
                pending_expand_scroll.set(None);
            }
            return;
        }

        pending_expand_scroll.set(None);
        scroll_restore.schedule(
            RestoreRafKind::ExpandBar,
            move |el| restore_expand_bar_scroll(el, anchor).then_some(()),
            move |card, ()| finish_expand_bar_scroll_restore(card, anchor),
        );
    });

    let on_select_md_tab = move |next_tab: MarkdownTab| {
        scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
        pending_expand_scroll.set(None);
        let article = card_ref.get_untracked();
        let card_el: Option<&web_sys::Element> = article.as_deref().map(AsRef::as_ref);
        switch_markdown_tab(card_el, md_tab, pending_md_scroll, next_tab);
    };
    let display_path = Memo::new(move |_| {
        file.with(|f| match f.old_path {
            Some(ref old) => alloc::format!("{old} -> {path_for_title}"),
            None => path_for_title.clone(),
        })
    });
    let expand_file_btn_state = Memo::new(move |_| {
        if is_commit_msg || is_img || is_collapsed_sig.get() || !show_code.get() {
            return ExpandFileButtonState::Hidden;
        }
        let mode = diff_mode.get();
        let current_limit = visible_line_limit.get();
        merged_chunks_memo.with(|chunks| {
            let auto_floor = visible_threads
                .with(|threads| auto_window_floor_for_threads(chunks, mode, threads));
            file.with(|f| {
                file_exp_memo.with(|exp| {
                    compute_expand_file_button_state(
                        f,
                        chunks,
                        exp.as_ref(),
                        mode,
                        current_limit,
                        auto_floor,
                    )
                })
            })
        })
    });

    view! {
        <article
            node_ref=card_ref
            id=path_for_id
            data-file=path_attr
            data-file-idx=move || file_index.get().to_string()
            data-card-columns=move || if is_md && !show_code.get() { "1" } else { "auto" }
            class=move || {
                match (is_single_file, is_viewed_sig.get()) {
                    (true, true) => "diff-card diff-card--single diff-card--viewed",
                    (true, false) => "diff-card diff-card--single",
                    (false, true) => "diff-card diff-card--viewed",
                    (false, false) => "diff-card",
                }
            }
        >
            <header class={if is_single_file {
                "diff-card__header diff-card__header--single"
            } else {
                "diff-card__header"
            }}>
                <div class="diff-card__left">
                    {if let Some(nav) = single_file_header {
                        view! {
                            <a
                                class="btn btn--ghost btn--xs overview-action-link single-file-bar__back"
                                href=move || nav.overview_url.get()
                                title="Return to change overview (u)"
                                on:click=move |ev: web_sys::MouseEvent| {
                                    if is_plain_primary_click(&ev) {
                                        ev.prevent_default();
                                        nav.on_back_to_overview.run(());
                                    }
                                }
                            >
                                "← Overview"
                            </a>
                        }
                        .into_any()
                    } else if show_collapse_toggle {
                        view! {
                            <button
                                type="button"
                                class="icon-btn"
                                title=move || if is_collapsed_sig.get() { "Expand file" } else { "Collapse file" }
                                aria-expanded=move || !is_collapsed_sig.get()
                                on:click=move |_| on_toggle_collapse.run(path_toggle_collapse.clone())
                            >
                                {move || if is_collapsed_sig.get() { "▸" } else { "▾" }}
                            </button>
                        }
                        .into_any()
                    } else {
                        ().into_any()
                    }}
                    {if is_commit_msg {
                        view! { <span class="file-status file-status--commit">"CM"</span> }.into_any()
                    } else {
                        view! {
                            <span class=move || file.with(|f| status_badge_class(f.status))>
                                {move || file.with(|f| f.status.short_code())}
                            </span>
                        }
                        .into_any()
                    }}
                    <span class="diff-card__path" title=move || display_path.get()>
                        {move || display_path.get()}
                    </span>
                    {is_single_file.then(|| view! {
                        <span class="diff-totals">
                            <span class="stat-add">{move || alloc::format!("+{}", file.with(|f| f.additions))}</span>
                            <span class="stat-del">{move || alloc::format!("-{}", file.with(|f| f.deletions))}</span>
                        </span>
                    })}
                    {move || file.with(|f| state::auto_collapse_reason(f)).map(|reason| {
                        let cls = if reason == AutoCollapseReason::Deleted {
                            "pill-tag pill-tag--del"
                        } else {
                            "pill-tag"
                        };
                        view! { <span class=cls>{reason.badge_label()}</span> }
                    })}
                    {move || {
                        let count = total_thread_count.get();
                        (count > 0).then(|| view! {
                            <span class="pill-tag pill-tag--warn">
                                {alloc::format!("{count} thread{}", if count == 1 { "" } else { "s" })}
                            </span>
                        })
                    }}
                    {single_file_header.map(|nav| view! {
                        <span class="single-file-bar__counter">
                            {move || nav.position_label.get()}
                        </span>
                    })}
                </div>

                <div class="diff-card__right">
                    {is_md.then(|| view! {
                        <div class="segmented" role="group" aria-label="Markdown view mode">
                            <button
                                type="button"
                                class=move || if md_tab.get() == MarkdownTab::Preview { "segmented__btn segmented__btn--active" } else { "segmented__btn" }
                                on:click=move |_| on_select_md_tab(MarkdownTab::Preview)
                            >
                                "Preview"
                            </button>
                            <button
                                type="button"
                                class=move || if md_tab.get() == MarkdownTab::Full { "segmented__btn segmented__btn--active" } else { "segmented__btn" }
                                on:click=move |_| on_select_md_tab(MarkdownTab::Full)
                            >
                                "Full"
                            </button>
                            <button
                                type="button"
                                class=move || if md_tab.get() == MarkdownTab::Code { "segmented__btn segmented__btn--active" } else { "segmented__btn" }
                                on:click=move |_| on_select_md_tab(MarkdownTab::Code)
                            >
                                "Code"
                            </button>
                        </div>
                    })}
                    {move || match expand_file_btn_state.get() {
                        ExpandFileButtonState::Hidden => ().into_any(),
                        ExpandFileButtonState::ExpandFile => view! {
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                data-action="expand-entire-file"
                                title="Expand all hidden context lines in this file"
                                aria-label="Expand entire file"
                                prop:disabled=move || expand_loading.get()
                                on:click=move |_| {
                                    scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
                                    pending_expand_scroll.set(None);
                                    let f = file.get_untracked();
                                    visible_line_limit.set(usize::MAX);
                                    on_window_expanded.run(());
                                    if supports_expansion(&f) {
                                        on_expand_lines.run(ExpandLinesEvent {
                                            file: f,
                                            action: ExpandAction::ExpandEntireFile,
                                        });
                                    }
                                }
                            >
                                "Expand file"
                            </button>
                        }
                        .into_any(),
                        ExpandFileButtonState::CollapseContext => view! {
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                data-action="collapse-context"
                                title="Collapse manually expanded context back to diff hunks"
                                aria-label="Collapse expanded context"
                                on:click=move |_| {
                                    scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
                                    pending_expand_scroll.set(None);
                                    let f = file.get_untracked();
                                    visible_line_limit.set(CHUNK_WINDOW_STEP_LINES);
                                    if supports_expansion(&f) {
                                        on_expand_lines.run(ExpandLinesEvent {
                                            file: f,
                                            action: ExpandAction::CollapseManualContext,
                                        });
                                    }
                                }
                            >
                                "Collapse context"
                            </button>
                        }
                        .into_any(),
                    }}
                    <button
                        type="button"
                        class="btn btn--ghost btn--xs"
                        title={if is_commit_msg {
                            "Add a comment on commit message"
                        } else {
                            "Add a file-level comment"
                        }}
                        on:click=move |_| whole_file_composing.update(|v| *v = !*v)
                    >
                        "+ Comment"
                    </button>

                    {move || (!is_commit_msg && file.with(|f| f.status != FileStatus::Deleted)).then(|| {
                        let edit_path = path_for_edit.clone();
                        view! {
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                title="Open file in external editor"
                                on:click=move |_| on_open_in_editor.run((edit_path.clone(), 1))
                            >
                                "Open ↗"
                            </button>
                        }
                    })}

                    {(!is_single_file).then(|| view! {
                        <span class="diff-totals">
                            <span class="stat-add">{move || alloc::format!("+{}", file.with(|f| f.additions))}</span>
                            <span class="stat-del">{move || alloc::format!("-{}", file.with(|f| f.deletions))}</span>
                        </span>
                    })}

                    {single_file_header.map(|nav| view! {
                        <>
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                title=move || {
                                    if nav.prev_path.with(Option::is_some) {
                                        "Previous file ([)"
                                    } else {
                                        "Return to overview ([)"
                                    }
                                }
                                on:click=move |_| match nav.prev_path.get_untracked() {
                                    Some(prev) => nav.on_open_file.run(prev),
                                    None => nav.on_back_to_overview.run(()),
                                }
                            >
                                "← Prev"
                            </button>
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                title=move || {
                                    if nav.next_path.with(Option::is_some) {
                                        "Next file (])"
                                    } else {
                                        "Return to overview (])"
                                    }
                                }
                                on:click=move |_| match nav.next_path.get_untracked() {
                                    Some(next) => nav.on_open_file.run(next),
                                    None => nav.on_back_to_overview.run(()),
                                }
                            >
                                "Next →"
                            </button>
                        </>
                    })}

                    <label class="viewed-toggle" title="Toggle viewed (v)">
                        <input
                            type="checkbox"
                            class="file-checkbox"
                            prop:checked=move || is_viewed_sig.get()
                            on:change=move |_| on_toggle_viewed.run(path_toggle_viewed.clone())
                        />
                        <span>"Viewed"</span>
                    </label>

                    {single_file_header.map(|nav| {
                        let next_path = path_viewed_and_next.clone();
                        view! {
                            <button
                                type="button"
                                class="btn btn--primary btn--xs"
                                title="Mark viewed and go to next unviewed file (Shift+V)"
                                on:click=move |_| nav.on_viewed_and_next.run(next_path.clone())
                            >
                                "Viewed & Next"
                            </button>
                        }
                    })}
                </div>
            </header>

            {move || if is_collapsed_sig.get() {
                let (hunks_count, chunks_loaded, additions, deletions, reason) = file.with(|f| {
                    (
                        f.chunks.len(),
                        f.chunks_loaded,
                        f.additions,
                        f.deletions,
                        state::auto_collapse_reason(f),
                    )
                });
                let has_summary = hunks_count > 0 || !chunks_loaded || additions > 0 || deletions > 0;
                has_summary.then(|| {
                    let prefix = reason.map_or("Collapsed", AutoCollapseReason::collapsed_prefix);
                    let detail = if chunks_loaded && hunks_count > 0 {
                        alloc::format!("{prefix} ({hunks_count} hunks)")
                    } else {
                        alloc::format!("{prefix} (+{additions} -{deletions}). Click to expand.")
                    };
                    view! { <div class="diff-card__collapsed-note">{detail}</div> }
                }).into_any()
            } else {
                let path_for_whole_submit = path_for_body.clone();
                let path_for_line_submit = path_for_body.clone();
                let path_for_code_retry = path_for_retry.clone();

                view! {
                    <div class="diff-card__body diff-card__body--flush">
                        {move || whole_file_composing.get().then(|| {
                            let submit_path = path_for_whole_submit.clone();
                            let title = if submit_path == COMMIT_MESSAGE_PATH {
                                String::from("Comment on Commit Message")
                            } else {
                                alloc::format!("Comment on {submit_path}")
                            };
                            view! {
                                <div class="whole-file-composer">
                                    <CommentComposer
                                        title=title
                                        on_submit=Callback::new(move |evt: CommentSubmitEvent| {
                                            let on_done = evt.on_done;
                                            let wrapped = Callback::new(move |res: Result<(), String>| {
                                                if res.is_ok() {
                                                    let _ = whole_file_composing.try_set(false);
                                                }
                                                on_done.run(res);
                                            });
                                            on_create_thread.run(CreateThreadEvent {
                                                file_path: submit_path.clone(),
                                                side: CommentSide::New,
                                                line_range: None,
                                                body: evt.body,
                                                on_done: wrapped,
                                            });
                                        })
                                        on_cancel=Callback::new(move |()| whole_file_composing.set(false))
                                    />
                                </div>
                            }
                        })}

                        {if is_img {
                            view! {
                                <>
                                    {move || render_file_threads_section(visible_threads.get(), on_reply, on_toggle_resolve)}
                                    {move || {
                                        if !is_near_viewport.get() {
                                            return view! {
                                                <div class="diff-card__summary">"Loading image diff..."</div>
                                            }.into_any();
                                        }
                                        let file_arc = file.get();
                                        let (base_c, target_c) = commits.get();
                                        view! {
                                            <ImageDiffBody
                                                file=file_arc
                                                base_commit=base_c
                                                target_commit=target_c
                                            />
                                        }.into_any()
                                    }}
                                </>
                            }.into_any()
                        } else {
                            let md_meta = Memo::new(move |_| {
                                file.with(|f| (f.status, f.old_path.clone()))
                            });
                            let md_preview_panel = is_md.then(|| {
                                view! {
                                    <div style:display=move || show_code.get().then_some("none")>
                                        {move || (!show_code.get()).then(|| {
                                            render_file_threads_section(visible_threads.get(), on_reply, on_toggle_resolve)
                                        })}
                                        {move || {
                                            if !is_near_viewport.get() {
                                                return view! {
                                                    <div class="diff-card__summary">"Loading Markdown preview..."</div>
                                                }.into_any();
                                            }
                                            // Only re-mount when commit IDs or file identity/status change,
                                            // not when diff chunks finish hydrating (which merged_chunks_memo handles).
                                            md_meta.track();
                                            let (md_base, md_target) = commits.get();
                                            let md_file = file.get_untracked();
                                            view! {
                                                <MarkdownPreviewBody
                                                    file=md_file
                                                    merged_chunks=merged_chunks_memo
                                                    base_commit=md_base
                                                    target_commit=md_target
                                                    active_tab=md_tab
                                                    full_ready=md_full_ready
                                                />
                                            }.into_any()
                                        }}
                                    </div>
                                }
                            });

                            view! {
                                <>
                                    {md_preview_panel}
                                    {move || {
                                        if !show_code.get() {
                                            composer_selector.with_value(Selector::clear);
                                            thread_notifier.update_value(ThreadSlotNotifier::clear);
                                            return ().into_any();
                                        }

                                        let chunks_loaded = file.with(|f| f.chunks_loaded);
                                        if !chunks_loaded {
                                            composer_selector.with_value(Selector::clear);
                                            thread_notifier.update_value(ThreadSlotNotifier::clear);
                                            if let Some(err_msg) = load_error.get() {
                                                let retry_path = path_for_code_retry.clone();
                                                return view! {
                                                    <div class="diff-load-error">
                                                        <span>{alloc::format!("Failed to load diff: {err_msg}")}</span>
                                                        <button
                                                            type="button"
                                                            class="btn btn--ghost btn--xs"
                                                            on:click=move |_| on_request_file_diff.run(retry_path.clone())
                                                        >
                                                            "Retry"
                                                        </button>
                                                    </div>
                                                }.into_any();
                                            }
                                            return view! {
                                                <div class="diff-card__summary">"Loading diff..."</div>
                                            }.into_any();
                                        }

                                        let merged_chunks = merged_chunks_memo.get();
                                        let mode = diff_mode.get();
                                        let file_snapshot = file.get_untracked();
                                        // Evict stale subscriber entries from prior mode or chunk renders.
                                        composer_selector.with_value(Selector::clear);
                                        thread_notifier.update_value(ThreadSlotNotifier::clear);

                                        let total_merged_lines: usize =
                                            merged_chunks.iter().map(|mc| mc.lines.len()).sum();
                                        let limit = if total_merged_lines > LARGE_FILE_WINDOW_THRESHOLD {
                                            visible_line_limit.get()
                                        } else {
                                            usize::MAX
                                        };
                                        // In split mode, pair full Delete/Add runs before slicing
                                        // to the window budget so side-by-side alignment stays
                                        // intact when the user reveals additional rows.
                                        let split_chunks: Vec<Vec<SideBySideRow>> =
                                            if mode == DiffViewMode::Split {
                                                merged_chunks
                                                    .iter()
                                                    .map(pair_side_by_side_rows)
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            };
                                        let chunk_counts: Vec<usize> =
                                            if mode == DiffViewMode::Split {
                                                split_chunks.iter().map(Vec::len).collect()
                                            } else {
                                                merged_chunks
                                                    .iter()
                                                    .map(|mc| mc.lines.len())
                                                    .collect()
                                            };
                                        let window_plan = compute_chunk_window(
                                            &chunk_counts,
                                            total_merged_lines,
                                            limit,
                                        );

                                        // Compute rendered `(side, line)` keys once per diff/window render
                                        // so `unplaced_threads` updates reactively without tearing down the
                                        // `.diff-chunk-wrapper` tables below it.
                                        let placed_keys = Arc::new(collect_rendered_code_keys(
                                            &merged_chunks,
                                            &split_chunks,
                                            &window_plan.chunk_limits,
                                            mode,
                                        ));
                                        let unplaced_threads = Memo::new(move |_| {
                                            visible_threads.with(|active_threads| {
                                                active_threads
                                                    .iter()
                                                    .filter(|t| {
                                                        t.line_range.is_none_or(|lr| {
                                                            !placed_keys.contains(&(t.side, lr.end))
                                                        })
                                                    })
                                                    .cloned()
                                                    .collect::<Vec<_>>()
                                            })
                                        });

                                        let chunk_count = merged_chunks.len();
                                        let path_clone = file_snapshot.path.clone();
                                        let use_old_gap_bounds =
                                            file_snapshot.status == FileStatus::Deleted;
                                        let remaining_lines = window_plan.remaining_lines;
                                        let shown_lines = window_plan.shown_lines;
                                        let total_lines = window_plan.total_lines;
                                        let emit_gap_expand = move |f: Arc<DiffFile>, req: expanded::GapSliceRequest| {
                                            let revealed = usize::try_from(
                                                req.slice
                                                    .end_offset
                                                    .saturating_sub(req.slice.start_offset),
                                            )
                                            .unwrap_or(0);
                                            if let Some(next_limit) = next_window_limit_after_gap_expand(
                                                total_merged_lines,
                                                shown_lines,
                                                visible_line_limit.get_untracked(),
                                                revealed,
                                            ) {
                                                visible_line_limit.set(next_limit);
                                                on_window_expanded.run(());
                                            }
                                            on_expand_lines.run(ExpandLinesEvent {
                                                file: f,
                                                action: ExpandAction::RevealGapSlice {
                                                    slice: req.slice,
                                                    new_line_range: req.new_line_range,
                                                    old_line_range: req.old_line_range,
                                                },
                                            });
                                        };
                                        let emit_partial_gap_expand = move |f: Arc<DiffFile>,
                                                                            gap: HiddenGap,
                                                                            edge: ExpandEdge,
                                                                            bar_el: Option<web_sys::Element>| {
                                            let use_old = f.status == FileStatus::Deleted;
                                            let expected = gap
                                                .line_bounds(use_old)
                                                .and_then(|b| {
                                                    b.surviving_after_partial_expand(
                                                        edge,
                                                        DEFAULT_EXPAND_COUNT,
                                                    )
                                                });
                                            let anchor = expected.and_then(|expected_gap| {
                                                let bar = bar_el?;
                                                let article = card_ref.get_untracked()?;
                                                let card: &web_sys::Element = article.as_ref();
                                                capture_expand_bar_scroll_anchor(
                                                    card,
                                                    &bar,
                                                    expected_gap,
                                                    edge,
                                                )
                                            });
                                            if anchor.is_none() {
                                                scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
                                            }
                                            pending_expand_scroll.set(anchor);
                                            emit_gap_expand(
                                                f,
                                                gap.take_from_edge(edge, DEFAULT_EXPAND_COUNT),
                                            );
                                        };
                                        let emit_full_gap_expand = move |f: Arc<DiffFile>, gap: HiddenGap| {
                                            scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
                                            pending_expand_scroll.set(None);
                                            emit_gap_expand(f, gap.as_full_slice());
                                        };

                                        view! {
                                            <>
                                                {move || render_file_threads_section(unplaced_threads.get(), on_reply, on_toggle_resolve)}

                                                {if merged_chunks.is_empty() {
                                                    view! {
                                                        <div class="diff-card__summary">
                                                            "No text hunk changes in this entry."
                                                        </div>
                                                    }.into_any()
                                                } else {
                                                    merged_chunks
                                                        .iter()
                                                        .enumerate()
                                                        .filter_map(|(merged_idx, mc)| {
                                                            let chunk_limit = window_plan
                                                                .chunk_limits
                                                                .get(merged_idx)
                                                                .copied()
                                                                .unwrap_or(0);
                                                            if chunk_limit == 0 {
                                                                return None;
                                                            }
                                                            let is_first = merged_idx == 0;
                                                            let is_last = merged_idx + 1 == chunk_count
                                                                && remaining_lines == 0;
                                                            let hidden_before = mc.hidden_lines_before;
                                                            let hidden_after = mc.hidden_lines_after.unwrap_or(0);
                                                            let before_gap = mc.before_gap;
                                                            let after_gap = mc.after_gap;
                                                            let file_top = Arc::clone(&file_snapshot);
                                                            let file_mid = Arc::clone(&file_snapshot);
                                                            let file_bot = Arc::clone(&file_snapshot);

                                                            Some(view! {
                                                                <div class="diff-chunk-wrapper">
                                                                    {(is_first && hidden_before > 0)
                                                                        .then_some(before_gap)
                                                                        .flatten()
                                                                        .map(|gap| view! {
                                                                        <ExpandBar
                                                                            position=ExpandBarPosition::Top
                                                                            hidden_lines=hidden_before
                                                                            gap_bounds=gap.line_bounds(use_old_gap_bounds)
                                                                            is_loading=expand_loading
                                                                            on_expand_up=Callback::new(|_| {})
                                                                            on_expand_down=Callback::new({
                                                                                let f = Arc::clone(&file_top);
                                                                                move |bar_el| emit_partial_gap_expand(Arc::clone(&f), gap, ExpandEdge::FromEnd, bar_el)
                                                                            })
                                                                            on_expand_all=Callback::new({
                                                                                let f = Arc::clone(&file_top);
                                                                                move |()| emit_full_gap_expand(Arc::clone(&f), gap)
                                                                            })
                                                                        />
                                                                    })}

                                                                    {(!is_first && hidden_before > 0)
                                                                        .then_some(before_gap)
                                                                        .flatten()
                                                                        .map(|gap| view! {
                                                                        <ExpandBar
                                                                            position=ExpandBarPosition::Middle
                                                                            hidden_lines=hidden_before
                                                                            gap_bounds=gap.line_bounds(use_old_gap_bounds)
                                                                            is_loading=expand_loading
                                                                            on_expand_up=Callback::new({
                                                                                let f = Arc::clone(&file_mid);
                                                                                move |bar_el| emit_partial_gap_expand(Arc::clone(&f), gap, ExpandEdge::FromStart, bar_el)
                                                                            })
                                                                            on_expand_down=Callback::new({
                                                                                let f = Arc::clone(&file_mid);
                                                                                move |bar_el| emit_partial_gap_expand(Arc::clone(&f), gap, ExpandEdge::FromEnd, bar_el)
                                                                            })
                                                                            on_expand_all=Callback::new({
                                                                                let f = Arc::clone(&file_mid);
                                                                                move |()| emit_full_gap_expand(Arc::clone(&f), gap)
                                                                            })
                                                                        />
                                                                    })}

                                                                    <div class="diff-chunk-header">{mc.header.clone()}</div>

                                                                    {if mode == DiffViewMode::Split {
                                                                        let visible_rows = &split_chunks[merged_idx]
                                                                            [..chunk_limit.min(
                                                                                split_chunks[merged_idx].len(),
                                                                            )];
                                                                        render_split_chunk(
                                                                            mc,
                                                                            visible_rows,
                                                                            &path_clone,
                                                                            &path_for_line_submit,
                                                                            chunk_ctx,
                                                                        ).into_any()
                                                                    } else {
                                                                        render_unified_chunk(
                                                                            mc,
                                                                            chunk_limit,
                                                                            &path_clone,
                                                                            &path_for_line_submit,
                                                                            chunk_ctx,
                                                                        ).into_any()
                                                                    }}

                                                                    {(is_last && hidden_after > 0)
                                                                        .then_some(after_gap)
                                                                        .flatten()
                                                                        .map(|gap| view! {
                                                                        <ExpandBar
                                                                            position=ExpandBarPosition::Bottom
                                                                            hidden_lines=hidden_after
                                                                            gap_bounds=gap.line_bounds(use_old_gap_bounds)
                                                                            is_loading=expand_loading
                                                                            on_expand_up=Callback::new({
                                                                                let f = Arc::clone(&file_bot);
                                                                                move |bar_el| emit_partial_gap_expand(Arc::clone(&f), gap, ExpandEdge::FromStart, bar_el)
                                                                            })
                                                                            on_expand_down=Callback::new(|_| {})
                                                                            on_expand_all=Callback::new({
                                                                                let f = Arc::clone(&file_bot);
                                                                                move |()| emit_full_gap_expand(Arc::clone(&f), gap)
                                                                            })
                                                                        />
                                                                    })}
                                                                </div>
                                                            })
                                                        })
                                                        .collect_view()
                                                        .into_any()
                                                }}

                                                {(remaining_lines > 0).then(|| {
                                                    let next_step = remaining_lines.min(CHUNK_WINDOW_STEP_LINES);
                                                    view! {
                                                        <div class="diff-window-bar">
                                                            <span class="diff-window-bar__label">
                                                                {alloc::format!("Showing {shown_lines} of {total_lines} lines")}
                                                            </span>
                                                            <div class="diff-window-bar__actions">
                                                                <button
                                                                    type="button"
                                                                    class="btn btn--ghost btn--xs"
                                                                    on:click=move |_| {
                                                                        visible_line_limit.update(|n| {
                                                                            *n = n.saturating_add(CHUNK_WINDOW_STEP_LINES);
                                                                        });
                                                                        on_window_expanded.run(());
                                                                    }
                                                                >
                                                                    {alloc::format!("Show next {next_step} lines")}
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="btn btn--ghost btn--xs"
                                                                    on:click=move |_| {
                                                                        visible_line_limit.set(usize::MAX);
                                                                        on_window_expanded.run(());
                                                                    }
                                                                >
                                                                    {alloc::format!("Show all ({remaining_lines} remaining)")}
                                                                </button>
                                                            </div>
                                                        </div>
                                                    }
                                                })}
                                            </>
                                        }.into_any()
                                    }}
                                </>
                            }.into_any()
                        }}
                    </div>
                }.into_any()
            }}
        </article>
    }
}

fn apply_selection_classes_to_card(
    article_el: &web_sys::Element,
    mode: DiffViewMode,
    drag: Option<LineSelectionDrag>,
    composer: Option<&ActiveComposer>,
    marked: &mut Vec<web_sys::Element>,
) {
    match mode {
        DiffViewMode::Unified => {
            let Ok(rows) = article_el.query_selector_all("tr[data-old-line], tr[data-new-line]")
            else {
                return;
            };
            for idx in 0..rows.length() {
                let Some(node) = rows.item(idx) else {
                    continue;
                };
                let Ok(el) = node.dyn_into::<web_sys::Element>() else {
                    continue;
                };
                let old_num = el
                    .get_attribute("data-old-line")
                    .and_then(|s| s.parse::<u32>().ok());
                let new_num = el
                    .get_attribute("data-new-line")
                    .and_then(|s| s.parse::<u32>().ok());

                let sel_new = selection_class(drag, composer, CommentSide::New, new_num);
                let sel = if sel_new.is_empty() {
                    selection_class(drag, composer, CommentSide::Old, old_num)
                } else {
                    sel_new
                };
                if !sel.is_empty() {
                    let _ = el.class_list().add_1(sel);
                    marked.push(el);
                }
            }
        }
        DiffViewMode::Split => {
            let Ok(cells) = article_el.query_selector_all("td[data-split-side][data-split-line]")
            else {
                return;
            };
            for idx in 0..cells.length() {
                let Some(node) = cells.item(idx) else {
                    continue;
                };
                let Ok(el) = node.dyn_into::<web_sys::Element>() else {
                    continue;
                };
                let Some(side) = el
                    .get_attribute("data-split-side")
                    .as_deref()
                    .and_then(parse_comment_side)
                else {
                    continue;
                };
                let line_num = el
                    .get_attribute("data-split-line")
                    .and_then(|s| s.parse::<u32>().ok());
                let sel = selection_class(drag, composer, side, line_num);
                if !sel.is_empty() {
                    let _ = el.class_list().add_1(sel);
                    marked.push(el);
                }
            }
        }
    }
}

fn render_file_threads_section(
    threads: Vec<JjCommentThread>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
) -> Option<AnyView> {
    if threads.is_empty() {
        return None;
    }
    Some(
        view! {
            <div class="file-threads-section">
                {threads.into_iter().map(|thread| {
                    view! {
                        <CommentThreadCard
                            thread=thread
                            on_reply=on_reply
                            on_toggle_resolve=on_toggle_resolve
                        />
                    }
                }).collect_view()}
            </div>
        }
        .into_any(),
    )
}

#[component]
fn ExpandBar(
    position: ExpandBarPosition,
    hidden_lines: u32,
    gap_bounds: Option<GapBounds>,
    #[prop(into)] is_loading: Signal<bool>,
    on_expand_up: Callback<Option<web_sys::Element>>,
    on_expand_down: Callback<Option<web_sys::Element>>,
    on_expand_all: Callback<()>,
) -> impl IntoView {
    let label = if hidden_lines == 1 {
        String::from("1 hidden line")
    } else {
        alloc::format!("{hidden_lines} hidden lines")
    };
    let bar_ref = NodeRef::<leptos::html::Div>::new();
    let current_bar_el =
        move || -> Option<web_sys::Element> { bar_ref.get_untracked().map(Into::into) };
    let data_gap_start = gap_bounds.map(|b| b.start.to_string());
    let data_gap_end = gap_bounds.map(|b| b.end.to_string());

    view! {
        <div
            node_ref=bar_ref
            class="expand-bar"
            data-gap-start=data_gap_start
            data-gap-end=data_gap_end
        >
            <span class="expand-bar__label">{label}</span>
            <div class="expand-bar__actions">
                {if hidden_lines <= DEFAULT_EXPAND_COUNT {
                    view! {
                        <button
                            type="button"
                            class="btn btn--ghost btn--xs"
                            prop:disabled=move || is_loading.get()
                            on:click=move |_| on_expand_all.run(())
                        >
                            {alloc::format!("↕ Expand all {hidden_lines}")}
                        </button>
                    }.into_any()
                } else {
                    match position {
                        ExpandBarPosition::Top => view! {
                            <>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_down.run(current_bar_el())
                                >
                                    "↓ Expand 20"
                                </button>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_all.run(())
                                >
                                    {alloc::format!("↕ Expand all ({hidden_lines})")}
                                </button>
                            </>
                        }.into_any(),
                        ExpandBarPosition::Middle => view! {
                            <>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_up.run(current_bar_el())
                                >
                                    "↑ 20 above"
                                </button>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_down.run(current_bar_el())
                                >
                                    "↓ 20 below"
                                </button>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_all.run(())
                                >
                                    {alloc::format!("↕ All ({hidden_lines})")}
                                </button>
                            </>
                        }.into_any(),
                        ExpandBarPosition::Bottom => view! {
                            <>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_up.run(current_bar_el())
                                >
                                    "↑ Expand 20"
                                </button>
                                <button
                                    type="button"
                                    class="btn btn--ghost btn--xs"
                                    prop:disabled=move || is_loading.get()
                                    on:click=move |_| on_expand_all.run(())
                                >
                                    {alloc::format!("↕ Expand all ({hidden_lines})")}
                                </button>
                            </>
                        }.into_any(),
                    }
                }}
            </div>
        </div>
    }
}

fn side_attr(side: CommentSide) -> &'static str {
    match side {
        CommentSide::Old => "old",
        CommentSide::New => "new",
    }
}

fn render_line_actions(
    side: CommentSide,
    line_num: u32,
    editor_line: Option<u32>,
) -> impl IntoView {
    let side_str = side_attr(side);
    let line_str = line_num.to_string();
    view! {
        <span class="diff-line-actions">
            {editor_line.map(|line_n| {
                let edit_line_str = line_n.to_string();
                view! {
                    <button
                        type="button"
                        class="line-action-btn"
                        title="Open line in external editor"
                        data-line-action="open-editor"
                        data-action-line=edit_line_str
                    >
                        "↗"
                    </button>
                }
            })}
            <button
                type="button"
                class="line-action-btn line-action-btn--comment"
                title="Comment on line (Shift+click or drag for range)"
                data-line-action="comment"
                data-gutter-side=side_str
                data-gutter-line=line_str
            >
                "+"
            </button>
        </span>
    }
}

fn render_unified_chunk(
    mc: &MergedChunk,
    line_limit: usize,
    file_path: &str,
    submit_file_path: &str,
    ctx: ChunkRenderCtx,
) -> impl IntoView {
    let limit = mc.lines.len().min(line_limit);
    view! {
        <table class="diff-table diff-table--unified">
            <colgroup>
                <col class="col-num" />
                <col class="col-num" />
                <col class="col-code" />
            </colgroup>
            <tbody>
                {(0..limit).filter_map(|idx| {
                    let line = mc.line(idx)?;
                    let is_expanded = mc.is_line_expanded(idx);
                    let row_class_base = unified_row_class(line.kind, is_expanded);
                    let default_side = if line.kind == DiffLineKind::Delete {
                        CommentSide::Old
                    } else {
                        CommentSide::New
                    };
                    let default_num = match default_side {
                        CommentSide::Old => line.old_line_number,
                        CommentSide::New => line.new_line_number.or(line.old_line_number),
                    };

                    let editor_line = (!ctx.is_commit_msg && line.kind != DiffLineKind::Delete)
                        .then(|| line.new_line_number.or(line.old_line_number))
                        .flatten();
                    let old_num = line.old_line_number;
                    let new_num = line.new_line_number;
                    let kind = line.kind;
                    let sigil = line_sigil(kind);
                    let sigil_class = line_sigil_class(kind);
                    let line_src = mc.line_source(idx);
                    let row_id = line_src.map(|(oc, ol)| {
                        state::diff_line_element_id(file_path, oc, ol, default_side)
                    });

                    let data_old_line = (kind != DiffLineKind::Add)
                        .then_some(old_num)
                        .flatten()
                        .map(|n| n.to_string());
                    let data_new_line = (kind != DiffLineKind::Delete)
                        .then_some(new_num)
                        .flatten()
                        .map(|n| n.to_string());
                    let old_gutter_line = old_num.map(|n| n.to_string());
                    let new_gutter_line = new_num.map(|n| n.to_string());

                    let old_gutter_text = old_gutter_line.clone().unwrap_or_default();
                    let new_gutter_text = new_gutter_line.clone().unwrap_or_default();

                    let is_composer_here = move || {
                        (kind != DiffLineKind::Delete
                            && new_num.is_some_and(|n| {
                                ctx.composer_selector
                                    .with_value(|sel| sel.selected(&Some((CommentSide::New, n))))
                            }))
                            || (kind != DiffLineKind::Add
                                && old_num.is_some_and(|n| {
                                    ctx.composer_selector.with_value(|sel| {
                                        sel.selected(&Some((CommentSide::Old, n)))
                                    })
                                }))
                    };
                    let submit_path = String::from(submit_file_path);

                    let thread_views = move || {
                        let _ = ctx.thread_notifier.try_update_value(|reg| {
                            if kind == DiffLineKind::Delete {
                                if let Some(n) = old_num {
                                    reg.track(CommentSide::Old, n);
                                }
                            } else {
                                if let Some(n) = new_num {
                                    reg.track(CommentSide::New, n);
                                }
                                if kind == DiffLineKind::Context
                                    && let Some(n) = old_num
                                {
                                    reg.track(CommentSide::Old, n);
                                }
                            }
                        });
                        let threads = ctx
                            .thread_index
                            .try_with_untracked(|idx| {
                                idx.unified_line_threads_for(kind, old_num, new_num)
                            })
                            .unwrap_or_default();
                        if threads.is_empty() {
                            return None;
                        }
                        Some(
                            threads
                                .into_iter()
                                .map(|thread| {
                                    let snippet = thread.line_range.and_then(|lr| {
                                        ctx.merged_chunks.try_with_untracked(|chunks| {
                                            extract_snippet_across_merged(chunks, thread.side, lr)
                                        })
                                    });
                                    view! {
                                        <tr class="diff-inline-slot">
                                            <td colspan=3 class="diff-inline-cell">
                                                <div class="diff-inline-inner">
                                                    <CommentThreadCard
                                                        thread=thread
                                                        code_snippet=snippet
                                                        on_reply=ctx.on_reply
                                                        on_toggle_resolve=ctx.on_toggle_resolve
                                                    />
                                                </div>
                                            </td>
                                        </tr>
                                    }
                                })
                                .collect_view(),
                        )
                    };

                    Some(view! {
                        <>
                            <tr
                                id=row_id
                                class=row_class_base
                                data-old-line=data_old_line
                                data-new-line=data_new_line
                            >
                                <td
                                    class="diff-gutter diff-gutter--num"
                                    title={old_num.map(|_| "Click or drag to comment on old line")}
                                    data-gutter-side=old_num.map(|_| "old")
                                    data-gutter-line=old_gutter_line
                                >
                                    {old_gutter_text}
                                </td>
                                <td
                                    class="diff-gutter diff-gutter--num diff-gutter--actions"
                                    title={new_num.map(|_| "Click or drag to comment on new line")}
                                    data-gutter-side=new_num.map(|_| "new")
                                    data-gutter-line=new_gutter_line
                                >
                                    <span>{new_gutter_text}</span>
                                    {default_num.map(|ln| {
                                        render_line_actions(default_side, ln, editor_line)
                                    })}
                                </td>
                                <td class="diff-code-cell">
                                    <div class="diff-code-inner">
                                        <span class=sigil_class>{sigil}</span>
                                        {render_code_line(line)}
                                    </div>
                                </td>
                            </tr>

                            {thread_views}

                            {move || {
                                if !is_composer_here() {
                                    return None;
                                }
                                ctx.active_composer.get().map(|comp| {
                                    let sp = submit_path.clone();
                                    let title = format_composer_title(comp.range, comp.side);
                                    view! {
                                        <tr class="diff-inline-slot">
                                            <td colspan=3 class="diff-inline-cell">
                                                <div class="diff-inline-inner">
                                                    <CommentComposer
                                                        title=title
                                                        selected_code=Some(comp.code_snippet.clone())
                                                        on_submit=Callback::new(move |evt: CommentSubmitEvent| {
                                                            let on_done = evt.on_done;
                                                            let wrapped = Callback::new(move |res: Result<(), String>| {
                                                                if res.is_ok() {
                                                                    let _ = ctx.active_composer.try_set(None);
                                                                }
                                                                on_done.run(res);
                                                            });
                                                            ctx.on_create_thread.run(CreateThreadEvent {
                                                                file_path: sp.clone(),
                                                                side: comp.side,
                                                                line_range: Some(comp.range),
                                                                body: evt.body,
                                                                on_done: wrapped,
                                                            });
                                                        })
                                                        on_cancel=Callback::new(move |()| ctx.active_composer.set(None))
                                                    />
                                                </div>
                                            </td>
                                        </tr>
                                    }
                                })
                            }}
                        </>
                    })
                }).collect_view()}
            </tbody>
        </table>
    }
}

fn render_split_chunk(
    mc: &MergedChunk,
    rows: &[SideBySideRow],
    file_path: &str,
    submit_file_path: &str,
    ctx: ChunkRenderCtx,
) -> impl IntoView {
    view! {
        <table class="diff-table diff-table--split">
            <colgroup>
                <col class="col-num" />
                <col class="col-code" />
                <col class="col-num" />
                <col class="col-code" />
            </colgroup>
            <tbody>
                {rows.iter().copied().map(|row| {
                    let old_line = row.old_line_idx.and_then(|i| mc.line(i));
                    let new_line = row.new_line_idx.and_then(|i| mc.line(i));
                    let old_is_expanded = row.old_line_idx.is_some_and(|i| mc.is_line_expanded(i));
                    let new_is_expanded = row.new_line_idx.is_some_and(|i| mc.is_line_expanded(i));
                    let old_src = row.old_line_idx.and_then(|i| mc.line_source(i));
                    let new_src = row.new_line_idx.and_then(|i| mc.line_source(i));

                    let old_num = old_line.and_then(|l| l.old_line_number);
                    let new_num = new_line.and_then(|l| l.new_line_number);

                    let old_class_base = match old_line {
                        Some(l) => split_cell_class(l.kind, old_is_expanded),
                        None => "diff-cell--blank",
                    };
                    let new_class_base = match new_line {
                        Some(l) => split_cell_class(l.kind, new_is_expanded),
                        None => "diff-cell--blank",
                    };

                    let is_context_pair = old_line.is_some_and(|l| l.kind == DiffLineKind::Context)
                        && new_line.is_some_and(|l| l.kind == DiffLineKind::Context);

                    let submit_old = String::from(submit_file_path);
                    let submit_new = String::from(submit_file_path);

                    let old_id = old_src.map(|(oc, ol)| {
                        state::diff_line_element_id(file_path, oc, ol, CommentSide::Old)
                    });
                    let new_id = new_src.map(|(oc, ol)| {
                        state::diff_line_element_id(file_path, oc, ol, CommentSide::New)
                    });

                    let old_line_str = old_num.map(|n| n.to_string());
                    let new_line_str = new_num.map(|n| n.to_string());
                    let old_line_text = old_line_str.clone().unwrap_or_default();
                    let new_line_text = new_line_str.clone().unwrap_or_default();

                    let old_composer_here = move || {
                        old_num.is_some_and(|n| {
                            ctx.composer_selector
                                .with_value(|sel| sel.selected(&Some((CommentSide::Old, n))))
                        })
                    };
                    let new_composer_here = move || {
                        new_num.is_some_and(|n| {
                            ctx.composer_selector
                                .with_value(|sel| sel.selected(&Some((CommentSide::New, n))))
                        })
                    };

                    let old_gutter_cls = alloc::format!("{old_class_base} diff-gutter diff-gutter--num diff-gutter--actions");
                    let old_code_cls = alloc::format!("{old_class_base} diff-code-cell diff-code-cell--split");
                    let new_gutter_cls = alloc::format!("{new_class_base} diff-gutter diff-gutter--num diff-gutter--actions");
                    let new_code_cls = alloc::format!("{new_class_base} diff-code-cell diff-code-cell--split");

                    let old_thread_views = move || {
                        let ln = old_num?;
                        let _ = ctx
                            .thread_notifier
                            .try_update_value(|reg| reg.track(CommentSide::Old, ln));
                        let threads = ctx
                            .thread_index
                            .try_with_untracked(|idx| idx.at(CommentSide::Old, ln).to_vec())
                            .unwrap_or_default();
                        if threads.is_empty() {
                            return None;
                        }
                        let align = if is_context_pair { SplitAlign::Full } else { SplitAlign::Left };
                        Some(
                            threads
                                .into_iter()
                                .map(|thread| {
                                    let snippet = thread.line_range.and_then(|lr| {
                                        ctx.merged_chunks.try_with_untracked(|chunks| {
                                            extract_snippet_across_merged(chunks, CommentSide::Old, lr)
                                        })
                                    });
                                    render_split_thread_row(
                                        thread,
                                        snippet,
                                        align,
                                        ctx.on_reply,
                                        ctx.on_toggle_resolve,
                                    )
                                })
                                .collect_view(),
                        )
                    };

                    let new_thread_views = move || {
                        let ln = new_num?;
                        let _ = ctx
                            .thread_notifier
                            .try_update_value(|reg| reg.track(CommentSide::New, ln));
                        let threads = ctx
                            .thread_index
                            .try_with_untracked(|idx| idx.at(CommentSide::New, ln).to_vec())
                            .unwrap_or_default();
                        if threads.is_empty() {
                            return None;
                        }
                        let align = if is_context_pair { SplitAlign::Full } else { SplitAlign::Right };
                        Some(
                            threads
                                .into_iter()
                                .map(|thread| {
                                    let snippet = thread.line_range.and_then(|lr| {
                                        ctx.merged_chunks.try_with_untracked(|chunks| {
                                            extract_snippet_across_merged(chunks, CommentSide::New, lr)
                                        })
                                    });
                                    render_split_thread_row(
                                        thread,
                                        snippet,
                                        align,
                                        ctx.on_reply,
                                        ctx.on_toggle_resolve,
                                    )
                                })
                                .collect_view(),
                        )
                    };

                    view! {
                        <>
                            <tr
                                class="diff-split-row"
                                data-old-line=old_line_str.clone()
                                data-new-line=new_line_str.clone()
                            >
                                <td
                                    id=old_id
                                    class=old_gutter_cls
                                    title={old_num.map(|_| "Click or drag to comment on old side")}
                                    data-gutter-side=old_num.map(|_| "old")
                                    data-gutter-line=old_line_str.clone()
                                    data-split-side=old_num.map(|_| "old")
                                    data-split-line=old_line_str.clone()
                                >
                                    <span>{old_line_text}</span>
                                    {old_num.map(|ln| {
                                        render_line_actions(CommentSide::Old, ln, None)
                                    })}
                                </td>
                                <td
                                    class=old_code_cls
                                    data-split-side=old_num.map(|_| "old")
                                    data-split-line=old_line_str.clone()
                                >
                                    {old_line.map(|l| view! {
                                        <div class="diff-code-inner">
                                            <span class=line_sigil_class(l.kind)>{line_sigil(l.kind)}</span>
                                            {render_code_line(l)}
                                        </div>
                                    })}
                                </td>

                                <td
                                    id=new_id
                                    class=new_gutter_cls
                                    title={new_num.map(|_| "Click or drag to comment on new side")}
                                    data-gutter-side=new_num.map(|_| "new")
                                    data-gutter-line=new_line_str.clone()
                                    data-split-side=new_num.map(|_| "new")
                                    data-split-line=new_line_str.clone()
                                >
                                    <span>{new_line_text}</span>
                                    {new_num.map(|ln| {
                                        render_line_actions(
                                            CommentSide::New,
                                            ln,
                                            (!ctx.is_commit_msg).then_some(ln),
                                        )
                                    })}
                                </td>
                                <td
                                    class=new_code_cls
                                    data-split-side=new_num.map(|_| "new")
                                    data-split-line=new_line_str.clone()
                                >
                                    {new_line.map(|l| view! {
                                        <div class="diff-code-inner">
                                            <span class=line_sigil_class(l.kind)>{line_sigil(l.kind)}</span>
                                            {render_code_line(l)}
                                        </div>
                                    })}
                                </td>
                            </tr>

                            {old_thread_views}
                            {new_thread_views}

                            {move || {
                                if !old_composer_here() {
                                    return None;
                                }
                                ctx.active_composer.get().map(|comp| {
                                    let align = if is_context_pair { SplitAlign::Full } else { SplitAlign::Left };
                                    render_split_composer_row(comp, submit_old.clone(), align, ctx.active_composer, ctx.on_create_thread)
                                })
                            }}

                            {move || {
                                if !new_composer_here() {
                                    return None;
                                }
                                ctx.active_composer.get().map(|comp| {
                                    let align = if is_context_pair { SplitAlign::Full } else { SplitAlign::Right };
                                    render_split_composer_row(comp, submit_new.clone(), align, ctx.active_composer, ctx.on_create_thread)
                                })
                            }}
                        </>
                    }
                }).collect_view()}
            </tbody>
        </table>
    }
}

fn render_split_thread_row(
    thread: JjCommentThread,
    snippet: Option<String>,
    align: SplitAlign,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
) -> impl IntoView {
    let slot_class = split_slot_class(align);
    view! {
        <tr class="diff-inline-slot">
            <td colspan=4 class="diff-inline-cell">
                <div class=slot_class>
                    <CommentThreadCard
                        thread=thread
                        code_snippet=snippet
                        on_reply=on_reply
                        on_toggle_resolve=on_toggle_resolve
                    />
                </div>
            </td>
        </tr>
    }
}

fn render_split_composer_row(
    comp: ActiveComposer,
    submit_file_path: String,
    align: SplitAlign,
    active_composer: RwSignal<Option<ActiveComposer>>,
    on_create_thread: Callback<CreateThreadEvent>,
) -> impl IntoView {
    let sp = submit_file_path;
    let slot_class = split_slot_class(align);
    let title = format_composer_title(comp.range, comp.side);
    view! {
        <tr class="diff-inline-slot">
            <td colspan=4 class="diff-inline-cell">
                <div class=slot_class>
                    <CommentComposer
                        title=title
                        selected_code=Some(comp.code_snippet.clone())
                        on_submit=Callback::new(move |evt: CommentSubmitEvent| {
                            let on_done = evt.on_done;
                            let wrapped = Callback::new(move |res: Result<(), String>| {
                                if res.is_ok() {
                                    let _ = active_composer.try_set(None);
                                }
                                on_done.run(res);
                            });
                            on_create_thread.run(CreateThreadEvent {
                                file_path: sp.clone(),
                                side: comp.side,
                                line_range: Some(comp.range),
                                body: evt.body,
                                on_done: wrapped,
                            });
                        })
                        on_cancel=Callback::new(move |()| active_composer.set(None))
                    />
                </div>
            </td>
        </tr>
    }
}

fn collect_rendered_code_keys(
    merged_chunks: &[MergedChunk],
    split_chunks: &[Vec<SideBySideRow>],
    chunk_limits: &[usize],
    mode: DiffViewMode,
) -> HashSet<(CommentSide, u32)> {
    let mut keys = HashSet::new();
    for (merged_idx, (mc, &chunk_limit)) in
        merged_chunks.iter().zip(chunk_limits.iter()).enumerate()
    {
        if chunk_limit == 0 {
            continue;
        }
        if mode == DiffViewMode::Split {
            let Some(rows) = split_chunks.get(merged_idx) else {
                continue;
            };
            let visible_rows = &rows[..chunk_limit.min(rows.len())];
            for row in visible_rows {
                if let Some(old_n) = row
                    .old_line_idx
                    .and_then(|i| mc.line(i))
                    .and_then(|l| l.old_line_number)
                {
                    keys.insert((CommentSide::Old, old_n));
                }
                if let Some(new_n) = row
                    .new_line_idx
                    .and_then(|i| mc.line(i))
                    .and_then(|l| l.new_line_number)
                {
                    keys.insert((CommentSide::New, new_n));
                }
            }
        } else {
            let limit = mc.lines.len().min(chunk_limit);
            for idx in 0..limit {
                let Some(line) = mc.line(idx) else {
                    continue;
                };
                if line.kind == DiffLineKind::Delete {
                    if let Some(old_n) = line.old_line_number {
                        keys.insert((CommentSide::Old, old_n));
                    }
                } else {
                    if let Some(new_n) = line.new_line_number {
                        keys.insert((CommentSide::New, new_n));
                    }
                    if line.kind == DiffLineKind::Context
                        && let Some(old_n) = line.old_line_number
                    {
                        keys.insert((CommentSide::Old, old_n));
                    }
                }
            }
        }
    }
    keys
}

fn extract_chunk_line_range_snippet(
    mc: &MergedChunk,
    side: CommentSide,
    range: LineRangeSpec,
) -> String {
    mc.iter_lines()
        .filter_map(|l| {
            let ln = match side {
                CommentSide::Old => l.old_line_number,
                CommentSide::New => l.new_line_number,
            }?;
            (ln >= range.start && ln <= range.end).then_some(l.content.as_str())
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn extract_snippet_across_merged(
    chunks: &[MergedChunk],
    side: CommentSide,
    range: LineRangeSpec,
) -> String {
    let mut parts = Vec::new();
    for chunk in chunks {
        let s = extract_chunk_line_range_snippet(chunk, side, range);
        if !s.is_empty() {
            parts.push(s);
        }
    }
    parts.join("\n")
}

fn selection_class(
    drag: Option<LineSelectionDrag>,
    composer: Option<&ActiveComposer>,
    side: CommentSide,
    line_num: Option<u32>,
) -> &'static str {
    let Some(ln) = line_num else {
        return "";
    };
    if let Some(d) = drag
        && d.side == side
    {
        let min = d.anchor_line.min(d.current_line);
        let max = d.anchor_line.max(d.current_line);
        if ln >= min && ln <= max {
            return "line-row--drag-selected";
        }
    }
    if let Some(c) = composer
        && c.side == side
        && ln >= c.range.start
        && ln <= c.range.end
    {
        return "line-row--comment-selected";
    }
    ""
}

fn format_composer_title(range: LineRangeSpec, side: CommentSide) -> String {
    let side_tag = if side == CommentSide::Old {
        " (old)"
    } else {
        ""
    };
    if range.start == range.end {
        alloc::format!("Comment on line {}{side_tag}", range.start)
    } else {
        alloc::format!("Comment on lines {}-{}{side_tag}", range.start, range.end)
    }
}

fn unified_row_class(kind: DiffLineKind, is_expanded: bool) -> &'static str {
    if is_expanded {
        return "diff-row diff-row--expanded";
    }
    match kind {
        DiffLineKind::Add => "diff-row diff-row--add",
        DiffLineKind::Delete => "diff-row diff-row--del",
        DiffLineKind::Context => "diff-row diff-row--ctx",
    }
}

fn split_cell_class(kind: DiffLineKind, is_expanded: bool) -> &'static str {
    if is_expanded {
        return "diff-cell--expanded";
    }
    match kind {
        DiffLineKind::Add => "diff-cell--add",
        DiffLineKind::Delete => "diff-cell--del",
        DiffLineKind::Context => "diff-cell--ctx",
    }
}

fn split_slot_class(align: SplitAlign) -> &'static str {
    match align {
        SplitAlign::Left => "diff-inline-inner diff-inline-inner--left",
        SplitAlign::Right => "diff-inline-inner diff-inline-inner--right",
        SplitAlign::Full => "diff-inline-inner diff-inline-inner--full",
    }
}

fn line_sigil(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Add => "+",
        DiffLineKind::Delete => "-",
        DiffLineKind::Context => " ",
    }
}

fn line_sigil_class(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Add => "diff-sigil diff-sigil--add",
        DiffLineKind::Delete => "diff-sigil diff-sigil--del",
        DiffLineKind::Context => "diff-sigil diff-sigil--ctx",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tellit_types::{DiffChunk, DiffLine};

    fn mk_line(kind: DiffLineKind, old_n: Option<u32>, new_n: Option<u32>, text: &str) -> DiffLine {
        DiffLine {
            kind,
            content: String::from(text),
            old_line_number: old_n,
            new_line_number: new_n,
            syntax_spans: Vec::new(),
            word_diff: Vec::new(),
        }
    }

    #[test]
    fn extracts_line_range_snippet_for_requested_side() {
        let file = Arc::new(DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 2,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 3,
                header: String::from("@@ -1,2 +1,3 @@"),
                lines: alloc::vec![
                    mk_line(DiffLineKind::Context, Some(1), Some(1), "ctx 1"),
                    mk_line(DiffLineKind::Delete, Some(2), None, "old 2"),
                    mk_line(DiffLineKind::Add, None, Some(2), "new 2"),
                    mk_line(DiffLineKind::Add, None, Some(3), "new 3"),
                ],
            }],
            chunks_loaded: true,
        });

        assert_eq!(
            extract_snippet_for_file(
                &file,
                None,
                CommentSide::New,
                LineRangeSpec { start: 1, end: 3 }
            ),
            "ctx 1\nnew 2\nnew 3"
        );
        assert_eq!(
            extract_snippet_for_file(
                &file,
                None,
                CommentSide::Old,
                LineRangeSpec { start: 2, end: 2 }
            ),
            "old 2"
        );
    }

    #[test]
    fn thread_index_resolves_unified_and_split_threads_in_constant_time() {
        let mk_thread = |id: &str, side: CommentSide, end: u32| JjCommentThread {
            id: String::from(id),
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: end, end }),
            side,
            resolved: false,
            commit_id: String::from("abc"),
            change_id: String::from("ch1"),
            comments: Vec::new(),
        };

        let threads = alloc::vec![
            mk_thread("t-new-2", CommentSide::New, 2),
            mk_thread("t-old-2", CommentSide::Old, 2),
        ];
        let idx = ThreadIndex::from_threads(&threads);

        let ctx_line = mk_line(DiffLineKind::Context, Some(2), Some(2), "ctx");
        let unified_ids: Vec<String> = idx
            .unified_line_threads_for(
                ctx_line.kind,
                ctx_line.old_line_number,
                ctx_line.new_line_number,
            )
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(unified_ids, alloc::vec!["t-new-2", "t-old-2"]);
        assert_eq!(idx.at(CommentSide::Old, 2).len(), 1);
        assert_eq!(idx.at(CommentSide::New, 2).len(), 1);
        assert!(idx.at(CommentSide::New, 99).is_empty());

        // Resolving one thread only reports that line's key as changed.
        let mut resolved_threads = threads.clone();
        resolved_threads[0].resolved = true;
        let next_idx = ThreadIndex::from_threads(&resolved_threads);
        assert_eq!(idx.diff_keys(&next_idx), alloc::vec![(CommentSide::New, 2)]);
        assert!(next_idx.diff_keys(&next_idx).is_empty());

        // Hiding a resolved thread reports only its removed key, leaving other lines untouched.
        let filtered_idx = ThreadIndex::from_threads(&threads[1..]);
        assert_eq!(
            idx.diff_keys(&filtered_idx),
            alloc::vec![(CommentSide::New, 2)]
        );
    }

    #[test]
    fn collects_rendered_code_keys_for_unified_and_split_windows() {
        let file = Arc::new(DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 10,
                old_lines: 2,
                new_start: 10,
                new_lines: 2,
                header: String::from("@@ -10,2 +10,2 @@"),
                lines: alloc::vec![
                    mk_line(DiffLineKind::Context, Some(10), Some(10), "ctx"),
                    mk_line(DiffLineKind::Delete, Some(11), None, "old"),
                    mk_line(DiffLineKind::Add, None, Some(11), "new"),
                ],
            }],
            chunks_loaded: true,
        });
        let merged = merge_chunks_for_file(&file, None);

        // Unified window limited to first 2 lines excludes the added line 11.
        let unified_partial = collect_rendered_code_keys(&merged, &[], &[2], DiffViewMode::Unified);
        assert!(unified_partial.contains(&(CommentSide::Old, 10)));
        assert!(unified_partial.contains(&(CommentSide::New, 10)));
        assert!(unified_partial.contains(&(CommentSide::Old, 11)));
        assert!(!unified_partial.contains(&(CommentSide::New, 11)));

        // Split mode pairs Delete 11 + Add 11 onto row index 1, so limit 2 includes both sides.
        let split_chunks: Vec<Vec<SideBySideRow>> =
            merged.iter().map(pair_side_by_side_rows).collect();
        let split_all =
            collect_rendered_code_keys(&merged, &split_chunks, &[2], DiffViewMode::Split);
        assert!(split_all.contains(&(CommentSide::Old, 10)));
        assert!(split_all.contains(&(CommentSide::New, 10)));
        assert!(split_all.contains(&(CommentSide::Old, 11)));
        assert!(split_all.contains(&(CommentSide::New, 11)));
    }

    #[test]
    fn chunk_window_renders_small_files_in_full_and_slices_large_files_progressively() {
        // Under the 500-line threshold, every chunk renders in full regardless of visible_limit.
        let small = compute_chunk_window(&[120, 200, 180], 500, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(small.total_lines, 500);
        assert_eq!(small.shown_lines, 500);
        assert_eq!(small.remaining_lines, 0);
        assert_eq!(small.chunk_limits, alloc::vec![120, 200, 180]);

        // Over 500 lines, slices chunks sequentially up to visible_limit.
        let step1 = compute_chunk_window(&[100, 400, 300], 800, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(step1.total_lines, 800);
        assert_eq!(step1.shown_lines, 150);
        assert_eq!(step1.remaining_lines, 650);
        assert_eq!(step1.chunk_limits, alloc::vec![100, 50, 0]);

        // Expanding the budget reveals more lines and eventually all chunks.
        let step2 = compute_chunk_window(&[100, 400, 300], 800, CHUNK_WINDOW_STEP_LINES * 4);
        assert_eq!(step2.shown_lines, 600);
        assert_eq!(step2.remaining_lines, 200);
        assert_eq!(step2.chunk_limits, alloc::vec![100, 400, 100]);

        let all = compute_chunk_window(&[100, 400, 300], 800, usize::MAX);
        assert_eq!(all.shown_lines, 800);
        assert_eq!(all.remaining_lines, 0);
        assert_eq!(all.chunk_limits, alloc::vec![100, 400, 300]);

        // Split mode: 300 paired rows from 600 merged lines (300 Delete + 300 Add) still windows
        // because progressive gating uses total_merged_lines (> 500), not paired row count.
        let split_window = compute_chunk_window(&[300], 600, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(split_window.total_lines, 300);
        assert_eq!(split_window.shown_lines, 150);
        assert_eq!(split_window.remaining_lines, 150);
        assert_eq!(split_window.chunk_limits, alloc::vec![150]);
    }

    #[test]
    fn gap_expand_window_limit_never_hides_visible_rows() {
        // Staying under the 500-line threshold requires no limit change.
        assert_eq!(
            next_window_limit_after_gap_expand(400, 400, CHUNK_WINDOW_STEP_LINES, 20),
            None
        );
        // Crossing the 500-line threshold keeps all 490 visible rows plus the 20 newly revealed rows.
        assert_eq!(
            next_window_limit_after_gap_expand(490, 490, CHUNK_WINDOW_STEP_LINES, 20),
            Some(510)
        );
        // Expanding an upper gap on an already-windowed diff grows the budget by the revealed count.
        assert_eq!(
            next_window_limit_after_gap_expand(800, 150, CHUNK_WINDOW_STEP_LINES, 20),
            Some(170)
        );
        // Already fully expanded (usize::MAX) stays untouched.
        assert_eq!(
            next_window_limit_after_gap_expand(800, 800, usize::MAX, 20),
            None
        );
    }

    #[test]
    fn expand_file_button_and_auto_window_floor_handle_large_added_and_modified_files() {
        // Large Added file (>500 lines): no hidden gaps, but progressive window truncates rows.
        let added_lines: Vec<tellit_types::DiffLine> = (1..=650u32)
            .map(|n| mk_line(DiffLineKind::Add, None, Some(n), "added"))
            .collect();
        let added_file = Arc::new(DiffFile {
            path: String::from("src/new_big.rs"),
            old_path: None,
            status: FileStatus::Added,
            additions: 650,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 0,
                old_lines: 0,
                new_start: 1,
                new_lines: 650,
                header: String::from("@@ -0,0 +1,650 @@"),
                lines: added_lines,
            }],
            chunks_loaded: true,
        });
        let added_merged = merge_chunks_for_file(&added_file, None);

        // Unresolved in-hunk comment at line 400 widens the auto window floor even with no auto_slices.
        let threads = alloc::vec![JjCommentThread {
            id: String::from("t-in-hunk"),
            change_id: String::from("chg"),
            commit_id: String::from("cid"),
            file_path: String::from("src/new_big.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec {
                start: 400,
                end: 400
            }),
            comments: alloc::vec![String::from("check")],
            resolved: false,
        }];
        let floor = auto_window_floor_for_threads(&added_merged, DiffViewMode::Unified, &threads);
        assert_eq!(floor, 400 + CHUNK_WINDOW_STEP_LINES);

        // Truncated at floor (550 < 650) shows "Expand file".
        assert_eq!(
            compute_expand_file_button_state(
                &added_file,
                &added_merged,
                None,
                DiffViewMode::Unified,
                floor,
                floor,
            ),
            ExpandFileButtonState::ExpandFile
        );
        // Expanding the window to usize::MAX flips to "Collapse context".
        assert_eq!(
            compute_expand_file_button_state(
                &added_file,
                &added_merged,
                None,
                DiffViewMode::Unified,
                usize::MAX,
                floor,
            ),
            ExpandFileButtonState::CollapseContext
        );

        // Large Modified file expanded across all gaps: stays ExpandFile if still window-truncated,
        // and flips to CollapseContext once visible_line_limit reveals all rows.
        let mod_lines: Vec<tellit_types::DiffLine> = (1..=600u32)
            .map(|n| mk_line(DiffLineKind::Context, Some(n), Some(n), "ctx"))
            .collect();
        let mod_file = Arc::new(DiffFile {
            path: String::from("src/big.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 600,
                new_start: 1,
                new_lines: 600,
                header: String::from("@@ -1,600 +1,600 @@"),
                lines: mod_lines,
            }],
            chunks_loaded: true,
        });
        let exp = FileExpandedState {
            new_total_lines: Some(600),
            expand_entire_file: true,
            ..FileExpandedState::default()
        };
        let mod_merged = merge_chunks_for_file(&mod_file, Some(&exp));
        assert_eq!(
            compute_expand_file_button_state(
                &mod_file,
                &mod_merged,
                Some(&exp),
                DiffViewMode::Unified,
                CHUNK_WINDOW_STEP_LINES,
                CHUNK_WINDOW_STEP_LINES,
            ),
            ExpandFileButtonState::ExpandFile
        );
        assert_eq!(
            compute_expand_file_button_state(
                &mod_file,
                &mod_merged,
                Some(&exp),
                DiffViewMode::Unified,
                usize::MAX,
                CHUNK_WINDOW_STEP_LINES,
            ),
            ExpandFileButtonState::CollapseContext
        );
    }

    #[test]
    fn expand_bar_scroll_offset_and_delta_pin_surviving_bar() {
        // Bar cleanly inside visible region keeps its exact clicked offset.
        let offset = compute_expand_bar_viewport_offset(420.0, 28.0, 50.0, 850.0, 90.0).unwrap();
        assert!((offset - 370.0).abs() < 1e-6);

        // Bar partially tucked behind sticky header clamps below header_bottom.
        let clamped_top =
            compute_expand_bar_viewport_offset(70.0, 28.0, 50.0, 850.0, 90.0).unwrap();
        assert!((clamped_top - 40.0).abs() < 1e-6);

        // Bar partially visible near the bottom of .diff-main stays pinned at its clicked position.
        let near_bottom =
            compute_expand_bar_viewport_offset(840.0, 28.0, 50.0, 850.0, 90.0).unwrap();
        assert!((near_bottom - (840.0 - 50.0)).abs() < 1e-6);

        // Bar completely off-screen below .diff-main clamps into view.
        let offscreen_bottom =
            compute_expand_bar_viewport_offset(900.0, 28.0, 50.0, 850.0, 90.0).unwrap();
        assert!((offscreen_bottom - (822.0 - 50.0)).abs() < 1e-6);

        // Unlaid-out zero-height bar returns None.
        assert_eq!(
            compute_expand_bar_viewport_offset(420.0, 0.0, 50.0, 850.0, 90.0),
            None
        );

        // Revealing 20 lines (~400px) above the bar pushes bar_top from 420 to 820 -> scroll_top +400.
        let pushed_down =
            compute_expand_bar_target_scroll_top(500.0, 820.0, 50.0, offset, 0.5).unwrap();
        assert!((pushed_down - 900.0).abs() < 1e-6);

        // Upward shift clamps scroll_top at 0.0.
        let shifted_up =
            compute_expand_bar_target_scroll_top(40.0, 300.0, 50.0, offset, 0.5).unwrap();
        assert!((shifted_up - 0.0).abs() < 1e-6);

        // Already pinned within tolerance returns None.
        assert_eq!(
            compute_expand_bar_target_scroll_top(900.0, 420.3, 50.0, offset, 0.5),
            None
        );
    }

    #[test]
    fn detects_surviving_gap_only_after_expansion_applies() {
        let file = Arc::new(DiffFile {
            path: String::from("src/example.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 51,
                old_lines: 1,
                new_start: 51,
                new_lines: 1,
                header: String::from("@@ -51,1 +51,1 @@"),
                lines: alloc::vec![mk_line(DiffLineKind::Add, None, Some(51), "added")],
            }],
            chunks_loaded: true,
        });
        let mut exp = FileExpandedState {
            new_total_lines: Some(120),
            ..FileExpandedState::default()
        };

        let before = merge_chunks_for_file(&file, Some(&exp));
        let top_gap = before[0].before_gap.unwrap();
        let expected_top = top_gap
            .line_bounds(false)
            .unwrap()
            .surviving_after_partial_expand(ExpandEdge::FromEnd, 20)
            .unwrap();
        let top_anchor = ExpandBarScrollAnchor {
            expected_gap: expected_top,
            edge: ExpandEdge::FromEnd,
            viewport_offset: 100.0,
        };

        // Pre-expansion chunks (while async fetch is still in flight) must not match.
        assert!(!merged_chunks_has_surviving_gap(&before, false, top_anchor));

        // Applying the slice makes the surviving top gap appear and match.
        exp.manual_slices
            .push(top_gap.take_from_edge(ExpandEdge::FromEnd, 20).slice);
        let after = merge_chunks_for_file(&file, Some(&exp));
        assert!(merged_chunks_has_surviving_gap(&after, false, top_anchor));
    }

    /// Builds a minimal [`JjCommentThread`] for inline visibility tests.
    fn mk_visibility_thread(commit_id: &str, resolved: bool) -> JjCommentThread {
        JjCommentThread {
            id: String::from("t-1"),
            change_id: String::from("chg1"),
            commit_id: String::from(commit_id),
            file_path: String::from("src/lib.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            comments: alloc::vec![String::from("note")],
            resolved,
        }
    }

    /// Verifies that unresolved threads remain visible inline regardless of commit or toggle.
    #[test]
    fn unresolved_threads_from_older_commits_stay_visible_inline() {
        let parent = "0000000000000000000000000000000000000001";
        let c0 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c2 = "cccccccccccccccccccccccccccccccccccccccc";
        let thread = mk_visibility_thread(c0, false);

        assert!(is_thread_visible_inline(&thread, true, parent, c2));
        assert!(is_thread_visible_inline(&thread, false, parent, c2));
        assert!(is_thread_visible_inline(&thread, false, "", ""));
    }

    /// Verifies parent-diff visibility for resolved threads from head versus earlier evolog commits.
    #[test]
    fn parent_diff_shows_resolved_threads_only_for_exact_base_or_head() {
        let parent = "0000000000000000000000000000000000000001";
        let c1 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let c2 = "cccccccccccccccccccccccccccccccccccccccc";

        let on_head = mk_visibility_thread(c2, true);
        assert!(is_thread_visible_inline(&on_head, true, parent, c2));
        assert!(!is_thread_visible_inline(&on_head, false, parent, c2));

        let on_earlier_evolog = mk_visibility_thread(c1, true);
        assert!(!is_thread_visible_inline(
            &on_earlier_evolog,
            true,
            parent,
            c2
        ));
        assert!(!is_thread_visible_inline(
            &on_earlier_evolog,
            false,
            parent,
            c2
        ));
    }

    /// Verifies interdiff visibility for resolved threads written on base, head, or unrelated commits.
    #[test]
    fn interdiff_shows_resolved_threads_on_base_or_head_and_hides_others() {
        let c0 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let c1 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let c2 = "cccccccccccccccccccccccccccccccccccccccc";

        let on_base = mk_visibility_thread(c1, true);
        assert!(is_thread_visible_inline(&on_base, true, c1, c2));
        assert!(!is_thread_visible_inline(&on_base, false, c1, c2));

        let on_head = mk_visibility_thread(c2, true);
        assert!(is_thread_visible_inline(&on_head, true, c1, c2));
        assert!(!is_thread_visible_inline(&on_head, false, c1, c2));

        let on_older = mk_visibility_thread(c0, true);
        assert!(!is_thread_visible_inline(&on_older, true, c1, c2));
    }

    /// Verifies case-insensitive OIDs, legacy short prefixes, and rejection of synthetic or invalid refs.
    #[test]
    fn resolved_thread_commit_matching_handles_case_prefixes_and_synthetic_refs() {
        let base_full = "0123456789abcdef0123456789abcdef01234567";
        let head_full = "fedcba9876543210fedcba9876543210fedcba98";
        let head_upper = "FEDCBA9876543210FEDCBA9876543210FEDCBA98";
        let synthetic_parent = alloc::format!("{base_full}-");

        // Case-insensitive full OID match.
        let upper_thread = mk_visibility_thread(head_upper, true);
        assert!(is_thread_visible_inline(
            &upper_thread,
            true,
            base_full,
            head_full
        ));

        // Legacy short hex prefix (>= 6 chars) stored under `.tellit/<change>/<short>/`.
        let short_base_thread = mk_visibility_thread("01234567", true);
        assert!(is_thread_visible_inline(
            &short_base_thread,
            true,
            base_full,
            head_full
        ));
        let short_head_upper = mk_visibility_thread("FEDCBA", true);
        assert!(is_thread_visible_inline(
            &short_head_upper,
            true,
            base_full,
            head_full
        ));

        // Too-short (< 6 chars), empty, or mismatched prefixes never match.
        let too_short = mk_visibility_thread("01234", true);
        assert!(!is_thread_visible_inline(
            &too_short, true, base_full, head_full
        ));
        let empty = mk_visibility_thread("", true);
        assert!(!is_thread_visible_inline(&empty, true, "", head_full));
        let non_matching_prefix = mk_visibility_thread("01234568", true);
        assert!(!is_thread_visible_inline(
            &non_matching_prefix,
            true,
            base_full,
            head_full
        ));

        // Synthetic non-OID fallback refs like `"<oid>-"`, `"parent"`, or `"@-"` never match.
        let on_base = mk_visibility_thread(base_full, true);
        assert!(!is_thread_visible_inline(
            &on_base,
            true,
            &synthetic_parent,
            head_full
        ));
        assert!(!is_thread_visible_inline(
            &on_base, true, "parent", head_full
        ));
        assert!(!is_thread_visible_inline(&on_base, true, "@-", head_full));
        let synthetic_thread = mk_visibility_thread(&synthetic_parent, true);
        assert!(!is_thread_visible_inline(
            &synthetic_thread,
            true,
            &synthetic_parent,
            head_full
        ));
    }
}
