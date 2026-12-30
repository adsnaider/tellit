//! Clean single-revision full-file code view with shared highlight caching, progressive windowing,
//! and inline review commenting.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use leptos::prelude::*;
use leptos::task::spawn_local;
use tellit_types::conflict::{find_plain_snapshot_conflict_ranges, parse_plain_snapshot_conflicts};
use tellit_types::{
    CommentSide, DiffFile, DiffLineKind, FileConflictState, FileStatus, HighlightedLine,
    HighlightedLinesResponse, JjCommentThread, LineRangeSpec, PlainConflictSpan,
};

use crate::api::{self, ApiError};
use crate::components::comments::{
    CommentComposer, CommentReplyEvent, CommentSubmitEvent, CommentThreadCard,
};
use crate::components::text_diff::conflict::{ConflictBlockView, ConflictLayoutMode};
use crate::components::text_diff::expanded::{FileExpandedState, SharedCachedLines};
use crate::components::text_diff::word_highlight::render_highlighted_code_line;
use crate::components::text_diff::{
    ActiveComposer, CHUNK_WINDOW_STEP_LINES, COMMIT_MESSAGE_PATH, ChunkWindowPlan,
    CreateThreadEvent, LARGE_FILE_WINDOW_THRESHOLD, ThreadIndex, ThreadSlotNotifier,
    WindowSentinelBar, align_window_limit_to_step, comment_submit_path, commit_oid_matches,
    compute_chunk_window, estimated_segment_intrinsic_height_px, format_composer_title,
    render_file_threads_section, render_line_actions,
};
use crate::state;

/// Fetch lifecycle state for loading a complete revision file via `GET /api/lines/{*path}`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FullViewFetchState {
    /// Idle or already satisfied from `expanded_lines`.
    #[default]
    Idle,
    /// Full-file highlight request is currently in flight.
    Loading,
    /// Server rejected the file as binary (`HTTP 400`).
    Binary,
    /// Request failed with a displayable error message.
    Error(String),
}

/// Payload emitted when [`FullCodeView`] fetches complete highlighted lines so the parent app can
/// store them in the shared `expanded_lines` cache.
#[derive(Clone)]
pub struct FullLinesLoadedEvent {
    /// Repository-relative file path key in `expanded_lines`.
    pub file_path: String,
    /// `true` when lines belong to the base revision (`FileStatus::Deleted`).
    pub is_old_side: bool,
    /// Base commit OID active when the fetch started.
    pub base_commit: String,
    /// Target commit OID active when the fetch started.
    pub target_commit: String,
    /// Highlighted lines payload returned by `GET /api/lines/{*path}`.
    pub response: HighlightedLinesResponse,
}

/// One inclusive 1-based line slice rendered inside a progressive `.diff-chunk-wrapper`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FullFileSegment {
    /// Inclusive 1-based first line number in this segment.
    pub start_line: u32,
    /// Inclusive 1-based last line number in this segment.
    pub end_line: u32,
}

/// Threads partitioned for display in [`FullCodeView`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilteredFullViewThreads {
    /// Whole-file (`line_range: None`) threads displayed above the full-file table.
    pub whole_file: Vec<JjCommentThread>,
    /// Line-anchored threads eligible to attach inline to the active revision side.
    pub inline: Vec<JjCommentThread>,
}

/// Classifies an [`ApiError`] returned by `GET /api/lines/{*path}` into [`FullViewFetchState`].
///
/// Server binary-blob rejections (`HTTP 400` with a `"binary"` message) map to
/// [`FullViewFetchState::Binary`] so binary files display a muted notice instead of an error bar.
#[must_use]
pub fn classify_full_view_api_error(err: &ApiError) -> FullViewFetchState {
    match err {
        ApiError::HttpStatus {
            status: 400,
            message,
        } if message.to_ascii_lowercase().contains("binary") => FullViewFetchState::Binary,
        other => FullViewFetchState::Error(other.to_string()),
    }
}

/// Returns `true` when the single-revision file shown by [`FullCodeView`] is known to contain
/// Jujutsu snapshot conflicts and should be parsed into structured conflict cards.
///
/// Unconflicted files and resolved target revisions always return `false` so files containing
/// literal column-0 snapshot markers (for example parser test fixtures) render as normal code.
/// Deleted files display `base_commit`, which is conflicted only when `conflict_state` is
/// [`FileConflictState::Resolved`] and `rebase_ignored` is `false` (under `rebase_ignored`,
/// `base_commit` is the pre-rebase revision rather than the synthetic conflicted rebased tree).
#[must_use]
pub const fn should_parse_full_view_conflicts(
    status: FileStatus,
    conflict_state: Option<FileConflictState>,
    rebase_ignored: bool,
) -> bool {
    match status {
        FileStatus::Deleted => {
            !rebase_ignored && matches!(conflict_state, Some(FileConflictState::Resolved))
        }
        FileStatus::Added | FileStatus::Modified | FileStatus::Renamed => matches!(
            conflict_state,
            Some(FileConflictState::Unresolved | FileConflictState::BothConflicted)
        ),
    }
}

/// Computes the progressive [`ChunkWindowPlan`] for a full file containing `total_lines` lines.
#[must_use]
pub fn compute_full_window_plan(total_lines: u32, visible_line_limit: usize) -> ChunkWindowPlan {
    let total_usize = usize::try_from(total_lines).unwrap_or(usize::MAX);
    compute_chunk_window(&[total_usize], total_usize, visible_line_limit)
}

/// Extends a 1-based inclusive line boundary `line` past any [`PlainConflictSpan`] that contains
/// it strictly before the span's closing line so cuts never split inside a conflict block.
fn snap_line_past_conflict_span(line: u32, total_lines: u32, spans: &[PlainConflictSpan]) -> u32 {
    if spans.is_empty() || line == 0 {
        return line;
    }
    let line_usize = usize::try_from(line).unwrap_or(usize::MAX);
    let idx = spans.partition_point(|span| span.end_idx < line_usize);
    if let Some(span) = spans.get(idx)
        && line_usize > span.start_idx
        && line_usize < span.end_idx
    {
        return u32::try_from(span.end_idx)
            .unwrap_or(total_lines)
            .min(total_lines);
    }
    line
}

/// Computes the progressive [`ChunkWindowPlan`] for a full file while snapping `shown_lines` past
/// any [`PlainConflictSpan`] that would otherwise be split across the window boundary.
#[must_use]
pub fn compute_full_window_plan_with_conflicts(
    total_lines: u32,
    visible_line_limit: usize,
    conflict_spans: &[PlainConflictSpan],
) -> ChunkWindowPlan {
    let mut plan = compute_full_window_plan(total_lines, visible_line_limit);
    if conflict_spans.is_empty() || plan.shown_lines == 0 {
        return plan;
    }
    let shown_u32 = u32::try_from(plan.shown_lines)
        .unwrap_or(total_lines)
        .min(total_lines);
    let snapped = snap_line_past_conflict_span(shown_u32, total_lines, conflict_spans);
    let snapped_usize = usize::try_from(snapped).unwrap_or(plan.total_lines);
    if snapped_usize > plan.shown_lines {
        plan.shown_lines = snapped_usize.min(plan.total_lines);
        plan.remaining_lines = plan.total_lines.saturating_sub(plan.shown_lines);
        if let Some(first) = plan.chunk_limits.first_mut() {
            *first = plan.shown_lines;
        }
    }
    plan
}

