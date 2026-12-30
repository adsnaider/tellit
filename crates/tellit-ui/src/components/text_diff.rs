//! Unified and split text diff viewer with context expansion, word highlighting, and inline review threads.

extern crate alloc;

pub(crate) mod conflict;
pub(crate) mod expanded;
pub mod full_view;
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
use crate::components::file_list::{conflict_state_pill, status_badge_class};
use crate::components::image_diff::ImageDiffBody;
use crate::components::is_plain_primary_click;
use crate::components::markdown_diff::scroll_anchor::{
    CodeRestoreFollowUp, MAX_NEAREST_LINE_DISTANCE, RestoreDistanceLimit, ScrollSurface,
    ViewScrollAnchor, ViewScrollTarget, capture_view_scroll_anchor,
    clear_chunk_content_visibility_overrides, finish_code_scroll_restore,
    force_chunks_content_visibility_visible, is_card_scrolled_into_view,
    required_window_limit_for_full_line, required_window_limit_for_line,
    required_window_limit_for_line_with_limit, restore_view_scroll_anchor,
    restore_view_scroll_anchor_with_limit, switch_markdown_mode,
};
use crate::components::markdown_diff::{MarkdownPreviewBody, MarkdownRenderMode};
use crate::components::viewed_check::{ViewedCheckIndicator, ViewedCheckState};
use crate::state::{self, AutoCollapseReason, ContentViewMode, DiffViewMode};

use conflict::{ConflictBlockView, ConflictLayoutMode, UnifiedRow, build_unified_rows};
use expanded::{
    DEFAULT_EXPAND_COUNT, ExpandEdge, ExpandedLinesMap, FileExpandedState, GapBounds, GapSlice,
    HiddenGap, MergedChunk, compute_auto_expand_plan, has_hidden_context, matches_surviving_gap,
    merge_chunks_for_file, supports_expansion,
};
use full_view::{
    FullCodeView, FullLinesLoadedEvent, build_commit_message_lines, extract_full_file_snippet,
};
use split::{SplitRow, pair_side_by_side_rows};
use word_highlight::render_code_line;

const COMMIT_MESSAGE_PATH: &str = "Commit Message";

/// Total merged line count above which an expanded file renders progressively in chunks.
pub const LARGE_FILE_WINDOW_THRESHOLD: usize = 600;
/// Initial line budget and incremental step size when progressively rendering a large file.
pub const CHUNK_WINDOW_STEP_LINES: usize = 300;
/// Bottom viewport margin in CSS pixels within which the window sentinel loads the next segment.
const WINDOW_SENTINEL_MARGIN_PX: f64 = 800.0;
/// `IntersectionObserver` root margin extending below `.diff-main` for scroll-triggered loading.
const WINDOW_SENTINEL_ROOT_MARGIN: &str = "0px 0px 800px 0px";
/// Approximate rendered CSS pixel height of one diff code row (`12px` mono at `1.45` line-height).
const ESTIMATED_ROW_HEIGHT_PX: usize = 20;

/// Progressive rendering budget across merged chunks of a large file diff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkWindowPlan {
    /// Maximum number of rows/lines to render from each merged chunk (`0` skips the chunk).
    pub chunk_limits: Vec<usize>,
    /// Total renderable rows/lines across all chunks in the file.
    pub total_lines: usize,
    /// Number of rows/lines rendered in the current window.
    pub shown_lines: usize,
    /// Remaining unrendered rows/lines deferred until scrolled into view or expanded manually.
    pub remaining_lines: usize,
}

/// One append-only render slice within a [`MergedChunk`] for progressive large-file rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChunkWindowSegment {
    /// Index of the owning merged chunk.
    pub chunk_idx: usize,
    /// Inclusive starting row index within the chunk.
    pub row_start: usize,
    /// Exclusive ending row index within the chunk.
    pub row_end: usize,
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

/// Rounds `min_limit` up to a multiple of [`CHUNK_WINDOW_STEP_LINES`], saturating on overflow.
///
/// Keeping progressive limits aligned to step boundaries ensures [`compute_chunk_window_segments`]
/// only appends new segments on subsequent steps rather than replacing a partial trailing slice.
#[must_use]
pub fn align_window_limit_to_step(min_limit: usize) -> usize {
    if min_limit == 0 {
        return 0;
    }
    let rem = min_limit % CHUNK_WINDOW_STEP_LINES;
    if rem == 0 {
        min_limit
    } else {
        min_limit.saturating_add(CHUNK_WINDOW_STEP_LINES - rem)
    }
}

/// Returns the next `visible_line_limit` after advancing by one [`CHUNK_WINDOW_STEP_LINES`] batch,
/// snapped to a step multiple (clamped to `total_rows`), or `None` once `current_limit` already
/// reaches `total_rows`.
#[must_use]
pub fn next_progressive_window_limit(current_limit: usize, total_rows: usize) -> Option<usize> {
    if current_limit >= total_rows {
        return None;
    }
    let next = align_window_limit_to_step(current_limit.saturating_add(CHUNK_WINDOW_STEP_LINES));
    Some(next.min(total_rows))
}

/// Returns the next `visible_line_limit` advancing past both `current_limit` and `shown_lines`,
/// snapped to a [`CHUNK_WINDOW_STEP_LINES`] multiple (clamped to `total_rows`).
///
/// Accounts for conflict blocks that snap `shown_lines` past the next step boundary so clicking
/// "Show next" or scrolling the sentinel always makes forward progress while keeping progressive
/// segments append-only.
#[must_use]
pub fn next_progressive_window_limit_from_shown(
    current_limit: usize,
    shown_lines: usize,
    total_rows: usize,
) -> Option<usize> {
    if shown_lines >= total_rows || current_limit >= total_rows {
        return None;
    }
    let shown_floor = (shown_lines / CHUNK_WINDOW_STEP_LINES) * CHUNK_WINDOW_STEP_LINES;
    let base = current_limit.max(shown_floor);
    let mut next = next_progressive_window_limit(base, total_rows)?;
    if next <= shown_lines && shown_lines < total_rows {
        next = next_progressive_window_limit(next, total_rows)?;
    }
    Some(next)
}

/// Partitions visible rows into append-only [`ChunkWindowSegment`] slices.
///
/// Files at or below [`LARGE_FILE_WINDOW_THRESHOLD`] emit one full segment per non-empty chunk.
/// Large files slice the visible row range into fixed `step_lines`-sized global pages split on
/// chunk boundaries, so stepping `visible_limit` by `step_lines` appends new segments without
/// remounting earlier chunk wrappers.
#[must_use]
pub fn compute_chunk_window_segments(
    chunk_row_counts: &[usize],
    total_merged_lines: usize,
    visible_limit: usize,
    step_lines: usize,
) -> Vec<ChunkWindowSegment> {
    if total_merged_lines <= LARGE_FILE_WINDOW_THRESHOLD {
        return chunk_row_counts
            .iter()
            .enumerate()
            .filter_map(|(chunk_idx, &count)| {
                (count > 0).then_some(ChunkWindowSegment {
                    chunk_idx,
                    row_start: 0,
                    row_end: count,
                })
            })
            .collect();
    }

    let plan = compute_chunk_window(chunk_row_counts, total_merged_lines, visible_limit);
    let shown = plan.shown_lines;
    if shown == 0 {
        return Vec::new();
    }

    let step = step_lines.max(1);
    let mut segments = Vec::new();
    let mut chunk_idx = 0usize;
    let mut chunk_global_start = 0usize;
    let mut page_start = 0usize;

    while page_start < shown {
        let page_end = page_start.saturating_add(step).min(shown);
        while chunk_idx < chunk_row_counts.len() {
            let chunk_global_end = chunk_global_start.saturating_add(chunk_row_counts[chunk_idx]);
            if chunk_global_end <= page_start {
                chunk_global_start = chunk_global_end;
                chunk_idx += 1;
            } else {
                break;
            }
        }

        let mut scan_idx = chunk_idx;
        let mut scan_start = chunk_global_start;
        while scan_idx < chunk_row_counts.len() && scan_start < page_end {
            let count = chunk_row_counts[scan_idx];
            let scan_end = scan_start.saturating_add(count);
            let ov_start = page_start.max(scan_start);
            let ov_end = page_end.min(scan_end);
            if ov_start < ov_end {
                segments.push(ChunkWindowSegment {
                    chunk_idx: scan_idx,
                    row_start: ov_start - scan_start,
                    row_end: ov_end - scan_start,
                });
            }
            if scan_end <= page_end {
                scan_start = scan_end;
                scan_idx += 1;
            } else {
                break;
            }
        }

        chunk_idx = scan_idx;
        chunk_global_start = scan_start;
        page_start = page_end;
    }

    segments
}

/// Estimates the `contain-intrinsic-size` block height for a chunk segment so newly appended
/// offscreen `content-visibility: auto` segments reserve realistic height and push the sentinel
/// cleanly outside the load margin instead of collapsing to a tiny placeholder.
#[must_use]
fn estimated_segment_intrinsic_height_px(row_count: usize) -> usize {
    row_count.saturating_mul(ESTIMATED_ROW_HEIGHT_PX).max(40)
}