/// Partitions visible full-file lines into append-only [`CHUNK_WINDOW_STEP_LINES`] (`300`-line)
/// segments aligned to step multiples, snapping boundaries past any [`PlainConflictSpan`] so a
/// conflict block is never split across segments.
#[must_use]
pub fn build_full_file_segments(
    total_lines: u32,
    visible_line_limit: usize,
    conflict_spans: &[PlainConflictSpan],
) -> Vec<FullFileSegment> {
    if total_lines == 0 {
        return Vec::new();
    }
    let plan =
        compute_full_window_plan_with_conflicts(total_lines, visible_line_limit, conflict_spans);
    let shown = u32::try_from(plan.shown_lines)
        .unwrap_or(u32::MAX)
        .min(total_lines);
    if shown == 0 {
        return Vec::new();
    }

    let step = u32::try_from(CHUNK_WINDOW_STEP_LINES.max(1)).unwrap_or(300);
    let mut segments = Vec::new();
    let mut start = 1u32;
    while start <= shown {
        let aligned_end = ((start - 1) / step)
            .saturating_add(1)
            .saturating_mul(step)
            .min(shown);
        let end = snap_line_past_conflict_span(aligned_end, shown, conflict_spans).min(shown);
        segments.push(FullFileSegment {
            start_line: start,
            end_line: end,
        });
        if end == u32::MAX {
            break;
        }
        start = end + 1;
    }
    segments
}

/// Returns `true` when 1-based `line_num` lies inside any sorted non-overlapping
/// [`PlainConflictSpan`].
#[must_use]
pub fn is_line_in_conflict_spans(line_num: u32, conflict_spans: &[PlainConflictSpan]) -> bool {
    if line_num == 0 || conflict_spans.is_empty() {
        return false;
    }
    let line_usize = usize::try_from(line_num).unwrap_or(usize::MAX);
    let idx = conflict_spans.partition_point(|span| span.end_idx < line_usize);
    conflict_spans
        .get(idx)
        .is_some_and(|span| line_usize > span.start_idx && line_usize <= span.end_idx)
}

/// Returns `true` when a thread anchored at `(thread_side, line_num)` attaches to a visible,
/// non-conflicted code row in [`FullCodeView`].
#[must_use]
pub fn is_full_line_placed(
    thread_side: CommentSide,
    line_num: u32,
    active_side: CommentSide,
    shown_lines: u32,
    conflict_spans: &[PlainConflictSpan],
) -> bool {
    thread_side == active_side
        && line_num >= 1
        && line_num <= shown_lines
        && !is_line_in_conflict_spans(line_num, conflict_spans)
}

/// Scans contiguous cached line runs in `1..=total_lines` for complete snapshot conflict blocks
/// without cloning line content, returning sorted non-overlapping 1-based inclusive
/// `(start_line, end_line)` spans.
#[must_use]
pub fn find_cached_full_conflict_ranges(
    lines: &SharedCachedLines,
    total_lines: u32,
) -> Vec<(u32, u32)> {
    if total_lines == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut run_start = 0u32;
    let mut run_refs: Vec<&str> = Vec::new();

    let flush_run = |run_start: u32, run_refs: &mut Vec<&str>, out: &mut Vec<(u32, u32)>| {
        if run_refs.is_empty() {
            return;
        }
        for range in find_plain_snapshot_conflict_ranges(run_refs) {
            let start_line =
                run_start.saturating_add(u32::try_from(range.start_idx).unwrap_or(u32::MAX));
            let end_line = run_start
                .saturating_add(u32::try_from(range.end_idx).unwrap_or(u32::MAX))
                .saturating_sub(1);
            out.push((start_line, end_line));
        }
        run_refs.clear();
    };

    for line_num in 1..=total_lines {
        if let Some(hl) = lines.get(line_num) {
            if run_refs.is_empty() {
                run_start = line_num;
            }
            run_refs.push(hl.content.as_str());
        } else {
            flush_run(run_start, &mut run_refs, &mut out);
        }
    }
    flush_run(run_start, &mut run_refs, &mut out);
    out
}

/// Filters visible file threads to those eligible for [`FullCodeView`].
///
/// - On non-deleted files, keeps `target_commit` whole-file threads and `target_commit`
///   [`CommentSide::New`] line-anchored threads.
/// - On [`FileStatus::Deleted`] files, keeps `target_commit` or `base_commit` whole-file threads
///   and `base_commit` [`CommentSide::Old`] line-anchored threads.
#[must_use]
pub fn full_view_threads_for_file(
    threads: &[JjCommentThread],
    file_status: FileStatus,
    base_commit: &str,
    target_commit: &str,
) -> FilteredFullViewThreads {
    let is_deleted = file_status == FileStatus::Deleted;
    let mut out = FilteredFullViewThreads::default();

    for thread in threads {
        let is_base = commit_oid_matches(&thread.commit_id, base_commit);
        let is_target = commit_oid_matches(&thread.commit_id, target_commit);
        if !is_base && !is_target {
            continue;
        }

        if thread.line_range.is_none() {
            let matches_whole_file = if is_deleted {
                is_target || is_base
            } else {
                is_target
            };
            if matches_whole_file {
                out.whole_file.push(thread.clone());
            }
            continue;
        }

        let matches_inline = if is_deleted {
            is_base && thread.side == CommentSide::Old
        } else {
            is_target && thread.side == CommentSide::New
        };
        if matches_inline {
            out.inline.push(thread.clone());
        }
    }

    out
}

/// Extracts newline-joined source lines for `range` directly from cached full-file lines.
#[must_use]
pub fn extract_full_file_snippet(lines: &SharedCachedLines, range: LineRangeSpec) -> String {
    if range.start == 0 || range.end < range.start {
        return String::new();
    }
    let mut out = Vec::new();
    for line_num in range.start..=range.end {
        if let Some(hl) = lines.get(line_num) {
            out.push(hl.content.as_str());
        }
    }
    out.join("\n")
}

/// Extracts newline-joined lines for `range` from a plain `Vec<HighlightedLine>` slice (1-based).
#[must_use]
pub fn extract_highlighted_slice_snippet(
    lines: &[HighlightedLine],
    range: LineRangeSpec,
) -> String {
    if range.start == 0 || range.end < range.start {
        return String::new();
    }
    let mut out = Vec::new();
    for line_num in range.start..=range.end {
        let idx = usize::try_from(line_num - 1).unwrap_or(usize::MAX);
        if let Some(hl) = lines.get(idx) {
            out.push(hl.content.as_str());
        }
    }
    out.join("\n")
}