/// Returns `true` when the sentinel band `[sentinel_top, sentinel_bottom]` intersects
/// `.diff-main`'s vertical band extended downward by `bottom_margin_px`.
#[must_use]
fn sentinel_within_load_margin(
    sentinel_top: f64,
    sentinel_bottom: f64,
    main_top: f64,
    main_bottom: f64,
    bottom_margin_px: f64,
) -> bool {
    sentinel_bottom > sentinel_top
        && main_bottom > main_top
        && sentinel_bottom >= main_top
        && sentinel_top <= main_bottom + bottom_margin_px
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
#[must_use]
pub fn commit_oid_matches(a: &str, b: &str) -> bool {
    if !is_hex_commit_ref(a) || !is_hex_commit_ref(b) {
        return false;
    }
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    longer
        .get(..shorter.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(shorter))
}

/// Returns `true` when `thread` targets `file`, matching `file.old_path` for `CommentSide::Old`
/// threads on renamed files.
#[must_use]
pub fn thread_matches_file(thread: &JjCommentThread, file: &DiffFile) -> bool {
    thread.file_path == file.path
        || (thread.side == CommentSide::Old
            && file.old_path.as_deref() == Some(thread.file_path.as_str()))
}

/// Selects the repository-relative path to submit when creating a comment on `side` of `file`.
///
/// For `CommentSide::Old` on a renamed file, comments are anchored against the base commit's
/// `old_path` so `.tellit/` matches the path that existed in `base_commit`.
#[must_use]
pub fn comment_submit_path(file: &DiffFile, side: CommentSide) -> &str {
    match side {
        CommentSide::Old => file.old_path.as_deref().unwrap_or(file.path.as_str()),
        CommentSide::New => file.path.as_str(),
    }
}

/// Filters `active_threads` to those that were not placed inline on any rendered code row in
/// `placed_keys`.
#[must_use]
fn collect_unplaced_threads(
    active_threads: &[JjCommentThread],
    placed_keys: &HashSet<(CommentSide, u32)>,
) -> Vec<JjCommentThread> {
    active_threads
        .iter()
        .filter(|t| {
            t.line_range
                .is_none_or(|lr| !placed_keys.contains(&(t.side, lr.end)))
        })
        .cloned()
        .collect()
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
    if let Some(exp) = exp_state {
        let (cached, total) = match side {
            CommentSide::Old => (&exp.old_lines, exp.old_total_lines),
            CommentSide::New => (&exp.new_lines, exp.new_total_lines),
        };
        if cached.is_complete() || cached.has_range(range.start, range.end, total) {
            let from_cache = extract_full_file_snippet(cached, range);
            if !from_cache.is_empty() {
                return from_cache;
            }
        }
    }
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
    ViewMode,
    ExpandBar,
}

/// Scroll anchor captured before a code context expand or collapse operation.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ContextScrollAnchor {
    /// Partial `ExpandBar` click (`↑ 20 above` / `↓ 20 below`): keep the surviving `ExpandBar`
    /// pinned at `viewport_offset`.
    SurvivingBar {
        /// Expected inclusive 1-based line bounds of the surviving hidden gap after expansion.
        expected_gap: GapBounds,
        /// Edge from which lines were revealed, used as a fallback selector if the far end splits.
        edge: ExpandEdge,
        /// Target vertical offset relative to `.diff-main`'s top edge.
        viewport_offset: f64,
    },
    /// Full-gap `ExpandBar` click (`↕ Expand all N`): the bar disappears, so pin the first newly
    /// revealed line (`target_line`) to the clicked bar's `viewport_offset`.
    GapStartLine {
        /// 1-based line number of `gap_bounds.start`.
        target_line: u32,
        /// Target vertical offset relative to `.diff-main`'s top edge.
        viewport_offset: f64,
        /// Whether `target_line` addresses the old-file side (deleted files).
        use_old: bool,
    },
    /// Header `"Expand file"` or `"Collapse context"` click while scrolled into the card: pin the
    /// viewport focal code line across the expansion or collapse.
    FocalLine {
        /// Captured code viewport anchor.
        tab_anchor: ViewScrollAnchor,
        /// Maximum line-matching distance (`Bounded` on expand, `Unbounded` on collapse).
        distance_limit: RestoreDistanceLimit,
        /// `true` when waiting for manual expansions to collapse (`"Collapse context"`).
        expect_collapsed: bool,
    },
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

/// Computes the updated `.diff-main.scroll_top` that returns `el_top` to
/// `main_top + viewport_offset`, or `None` when already within `tolerance_px`.
#[must_use]
fn compute_expand_bar_target_scroll_top(
    current_scroll_top: f64,
    el_top: f64,
    main_top: f64,
    viewport_offset: f64,
    tolerance_px: f64,
) -> Option<f64> {
    let desired_top = main_top + viewport_offset;
    let delta = el_top - desired_top;
    if delta.abs() <= tolerance_px {
        return None;
    }
    Some((current_scroll_top + delta).max(0.0))
}

fn merged_chunks_has_surviving_gap(
    merged_chunks: &[MergedChunk],
    use_old: bool,
    expected_gap: GapBounds,
    edge: ExpandEdge,
) -> bool {
    merged_chunks.iter().any(|mc| {
        mc.before_gap
            .and_then(|g| g.line_bounds(use_old))
            .is_some_and(|b| matches_surviving_gap(b, expected_gap, edge))
            || mc
                .after_gap
                .and_then(|g| g.line_bounds(use_old))
                .is_some_and(|b| matches_surviving_gap(b, expected_gap, edge))
    })
}

fn merged_chunks_contains_line(
    merged_chunks: &[MergedChunk],
    use_old: bool,
    target_line: u32,
) -> bool {
    merged_chunks.iter().any(|mc| {
        mc.iter_lines().any(|line| {
            let line_num = if use_old {
                line.old_line_number.or(line.new_line_number)
            } else {
                line.new_line_number.or(line.old_line_number)
            };
            line_num == Some(target_line)
        })
    })
}

fn merged_chunks_all_gaps_expanded(
    file: &DiffFile,
    merged_chunks: &[MergedChunk],
    exp_state: Option<&FileExpandedState>,
) -> bool {
    file.chunks_loaded && !has_hidden_context(file, merged_chunks, exp_state)
}

fn context_anchor_is_ready(
    anchor: ContextScrollAnchor,
    file: &DiffFile,
    merged_chunks: &[MergedChunk],
    exp_state: Option<&FileExpandedState>,
) -> bool {
    let use_old = file.status == FileStatus::Deleted;
    match anchor {
        ContextScrollAnchor::SurvivingBar {
            expected_gap, edge, ..
        } => merged_chunks_has_surviving_gap(merged_chunks, use_old, expected_gap, edge),
        ContextScrollAnchor::GapStartLine {
            target_line,
            use_old: anchor_old,
            ..
        } => merged_chunks_contains_line(merged_chunks, anchor_old || use_old, target_line),
        ContextScrollAnchor::FocalLine {
            expect_collapsed: true,
            ..
        } => exp_state.is_none_or(|st| !st.has_manual_expansion()),
        ContextScrollAnchor::FocalLine {
            expect_collapsed: false,
            ..
        } => merged_chunks_all_gaps_expanded(file, merged_chunks, exp_state),
    }
}

fn required_window_limit_for_context_anchor(
    anchor: ContextScrollAnchor,
    merged_chunks: &[MergedChunk],
    mode: DiffViewMode,
    current_limit: usize,
) -> Option<usize> {
    let (target_line, distance_limit) = match anchor {
        ContextScrollAnchor::SurvivingBar {
            expected_gap, edge, ..
        } => {
            let adjacent = match edge {
                ExpandEdge::FromStart => expected_gap.start.saturating_sub(1).max(1),
                ExpandEdge::FromEnd => expected_gap.end.saturating_add(1),
            };
            (
                adjacent,
                RestoreDistanceLimit::Bounded(MAX_NEAREST_LINE_DISTANCE),
            )
        }
        ContextScrollAnchor::GapStartLine { target_line, .. } => (
            target_line,
            RestoreDistanceLimit::Bounded(MAX_NEAREST_LINE_DISTANCE),
        ),
        ContextScrollAnchor::FocalLine {
            tab_anchor,
            distance_limit,
            ..
        } => (tab_anchor.source_line?, distance_limit),
    };
    required_window_limit_for_line_with_limit(
        merged_chunks,
        mode,
        current_limit,
        target_line,
        distance_limit,
    )
}

fn measure_expand_bar_viewport_offset(
    card_el: &web_sys::Element,
    bar_el: &web_sys::Element,
) -> Option<f64> {
    let main_el = card_el.closest(".diff-main").ok().flatten()?;
    let main_rect = main_el.get_bounding_client_rect();
    let bar_rect = bar_el.get_bounding_client_rect();
    let header_bottom = card_el
        .query_selector(".diff-card__header")
        .ok()
        .flatten()
        .map_or(main_rect.top(), |h| h.get_bounding_client_rect().bottom());
    compute_expand_bar_viewport_offset(
        bar_rect.top(),
        bar_rect.height(),
        main_rect.top(),
        main_rect.bottom(),
        header_bottom,
    )
}

fn capture_partial_gap_scroll_anchor(
    card_el: &web_sys::Element,
    bar_el: &web_sys::Element,
    expected_gap: GapBounds,
    edge: ExpandEdge,
) -> Option<ContextScrollAnchor> {
    let viewport_offset = measure_expand_bar_viewport_offset(card_el, bar_el)?;
    Some(ContextScrollAnchor::SurvivingBar {
        expected_gap,
        edge,
        viewport_offset,
    })
}

fn capture_full_gap_scroll_anchor(
    card_el: &web_sys::Element,
    bar_el: &web_sys::Element,
    gap_bounds: GapBounds,
    use_old: bool,
) -> Option<ContextScrollAnchor> {
    let viewport_offset = measure_expand_bar_viewport_offset(card_el, bar_el)?;
    Some(ContextScrollAnchor::GapStartLine {
        target_line: gap_bounds.start,
        viewport_offset,
        use_old,
    })
}

fn find_surviving_expand_bar(
    card_el: &web_sys::Element,
    expected_gap: GapBounds,
    edge: ExpandEdge,
) -> Option<web_sys::Element> {
    let exact_selector = alloc::format!(
        ".expand-bar[data-gap-start=\"{}\"][data-gap-end=\"{}\"]",
        expected_gap.start,
        expected_gap.end,
    );
    if let Ok(Some(el)) = card_el.query_selector(&exact_selector) {
        return Some(el);
    }
    let fallback_selector = match edge {
        ExpandEdge::FromStart => {
            alloc::format!(".expand-bar[data-gap-start=\"{}\"]", expected_gap.start)
        }
        ExpandEdge::FromEnd => {
            alloc::format!(".expand-bar[data-gap-end=\"{}\"]", expected_gap.end)
        }
    };
    card_el.query_selector(&fallback_selector).ok().flatten()
}

fn find_gap_start_row(
    card_el: &web_sys::Element,
    target_line: u32,
    use_old: bool,
) -> Option<web_sys::Element> {
    let attr = if use_old {
        "data-old-line"
    } else {
        "data-new-line"
    };
    let selector = alloc::format!("tr[{attr}=\"{target_line}\"]");
    card_el.query_selector(&selector).ok().flatten()
}

fn align_element_to_offset(
    main_el: &web_sys::Element,
    el: &web_sys::Element,
    viewport_offset: f64,
) {
    if !el.is_connected() {
        return;
    }
    let rect = el.get_bounding_client_rect();
    if rect.height() <= 0.0 {
        return;
    }
    let main_top = main_el.get_bounding_client_rect().top();
    if let Some(target) = compute_expand_bar_target_scroll_top(
        f64::from(main_el.scroll_top()),
        rect.top(),
        main_top,
        viewport_offset,
        0.5,
    ) {
        main_el.set_scroll_top(target.round() as i32);
    }
}

enum ContextRestoreFollowUp {
    Element { anchor: ContextScrollAnchor },
    Focal(CodeRestoreFollowUp),
}

fn find_context_anchor_element(
    card_el: &web_sys::Element,
    anchor: ContextScrollAnchor,
) -> Option<(web_sys::Element, f64)> {
    match anchor {
        ContextScrollAnchor::SurvivingBar {
            expected_gap,
            edge,
            viewport_offset,
        } => find_surviving_expand_bar(card_el, expected_gap, edge).map(|el| (el, viewport_offset)),
        ContextScrollAnchor::GapStartLine {
            target_line,
            viewport_offset,
            use_old,
        } => find_gap_start_row(card_el, target_line, use_old).map(|el| (el, viewport_offset)),
        ContextScrollAnchor::FocalLine { .. } => None,
    }
}

/// Restores `.diff-main.scroll_top` so the element matching `anchor` stays pinned after context
/// expansion or collapse.
fn restore_context_scroll_anchor(
    card_el: &web_sys::Element,
    anchor: ContextScrollAnchor,
) -> Option<ContextRestoreFollowUp> {
    if let ContextScrollAnchor::FocalLine {
        tab_anchor,
        distance_limit,
        ..
    } = anchor
    {
        return restore_view_scroll_anchor_with_limit(card_el, tab_anchor, distance_limit)
            .map(ContextRestoreFollowUp::Focal);
    }

    let forced_chunks = force_chunks_content_visibility_visible(card_el);
    let Ok(Some(main_el)) = card_el.closest(".diff-main") else {
        if forced_chunks {
            clear_chunk_content_visibility_overrides(card_el);
        }
        return None;
    };
    let Some((target_el, viewport_offset)) = find_context_anchor_element(card_el, anchor) else {
        if forced_chunks {
            clear_chunk_content_visibility_overrides(card_el);
        }
        return None;
    };

    align_element_to_offset(&main_el, &target_el, viewport_offset);
    // Re-check immediately in case setting `scroll_top` changed scrollbar/layout metrics.
    align_element_to_offset(&main_el, &target_el, viewport_offset);

    forced_chunks.then_some(ContextRestoreFollowUp::Element { anchor })
}

/// Releases temporary `.diff-chunk-wrapper` `content-visibility` overrides after the restore
/// frame paints and corrects any residual anchor drift.
fn finish_context_scroll_restore(card_el: &web_sys::Element, follow_up: &ContextRestoreFollowUp) {
    match follow_up {
        ContextRestoreFollowUp::Element { anchor } => {
            clear_chunk_content_visibility_overrides(card_el);
            if let Ok(Some(main_el)) = card_el.closest(".diff-main")
                && let Some((target_el, viewport_offset)) =
                    find_context_anchor_element(card_el, *anchor)
            {
                align_element_to_offset(&main_el, &target_el, viewport_offset);
            }
        }
        ContextRestoreFollowUp::Focal(code_follow_up) => {
            finish_code_scroll_restore(card_el, code_follow_up);
        }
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

    fn is_active(self) -> bool {
        self.raf_id.try_get_value().flatten().is_some()
            || self.chunks_cv_overridden.try_get_value().unwrap_or(false)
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
            let Some(_current_cb) = self.raf_cb.try_update_value(Option::take).flatten() else {
                return;
            };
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
                let Some(_finish_self) = self.raf_cb.try_update_value(Option::take).flatten()
                else {
                    return;
                };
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
                if self.raf_id.try_set_value(Some(follow_id)).is_some() {
                    let _ = win.cancel_animation_frame(follow_id);
                    let _ = self.chunks_cv_overridden.try_set_value(false);
                    clear_chunk_content_visibility_overrides(el);
                    return;
                }
                let _ = self.raf_kind.try_set_value(Some(kind));
                let _ = self.raf_cb.try_set_value(Some(finish_cb));
            } else {
                let _ = self.chunks_cv_overridden.try_set_value(false);
                clear_chunk_content_visibility_overrides(el);
            }
        });
        if let Ok(id) = window.request_animation_frame(cb.as_ref().unchecked_ref()) {
            if self.raf_id.try_set_value(Some(id)).is_some() {
                let _ = window.cancel_animation_frame(id);
                return;
            }
            let _ = self.raf_kind.try_set_value(Some(kind));
            let _ = self.raf_cb.try_set_value(Some(cb));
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

fn conflict_block_matches_new_line(
    mc: &MergedChunk,
    chunk_idx: usize,
    conflict_idx: usize,
    target_line: u32,
) -> bool {
    mc.file
        .chunks
        .get(chunk_idx)
        .and_then(|c| c.conflicts.get(conflict_idx))
        .and_then(|b| b.resolved.as_ref())
        .is_some_and(|lines| lines.iter().any(|l| l.new_line_number == target_line))
}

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
                let rows = build_unified_rows(mc);
                for (idx, row) in rows.iter().enumerate() {
                    let matches = match *row {
                        UnifiedRow::Line(line_idx) => {
                            mc.line(line_idx).is_some_and(|line| match side {
                                CommentSide::Old => {
                                    line.kind != DiffLineKind::Add
                                        && line.old_line_number == Some(target_line)
                                }
                                CommentSide::New => {
                                    line.kind != DiffLineKind::Delete
                                        && line.new_line_number == Some(target_line)
                                }
                            })
                        }
                        UnifiedRow::Conflict {
                            chunk_idx,
                            conflict_idx,
                        } => {
                            side == CommentSide::New
                                && conflict_block_matches_new_line(
                                    mc,
                                    chunk_idx,
                                    conflict_idx,
                                    target_line,
                                )
                        }
                    };
                    if matches {
                        let needed = rows_before.saturating_add(idx + 1);
                        return (needed > current_limit).then(|| {
                            align_window_limit_to_step(
                                needed.saturating_add(CHUNK_WINDOW_STEP_LINES),
                            )
                        });
                    }
                }
                rows_before = rows_before.saturating_add(rows.len());
            }
            DiffViewMode::Split => {
                let rows = pair_side_by_side_rows(mc);
                for (idx, row) in rows.iter().enumerate() {
                    let matches = match *row {
                        SplitRow::Line(pair) => match side {
                            CommentSide::Old => {
                                pair.old_line_idx
                                    .and_then(|i| mc.line(i))
                                    .and_then(|l| l.old_line_number)
                                    == Some(target_line)
                            }
                            CommentSide::New => {
                                pair.new_line_idx
                                    .and_then(|i| mc.line(i))
                                    .and_then(|l| l.new_line_number)
                                    == Some(target_line)
                            }
                        },
                        SplitRow::Conflict {
                            chunk_idx,
                            conflict_idx,
                        } => {
                            side == CommentSide::New
                                && conflict_block_matches_new_line(
                                    mc,
                                    chunk_idx,
                                    conflict_idx,
                                    target_line,
                                )
                        }
                    };
                    if matches {
                        let needed = rows_before.saturating_add(idx + 1);
                        return (needed > current_limit).then(|| {
                            align_window_limit_to_step(
                                needed.saturating_add(CHUNK_WINDOW_STEP_LINES),
                            )
                        });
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
    let aligned_limit = align_window_limit_to_step(prev_shown_rows.saturating_add(revealed_count));
    (aligned_limit > current_limit).then_some(aligned_limit)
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
        merged_chunks
            .iter()
            .map(|mc| build_unified_rows(mc).len())
            .sum()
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
pub(crate) struct ThreadIndex {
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
pub(crate) struct ThreadSlotNotifier {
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
pub(crate) struct ChunkRenderCtx {
    pub is_commit_msg: bool,
    pub composer_selector: StoredValue<Selector<Option<(CommentSide, u32)>>, LocalStorage>,
    pub active_composer: RwSignal<Option<ActiveComposer>>,
    pub thread_index: Memo<Arc<ThreadIndex>>,
    pub thread_notifier: StoredValue<ThreadSlotNotifier, LocalStorage>,
    pub merged_chunks: Memo<Arc<Vec<MergedChunk>>>,
    pub on_create_thread: Callback<CreateThreadEvent>,
    pub on_reply: Callback<CommentReplyEvent>,
    pub on_toggle_resolve: Callback<(String, bool)>,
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

const fn card_columns_attr(content_mode: ContentViewMode) -> &'static str {
    match content_mode {
        ContentViewMode::Full => "1",
        ContentViewMode::Diff => "auto",
    }
}

/// Interactive diff card supporting Text, Markdown, Image views, full-file mode, expansion,
/// drag selection, and threads.
#[component]
pub fn TextDiffCard(
    path: String,
    #[prop(into)] file: Signal<Arc<DiffFile>>,
    #[prop(into)] file_index: Signal<usize>,
    #[prop(into)] commits: Signal<(String, String)>,
    #[prop(into)] commit_description: Signal<Option<String>>,
    drag_state: RwSignal<Option<LineSelectionDrag>>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    md_mode: RwSignal<MarkdownRenderMode>,
    md_full_ready: RwSignal<bool>,
    pending_view_scroll: RwSignal<Option<ViewScrollAnchor>>,
    #[prop(into)] is_near_viewport: Signal<bool>,
    #[prop(into)] loading_chunks: Signal<bool>,
    #[prop(into)] load_error: Signal<Option<String>>,
    visible_line_limit: RwSignal<usize>,
    #[prop(into)] all_threads: Signal<Vec<JjCommentThread>>,
    #[prop(into)] reviewed_files: Signal<HashSet<String>>,
    #[prop(into)] collapsed_files: Signal<HashSet<String>>,
    #[prop(into)] content_mode: Signal<ContentViewMode>,
    #[prop(into)] diff_mode: Signal<DiffViewMode>,
    #[prop(into)] rebase_ignored: Signal<bool>,
    #[prop(into)] show_resolved_inline: Signal<bool>,
    #[prop(into)] expanded_lines: Signal<ExpandedLinesMap>,
    #[prop(into)] expand_loading: Signal<bool>,
    #[prop(default = true)] show_collapse_toggle: bool,
    #[prop(optional)] single_file_header: Option<SingleFileHeaderProps>,
    on_register_card: Callback<(String, web_sys::Element)>,
    on_unregister_card: Callback<web_sys::Element>,
    on_request_file_diff: Callback<String>,
    on_store_full_lines: Callback<FullLinesLoadedEvent>,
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
    let full_code_failed = RwSignal::new(false);
    let pending_expand_scroll = RwSignal::new(Option::<ContextScrollAnchor>::None);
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
        let _ = pending_view_scroll.try_set(None);
        let _ = pending_expand_scroll.try_set(None);
        let mut prev = None;
        let _ = observed_el.try_update_value(|slot| {
            prev = slot.take();
        });
        if let Some(el) = prev {
            on_unregister_card.run(el);
        }
    });

    // Hydrate summary-only files lazily once the card is uncollapsed, near the viewport, and in `Diff` scope.
    Effect::new(move |_| {
        if content_mode.get() == ContentViewMode::Full
            || is_collapsed_sig.get()
            || !is_near_viewport.get()
        {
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
        file.with(|f| {
            all_threads.with(|list| {
                list.iter()
                    .filter(|t| {
                        thread_matches_file(t, f)
                            && is_thread_visible_inline(
                                t,
                                show_resolved,
                                &base_commit,
                                &target_commit,
                            )
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            })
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

    // Defer `/api/line-count` until the card is uncollapsed, near the viewport, in `Diff` scope, and hydrated.
    Effect::new(move |_| {
        if content_mode.get() == ContentViewMode::Full
            || is_collapsed_sig.get()
            || (!is_single_file && !is_near_viewport.get())
        {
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
        content_mode.track();
        diff_mode.track();
        merged_chunks_memo.track();
        file_exp_memo.track();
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
            let Some(cm_now) = content_mode.try_get_untracked() else {
                return;
            };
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
                cm_now,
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

    let show_code = Memo::new(move |_| !is_md || md_mode.get() == MarkdownRenderMode::Code);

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
            let _ = pending_view_scroll.try_set(None);
            let _ = pending_expand_scroll.try_set(None);
            let _ = full_code_failed.try_set(false);
        }
    });

    // Auto-expand surrounding context for unresolved inline comments outside visible diff hunks
    // (both Old and New sides) and widen progressive windows for unresolved inline threads once
    // the card is uncollapsed, near viewport (or active in single-file view), in `Diff` scope, and hydrated.
    Effect::new(move |_| {
        if content_mode.get() == ContentViewMode::Full
            || is_commit_msg
            || is_img
            || is_collapsed_sig.get()
        {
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

    // Restore viewport scroll position once the destination view mode (`Diff <-> Full`,
    // `Preview <-> Code`, or `Unified <-> Split`) mounts and lays out.
    Effect::new(move |_| {
        if is_img {
            return;
        }
        let Some(anchor) = pending_view_scroll.get() else {
            return;
        };
        let cm = content_mode.get();
        let card_md_mode = if is_md {
            md_mode.get()
        } else {
            MarkdownRenderMode::Code
        };
        let current_target = ViewScrollTarget::new(is_md, cm, card_md_mode);
        if current_target != anchor.target || is_collapsed_sig.get() {
            scroll_restore.cancel_if(RestoreRafKind::ViewMode);
            pending_view_scroll.set(None);
            return;
        }

        match (cm, current_target.surface) {
            (ContentViewMode::Full, ScrollSurface::CodeLines) => {
                if !is_single_file && !is_near_viewport.get() {
                    return;
                }
                if full_code_failed.get() {
                    pending_view_scroll.set(None);
                    return;
                }
                let total_lines = if is_commit_msg {
                    let desc = commit_description.get();
                    let count = file.with(|f| build_commit_message_lines(f, desc.as_deref()).len());
                    Some(u32::try_from(count).unwrap_or(u32::MAX))
                } else {
                    let is_deleted = file.with(|f| f.status == FileStatus::Deleted);
                    file_exp_memo.with(|exp_opt| {
                        let exp = exp_opt.as_ref()?;
                        if is_deleted {
                            exp.old_lines.is_complete().then(|| {
                                exp.old_total_lines
                                    .unwrap_or_else(|| exp.old_lines.cached_line_count())
                            })
                        } else {
                            exp.new_lines.is_complete().then(|| {
                                exp.new_total_lines
                                    .unwrap_or_else(|| exp.new_lines.cached_line_count())
                            })
                        }
                    })
                };
                let Some(total_lines) = total_lines else {
                    return;
                };
                if let Some(target_line) = anchor.source_line {
                    let current_limit = visible_line_limit.get();
                    if let Some(next_limit) =
                        required_window_limit_for_full_line(total_lines, current_limit, target_line)
                    {
                        visible_line_limit.set(next_limit);
                        on_window_expanded.run(());
                        return;
                    }
                }
            }
            (ContentViewMode::Diff, ScrollSurface::CodeLines) => {
                diff_mode.track();
                if !is_single_file && !is_near_viewport.get() {
                    return;
                }
                let chunks_loaded = file.with(|f| f.chunks_loaded);
                if !chunks_loaded {
                    if load_error.with(Option::is_some) {
                        pending_view_scroll.set(None);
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
            (ContentViewMode::Full, ScrollSurface::RenderedMarkdown) => {
                if (!is_single_file && !is_near_viewport.get()) || !md_full_ready.get() {
                    return;
                }
            }
            (ContentViewMode::Diff, ScrollSurface::RenderedMarkdown) => {
                diff_mode.track();
                if !is_single_file && !is_near_viewport.get() {
                    return;
                }
                if !file.with(|f| f.chunks_loaded) {
                    if load_error.with(Option::is_some) {
                        pending_view_scroll.set(None);
                    }
                    return;
                }
            }
        }

        pending_view_scroll.set(None);
        scroll_restore.schedule(
            RestoreRafKind::ViewMode,
            move |el| restore_view_scroll_anchor(el, anchor),
            move |card, follow_up| finish_code_scroll_restore(card, &follow_up),
        );
    });

    // Pin the viewport anchor once a context expand or collapse lands in `merged_chunks_memo`
    // and `visible_line_limit` (handling both synchronous cache hits and async `/api/lines`
    // fetches across `SurvivingBar`, `GapStartLine`, and `FocalLine` anchors).
    Effect::new(move |_| {
        let Some(anchor) = pending_expand_scroll.get() else {
            return;
        };
        if content_mode.get() == ContentViewMode::Full || is_collapsed_sig.get() || !show_code.get()
        {
            scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
            pending_expand_scroll.set(None);
            return;
        }
        let mode = diff_mode.get();
        let current_limit = visible_line_limit.get();
        let ready = file.with(|f| {
            merged_chunks_memo.with(|chunks| {
                file_exp_memo.with(|exp| context_anchor_is_ready(anchor, f, chunks, exp.as_ref()))
            })
        });
        if !ready {
            if !expand_loading.get() {
                // Request finished without producing the expected layout change (for example a fetch error).
                pending_expand_scroll.set(None);
            }
            return;
        }

        if let Some(next_limit) = merged_chunks_memo.with(|chunks| {
            required_window_limit_for_context_anchor(anchor, chunks, mode, current_limit)
        }) {
            visible_line_limit.set(next_limit);
            on_window_expanded.run(());
            return;
        }

        pending_expand_scroll.set(None);
        scroll_restore.schedule(
            RestoreRafKind::ExpandBar,
            move |el| restore_context_scroll_anchor(el, anchor),
            move |card, follow_up| finish_context_scroll_restore(card, &follow_up),
        );
    });

    let on_select_md_mode = move |next_mode: MarkdownRenderMode| {
        scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
        pending_expand_scroll.set(None);
        let article = card_ref.get_untracked();
        let card_el: Option<&web_sys::Element> = article.as_deref().map(AsRef::as_ref);
        switch_markdown_mode(
            card_el,
            content_mode.get_untracked(),
            md_mode,
            pending_view_scroll,
            next_mode,
        );
    };
    let display_path = Memo::new(move |_| {
        file.with(|f| match f.old_path {
            Some(ref old) => alloc::format!("{old} -> {path_for_title}"),
            None => path_for_title.clone(),
        })
    });
    let expand_file_btn_state = Memo::new(move |_| {
        if content_mode.get() == ContentViewMode::Full
            || is_commit_msg
            || is_img
            || is_collapsed_sig.get()
            || !show_code.get()
        {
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
            data-card-columns=move || card_columns_attr(content_mode.get())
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
                    {move || file.with(|f| f.conflict_state).map(|state| {
                        let pill = conflict_state_pill(state);
                        view! { <span class=pill.class_name>{pill.label}</span> }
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
                        <div class="segmented" role="group" aria-label="Markdown render mode">
                            <button
                                type="button"
                                class=move || if md_mode.get() == MarkdownRenderMode::Preview { "segmented__btn segmented__btn--active" } else { "segmented__btn" }
                                on:click=move |_| on_select_md_mode(MarkdownRenderMode::Preview)
                            >
                                "Preview"
                            </button>
                            <button
                                type="button"
                                class=move || if md_mode.get() == MarkdownRenderMode::Code { "segmented__btn segmented__btn--active" } else { "segmented__btn" }
                                on:click=move |_| on_select_md_mode(MarkdownRenderMode::Code)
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
                                    let anchor = card_ref
                                        .get_untracked()
                                        .filter(|article| is_card_scrolled_into_view(article.as_ref()))
                                        .and_then(|article| {
                                            capture_view_scroll_anchor(
                                                article.as_ref(),
                                                ScrollSurface::CodeLines,
                                                ViewScrollTarget::new(
                                                    false,
                                                    ContentViewMode::Diff,
                                                    MarkdownRenderMode::Code,
                                                ),
                                            )
                                        })
                                        .map(|tab_anchor| ContextScrollAnchor::FocalLine {
                                            tab_anchor,
                                            distance_limit: RestoreDistanceLimit::Bounded(
                                                MAX_NEAREST_LINE_DISTANCE,
                                            ),
                                            expect_collapsed: false,
                                        });
                                    pending_expand_scroll.set(anchor);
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
                                    let has_manual_gaps = file_exp_memo.with_untracked(|exp| {
                                        exp.as_ref().is_some_and(FileExpandedState::has_manual_expansion)
                                    });
                                    let anchor = has_manual_gaps
                                        .then(|| {
                                            card_ref
                                                .get_untracked()
                                                .filter(|article| is_card_scrolled_into_view(article.as_ref()))
                                                .and_then(|article| {
                                                    capture_view_scroll_anchor(
                                                        article.as_ref(),
                                                        ScrollSurface::CodeLines,
                                                        ViewScrollTarget::new(
                                                            false,
                                                            ContentViewMode::Diff,
                                                            MarkdownRenderMode::Code,
                                                        ),
                                                    )
                                                })
                                                .map(|tab_anchor| ContextScrollAnchor::FocalLine {
                                                    tab_anchor,
                                                    distance_limit: RestoreDistanceLimit::Unbounded,
                                                    expect_collapsed: true,
                                                })
                                        })
                                        .flatten();
                                    pending_expand_scroll.set(anchor);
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

                    <button
                        type="button"
                        role="checkbox"
                        class=move || {
                            if is_viewed_sig.get() {
                                "viewed-toggle viewed-toggle--checked"
                            } else {
                                "viewed-toggle"
                            }
                        }
                        aria-checked=move || {
                            ViewedCheckState::from_bool(is_viewed_sig.get()).aria_checked()
                        }
                        aria-label=move || {
                            if is_viewed_sig.get() {
                                "Mark file as not viewed"
                            } else {
                                "Mark file as viewed"
                            }
                        }
                        title="Toggle viewed (v)"
                        on:click=move |_| on_toggle_viewed.run(path_toggle_viewed.clone())
                    >
                        <ViewedCheckIndicator
                            state=Signal::derive(move || ViewedCheckState::from_bool(is_viewed_sig.get()))
                        />
                        <span>"Viewed"</span>
                    </button>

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
                                                content_mode=content_mode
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
                                                    content_mode=content_mode
                                                    render_mode=md_mode
                                                    diff_mode=diff_mode
                                                    visible_threads=visible_threads
                                                    active_composer=active_composer
                                                    on_create_thread=on_create_thread
                                                    on_reply=on_reply
                                                    on_toggle_resolve=on_toggle_resolve
                                                    full_ready=md_full_ready
                                                />
                                            }.into_any()
                                        }}
                                    </div>
                                }
                            });

                            let path_for_full = path_for_code_retry.clone();
                            view! {
                                <>
                                    {md_preview_panel}
                                    {move || {
                                        if !show_code.get() {
                                            full_code_failed.set(false);
                                            composer_selector.with_value(Selector::clear);
                                            thread_notifier.update_value(ThreadSlotNotifier::clear);
                                            return ().into_any();
                                        }

                                        if content_mode.get() == ContentViewMode::Full {
                                            full_code_failed.set(false);
                                            composer_selector.with_value(Selector::clear);
                                            thread_notifier.update_value(ThreadSlotNotifier::clear);
                                            let has_pending_scroll = Signal::derive(move || {
                                                pending_view_scroll.with(Option::is_some)
                                                    || pending_expand_scroll.with(Option::is_some)
                                            });
                                            let is_scroll_restore_active =
                                                Callback::new(move |()| scroll_restore.is_active());
                                            return view! {
                                                <FullCodeView
                                                    path=path_for_full.clone()
                                                    file=file
                                                    commits=commits
                                                    commit_description=commit_description
                                                    rebase_ignored=rebase_ignored
                                                    is_near_viewport=is_near_viewport
                                                    is_single_file=is_single_file
                                                    file_exp=file_exp_memo
                                                    visible_threads=visible_threads
                                                    card_ref=card_ref
                                                    visible_line_limit=visible_line_limit
                                                    has_pending_scroll=has_pending_scroll
                                                    is_scroll_restore_active=is_scroll_restore_active
                                                    active_composer=active_composer
                                                    on_store_full_lines=on_store_full_lines
                                                    on_window_expanded=on_window_expanded
                                                    on_create_thread=on_create_thread
                                                    on_reply=on_reply
                                                    on_toggle_resolve=on_toggle_resolve
                                                    full_code_failed=full_code_failed
                                                />
                                            }
                                            .into_any();
                                        }

                                        full_code_failed.set(false);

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
                                        // Collapse conflict blocks into atomic rows before slicing
                                        // to the window budget so progressive segments never cut
                                        // mid-conflict and split pairing stays aligned.
                                        let unified_chunks: Arc<Vec<Vec<UnifiedRow>>> = Arc::new(
                                            if mode == DiffViewMode::Unified {
                                                merged_chunks
                                                    .iter()
                                                    .map(build_unified_rows)
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            },
                                        );
                                        let split_chunks: Arc<Vec<Vec<SplitRow>>> = Arc::new(
                                            if mode == DiffViewMode::Split {
                                                merged_chunks
                                                    .iter()
                                                    .map(pair_side_by_side_rows)
                                                    .collect()
                                            } else {
                                                Vec::new()
                                            },
                                        );
                                        let chunk_counts: Arc<Vec<usize>> = Arc::new(
                                            if mode == DiffViewMode::Split {
                                                split_chunks.iter().map(Vec::len).collect()
                                            } else {
                                                unified_chunks.iter().map(Vec::len).collect()
                                            },
                                        );
                                        let counts_for_plan = Arc::clone(&chunk_counts);
                                        let window_plan_memo = Memo::new(move |_| {
                                            let limit = if total_merged_lines
                                                > LARGE_FILE_WINDOW_THRESHOLD
                                            {
                                                visible_line_limit.get()
                                            } else {
                                                usize::MAX
                                            };
                                            compute_chunk_window(
                                                &counts_for_plan,
                                                total_merged_lines,
                                                limit,
                                            )
                                        });
                                        let counts_for_segments = Arc::clone(&chunk_counts);
                                        let segments_memo = Memo::new(move |_| {
                                            let limit = if total_merged_lines
                                                > LARGE_FILE_WINDOW_THRESHOLD
                                            {
                                                visible_line_limit.get()
                                            } else {
                                                usize::MAX
                                            };
                                            compute_chunk_window_segments(
                                                &counts_for_segments,
                                                total_merged_lines,
                                                limit,
                                                CHUNK_WINDOW_STEP_LINES,
                                            )
                                        });
                                        let has_remaining_memo = Memo::new(move |_| {
                                            window_plan_memo.with(|p| p.remaining_lines > 0)
                                        });

                                        // Recompute unplaced threads reactively as progressive
                                        // segments mount without remounting existing chunks.
                                        let merged_for_unplaced = Arc::clone(&merged_chunks);
                                        let unified_for_unplaced = Arc::clone(&unified_chunks);
                                        let split_for_unplaced = Arc::clone(&split_chunks);
                                        let unplaced_threads = Memo::new(move |_| {
                                            let active_threads = visible_threads.get();
                                            if active_threads.is_empty() {
                                                return Vec::new();
                                            }
                                            let has_line_threads = active_threads
                                                .iter()
                                                .any(|t| t.line_range.is_some());
                                            if !has_line_threads {
                                                return collect_unplaced_threads(
                                                    &active_threads,
                                                    &HashSet::new(),
                                                );
                                            }
                                            let placed_keys = window_plan_memo.with(|plan| {
                                                collect_rendered_code_keys(
                                                    &merged_for_unplaced,
                                                    &unified_for_unplaced,
                                                    &split_for_unplaced,
                                                    &plan.chunk_limits,
                                                    mode,
                                                )
                                            });
                                            collect_unplaced_threads(&active_threads, &placed_keys)
                                        });

                                        let chunk_count = merged_chunks.len();
                                        let path_clone = file_snapshot.path.clone();
                                        let use_old_gap_bounds =
                                            file_snapshot.status == FileStatus::Deleted;
                                        let emit_gap_expand = move |f: Arc<DiffFile>, req: expanded::GapSliceRequest| {
                                            let revealed = usize::try_from(
                                                req.slice
                                                    .end_offset
                                                    .saturating_sub(req.slice.start_offset),
                                            )
                                            .unwrap_or(0);
                                            let shown_lines = window_plan_memo
                                                .try_with_untracked(|p| p.shown_lines)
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
                                                capture_partial_gap_scroll_anchor(
                                                    card,
                                                    &bar,
                                                    expected_gap,
                                                    edge,
                                                )
                                            });
                                            scroll_restore.cancel_if(RestoreRafKind::ExpandBar);
                                            pending_expand_scroll.set(anchor);
                                            emit_gap_expand(
                                                f,
                                                gap.take_from_edge(edge, DEFAULT_EXPAND_COUNT),
                                            );
                                        };
                                        let emit_full_gap_expand =
                                            move |f: Arc<DiffFile>,
                                                  gap: HiddenGap,
                                                  bar_el: Option<web_sys::Element>| {
                                                let use_old = f.status == FileStatus::Deleted;
                                                let anchor = gap
                                                    .line_bounds(use_old)
                                                    .and_then(|bounds| {
                                                        let bar = bar_el?;
                                                        let article = card_ref.get_untracked()?;
                                                        let card: &web_sys::Element =
                                                            article.as_ref();
                                                        capture_full_gap_scroll_anchor(
                                                            card,
                                                            &bar,
                                                            bounds,
                                                            use_old,
                                                        )
                                                    });
                                                scroll_restore
                                                    .cancel_if(RestoreRafKind::ExpandBar);
                                                pending_expand_scroll.set(anchor);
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
                                                    let merged_for_for = Arc::clone(&merged_chunks);
                                                    let unified_for_for = Arc::clone(&unified_chunks);
                                                    let split_for_for = Arc::clone(&split_chunks);
                                                    let counts_for_for = Arc::clone(&chunk_counts);
                                                    let file_for_for = Arc::clone(&file_snapshot);
                                                    let path_for_for = path_clone.clone();
                                                    let submit_old_for_for =
                                                        comment_submit_path(&file_snapshot, CommentSide::Old)
                                                            .to_owned();
                                                    let submit_new_for_for =
                                                        comment_submit_path(&file_snapshot, CommentSide::New)
                                                            .to_owned();

                                                    view! {
                                                        <For
                                                            each=move || segments_memo.get()
                                                            key=|seg| (seg.chunk_idx, seg.row_start, seg.row_end)
                                                            children=move |seg| {
                                                                let merged_idx = seg.chunk_idx;
                                                                let mc = &merged_for_for[merged_idx];
                                                                let chunk_total_rows = counts_for_for[merged_idx];
                                                                let is_chunk_head = seg.row_start == 0;
                                                                let is_first = merged_idx == 0 && is_chunk_head;
                                                                let is_last = merged_idx + 1 == chunk_count
                                                                    && seg.row_end == chunk_total_rows;
                                                                let wrapper_class = if is_chunk_head {
                                                                    "diff-chunk-wrapper"
                                                                } else {
                                                                    "diff-chunk-wrapper diff-chunk-wrapper--continuation"
                                                                };
                                                                let intrinsic_size = alloc::format!(
                                                                    "auto {}px",
                                                                    estimated_segment_intrinsic_height_px(
                                                                        seg.row_end.saturating_sub(seg.row_start),
                                                                    )
                                                                );
                                                                let hidden_before = mc.hidden_lines_before;
                                                                let hidden_after = mc.hidden_lines_after.unwrap_or(0);
                                                                let before_gap = mc.before_gap;
                                                                let after_gap = mc.after_gap;
                                                                let file_top = Arc::clone(&file_for_for);
                                                                let file_mid = Arc::clone(&file_for_for);
                                                                let file_bot = Arc::clone(&file_for_for);

                                                                view! {
                                                                    <div
                                                                        class=wrapper_class
                                                                        style:contain-intrinsic-size=intrinsic_size
                                                                    >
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
                                                                                    move |bar_el| emit_full_gap_expand(Arc::clone(&f), gap, bar_el)
                                                                                })
                                                                            />
                                                                        })}

                                                                        {(is_chunk_head && !is_first && hidden_before > 0)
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
                                                                                    move |bar_el| emit_full_gap_expand(Arc::clone(&f), gap, bar_el)
                                                                                })
                                                                            />
                                                                        })}

                                                                        {is_chunk_head.then(|| view! {
                                                                            <div class="diff-chunk-header">{mc.header.clone()}</div>
                                                                        })}

                                                                        {if mode == DiffViewMode::Split {
                                                                            let all_rows = &split_for_for[merged_idx];
                                                                            let start = seg.row_start.min(all_rows.len());
                                                                            let end = seg.row_end.min(all_rows.len());
                                                                            render_split_chunk(
                                                                                mc,
                                                                                &all_rows[start..end],
                                                                                &path_for_for,
                                                                                ChunkSubmitPaths {
                                                                                    old: &submit_old_for_for,
                                                                                    new: &submit_new_for_for,
                                                                                },
                                                                                chunk_ctx,
                                                                            ).into_any()
                                                                        } else {
                                                                            let all_rows = &unified_for_for[merged_idx];
                                                                            let start = seg.row_start.min(all_rows.len());
                                                                            let end = seg.row_end.min(all_rows.len());
                                                                            render_unified_chunk(
                                                                                mc,
                                                                                &all_rows[start..end],
                                                                                &path_for_for,
                                                                                ChunkSubmitPaths {
                                                                                    old: &submit_old_for_for,
                                                                                    new: &submit_new_for_for,
                                                                                },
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
                                                                                    move |bar_el| emit_full_gap_expand(Arc::clone(&f), gap, bar_el)
                                                                                })
                                                                            />
                                                                        })}
                                                                    </div>
                                                                }
                                                            }
                                                        />
                                                    }.into_any()
                                                }}

                                                {move || has_remaining_memo.get().then(|| {
                                                    let has_pending_scroll = Signal::derive(move || {
                                                        pending_view_scroll.with(Option::is_some)
                                                            || pending_expand_scroll.with(Option::is_some)
                                                    });
                                                    let is_scroll_restore_active =
                                                        Callback::new(move |()| scroll_restore.is_active());
                                                    view! {
                                                        <WindowSentinelBar
                                                            card_ref=card_ref
                                                            window_plan=window_plan_memo
                                                            visible_line_limit=visible_line_limit
                                                            has_pending_scroll=has_pending_scroll
                                                            is_scroll_restore_active=is_scroll_restore_active
                                                            on_window_expanded=on_window_expanded
                                                        />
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
    content_mode: ContentViewMode,
    mode: DiffViewMode,
    drag: Option<LineSelectionDrag>,
    composer: Option<&ActiveComposer>,
    marked: &mut Vec<web_sys::Element>,
) {
    if content_mode == ContentViewMode::Full || mode == DiffViewMode::Unified {
        let Ok(rows) = article_el.query_selector_all("tr[data-old-line], tr[data-new-line]") else {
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
        return;
    }

    let Ok(cells) = article_el.query_selector_all("td[data-split-side][data-split-line]") else {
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
    on_expand_all: Callback<Option<web_sys::Element>>,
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
                            on:click=move |_| on_expand_all.run(current_bar_el())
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
                                    on:click=move |_| on_expand_all.run(current_bar_el())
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
                                    on:click=move |_| on_expand_all.run(current_bar_el())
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
                                    on:click=move |_| on_expand_all.run(current_bar_el())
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

/// Owned `IntersectionObserver` handle for a progressive window sentinel that disconnects on drop.
struct SentinelObserverHandle {
    observer: web_sys::IntersectionObserver,
    _callback: Closure<dyn FnMut(js_sys::Array)>,
}

impl Drop for SentinelObserverHandle {
    fn drop(&mut self) {
        self.observer.disconnect();
    }
}

/// Decision for a queued progressive sentinel step when scroll restoration may be active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SentinelStepDecision {
    /// Proceed with measuring the sentinel and advancing the window.
    Proceed,
    /// Wait for pending Markdown or `ExpandBar` scroll anchors to clear before re-arming.
    DeferUntilPendingClears,
    /// Defer by one animation frame while `ScrollRestoreState`'s 2-frame rAF chain is running.
    DeferNextFrame,
}

/// Decides whether a queued sentinel rAF should proceed or defer to an active scroll restore.
#[must_use]
fn decide_sentinel_step(
    has_pending_scroll_anchor: bool,
    scroll_restore_active: bool,
) -> SentinelStepDecision {
    if has_pending_scroll_anchor {
        SentinelStepDecision::DeferUntilPendingClears
    } else if scroll_restore_active {
        SentinelStepDecision::DeferNextFrame
    } else {
        SentinelStepDecision::Proceed
    }
}

/// Schedules at most one progressive window increment per animation frame while the sentinel
/// intersects `.diff-main`'s extended bottom load margin.
#[derive(Clone, Copy)]
struct WindowSentinelController {
    card_ref: NodeRef<leptos::html::Article>,
    sentinel_ref: NodeRef<leptos::html::Div>,
    window_plan: Memo<ChunkWindowPlan>,
    visible_line_limit: RwSignal<usize>,
    has_pending_scroll: Signal<bool>,
    is_scroll_restore_active: Callback<(), bool>,
    on_window_expanded: Callback<()>,
    raf_id: StoredValue<Option<i32>, LocalStorage>,
    raf_cb: StoredValue<Option<Closure<dyn FnMut()>>, LocalStorage>,
    deferred_wakeup: StoredValue<bool, LocalStorage>,
}

impl WindowSentinelController {
    fn cancel(self) {
        let mut prev_id = None;
        let _ = self.raf_id.try_update_value(|slot| {
            prev_id = slot.take();
        });
        if let Some(id) = prev_id
            && let Some(window) = web_sys::window()
        {
            let _ = window.cancel_animation_frame(id);
        }
        let _ = self.raf_cb.try_set_value(None);
        let _ = self.deferred_wakeup.try_set_value(false);
    }

    fn take_deferred_wakeup(self) -> bool {
        let mut was_deferred = false;
        let _ = self.deferred_wakeup.try_update_value(|flag| {
            was_deferred = core::mem::replace(flag, false);
        });
        was_deferred
    }

    fn is_sentinel_within_margin(self) -> bool {
        let Some(sentinel_div) = self.sentinel_ref.try_get_untracked().flatten() else {
            return false;
        };
        let sentinel_el: &web_sys::Element = sentinel_div.as_ref();
        if !sentinel_el.is_connected() {
            return false;
        }
        let sentinel_rect = sentinel_el.get_bounding_client_rect();
        let (main_top, main_bottom) =
            match self
                .card_ref
                .try_get_untracked()
                .flatten()
                .and_then(|article| {
                    let el: &web_sys::Element = article.as_ref();
                    el.closest(".diff-main").ok().flatten()
                }) {
                Some(main_el) => {
                    let rect = main_el.get_bounding_client_rect();
                    (rect.top(), rect.bottom())
                }
                None => {
                    let Some(height) = web_sys::window()
                        .and_then(|w| w.inner_height().ok())
                        .and_then(|v| v.as_f64())
                    else {
                        return false;
                    };
                    (0.0, height)
                }
            };
        sentinel_within_load_margin(
            sentinel_rect.top(),
            sentinel_rect.bottom(),
            main_top,
            main_bottom,
            WINDOW_SENTINEL_MARGIN_PX,
        )
    }

    fn schedule_step(self) {
        // Bail if this sentinel has been disposed or already has a frame queued.
        let Some(existing_raf) = self.raf_id.try_get_value() else {
            return;
        };
        if existing_raf.is_some() {
            return;
        }
        let Some(window) = web_sys::window() else {
            return;
        };
        let cb = Closure::<dyn FnMut()>::new(move || {
            let _ = self.raf_id.try_set_value(None);
            let _current_cb = self.raf_cb.try_update_value(Option::take);

            let has_pending = self.has_pending_scroll.try_get_untracked().unwrap_or(false);
            let restore_active = self.is_scroll_restore_active.run(());
            match decide_sentinel_step(has_pending, restore_active) {
                SentinelStepDecision::DeferUntilPendingClears => {
                    let _ = self.deferred_wakeup.try_set_value(true);
                    return;
                }
                SentinelStepDecision::DeferNextFrame => {
                    self.schedule_step();
                    return;
                }
                SentinelStepDecision::Proceed => {
                    let _ = self.deferred_wakeup.try_set_value(false);
                }
            }
            if !self.is_sentinel_within_margin() {
                return;
            }
            let Some((shown_lines, total_lines, remaining_lines)) = self
                .window_plan
                .try_with_untracked(|p| (p.shown_lines, p.total_lines, p.remaining_lines))
            else {
                return;
            };
            if remaining_lines == 0 {
                return;
            }
            let Some(current_limit) = self.visible_line_limit.try_get_untracked() else {
                return;
            };
            let Some(next_limit) =
                next_progressive_window_limit_from_shown(current_limit, shown_lines, total_lines)
            else {
                return;
            };

            let _ = self.visible_line_limit.try_set(next_limit);
            self.on_window_expanded.run(());

            // Schedule one next-frame recheck in case the sentinel still sits inside the load
            // margin after the new segment mounts (for example on tall viewports or fast scrubs).
            if next_limit < total_lines {
                self.schedule_step();
            }
        });
        if let Ok(id) = window.request_animation_frame(cb.as_ref().unchecked_ref()) {
            // `try_set_value` returns `Some(value)` when the arena slot is already disposed.
            if self.raf_id.try_set_value(Some(id)).is_some() {
                let _ = window.cancel_animation_frame(id);
                return;
            }
            let _ = self.raf_cb.try_set_value(Some(cb));
        }
    }
}

/// Footer bar and `IntersectionObserver` sentinel for scroll-triggered progressive loading.
#[component]
fn WindowSentinelBar(
    card_ref: NodeRef<leptos::html::Article>,
    window_plan: Memo<ChunkWindowPlan>,
    visible_line_limit: RwSignal<usize>,
    #[prop(into)] has_pending_scroll: Signal<bool>,
    is_scroll_restore_active: Callback<(), bool>,
    on_window_expanded: Callback<()>,
) -> impl IntoView {
    let sentinel_ref = NodeRef::<leptos::html::Div>::new();
    let observer_handle = StoredValue::new_local(Option::<SentinelObserverHandle>::None);
    let controller = WindowSentinelController {
        card_ref,
        sentinel_ref,
        window_plan,
        visible_line_limit,
        has_pending_scroll,
        is_scroll_restore_active,
        on_window_expanded,
        raf_id: StoredValue::new_local(None),
        raf_cb: StoredValue::new_local(None),
        deferred_wakeup: StoredValue::new_local(false),
    };

    // Re-arm an edge-triggered observer wakeup that arrived while a scroll anchor was pending.
    Effect::new(move |_| {
        if !has_pending_scroll.get() && controller.take_deferred_wakeup() {
            controller.schedule_step();
        }
    });

    Effect::new(move |_| {
        let Some(sentinel_div) = sentinel_ref.get() else {
            return;
        };
        if observer_handle.with_value(Option::is_some) {
            return;
        }
        let sentinel_el: web_sys::Element = sentinel_div.into();
        let root_el = card_ref.get_untracked().and_then(|article| {
            let el: &web_sys::Element = article.as_ref();
            el.closest(".diff-main").ok().flatten()
        });

        let cb = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
            let intersecting = entries.iter().any(|entry_val| {
                entry_val
                    .dyn_into::<web_sys::IntersectionObserverEntry>()
                    .is_ok_and(|entry| entry.is_intersecting())
            });
            if intersecting {
                controller.schedule_step();
            }
        });

        let init = web_sys::IntersectionObserverInit::new();
        init.set_root(root_el.as_ref());
        init.set_root_margin(WINDOW_SENTINEL_ROOT_MARGIN);

        if let Ok(observer) =
            web_sys::IntersectionObserver::new_with_options(cb.as_ref().unchecked_ref(), &init)
        {
            observer.observe(&sentinel_el);
            observer_handle.set_value(Some(SentinelObserverHandle {
                observer,
                _callback: cb,
            }));
        }
    });

    on_cleanup(move || {
        controller.cancel();
        let _ = observer_handle.try_set_value(None);
    });

    view! {
        <div
            node_ref=sentinel_ref
            class="diff-window-bar"
            data-window-shown=move || window_plan.with(|p| p.shown_lines.to_string())
            data-window-total=move || window_plan.with(|p| p.total_lines.to_string())
        >
            <span class="diff-window-bar__label">
                {move || {
                    window_plan.with(|p| {
                        alloc::format!("Showing {} of {} lines", p.shown_lines, p.total_lines)
                    })
                }}
            </span>
            <div class="diff-window-bar__actions">
                <button
                    type="button"
                    class="btn btn--ghost btn--xs"
                    on:click=move |_| {
                        controller.cancel();
                        let (shown, total) =
                            window_plan.with_untracked(|p| (p.shown_lines, p.total_lines));
                        let current = visible_line_limit.get_untracked();
                        if let Some(next_limit) =
                            next_progressive_window_limit_from_shown(current, shown, total)
                        {
                            visible_line_limit.set(next_limit);
                            on_window_expanded.run(());
                        }
                    }
                >
                    {move || {
                        let current = visible_line_limit.get();
                        let next_step = window_plan.with(|p| {
                            next_progressive_window_limit_from_shown(
                                current,
                                p.shown_lines,
                                p.total_lines,
                            )
                            .map_or(p.remaining_lines, |next| {
                                next.saturating_sub(p.shown_lines)
                            })
                        });
                        alloc::format!("Show next {next_step} lines")
                    }}
                </button>
                <button
                    type="button"
                    class="btn btn--ghost btn--xs"
                    on:click=move |_| {
                        controller.cancel();
                        visible_line_limit.set(usize::MAX);
                        on_window_expanded.run(());
                    }
                >
                    {move || {
                        let remaining = window_plan.with(|p| p.remaining_lines);
                        alloc::format!("Show all ({remaining} remaining)")
                    }}
                </button>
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

/// Repository-relative paths submitted when commenting on the old or new side of a diff chunk.
#[derive(Clone, Copy)]
struct ChunkSubmitPaths<'a> {
    old: &'a str,
    new: &'a str,
}

fn render_unified_chunk(
    mc: &MergedChunk,
    rows: &[UnifiedRow],
    file_path: &str,
    submit_paths: ChunkSubmitPaths<'_>,
    ctx: ChunkRenderCtx,
) -> impl IntoView {
    view! {
        <table class="diff-table diff-table--unified">
            <colgroup>
                <col class="col-num" />
                <col class="col-num" />
                <col class="col-code" />
            </colgroup>
            <tbody>
                {rows.iter().copied().filter_map(|row| match row {
                    UnifiedRow::Conflict {
                        chunk_idx,
                        conflict_idx,
                    } => {
                        let block = mc
                            .file
                            .chunks
                            .get(chunk_idx)?
                            .conflicts
                            .get(conflict_idx)?
                            .clone();
                        let fp = String::from(file_path);
                        let submit_new = String::from(submit_paths.new);
                        Some(
                            view! {
                                <tr class="diff-row diff-row--conflict">
                                    <td colspan=3 class="diff-conflict-cell">
                                        <ConflictBlockView
                                            block=block
                                            layout=ConflictLayoutMode::Unified
                                            file_path=fp
                                            chunk_idx=chunk_idx
                                            conflict_idx=conflict_idx
                                            submit_new_path=submit_new
                                            chunk_ctx=ctx
                                        />
                                    </td>
                                </tr>
                            }
                            .into_any(),
                        )
                    }
                    UnifiedRow::Line(idx) => {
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
                        let submit_old = String::from(submit_paths.old);
                        let submit_new = String::from(submit_paths.new);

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
                                                extract_snippet_across_merged(
                                                    chunks,
                                                    thread.side,
                                                    lr,
                                                )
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

                        Some(
                            view! {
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
                                            let sp = match comp.side {
                                                CommentSide::Old => submit_old.clone(),
                                                CommentSide::New => submit_new.clone(),
                                            };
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
                            }
                            .into_any(),
                        )
                    }
                }).collect_view()}
            </tbody>
        </table>
    }
}

fn render_split_chunk(
    mc: &MergedChunk,
    rows: &[SplitRow],
    file_path: &str,
    submit_paths: ChunkSubmitPaths<'_>,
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
                {rows.iter().copied().filter_map(|split_row| match split_row {
                    SplitRow::Conflict {
                        chunk_idx,
                        conflict_idx,
                    } => {
                        let block = mc
                            .file
                            .chunks
                            .get(chunk_idx)?
                            .conflicts
                            .get(conflict_idx)?
                            .clone();
                        let fp = String::from(file_path);
                        let submit_new = String::from(submit_paths.new);
                        Some(
                            view! {
                                <tr class="diff-row diff-row--conflict">
                                    <td colspan=4 class="diff-conflict-cell">
                                        <ConflictBlockView
                                            block=block
                                            layout=ConflictLayoutMode::Split
                                            file_path=fp
                                            chunk_idx=chunk_idx
                                            conflict_idx=conflict_idx
                                            submit_new_path=submit_new
                                            chunk_ctx=ctx
                                        />
                                    </td>
                                </tr>
                            }
                            .into_any(),
                        )
                    }
                    SplitRow::Line(row) => {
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

                        let submit_old = String::from(submit_paths.old);
                        let submit_new = String::from(submit_paths.new);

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

                        Some(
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
                            .into_any(),
                        )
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

fn insert_conflict_resolved_keys(
    mc: &MergedChunk,
    chunk_idx: usize,
    conflict_idx: usize,
    keys: &mut HashSet<(CommentSide, u32)>,
) {
    if let Some(resolved) = mc
        .file
        .chunks
        .get(chunk_idx)
        .and_then(|c| c.conflicts.get(conflict_idx))
        .and_then(|b| b.resolved.as_ref())
    {
        for line in resolved {
            keys.insert((CommentSide::New, line.new_line_number));
        }
    }
}

fn collect_rendered_code_keys(
    merged_chunks: &[MergedChunk],
    unified_chunks: &[Vec<UnifiedRow>],
    split_chunks: &[Vec<SplitRow>],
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
                match *row {
                    SplitRow::Conflict {
                        chunk_idx,
                        conflict_idx,
                    } => {
                        insert_conflict_resolved_keys(mc, chunk_idx, conflict_idx, &mut keys);
                    }
                    SplitRow::Line(pair) => {
                        if let Some(old_n) = pair
                            .old_line_idx
                            .and_then(|i| mc.line(i))
                            .and_then(|l| l.old_line_number)
                        {
                            keys.insert((CommentSide::Old, old_n));
                        }
                        if let Some(new_n) = pair
                            .new_line_idx
                            .and_then(|i| mc.line(i))
                            .and_then(|l| l.new_line_number)
                        {
                            keys.insert((CommentSide::New, new_n));
                        }
                    }
                }
            }
        } else {
            let Some(rows) = unified_chunks.get(merged_idx) else {
                continue;
            };
            let visible_rows = &rows[..chunk_limit.min(rows.len())];
            for row in visible_rows {
                match *row {
                    UnifiedRow::Conflict {
                        chunk_idx,
                        conflict_idx,
                    } => {
                        insert_conflict_resolved_keys(mc, chunk_idx, conflict_idx, &mut keys);
                    }
                    UnifiedRow::Line(idx) => {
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

/// Extracts the newline-joined source snippet for `range` on `side` across `chunks`.
#[must_use]
pub fn extract_snippet_across_merged(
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

/// Formats the header title of an inline [`CommentComposer`] for `range` on `side`.
#[must_use]
pub fn format_composer_title(range: LineRangeSpec, side: CommentSide) -> String {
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
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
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
            originated_commit_id: None,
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
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let merged = merge_chunks_for_file(&file, None);

        // Unified window limited to first 2 lines excludes the added line 11.
        let unified_chunks: Vec<Vec<UnifiedRow>> = merged.iter().map(build_unified_rows).collect();
        let unified_partial =
            collect_rendered_code_keys(&merged, &unified_chunks, &[], &[2], DiffViewMode::Unified);
        assert!(unified_partial.contains(&(CommentSide::Old, 10)));
        assert!(unified_partial.contains(&(CommentSide::New, 10)));
        assert!(unified_partial.contains(&(CommentSide::Old, 11)));
        assert!(!unified_partial.contains(&(CommentSide::New, 11)));

        // Split mode pairs Delete 11 + Add 11 onto row index 1, so limit 2 includes both sides.
        let split_chunks: Vec<Vec<SplitRow>> = merged.iter().map(pair_side_by_side_rows).collect();
        let split_all =
            collect_rendered_code_keys(&merged, &[], &split_chunks, &[2], DiffViewMode::Split);
        assert!(split_all.contains(&(CommentSide::Old, 10)));
        assert!(split_all.contains(&(CommentSide::New, 10)));
        assert!(split_all.contains(&(CommentSide::Old, 11)));
        assert!(split_all.contains(&(CommentSide::New, 11)));
    }

    /// Verifies that `compute_chunk_window` renders small files in full and slices large files progressively.
    #[test]
    fn chunk_window_renders_small_files_in_full_and_slices_large_files_progressively() {
        // At or below the 600-line threshold, every chunk renders in full regardless of visible_limit.
        let small = compute_chunk_window(&[150, 250, 200], 600, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(small.total_lines, 600);
        assert_eq!(small.shown_lines, 600);
        assert_eq!(small.remaining_lines, 0);
        assert_eq!(small.chunk_limits, alloc::vec![150, 250, 200]);

        // Over 600 lines, slices chunks sequentially up to visible_limit.
        let step1 = compute_chunk_window(&[100, 400, 500], 1_000, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(step1.total_lines, 1_000);
        assert_eq!(step1.shown_lines, 300);
        assert_eq!(step1.remaining_lines, 700);
        assert_eq!(step1.chunk_limits, alloc::vec![100, 200, 0]);

        // Expanding the budget reveals more lines and eventually all chunks.
        let step2 = compute_chunk_window(&[100, 400, 500], 1_000, CHUNK_WINDOW_STEP_LINES * 2);
        assert_eq!(step2.shown_lines, 600);
        assert_eq!(step2.remaining_lines, 400);
        assert_eq!(step2.chunk_limits, alloc::vec![100, 400, 100]);

        let all = compute_chunk_window(&[100, 400, 500], 1_000, usize::MAX);
        assert_eq!(all.shown_lines, 1_000);
        assert_eq!(all.remaining_lines, 0);
        assert_eq!(all.chunk_limits, alloc::vec![100, 400, 500]);

        // Split mode: 400 paired rows from 800 merged lines (400 Delete + 400 Add) still windows
        // because progressive gating uses total_merged_lines (> 600), not paired row count.
        let split_window = compute_chunk_window(&[400], 800, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(split_window.total_lines, 400);
        assert_eq!(split_window.shown_lines, 300);
        assert_eq!(split_window.remaining_lines, 100);
        assert_eq!(split_window.chunk_limits, alloc::vec![300]);
    }

    /// Verifies that step alignment and progressive advancement snap onto step multiples and stop at `total_rows`.
    #[test]
    fn progressive_window_limit_advances_by_step_and_stops_at_total() {
        assert_eq!(align_window_limit_to_step(0), 0);
        assert_eq!(
            align_window_limit_to_step(CHUNK_WINDOW_STEP_LINES),
            CHUNK_WINDOW_STEP_LINES
        );
        assert_eq!(
            align_window_limit_to_step(CHUNK_WINDOW_STEP_LINES + 20),
            CHUNK_WINDOW_STEP_LINES * 2
        );
        assert_eq!(align_window_limit_to_step(usize::MAX), usize::MAX);

        let total = CHUNK_WINDOW_STEP_LINES * 3 + 120;
        let first = CHUNK_WINDOW_STEP_LINES;

        let second = next_progressive_window_limit(first, total).unwrap();
        assert_eq!(second, CHUNK_WINDOW_STEP_LINES * 2);

        // Even an unaligned starting limit snaps onto a step multiple on the next advance.
        let snapped = next_progressive_window_limit(CHUNK_WINDOW_STEP_LINES + 20, total).unwrap();
        assert_eq!(snapped, CHUNK_WINDOW_STEP_LINES * 3);

        let final_step = next_progressive_window_limit(snapped, total).unwrap();
        assert_eq!(final_step, total);

        assert_eq!(next_progressive_window_limit(final_step, total), None);
        assert_eq!(next_progressive_window_limit(usize::MAX, total), None);
        assert_eq!(next_progressive_window_limit(0, 0), None);

        // When a Full-view conflict snaps `shown_lines` past 300 (for example 310, 600, or 650),
        // `next_progressive_window_limit_from_shown` advances cleanly without a no-op or double jump.
        assert_eq!(
            next_progressive_window_limit_from_shown(300, 310, 1_000),
            Some(600)
        );
        assert_eq!(
            next_progressive_window_limit_from_shown(300, 600, 1_000),
            Some(900)
        );
        assert_eq!(
            next_progressive_window_limit_from_shown(300, 650, 1_000),
            Some(900)
        );
        assert_eq!(
            next_progressive_window_limit_from_shown(300, 1_000, 1_000),
            None
        );
    }

    /// Verifies that `compute_chunk_window_segments` preserves prior segment prefixes as the window grows.
    #[test]
    fn chunk_window_segments_append_without_changing_earlier_slices() {
        // Small files emit one full segment per non-empty chunk without splitting.
        let small = compute_chunk_window_segments(
            &[200, 0, 400],
            600,
            CHUNK_WINDOW_STEP_LINES,
            CHUNK_WINDOW_STEP_LINES,
        );
        assert_eq!(
            small,
            alloc::vec![
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 0,
                    row_end: 200,
                },
                ChunkWindowSegment {
                    chunk_idx: 2,
                    row_start: 0,
                    row_end: 400,
                },
            ]
        );

        // Multi-chunk large file keeps identical prefix slices across every progressive step.
        let counts = [100, 450, 0, 250];
        let step1 = compute_chunk_window_segments(
            &counts,
            800,
            CHUNK_WINDOW_STEP_LINES,
            CHUNK_WINDOW_STEP_LINES,
        );
        let step2 = compute_chunk_window_segments(
            &counts,
            800,
            CHUNK_WINDOW_STEP_LINES * 2,
            CHUNK_WINDOW_STEP_LINES,
        );
        let step3 =
            compute_chunk_window_segments(&counts, 800, usize::MAX, CHUNK_WINDOW_STEP_LINES);

        assert_eq!(
            step1,
            alloc::vec![
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 0,
                    row_end: 100,
                },
                ChunkWindowSegment {
                    chunk_idx: 1,
                    row_start: 0,
                    row_end: 200,
                },
            ]
        );
        assert_eq!(&step2[..step1.len()], step1.as_slice());
        assert_eq!(
            &step2[step1.len()..],
            &[
                ChunkWindowSegment {
                    chunk_idx: 1,
                    row_start: 200,
                    row_end: 450,
                },
                ChunkWindowSegment {
                    chunk_idx: 3,
                    row_start: 0,
                    row_end: 50,
                },
            ]
        );
        assert_eq!(&step3[..step2.len()], step2.as_slice());
        assert_eq!(
            &step3[step2.len()..],
            &[ChunkWindowSegment {
                chunk_idx: 3,
                row_start: 50,
                row_end: 250,
            }]
        );

        // Single huge chunk splits cleanly into step-sized continuation segments.
        let single_1 = compute_chunk_window_segments(&[950], 950, 300, 300);
        let single_all = compute_chunk_window_segments(&[950], 950, 950, 300);
        assert_eq!(&single_all[..single_1.len()], single_1.as_slice());
        assert_eq!(
            single_all,
            alloc::vec![
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 0,
                    row_end: 300,
                },
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 300,
                    row_end: 600,
                },
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 600,
                    row_end: 900,
                },
                ChunkWindowSegment {
                    chunk_idx: 0,
                    row_start: 900,
                    row_end: 950,
                },
            ]
        );
    }

    /// Verifies that the sentinel load-margin check matches only elements inside or within the bottom preload band.
    #[test]
    fn sentinel_load_margin_rejects_far_offscreen_and_collapsed_elements() {
        let main_top = 50.0;
        let main_bottom = 950.0;
        let margin = WINDOW_SENTINEL_MARGIN_PX;

        // Visible inside `.diff-main`.
        assert!(sentinel_within_load_margin(
            800.0,
            836.0,
            main_top,
            main_bottom,
            margin
        ));
        // Below `.diff-main` but inside the 800px bottom preload band (950 + 800 = 1750).
        assert!(sentinel_within_load_margin(
            1740.0,
            1776.0,
            main_top,
            main_bottom,
            margin
        ));
        // Far below viewport (for example an inline-expanded large file further down ChangeOverview).
        assert!(!sentinel_within_load_margin(
            5000.0,
            5036.0,
            main_top,
            main_bottom,
            margin
        ));
        // Scrolled completely above `.diff-main` top edge.
        assert!(!sentinel_within_load_margin(
            -400.0,
            -364.0,
            main_top,
            main_bottom,
            margin
        ));
        // Zero-height unlaid-out sentinel or scroll root.
        assert!(!sentinel_within_load_margin(
            800.0,
            800.0,
            main_top,
            main_bottom,
            margin
        ));
        assert!(!sentinel_within_load_margin(
            800.0, 836.0, 50.0, 50.0, margin
        ));

        // Intrinsic height estimates scale with row count so offscreen segments push the sentinel out of margin.
        assert_eq!(estimated_segment_intrinsic_height_px(0), 40);
        assert_eq!(estimated_segment_intrinsic_height_px(1), 40);
        assert_eq!(
            estimated_segment_intrinsic_height_px(CHUNK_WINDOW_STEP_LINES),
            CHUNK_WINDOW_STEP_LINES * ESTIMATED_ROW_HEIGHT_PX
        );
    }

    /// Verifies that sentinel stepping defers while scroll anchors are pending or restoring.
    #[test]
    fn sentinel_step_decision_defers_to_pending_and_active_scroll_restore() {
        assert_eq!(
            decide_sentinel_step(false, false),
            SentinelStepDecision::Proceed
        );
        assert_eq!(
            decide_sentinel_step(true, false),
            SentinelStepDecision::DeferUntilPendingClears
        );
        assert_eq!(
            decide_sentinel_step(true, true),
            SentinelStepDecision::DeferUntilPendingClears
        );
        assert_eq!(
            decide_sentinel_step(false, true),
            SentinelStepDecision::DeferNextFrame
        );
    }

    /// Verifies that expanding a hidden context gap keeps visible rows and aligns limits for append-only steps.
    #[test]
    fn gap_expand_window_limit_never_hides_visible_rows() {
        // Staying under the 600-line threshold requires no limit change.
        assert_eq!(
            next_window_limit_after_gap_expand(500, 500, CHUNK_WINDOW_STEP_LINES, 20),
            None
        );
        // Crossing the 600-line threshold keeps all 590 + 20 rows and snaps up to a step multiple.
        assert_eq!(
            next_window_limit_after_gap_expand(590, 590, CHUNK_WINDOW_STEP_LINES, 20),
            Some(CHUNK_WINDOW_STEP_LINES * 3)
        );
        // Expanding an upper gap on an already-windowed diff snaps to the next step multiple so
        // subsequent scroll steps remain strictly append-only.
        let after_gap =
            next_window_limit_after_gap_expand(1_200, 300, CHUNK_WINDOW_STEP_LINES, 20).unwrap();
        assert_eq!(after_gap, CHUNK_WINDOW_STEP_LINES * 2);

        let counts = [1_220];
        let segs_after_gap =
            compute_chunk_window_segments(&counts, 1_220, after_gap, CHUNK_WINDOW_STEP_LINES);
        let next_limit = next_progressive_window_limit(after_gap, 1_220).unwrap();
        let segs_after_scroll =
            compute_chunk_window_segments(&counts, 1_220, next_limit, CHUNK_WINDOW_STEP_LINES);
        assert_eq!(
            &segs_after_scroll[..segs_after_gap.len()],
            segs_after_gap.as_slice()
        );

        // Already fully expanded (usize::MAX) stays untouched.
        assert_eq!(
            next_window_limit_after_gap_expand(900, 900, usize::MAX, 20),
            None
        );
    }

    /// Verifies `Expand file` / `Collapse context` header button state and unresolved thread window floors.
    #[test]
    fn expand_file_button_and_auto_window_floor_handle_large_added_and_modified_files() {
        // Large Added file (>600 lines): no hidden gaps, but progressive window truncates rows.
        let added_lines: Vec<tellit_types::DiffLine> = (1..=1_200u32)
            .map(|n| mk_line(DiffLineKind::Add, None, Some(n), "added"))
            .collect();
        let added_file = Arc::new(DiffFile {
            path: String::from("src/new_big.rs"),
            old_path: None,
            status: FileStatus::Added,
            additions: 1_200,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 0,
                old_lines: 0,
                new_start: 1,
                new_lines: 1_200,
                header: String::from("@@ -0,0 +1,1200 @@"),
                lines: added_lines,
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let added_merged = merge_chunks_for_file(&added_file, None);

        // Unresolved in-hunk comment at line 400 widens the auto window floor to a step multiple.
        let threads = alloc::vec![JjCommentThread {
            id: String::from("t-in-hunk"),
            change_id: String::from("chg"),
            commit_id: String::from("cid"),
            originated_commit_id: None,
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
        assert_eq!(
            floor,
            align_window_limit_to_step(400 + CHUNK_WINDOW_STEP_LINES)
        );
        assert_eq!(floor % CHUNK_WINDOW_STEP_LINES, 0);

        // Truncated at floor (900 < 1200) shows "Expand file".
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
        let mod_lines: Vec<tellit_types::DiffLine> = (1..=800u32)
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
                old_lines: 800,
                new_start: 1,
                new_lines: 800,
                header: String::from("@@ -1,800 +1,800 @@"),
                lines: mod_lines,
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let exp = FileExpandedState {
            new_total_lines: Some(800),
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
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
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
        let top_anchor = ContextScrollAnchor::SurvivingBar {
            expected_gap: expected_top,
            edge: ExpandEdge::FromEnd,
            viewport_offset: 100.0,
        };

        // Pre-expansion chunks (while async fetch is still in flight) must not match.
        assert!(!context_anchor_is_ready(
            top_anchor,
            &file,
            &before,
            Some(&exp)
        ));

        // Applying the slice makes the surviving top gap appear and match.
        exp.manual_slices
            .push(top_gap.take_from_edge(ExpandEdge::FromEnd, 20).slice);
        let after = merge_chunks_for_file(&file, Some(&exp));
        assert!(context_anchor_is_ready(
            top_anchor,
            &file,
            &after,
            Some(&exp)
        ));
    }

    #[test]
    fn context_scroll_anchors_cover_full_gap_expand_file_collapse_and_windows() {
        let mut new_lines = tellit_types::HighlightedLinesResponse {
            total_lines: 960,
            start_line: 1,
            lines: Vec::new(),
        };
        for ln in 1..=960 {
            new_lines.lines.push(tellit_types::HighlightedLine {
                content: alloc::format!("line {ln}"),
                syntax_spans: Vec::new(),
            });
        }
        let file = Arc::new(DiffFile {
            path: String::from("src/big.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![
                DiffChunk {
                    old_start: 10,
                    old_lines: 1,
                    new_start: 10,
                    new_lines: 1,
                    header: String::from("@@ -10,1 +10,1 @@"),
                    lines: alloc::vec![mk_line(DiffLineKind::Context, Some(10), Some(10), "hunk1")],
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 950,
                    old_lines: 1,
                    new_start: 950,
                    new_lines: 1,
                    header: String::from("@@ -950,1 +950,1 @@"),
                    lines: alloc::vec![mk_line(DiffLineKind::Add, None, Some(950), "hunk2")],
                    conflicts: Vec::new(),
                },
            ],
            chunks_loaded: true,
            conflict_state: None,
        });
        let mut exp = FileExpandedState {
            new_total_lines: Some(960),
            ..FileExpandedState::default()
        };
        exp.new_lines.insert_response(new_lines, true);

        let before = merge_chunks_for_file(&file, Some(&exp));
        let mid_gap = before[1].before_gap.unwrap();
        let mid_bounds = mid_gap.line_bounds(false).unwrap();
        assert_eq!(mid_bounds.start, 11);

        // Full-gap expand anchor (`GapStartLine`) becomes ready only after gap lines materialize,
        // and widens progressive windows if line 11 + gap push past CHUNK_WINDOW_STEP_LINES.
        let full_gap_anchor = ContextScrollAnchor::GapStartLine {
            target_line: mid_bounds.start,
            viewport_offset: 140.0,
            use_old: false,
        };
        assert!(!merged_chunks_contains_line(&before, false, 11));
        assert!(!context_anchor_is_ready(
            full_gap_anchor,
            &file,
            &before,
            Some(&exp)
        ));
        assert!(!merged_chunks_all_gaps_expanded(&file, &before, Some(&exp)));

        exp.manual_slices.push(mid_gap.as_full_slice().slice);
        let after_mid = merge_chunks_for_file(&file, Some(&exp));
        assert!(merged_chunks_contains_line(&after_mid, false, 11));
        assert!(context_anchor_is_ready(
            full_gap_anchor,
            &file,
            &after_mid,
            Some(&exp)
        ));

        // Partial `SurvivingBar` anchor pushed past `visible_line_limit = 300` (with total >
        // `LARGE_FILE_WINDOW_THRESHOLD = 600`) widens the window to cover the surviving bar.
        let mut partial_exp = FileExpandedState {
            new_total_lines: Some(960),
            ..FileExpandedState::default()
        };
        partial_exp.new_lines = exp.new_lines.clone();
        partial_exp
            .manual_slices
            .push(mid_gap.take_from_edge(ExpandEdge::FromStart, 650).slice);
        let after_partial = merge_chunks_for_file(&file, Some(&partial_exp));
        let surviving_anchor = ContextScrollAnchor::SurvivingBar {
            expected_gap: GapBounds {
                start: 661,
                end: 949,
            },
            edge: ExpandEdge::FromStart,
            viewport_offset: 200.0,
        };
        assert_eq!(
            required_window_limit_for_context_anchor(
                surviving_anchor,
                &after_partial,
                DiffViewMode::Unified,
                CHUNK_WINDOW_STEP_LINES,
            ),
            Some(after_partial.iter().map(|mc| mc.lines.len()).sum())
        );

        // `ExpandEntireFile` waits until every gap (top, middle, trailing) is expanded.
        let expand_file_anchor = ContextScrollAnchor::FocalLine {
            tab_anchor: ViewScrollAnchor {
                target: ViewScrollTarget::new(
                    false,
                    ContentViewMode::Diff,
                    MarkdownRenderMode::Code,
                ),
                source_line: Some(360),
                viewport_offset: 240.0,
                fallback_ratio: 0.5,
            },
            distance_limit: RestoreDistanceLimit::Bounded(MAX_NEAREST_LINE_DISTANCE),
            expect_collapsed: false,
        };
        assert!(!context_anchor_is_ready(
            expand_file_anchor,
            &file,
            &after_mid,
            Some(&exp)
        ));
        exp.expand_entire_file = true;
        let expanded_all = merge_chunks_for_file(&file, Some(&exp));
        assert!(merged_chunks_all_gaps_expanded(
            &file,
            &expanded_all,
            Some(&exp)
        ));
        assert!(context_anchor_is_ready(
            expand_file_anchor,
            &file,
            &expanded_all,
            Some(&exp)
        ));

        // `CollapseManualContext` clears manual gaps and uses `Unbounded` matching so a focal
        // line inside the collapsed middle gap snaps to the nearest surviving hunk row.
        let collapse_anchor = ContextScrollAnchor::FocalLine {
            tab_anchor: ViewScrollAnchor {
                target: ViewScrollTarget::new(
                    false,
                    ContentViewMode::Diff,
                    MarkdownRenderMode::Code,
                ),
                source_line: Some(350),
                viewport_offset: 220.0,
                fallback_ratio: 0.5,
            },
            distance_limit: RestoreDistanceLimit::Unbounded,
            expect_collapsed: true,
        };
        assert!(!context_anchor_is_ready(
            collapse_anchor,
            &file,
            &expanded_all,
            Some(&exp)
        ));
        exp.expand_entire_file = false;
        exp.manual_slices.clear();
        let collapsed = merge_chunks_for_file(&file, Some(&exp));
        assert!(context_anchor_is_ready(
            collapse_anchor,
            &file,
            &collapsed,
            Some(&exp)
        ));
    }

    /// Builds a minimal [`JjCommentThread`] for inline visibility tests.
    fn mk_visibility_thread(commit_id: &str, resolved: bool) -> JjCommentThread {
        JjCommentThread {
            id: String::from("t-1"),
            change_id: String::from("chg1"),
            commit_id: String::from(commit_id),
            originated_commit_id: None,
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

    #[test]
    fn renamed_file_matching_and_submit_path_routing() {
        let renamed = DiffFile {
            path: String::from("docs/new_name.md"),
            old_path: Some(String::from("docs/old_name.md")),
            status: FileStatus::Renamed,
            additions: 2,
            deletions: 1,
            is_generated: false,
            chunks: Vec::new(),
            chunks_loaded: true,
            conflict_state: None,
        };
        let modified = DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: Vec::new(),
            chunks_loaded: true,
            conflict_state: None,
        };

        assert_eq!(
            comment_submit_path(&renamed, CommentSide::Old),
            "docs/old_name.md"
        );
        assert_eq!(
            comment_submit_path(&renamed, CommentSide::New),
            "docs/new_name.md"
        );
        assert_eq!(
            comment_submit_path(&modified, CommentSide::Old),
            "src/lib.rs"
        );
        assert_eq!(
            comment_submit_path(&modified, CommentSide::New),
            "src/lib.rs"
        );

        let mk_thread = |file_path: &str, side: CommentSide| JjCommentThread {
            id: String::from("t-1"),
            commit_id: String::from("0123456789abcdef0123456789abcdef01234567"),
            originated_commit_id: None,
            change_id: String::from("chg-1"),
            file_path: String::from(file_path),
            side,
            line_range: Some(LineRangeSpec { start: 2, end: 2 }),
            resolved: false,
            comments: alloc::vec![String::from("note")],
        };

        // Old-side threads match either `old_path` or `path`; New-side threads match only `path`.
        assert!(thread_matches_file(
            &mk_thread("docs/old_name.md", CommentSide::Old),
            &renamed,
        ));
        assert!(thread_matches_file(
            &mk_thread("docs/new_name.md", CommentSide::Old),
            &renamed,
        ));
        assert!(thread_matches_file(
            &mk_thread("docs/new_name.md", CommentSide::New),
            &renamed,
        ));
        assert!(!thread_matches_file(
            &mk_thread("docs/old_name.md", CommentSide::New),
            &renamed,
        ));
        assert!(!thread_matches_file(
            &mk_thread("docs/other.md", CommentSide::Old),
            &renamed,
        ));
    }

    /// Verifies `data-card-columns` constrains all cards in `Full` mode to `"1"` while letting
    /// cards in `Diff` mode use `"auto"`.
    #[test]
    fn card_columns_attr_constrains_full_content_mode_cards() {
        assert_eq!(card_columns_attr(ContentViewMode::Diff), "auto");
        assert_eq!(card_columns_attr(ContentViewMode::Full), "1");
    }

    /// Verifies progressive windowing keeps conflicts atomic, `collect_rendered_code_keys`
    /// excludes synthetic old conflict lines while preserving resolved new lines, and
    /// `required_window_limit_for_side_line` widens to include resolved lines inside a conflict.
    #[test]
    fn conflict_rows_preserve_resolved_keys_and_widen_progressive_windows() {
        use tellit_types::{
            ConflictBlock, ConflictOutcome, ConflictResolvedLine, FileConflictState,
        };

        let mut lines = Vec::new();
        for n in 1..=350u32 {
            lines.push(mk_line(DiffLineKind::Context, Some(n), Some(n), "ctx"));
        }
        // Conflict block at indices 350..360 spanning 8 deleted marker/input lines + 2 resolved adds.
        let conflict_start = lines.len();
        for offset in 0..8u32 {
            lines.push(mk_line(
                DiffLineKind::Delete,
                Some(351 + offset),
                None,
                "conflict marker or input",
            ));
        }
        let resolved_idx_1 = lines.len();
        lines.push(mk_line(DiffLineKind::Add, None, Some(351), "resolved 1"));
        let resolved_idx_2 = lines.len();
        lines.push(mk_line(DiffLineKind::Add, None, Some(352), "resolved 2"));
        let conflict_end = lines.len();

        // Pad past LARGE_FILE_WINDOW_THRESHOLD (600) so progressive windowing is active.
        for offset in 0..260u32 {
            lines.push(mk_line(
                DiffLineKind::Context,
                Some(359 + offset),
                Some(353 + offset),
                "tail",
            ));
        }

        let file = Arc::new(DiffFile {
            path: String::from("src/conflict.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 2,
            deletions: 8,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 618,
                new_start: 1,
                new_lines: 612,
                header: String::from("@@ -1,618 +1,612 @@"),
                lines,
                conflicts: alloc::vec![ConflictBlock {
                    line_start: conflict_start,
                    line_end: conflict_end,
                    conflict_index: 1,
                    conflict_total: 1,
                    outcome: ConflictOutcome::ManualMerge,
                    sections: Vec::new(),
                    resolved: Some(alloc::vec![
                        ConflictResolvedLine {
                            new_line_number: 351,
                            orig_line_idx: resolved_idx_1,
                            content: String::from("resolved 1"),
                            syntax_spans: Vec::new(),
                        },
                        ConflictResolvedLine {
                            new_line_number: 352,
                            orig_line_idx: resolved_idx_2,
                            content: String::from("resolved 2"),
                            syntax_spans: Vec::new(),
                        },
                    ]),
                }],
            }],
            chunks_loaded: true,
            conflict_state: Some(FileConflictState::Resolved),
        });
        let merged = merge_chunks_for_file(&file, None);
        let unified = merged.iter().map(build_unified_rows).collect::<Vec<_>>();
        let split = merged
            .iter()
            .map(pair_side_by_side_rows)
            .collect::<Vec<_>>();

        // The 10-line conflict collapses to one atomic row at index 350 in both Unified and Split.
        assert_eq!(
            unified[0][350],
            UnifiedRow::Conflict {
                chunk_idx: 0,
                conflict_idx: 0,
            }
        );
        assert_eq!(
            split[0][350],
            SplitRow::Conflict {
                chunk_idx: 0,
                conflict_idx: 0,
            }
        );

        // Progressive segments over Unified/Split row counts never cut inside the conflict row.
        let total_merged = merged[0].lines.len();
        let segs = compute_chunk_window_segments(
            &[unified[0].len()],
            total_merged,
            CHUNK_WINDOW_STEP_LINES * 2,
            CHUNK_WINDOW_STEP_LINES,
        );
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].row_start..segs[0].row_end, 0..300);
        assert_eq!(segs[1].row_start..segs[1].row_end, 300..600);
        assert!(segs[1].row_start <= 350 && 350 < segs[1].row_end);

        // `collect_rendered_code_keys` includes resolved New lines (351, 352) and excludes
        // synthetic Old conflict lines (351..=358) in both Unified and Split modes.
        let unified_keys =
            collect_rendered_code_keys(&merged, &unified, &[], &[400], DiffViewMode::Unified);
        assert!(unified_keys.contains(&(CommentSide::New, 351)));
        assert!(unified_keys.contains(&(CommentSide::New, 352)));
        for old_ln in 351..=358 {
            assert!(!unified_keys.contains(&(CommentSide::Old, old_ln)));
        }

        let split_keys =
            collect_rendered_code_keys(&merged, &[], &split, &[400], DiffViewMode::Split);
        assert!(split_keys.contains(&(CommentSide::New, 351)));
        assert!(split_keys.contains(&(CommentSide::New, 352)));
        for old_ln in 351..=358 {
            assert!(!split_keys.contains(&(CommentSide::Old, old_ln)));
        }

        // `required_window_limit_for_side_line` finds resolved New line 352 past the 300-row
        // window and ignores synthetic Old lines inside the conflict.
        assert_eq!(
            required_window_limit_for_side_line(
                &merged,
                DiffViewMode::Unified,
                CHUNK_WINDOW_STEP_LINES,
                CommentSide::New,
                352,
            ),
            Some(align_window_limit_to_step(351 + CHUNK_WINDOW_STEP_LINES))
        );
        assert_eq!(
            required_window_limit_for_side_line(
                &merged,
                DiffViewMode::Split,
                CHUNK_WINDOW_STEP_LINES,
                CommentSide::New,
                352,
            ),
            Some(align_window_limit_to_step(351 + CHUNK_WINDOW_STEP_LINES))
        );
        assert_eq!(
            required_window_limit_for_side_line(
                &merged,
                DiffViewMode::Unified,
                CHUNK_WINDOW_STEP_LINES,
                CommentSide::Old,
                355,
            ),
            None
        );
    }
}