/// Builds 1-based highlighted lines for the synthetic `"Commit Message"` file without calling
/// `/api/lines`.
///
/// Uses `commit_description` when present (normalizing CRLF and trimming trailing whitespace to
/// match the server's commit message diff line numbering); falls back to non-deleted lines in
/// `file.chunks` when `commit_description` is unavailable.
#[must_use]
pub fn build_commit_message_lines(
    file: &DiffFile,
    commit_description: Option<&str>,
) -> Vec<HighlightedLine> {
    if let Some(desc) = commit_description {
        let normalized = desc.replace("\r\n", "\n");
        let trimmed = normalized.trim_end();
        if trimmed.is_empty() {
            return Vec::new();
        }
        return trimmed
            .split('\n')
            .map(|line| HighlightedLine {
                content: String::from(line),
                syntax_spans: Vec::new(),
            })
            .collect();
    }

    let mut out = Vec::new();
    for chunk in &file.chunks {
        for line in &chunk.lines {
            if line.kind != DiffLineKind::Delete {
                out.push(HighlightedLine {
                    content: line.content.clone(),
                    syntax_spans: line.syntax_spans.clone(),
                });
            }
        }
    }
    out
}

/// Computes the minimum progressive window limit needed so every unresolved inline thread in
/// `threads` renders within the shown window of a `total_lines`-line full file.
#[must_use]
fn auto_full_window_floor_for_threads(total_lines: u32, threads: &[JjCommentThread]) -> usize {
    let total_usize = usize::try_from(total_lines).unwrap_or(usize::MAX);
    if total_usize <= LARGE_FILE_WINDOW_THRESHOLD {
        return CHUNK_WINDOW_STEP_LINES;
    }
    let Some(max_end) = threads
        .iter()
        .filter(|t| !t.resolved)
        .filter_map(|t| t.line_range.map(|lr| lr.end))
        .filter(|&end| end > 0 && end <= total_lines)
        .max()
    else {
        return CHUNK_WINDOW_STEP_LINES;
    };
    let max_end_usize = usize::try_from(max_end).unwrap_or(usize::MAX);
    let lookahead = CHUNK_WINDOW_STEP_LINES / 3;
    align_window_limit_to_step(max_end_usize.saturating_add(lookahead))
        .min(total_usize)
        .max(CHUNK_WINDOW_STEP_LINES)
}

#[derive(Clone, PartialEq, Eq)]
enum FullLineSource {
    Cached {
        lines: SharedCachedLines,
        total_lines: u32,
    },
    CommitMessage(Arc<Vec<HighlightedLine>>),
}

impl FullLineSource {
    fn total_lines(&self) -> u32 {
        match self {
            Self::Cached { total_lines, .. } => *total_lines,
            Self::CommitMessage(lines) => u32::try_from(lines.len()).unwrap_or(u32::MAX),
        }
    }

    fn get(&self, line_num: u32) -> Option<&HighlightedLine> {
        if line_num == 0 {
            return None;
        }
        match self {
            Self::Cached { lines, .. } => lines.get(line_num),
            Self::CommitMessage(lines) => {
                let idx = usize::try_from(line_num - 1).ok()?;
                lines.get(idx)
            }
        }
    }

    fn extract_snippet(&self, range: LineRangeSpec) -> String {
        match self {
            Self::Cached { lines, .. } => extract_full_file_snippet(lines, range),
            Self::CommitMessage(lines) => extract_highlighted_slice_snippet(lines, range),
        }
    }

    /// Scans contiguous loaded line runs in `1..=total_lines` for complete snapshot conflict
    /// spans, returning spans whose `start_idx..end_idx` are 0-based file indices (covering
    /// 1-based lines `(start_idx + 1)..=end_idx`).
    fn parse_conflicts(&self) -> Vec<PlainConflictSpan> {
        let total = self.total_lines();
        if total == 0 {
            return Vec::new();
        }
        let mut all_spans = Vec::new();
        let mut run_start = 0u32;
        let mut run_lines: Vec<HighlightedLine> = Vec::new();

        let flush_run = |run_start: u32,
                         run_lines: &mut Vec<HighlightedLine>,
                         out: &mut Vec<PlainConflictSpan>| {
            if run_lines.is_empty() {
                return;
            }
            let base_zero = usize::try_from(run_start.saturating_sub(1)).unwrap_or(0);
            for mut span in parse_plain_snapshot_conflicts(run_lines) {
                span.start_idx = span.start_idx.saturating_add(base_zero);
                span.end_idx = span.end_idx.saturating_add(base_zero);
                span.block.line_start = span.start_idx;
                span.block.line_end = span.end_idx;
                out.push(span);
            }
            run_lines.clear();
        };

        for line_num in 1..=total {
            if let Some(hl) = self.get(line_num) {
                if run_lines.is_empty() {
                    run_start = line_num;
                }
                run_lines.push(hl.clone());
            } else {
                flush_run(run_start, &mut run_lines, &mut all_spans);
            }
        }
        flush_run(run_start, &mut run_lines, &mut all_spans);
        all_spans
    }
}

#[derive(Clone, Copy)]
struct FullSegmentRenderCtx {
    is_commit_msg: bool,
    active_side: CommentSide,
    composer_selector: StoredValue<Selector<Option<(CommentSide, u32)>>, LocalStorage>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    thread_index: Memo<Arc<ThreadIndex>>,
    thread_notifier: StoredValue<ThreadSlotNotifier, LocalStorage>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
}

fn render_full_segment_table(
    source: &FullLineSource,
    conflict_spans: &[PlainConflictSpan],
    seg: FullFileSegment,
    file_path: &str,
    submit_path: &str,
    ctx: FullSegmentRenderCtx,
) -> AnyView {
    let side_str = match ctx.active_side {
        CommentSide::Old => "old",
        CommentSide::New => "new",
    };
    let is_deleted = ctx.active_side == CommentSide::Old;
    let row_title = if is_deleted {
        "Click or drag to comment on base line"
    } else {
        "Click or drag to comment on line"
    };
    let submit_path_owned = String::from(submit_path);

    let mut rows: Vec<AnyView> = Vec::new();
    let mut line_num = seg.start_line;
    let mut span_cursor = conflict_spans
        .partition_point(|s| s.end_idx < usize::try_from(seg.start_line).unwrap_or(0));

    while line_num <= seg.end_line {
        let line_zero = usize::try_from(line_num.saturating_sub(1)).unwrap_or(usize::MAX);
        while span_cursor < conflict_spans.len() && conflict_spans[span_cursor].end_idx <= line_zero
        {
            span_cursor += 1;
        }
        if let Some(span) = conflict_spans.get(span_cursor)
            && span.start_idx == line_zero
        {
            let fp = String::from(file_path);
            let elem_id = state::full_line_element_id(file_path, line_num);
            rows.push(
                view! {
                    <tr class="diff-row diff-row--conflict">
                        <td colspan=2 class="diff-conflict-cell">
                            <ConflictBlockView
                                block=span.block.clone()
                                layout=ConflictLayoutMode::Full
                                file_path=fp
                                chunk_idx=0
                                conflict_idx=span_cursor
                                submit_new_path=String::new()
                                element_id=elem_id
                            />
                        </td>
                    </tr>
                }
                .into_any(),
            );
            let end_one = u32::try_from(span.end_idx).unwrap_or(seg.end_line);
            line_num = end_one.saturating_add(1);
            span_cursor += 1;
            continue;
        }

        let row_id = state::full_line_element_id(file_path, line_num);
        let line_str = line_num.to_string();
        let gutter_line_attr = line_str.clone();
        let data_old_line = is_deleted.then(|| line_str.clone());
        let data_new_line = (!is_deleted).then(|| line_str.clone());
        let editor_line = (!ctx.is_commit_msg && !is_deleted).then_some(line_num);

        let code_view = match source.get(line_num) {
            Some(hl) => render_highlighted_code_line(&hl.content, &hl.syntax_spans),
            None => view! { <code class="diff-code-text">"\u{00a0}"</code> }.into_any(),
        };

        let source_for_threads = source.clone();
        let active_side = ctx.active_side;
        let thread_views = move || {
            let _ = ctx.thread_notifier.try_update_value(|reg| {
                reg.track(active_side, line_num);
            });
            let threads = ctx
                .thread_index
                .try_with_untracked(|idx| idx.at(active_side, line_num).to_vec())
                .unwrap_or_default();
            if threads.is_empty() {
                return None;
            }
            Some(
                threads
                    .into_iter()
                    .map(|thread| {
                        let snippet = thread
                            .line_range
                            .map(|lr| source_for_threads.extract_snippet(lr));
                        view! {
                            <tr class="diff-inline-slot">
                                <td colspan=2 class="diff-inline-cell">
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

        let is_composer_here = move || {
            ctx.composer_selector
                .with_value(|sel| sel.selected(&Some((active_side, line_num))))
        };
        let sp = submit_path_owned.clone();

        rows.push(
            view! {
                <>
                    <tr
                        id=row_id
                        class="diff-row diff-row--full"
                        data-old-line=data_old_line
                        data-new-line=data_new_line
                    >
                        <td
                            class="diff-gutter diff-gutter--num diff-gutter--actions"
                            title=row_title
                            data-gutter-side=side_str
                            data-gutter-line=gutter_line_attr
                        >
                            <span>{line_str}</span>
                            {render_line_actions(active_side, line_num, editor_line)}
                        </td>
                        <td class="diff-code-cell">
                            <div class="diff-code-inner">
                                {code_view}
                            </div>
                        </td>
                    </tr>

                    {thread_views}

                    {move || {
                        if !is_composer_here() {
                            return None;
                        }
                        ctx.active_composer.get().map(|comp| {
                            let submit_target = sp.clone();
                            let title = format_composer_title(comp.range, comp.side);
                            view! {
                                <tr class="diff-inline-slot">
                                    <td colspan=2 class="diff-inline-cell">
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
                                                        file_path: submit_target.clone(),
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
        );
        line_num = line_num.saturating_add(1);
    }

    view! {
        <table class="diff-table diff-table--full">
            <colgroup>
                <col class="col-num" />
                <col class="col-code" />
            </colgroup>
            <tbody>{rows}</tbody>
        </table>
    }
    .into_any()
}

/// Clean single-column full-file code viewer sharing `expanded_lines` with diff context expansion.
#[component]
pub fn FullCodeView(
    path: String,
    #[prop(into)] file: Signal<Arc<DiffFile>>,
    #[prop(into)] commits: Signal<(String, String)>,
    #[prop(into)] commit_description: Signal<Option<String>>,
    #[prop(into)] rebase_ignored: Signal<bool>,
    #[prop(into)] is_near_viewport: Signal<bool>,
    is_single_file: bool,
    #[prop(into)] file_exp: Signal<Option<FileExpandedState>>,
    #[prop(into)] visible_threads: Signal<Vec<JjCommentThread>>,
    card_ref: NodeRef<leptos::html::Article>,
    visible_line_limit: RwSignal<usize>,
    #[prop(into)] has_pending_scroll: Signal<bool>,
    is_scroll_restore_active: Callback<(), bool>,
    active_composer: RwSignal<Option<ActiveComposer>>,
    on_store_full_lines: Callback<FullLinesLoadedEvent>,
    on_window_expanded: Callback<()>,
    on_create_thread: Callback<CreateThreadEvent>,
    on_reply: Callback<CommentReplyEvent>,
    on_toggle_resolve: Callback<(String, bool)>,
    #[prop(optional)] full_code_failed: Option<RwSignal<bool>>,
) -> impl IntoView {
    let is_commit_msg = path == COMMIT_MESSAGE_PATH;
    let fetch_state = RwSignal::new(FullViewFetchState::Idle);
    let retry_seq = RwSignal::new(0u64);
    let alive = StoredValue::new_local(true);
    let fetch_gen = StoredValue::new_local(0u64);
    let last_fetch_key = StoredValue::new_local(Option::<(String, String, u64)>::None);

    // Track only identity/status/conflict metadata so background diff-chunk hydration never remounts Full view.
    let file_meta =
        Memo::new(move |_| file.with(|f| (f.status, f.old_path.clone(), f.conflict_state)));

    let line_source = Memo::new(move |_| -> Option<FullLineSource> {
        if is_commit_msg {
            let desc = commit_description.get();
            let lines = if desc.is_some() {
                file.with_untracked(|f| build_commit_message_lines(f, desc.as_deref()))
            } else {
                file.with(|f| build_commit_message_lines(f, None))
            };
            return Some(FullLineSource::CommitMessage(Arc::new(lines)));
        }
        let is_deleted = file_meta.with(|(status, _, _)| *status == FileStatus::Deleted);
        file_exp.with(|exp_opt| {
            let exp = exp_opt.as_ref()?;
            if is_deleted {
                if !exp.old_lines.is_complete() {
                    return None;
                }
                let total_lines = exp
                    .old_total_lines
                    .unwrap_or_else(|| exp.old_lines.cached_line_count());
                Some(FullLineSource::Cached {
                    lines: exp.old_lines.clone(),
                    total_lines,
                })
            } else {
                if !exp.new_lines.is_complete() {
                    return None;
                }
                let total_lines = exp
                    .new_total_lines
                    .unwrap_or_else(|| exp.new_lines.cached_line_count());
                Some(FullLineSource::Cached {
                    lines: exp.new_lines.clone(),
                    total_lines,
                })
            }
        })
    });

    // Fetch full highlighted lines on cache miss and store them in the shared `expanded_lines` map.
    let path_for_fetch = path.clone();
    Effect::new(move |_| {
        if is_commit_msg {
            return;
        }
        if !is_single_file && !is_near_viewport.get() {
            return;
        }
        let (base_commit, target_commit) = commits.get();
        let (status, old_path, _) = file_meta.get();
        let is_deleted = status == FileStatus::Deleted;
        let fetch_commit = if is_deleted {
            base_commit.clone()
        } else {
            target_commit.clone()
        };
        if fetch_commit.is_empty() {
            return;
        }
        let fetch_path = if is_deleted {
            old_path.unwrap_or_else(|| path_for_fetch.clone())
        } else {
            path_for_fetch.clone()
        };

        if line_source.with(Option::is_some) {
            // Clear the dedup key once cached so a later cache reset (Refresh, ignore_rebase
            // toggle, or amend on a Deleted file) triggers a fresh fetch instead of stalling.
            last_fetch_key.set_value(None);
            if fetch_state.get_untracked() != FullViewFetchState::Idle {
                fetch_state.set(FullViewFetchState::Idle);
            }
            if let Some(sig) = full_code_failed {
                let _ = sig.try_set(false);
            }
            return;
        }

        let seq = retry_seq.get();
        let key = (fetch_path.clone(), fetch_commit.clone(), seq);
        if last_fetch_key.with_value(|prev| prev.as_ref() == Some(&key)) {
            return;
        }
        last_fetch_key.set_value(Some(key));
        let mut gen_id = 0u64;
        fetch_gen.update_value(|g| {
            *g = g.wrapping_add(1);
            gen_id = *g;
        });
        fetch_state.set(FullViewFetchState::Loading);
        if let Some(sig) = full_code_failed {
            let _ = sig.try_set(false);
        }

        let cache_key_path = path_for_fetch.clone();
        spawn_local(async move {
            let res = api::fetch_highlighted_lines(&fetch_path, &fetch_commit, None, None).await;
            if !alive.try_get_value().unwrap_or(false) || fetch_gen.try_get_value() != Some(gen_id)
            {
                return;
            }
            match res {
                Ok(resp) => {
                    on_store_full_lines.run(FullLinesLoadedEvent {
                        file_path: cache_key_path,
                        is_old_side: is_deleted,
                        base_commit,
                        target_commit,
                        response: resp,
                    });
                    let _ = fetch_state.try_set(FullViewFetchState::Idle);
                    if let Some(sig) = full_code_failed {
                        let _ = sig.try_set(false);
                    }
                }
                Err(err) => {
                    let _ = fetch_state.try_set(classify_full_view_api_error(&err));
                    if let Some(sig) = full_code_failed {
                        let _ = sig.try_set(true);
                    }
                }
            }
        });
    });

    let filtered_threads = Memo::new(move |_| {
        let status = file_meta.with(|(status, _, _)| *status);
        let (base_commit, target_commit) = commits.get();
        visible_threads.with(|threads| {
            full_view_threads_for_file(threads, status, &base_commit, &target_commit)
        })
    });

    let full_composer_selector = StoredValue::new_local(Selector::new(move || {
        active_composer.with(|c| c.as_ref().map(|c| (c.side, c.range.end)))
    }));
    let full_thread_index = Memo::new(move |_| {
        filtered_threads.with(|ft| Arc::new(ThreadIndex::from_threads(&ft.inline)))
    });
    let full_thread_notifier = StoredValue::new_local(ThreadSlotNotifier::default());
    let prev_thread_index = StoredValue::new_local(full_thread_index.get_untracked());

    on_cleanup(move || {
        let _ = alive.try_set_value(false);
        let _ = full_composer_selector.try_with_value(Selector::clear);
        let _ = full_thread_notifier.try_update_value(ThreadSlotNotifier::clear);
    });

    // Wake only the specific `(side, end_line)` inline thread slots whose threads changed.
    Effect::new(move |_| {
        let next_index = full_thread_index.get();
        let changed = prev_thread_index.with_value(|prev| prev.diff_keys(&next_index));
        prev_thread_index.set_value(next_index);
        if !changed.is_empty() {
            full_thread_notifier.with_value(|n| n.notify_changed(&changed));
        }
    });

    // Widen the progressive line window automatically so unresolved inline comments stay visible.
    Effect::new(move |_| {
        let Some(total_lines) =
            line_source.with(|opt| opt.as_ref().map(FullLineSource::total_lines))
        else {
            return;
        };
        if usize::try_from(total_lines).unwrap_or(usize::MAX) <= LARGE_FILE_WINDOW_THRESHOLD {
            return;
        }
        let target_limit =
            filtered_threads.with(|ft| auto_full_window_floor_for_threads(total_lines, &ft.inline));
        if target_limit > visible_line_limit.get() {
            visible_line_limit.set(target_limit);
            on_window_expanded.run(());
        }
    });

    let path_for_render = path;

    view! {
        {move || {
            let (status, _, conflict_state) = file_meta.get();
            let is_rebase_ignored = rebase_ignored.get();
            let file_snapshot = file.get_untracked();
            let is_deleted = status == FileStatus::Deleted;
            let active_side = if is_deleted {
                CommentSide::Old
            } else {
                CommentSide::New
            };
            let submit_path = comment_submit_path(&file_snapshot, active_side).to_owned();

            let Some(source) = line_source.get() else {
                full_composer_selector.with_value(Selector::clear);
                full_thread_notifier.update_value(ThreadSlotNotifier::clear);
                let whole_threads = filtered_threads.with(|ft| ft.whole_file.clone());
                let body = match fetch_state.get() {
                    FullViewFetchState::Binary => view! {
                        <div class="diff-card__summary">
                            "Binary file (full text view unavailable)."
                        </div>
                    }
                    .into_any(),
                    FullViewFetchState::Error(err_msg) => view! {
                        <div class="diff-load-error">
                            <span>{alloc::format!("Failed to load full file: {err_msg}")}</span>
                            <button
                                type="button"
                                class="btn btn--ghost btn--xs"
                                on:click=move |_| retry_seq.update(|n| *n = n.wrapping_add(1))
                            >
                                "Retry"
                            </button>
                        </div>
                    }
                    .into_any(),
                    FullViewFetchState::Idle | FullViewFetchState::Loading => view! {
                        <div class="diff-card__summary">"Loading full file..."</div>
                    }
                    .into_any(),
                };
                return view! {
                    <>
                        {render_file_threads_section(whole_threads, on_reply, on_toggle_resolve)}
                        {is_deleted.then(|| view! {
                            <div class="full-view-notice">"Deleted file (base revision)"</div>
                        })}
                        {body}
                    </>
                }
                .into_any();
            };

            full_composer_selector.with_value(Selector::clear);
            full_thread_notifier.update_value(ThreadSlotNotifier::clear);
            let total_lines = source.total_lines();
            let total_usize = usize::try_from(total_lines).unwrap_or(usize::MAX);
            let parse_conflicts = !is_commit_msg
                && should_parse_full_view_conflicts(status, conflict_state, is_rebase_ignored);
            let conflict_spans: Arc<Vec<PlainConflictSpan>> = Arc::new(if parse_conflicts {
                source.parse_conflicts()
            } else {
                Vec::new()
            });

            let spans_for_plan = Arc::clone(&conflict_spans);
            let window_plan_memo = Memo::new(move |_| {
                let limit = if total_usize > LARGE_FILE_WINDOW_THRESHOLD {
                    visible_line_limit.get()
                } else {
                    usize::MAX
                };
                compute_full_window_plan_with_conflicts(total_lines, limit, &spans_for_plan)
            });
            let spans_for_segments = Arc::clone(&conflict_spans);
            let segments_memo = Memo::new(move |_| {
                let limit = if total_usize > LARGE_FILE_WINDOW_THRESHOLD {
                    visible_line_limit.get()
                } else {
                    usize::MAX
                };
                build_full_file_segments(total_lines, limit, &spans_for_segments)
            });
            let has_remaining_memo = Memo::new(move |_| {
                window_plan_memo.with(|p| p.remaining_lines > 0)
            });
            let spans_for_unplaced = Arc::clone(&conflict_spans);
            let unplaced_threads = Memo::new(move |_| {
                let shown = u32::try_from(window_plan_memo.with(|p| p.shown_lines))
                    .unwrap_or(u32::MAX)
                    .min(total_lines);
                filtered_threads.with(|ft| {
                    let mut out = ft.whole_file.clone();
                    if ft.inline.is_empty() {
                        return out;
                    }
                    for thread in &ft.inline {
                        let placed = thread.line_range.is_some_and(|lr| {
                            is_full_line_placed(
                                thread.side,
                                lr.end,
                                active_side,
                                shown,
                                &spans_for_unplaced,
                            )
                        });
                        if !placed {
                            out.push(thread.clone());
                        }
                    }
                    out
                })
            });

            let seg_ctx = FullSegmentRenderCtx {
                is_commit_msg,
                active_side,
                composer_selector: full_composer_selector,
                active_composer,
                thread_index: full_thread_index,
                thread_notifier: full_thread_notifier,
                on_create_thread,
                on_reply,
                on_toggle_resolve,
            };
            let path_for_segments = path_for_render.clone();

            view! {
                <>
                    {move || render_file_threads_section(unplaced_threads.get(), on_reply, on_toggle_resolve)}

                    {is_deleted.then(|| view! {
                        <div class="full-view-notice">"Deleted file (base revision)"</div>
                    })}

                    {if total_lines == 0 {
                        let empty_label = if is_commit_msg {
                            "(no description set)"
                        } else {
                            "Empty file (0 lines)."
                        };
                        view! {
                            <div class="diff-card__summary">{empty_label}</div>
                        }
                        .into_any()
                    } else {
                        view! {
                            <For
                                each=move || segments_memo.get()
                                key=|seg| (seg.start_line, seg.end_line)
                                children=move |seg| {
                                    let row_count = usize::try_from(
                                        seg.end_line.saturating_sub(seg.start_line).saturating_add(1),
                                    )
                                    .unwrap_or(1);
                                    let wrapper_class = if seg.start_line == 1 {
                                        "diff-chunk-wrapper"
                                    } else {
                                        "diff-chunk-wrapper diff-chunk-wrapper--continuation"
                                    };
                                    let intrinsic_size = alloc::format!(
                                        "auto {}px",
                                        estimated_segment_intrinsic_height_px(row_count)
                                    );
                                    view! {
                                        <div
                                            class=wrapper_class
                                            style:contain-intrinsic-size=intrinsic_size
                                        >
                                            {render_full_segment_table(
                                                &source,
                                                &conflict_spans,
                                                seg,
                                                &path_for_segments,
                                                &submit_path,
                                                seg_ctx,
                                            )}
                                        </div>
                                    }
                                }
                            />
                        }
                        .into_any()
                    }}

                    {move || has_remaining_memo.get().then(|| view! {
                        <WindowSentinelBar
                            card_ref=card_ref
                            window_plan=window_plan_memo
                            visible_line_limit=visible_line_limit
                            has_pending_scroll=has_pending_scroll
                            is_scroll_restore_active=is_scroll_restore_active
                            on_window_expanded=on_window_expanded
                        />
                    })}
                </>
            }
            .into_any()
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tellit_types::{DiffChunk, DiffLine};

    const BASE_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET_OID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OLDER_OID: &str = "cccccccccccccccccccccccccccccccccccccccc";

    /// Constructs a synthetic unresolved review thread for `full_view` unit tests.
    fn mk_thread(
        id: &str,
        commit_id: &str,
        side: CommentSide,
        line_range: Option<LineRangeSpec>,
    ) -> JjCommentThread {
        JjCommentThread {
            id: String::from(id),
            change_id: String::from("chg-1"),
            commit_id: String::from(commit_id),
            originated_commit_id: None,
            file_path: String::from("src/lib.rs"),
            side,
            line_range,
            resolved: false,
            comments: alloc::vec![String::from("note")],
        }
    }

    /// Constructs a plain `HighlightedLine` with no syntax spans for unit tests.
    fn mk_hl(content: &str) -> HighlightedLine {
        HighlightedLine {
            content: String::from(content),
            syntax_spans: Vec::new(),
        }
    }

    /// Verifies `build_full_file_segments` produces append-only 300-line slices for both small and large files.
    #[test]
    fn builds_append_only_300_line_segments_and_handles_empty_files() {
        assert!(build_full_file_segments(0, 300, &[]).is_empty());

        // Small file (<= 600 lines) shows every line regardless of `visible_line_limit`.
        assert_eq!(
            build_full_file_segments(450, 300, &[]),
            alloc::vec![
                FullFileSegment {
                    start_line: 1,
                    end_line: 300
                },
                FullFileSegment {
                    start_line: 301,
                    end_line: 450
                },
            ]
        );

        // Large file (> 600 lines) gates on `visible_line_limit` and appends new segments without
        // mutating earlier ones.
        let step1 = build_full_file_segments(1000, 300, &[]);
        let step2 = build_full_file_segments(1000, 600, &[]);
        let step3 = build_full_file_segments(1000, usize::MAX, &[]);
        assert_eq!(
            step1,
            alloc::vec![FullFileSegment {
                start_line: 1,
                end_line: 300
            }]
        );
        assert_eq!(&step2[..1], &step1[..]);
        assert_eq!(
            step2[1],
            FullFileSegment {
                start_line: 301,
                end_line: 600
            }
        );
        assert_eq!(
            step3,
            alloc::vec![
                FullFileSegment {
                    start_line: 1,
                    end_line: 300
                },
                FullFileSegment {
                    start_line: 301,
                    end_line: 600
                },
                FullFileSegment {
                    start_line: 601,
                    end_line: 900
                },
                FullFileSegment {
                    start_line: 901,
                    end_line: 1000
                },
            ]
        );
    }

    /// Verifies `full_view_threads_for_file` filters threads strictly to the active revision side.
    #[test]
    fn filters_full_view_threads_for_modified_and_deleted_files() {
        let threads = alloc::vec![
            mk_thread(
                "t-new-line",
                TARGET_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 10, end: 12 }),
            ),
            mk_thread(
                "t-old-line",
                BASE_OID,
                CommentSide::Old,
                Some(LineRangeSpec { start: 4, end: 4 }),
            ),
            mk_thread(
                "t-evolog-line",
                OLDER_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 8, end: 8 }),
            ),
            mk_thread("t-head-file", TARGET_OID, CommentSide::New, None),
            mk_thread("t-base-file", BASE_OID, CommentSide::Old, None),
            mk_thread("t-evolog-file", OLDER_OID, CommentSide::New, None),
        ];

        let modified =
            full_view_threads_for_file(&threads, FileStatus::Modified, BASE_OID, TARGET_OID);
        assert_eq!(
            modified
                .whole_file
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-head-file"]
        );
        assert_eq!(
            modified
                .inline
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-new-line"]
        );

        let deleted =
            full_view_threads_for_file(&threads, FileStatus::Deleted, BASE_OID, TARGET_OID);
        assert_eq!(
            deleted
                .whole_file
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-head-file", "t-base-file"]
        );
        assert_eq!(
            deleted
                .inline
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-old-line"]
        );
    }

    /// Verifies `extract_full_file_snippet` slices inclusive 1-based line spans from cached lines.
    #[test]
    fn extracts_snippets_from_cached_full_lines() {
        let cached = SharedCachedLines::from_full_lines(alloc::vec![
            mk_hl("fn main() {"),
            mk_hl("    let x = 1;"),
            mk_hl("    println!(\"{x}\");"),
            mk_hl("}"),
        ]);
        assert_eq!(
            extract_full_file_snippet(&cached, LineRangeSpec { start: 2, end: 3 }),
            "    let x = 1;\n    println!(\"{x}\");"
        );
        assert_eq!(
            extract_full_file_snippet(&cached, LineRangeSpec { start: 0, end: 2 }),
            ""
        );
        assert_eq!(
            extract_full_file_snippet(&cached, LineRangeSpec { start: 4, end: 2 }),
            ""
        );
    }

    /// Verifies HTTP 400 binary-blob errors classify cleanly into `FullViewFetchState::Binary`.
    #[test]
    fn classifies_binary_api_errors_separately_from_generic_errors() {
        let binary_err = ApiError::HttpStatus {
            status: 400,
            message: String::from("cannot return highlighted lines for binary file"),
        };
        assert_eq!(
            classify_full_view_api_error(&binary_err),
            FullViewFetchState::Binary
        );

        let not_found = ApiError::HttpStatus {
            status: 404,
            message: String::from("file not found"),
        };
        assert!(matches!(
            classify_full_view_api_error(&not_found),
            FullViewFetchState::Error(msg) if msg.contains("file not found")
        ));

        let bad_range = ApiError::HttpStatus {
            status: 400,
            message: String::from("invalid line range"),
        };
        assert!(matches!(
            classify_full_view_api_error(&bad_range),
            FullViewFetchState::Error(_)
        ));
    }

    /// Verifies synthetic Commit Message full-file lines use description first and fall back to diff chunks.
    #[test]
    fn builds_commit_message_lines_from_description_or_chunks() {
        let cm_file = DiffFile {
            path: String::from(COMMIT_MESSAGE_PATH),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 1,
                new_start: 1,
                new_lines: 2,
                header: String::from("@@ -1,1 +1,2 @@"),
                lines: alloc::vec![
                    DiffLine {
                        kind: DiffLineKind::Delete,
                        content: String::from("old title"),
                        old_line_number: Some(1),
                        new_line_number: None,
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        content: String::from("new title"),
                        old_line_number: None,
                        new_line_number: Some(1),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("body line"),
                        old_line_number: Some(2),
                        new_line_number: Some(2),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        };

        let from_desc =
            build_commit_message_lines(&cm_file, Some("feat: add full view\r\n\r\nDetails\n\n"));
        assert_eq!(
            from_desc
                .iter()
                .map(|l| l.content.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["feat: add full view", "", "Details"]
        );

        let empty_desc = build_commit_message_lines(&cm_file, Some("  \t\r\n\n"));
        assert!(empty_desc.is_empty());

        let from_chunks = build_commit_message_lines(&cm_file, None);
        assert_eq!(
            from_chunks
                .iter()
                .map(|l| l.content.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["new title", "body line"]
        );
    }

    /// Verifies `build_commit_message_lines` preserves all lines and 1-based positions from a
    /// long multi-line description even when the interdiff `DiffFile` omits middle lines.
    #[test]
    fn commit_message_lines_preserve_full_description_over_partial_interdiff() {
        let partial_interdiff = DiffFile {
            path: String::from(COMMIT_MESSAGE_PATH),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 4,
                new_start: 1,
                new_lines: 4,
                header: String::from("@@ -1,4 +1,4 @@"),
                lines: alloc::vec![
                    DiffLine {
                        kind: DiffLineKind::Delete,
                        content: String::from("old title"),
                        old_line_number: Some(1),
                        new_line_number: None,
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        content: String::from("new title"),
                        old_line_number: None,
                        new_line_number: Some(1),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::new(),
                        old_line_number: Some(2),
                        new_line_number: Some(2),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("line 3"),
                        old_line_number: Some(3),
                        new_line_number: Some(3),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Context,
                        content: String::from("line 4"),
                        old_line_number: Some(4),
                        new_line_number: Some(4),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        };
        let expected: Vec<String> = core::iter::once(String::from("new title"))
            .chain(core::iter::once(String::new()))
            .chain((3..=12).map(|n| alloc::format!("line {n}")))
            .collect();
        let full_desc = alloc::format!("{}\n", expected.join("\n"));

        let built = build_commit_message_lines(&partial_interdiff, Some(&full_desc));
        let contents: Vec<&str> = built.iter().map(|l| l.content.as_str()).collect();
        assert_eq!(contents.len(), 12);
        assert_eq!(
            contents,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    /// Verifies `auto_full_window_floor_for_threads` widens progressive limits only for deep
    /// unresolved inline threads and clamps to the total line count.
    #[test]
    fn auto_full_window_floor_widens_for_deep_unresolved_threads() {
        let unresolved_deep = mk_thread(
            "t-deep",
            TARGET_OID,
            CommentSide::New,
            Some(LineRangeSpec {
                start: 510,
                end: 520,
            }),
        );
        let mut resolved_very_deep = mk_thread(
            "t-resolved",
            TARGET_OID,
            CommentSide::New,
            Some(LineRangeSpec {
                start: 900,
                end: 950,
            }),
        );
        resolved_very_deep.resolved = true;

        // Small files never exceed the initial window step.
        assert_eq!(
            auto_full_window_floor_for_threads(550, core::slice::from_ref(&unresolved_deep)),
            CHUNK_WINDOW_STEP_LINES
        );

        // Resolved threads alone do not widen the progressive window.
        assert_eq!(
            auto_full_window_floor_for_threads(1000, core::slice::from_ref(&resolved_very_deep)),
            CHUNK_WINDOW_STEP_LINES
        );

        // Deep unresolved thread at line 520 (+100 lookahead = 620 -> aligned to 900) widens past 300.
        assert_eq!(
            auto_full_window_floor_for_threads(
                1200,
                &[unresolved_deep.clone(), resolved_very_deep],
            ),
            CHUNK_WINDOW_STEP_LINES * 3
        );

        // Clamps to total_lines when the aligned step exceeds file length.
        let near_end = mk_thread(
            "t-end",
            TARGET_OID,
            CommentSide::New,
            Some(LineRangeSpec {
                start: 740,
                end: 750,
            }),
        );
        assert_eq!(auto_full_window_floor_for_threads(780, &[near_end]), 780);
    }

    /// Verifies full-view conflict parsing is gated strictly on `conflict_state` and
    /// `rebase_ignored` so unconflicted files with literal markers are never parsed as conflicts.
    #[test]
    fn gates_full_view_conflict_parsing_on_conflict_state_and_rebase_mode() {
        // Unconflicted files and resolved target revisions must never parse literal markers.
        assert!(!should_parse_full_view_conflicts(
            FileStatus::Modified,
            None,
            false
        ));
        assert!(!should_parse_full_view_conflicts(
            FileStatus::Modified,
            Some(FileConflictState::Resolved),
            false
        ));
        assert!(!should_parse_full_view_conflicts(
            FileStatus::Added,
            None,
            false
        ));

        // Unresolved and BothConflicted non-deleted files parse target snapshot conflicts.
        assert!(should_parse_full_view_conflicts(
            FileStatus::Modified,
            Some(FileConflictState::Unresolved),
            false
        ));
        assert!(should_parse_full_view_conflicts(
            FileStatus::Modified,
            Some(FileConflictState::Unresolved),
            true
        ));
        assert!(should_parse_full_view_conflicts(
            FileStatus::Modified,
            Some(FileConflictState::BothConflicted),
            true
        ));

        // Deleted + Resolved parses base snapshot conflicts only when not rebase-isolated.
        assert!(should_parse_full_view_conflicts(
            FileStatus::Deleted,
            Some(FileConflictState::Resolved),
            false
        ));
        assert!(!should_parse_full_view_conflicts(
            FileStatus::Deleted,
            Some(FileConflictState::Resolved),
            true
        ));
        assert!(!should_parse_full_view_conflicts(
            FileStatus::Deleted,
            None,
            false
        ));
    }

    /// Verifies full-file progressive segments snap past `PlainConflictSpan` boundaries while
    /// staying append-only, and `collect_rendered_code_keys` excludes lines inside conflict spans.
    #[test]
    fn snaps_full_file_segments_around_conflicts_and_excludes_conflict_lines_from_code_keys() {
        let mut raw_lines: Vec<HighlightedLine> = (1..=294)
            .map(|n| mk_hl(&alloc::format!("line {n}")))
            .collect();
        // 16-line snapshot conflict spanning 1-based lines 295..=310 (crossing the 300 boundary).
        raw_lines.push(mk_hl("<<<<<<< conflict 1 of 1"));
        raw_lines.push(mk_hl("+++++++ side #1 (new parents)"));
        for n in 0..5 {
            raw_lines.push(mk_hl(&alloc::format!("up {n}")));
        }
        raw_lines.push(mk_hl("------- base"));
        raw_lines.push(mk_hl("base"));
        raw_lines.push(mk_hl("+++++++ side #2 (original revision)"));
        for n in 0..5 {
            raw_lines.push(mk_hl(&alloc::format!("prev {n}")));
        }
        raw_lines.push(mk_hl(">>>>>>> conflict 1 of 1 ends"));
        assert_eq!(raw_lines.len(), 310);
        for n in 311..=1000 {
            raw_lines.push(mk_hl(&alloc::format!("tail {n}")));
        }

        let source = FullLineSource::Cached {
            lines: SharedCachedLines::from_full_lines(raw_lines),
            total_lines: 1000,
        };
        let spans = source.parse_conflicts();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_idx, 294); // 1-based line 295
        assert_eq!(spans[0].end_idx, 310); // 1-based line 310

        // Progressive steps snap past line 310 and remain strictly append-only across steps.
        let step1 = build_full_file_segments(1000, 300, &spans);
        let step2 = build_full_file_segments(1000, 600, &spans);
        let step3 = build_full_file_segments(1000, 900, &spans);
        let step_all = build_full_file_segments(1000, usize::MAX, &spans);

        assert_eq!(
            step1,
            alloc::vec![FullFileSegment {
                start_line: 1,
                end_line: 310
            }]
        );
        assert_eq!(&step2[..1], &step1[..]);
        assert_eq!(
            step2[1],
            FullFileSegment {
                start_line: 311,
                end_line: 600
            }
        );
        assert_eq!(&step3[..2], &step2[..]);
        assert_eq!(
            step3[2],
            FullFileSegment {
                start_line: 601,
                end_line: 900
            }
        );
        assert_eq!(&step_all[..3], &step3[..]);
        assert_eq!(
            step_all[3],
            FullFileSegment {
                start_line: 901,
                end_line: 1000
            }
        );

        // `is_full_line_placed` keeps lines before/after the conflict, excludes 295..=310,
        // and rejects mismatched sides or lines beyond `shown`.
        assert!(is_full_line_placed(
            CommentSide::New,
            294,
            CommentSide::New,
            320,
            &spans
        ));
        assert!(is_full_line_placed(
            CommentSide::New,
            311,
            CommentSide::New,
            320,
            &spans
        ));
        assert!(!is_full_line_placed(
            CommentSide::Old,
            294,
            CommentSide::New,
            320,
            &spans
        ));
        assert!(!is_full_line_placed(
            CommentSide::New,
            321,
            CommentSide::New,
            320,
            &spans
        ));
        for ln in 295..=310 {
            assert!(!is_full_line_placed(
                CommentSide::New,
                ln,
                CommentSide::New,
                320,
                &spans
            ));
        }
    }

    /// Verifies gapped caches ignore conflicts split across an unloaded gap and preserve exact
    /// 1-based/0-based offsets for complete conflicts in later contiguous runs.
    #[test]
    fn parses_conflicts_across_gapped_cached_runs_without_shifting_line_numbers() {
        let mut cached = SharedCachedLines::default();
        // Run 1 (lines 1..=3): incomplete conflict opening before an unloaded gap at lines 4..=9.
        cached.insert_response(
            HighlightedLinesResponse {
                total_lines: 20,
                start_line: 1,
                lines: alloc::vec![
                    mk_hl("header"),
                    mk_hl("<<<<<<< conflict 1 of 2"),
                    mk_hl("+++++++ side #1 (new parents)"),
                ],
            },
            false,
        );
        // Run 2 (lines 10..=18): stray closer for the split conflict followed by a complete conflict on lines 12..=17.
        cached.insert_response(
            HighlightedLinesResponse {
                total_lines: 20,
                start_line: 10,
                lines: alloc::vec![
                    mk_hl(">>>>>>> conflict 1 of 2 ends"),
                    mk_hl("between"),
                    mk_hl("<<<<<<< conflict 2 of 2"),
                    mk_hl("+++++++ side #1 (new parents)"),
                    mk_hl("upstream"),
                    mk_hl("+++++++ side #2 (original revision)"),
                    mk_hl("previous"),
                    mk_hl(">>>>>>> conflict 2 of 2 ends"),
                    mk_hl("footer"),
                ],
            },
            false,
        );

        let ranges = find_cached_full_conflict_ranges(&cached, 20);
        assert_eq!(ranges, alloc::vec![(12, 17)]);

        let source = FullLineSource::Cached {
            lines: cached,
            total_lines: 20,
        };
        let spans = source.parse_conflicts();
        assert_eq!(spans.len(), 1);
        assert_eq!(spans[0].start_idx, 11); // 1-based line 12
        assert_eq!(spans[0].end_idx, 17); // 1-based line 17
        assert_eq!(spans[0].block.line_start, 11);
        assert_eq!(spans[0].block.line_end, 17);
        assert_eq!(spans[0].block.conflict_index, 2);
        assert_eq!(spans[0].block.conflict_total, 2);
    }
}
