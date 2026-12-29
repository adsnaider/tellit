//! Keyboard cursor navigation engine and DOM scroll utilities for diff review.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::borrow::Borrow;
use std::collections::HashSet;

use tellit_types::{CommentSide, ConflictBlock, DiffChunk, DiffFile, DiffLineKind, FileStatus};
use wasm_bindgen::JsCast;
use web_sys::{HtmlElement, KeyboardEvent, ScrollIntoViewOptions, ScrollLogicalPosition};

use crate::state::{self, DiffViewMode};

/// Focused row coordinates inside the active diff file list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorPosition {
    /// Index into `JjDiffResponse::files`.
    pub file_index: usize,
    /// Index into `DiffFile::chunks`.
    pub chunk_index: usize,
    /// Index into `DiffChunk::lines`.
    pub line_index: usize,
    /// Active diff pane side (`Old` on left split pane, `New` on right or unified).
    pub side: CommentSide,
}

/// Focused 1-based source line inside a file card when navigating in `ContentViewMode::Full`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FullLineCursor {
    /// Index into the ordered diff file list.
    pub file_index: usize,
    /// 1-based line number within the rendered revision (`1..=total_lines`).
    pub line_number: u32,
}

/// Relative traversal direction for keyboard shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationDirection {
    /// Move forward (`j`, `n`, `]`, `Shift+N`).
    Next,
    /// Move backward (`k`, `p`, `[`, `Shift+P`).
    Prev,
}

/// Filters what kind of diff target a keyboard jump lands on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavigationTarget {
    /// Every visible diff line (on the active side in split mode).
    Line,
    /// First non-context line of each contiguous change run.
    Chunk,
    /// First line (or card header) of each file.
    File,
}

/// Returns `true` when `ev` comes from a form control or holds `Ctrl`/`Meta`/`Alt` modifiers.
#[must_use]
pub fn should_ignore_shortcut(ev: &KeyboardEvent) -> bool {
    if ev.ctrl_key() || ev.meta_key() || ev.alt_key() || ev.is_composing() {
        return true;
    }
    let Some(target) = ev.target() else {
        return false;
    };
    let Some(el) = target.dyn_ref::<web_sys::Element>() else {
        return false;
    };
    let tag = el.tag_name();
    if tag.eq_ignore_ascii_case("INPUT")
        || tag.eq_ignore_ascii_case("TEXTAREA")
        || tag.eq_ignore_ascii_case("SELECT")
    {
        return true;
    }
    el.dyn_ref::<HtmlElement>()
        .is_some_and(|html| html.is_content_editable())
}

/// Scrolls `element_id` into view smoothly inside the diff pane without jumping if already centered.
///
/// Returns `true` when the element was found in the document and scrolled.
pub fn scroll_to_element_id(element_id: &str, block: ScrollLogicalPosition) -> bool {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return false;
    };
    let Some(el) = doc.get_element_by_id(element_id) else {
        return false;
    };
    let opts = ScrollIntoViewOptions::new();
    opts.set_block(block);
    el.scroll_into_view_with_scroll_into_view_options(&opts);
    true
}

fn conflict_at_line(chunk: &DiffChunk, line_index: usize) -> Option<(usize, &ConflictBlock)> {
    if chunk.conflicts.is_empty() {
        return None;
    }
    let idx = chunk
        .conflicts
        .partition_point(|b| b.line_end <= line_index);
    let block = chunk.conflicts.get(idx)?;
    (line_index >= block.line_start).then_some((idx, block))
}

fn is_resolved_conflict_line(block: &ConflictBlock, line_index: usize) -> bool {
    block
        .resolved
        .as_ref()
        .is_some_and(|lines| lines.iter().any(|l| l.orig_line_idx == line_index))
}

fn is_conflict_primary_stop(block: &ConflictBlock, line_index: usize) -> bool {
    match block.resolved.as_deref() {
        Some([first, ..]) => line_index == first.orig_line_idx,
        Some([]) | None => line_index == block.line_start,
    }
}

/// Returns `true` when `pos` points to a real, commentable diff line (rather than a synthetic
/// conflict marker row inside an unresolved or shadowed conflict span).
#[must_use]
pub fn is_cursor_commentable<F: Borrow<DiffFile>>(pos: CursorPosition, files: &[F]) -> bool {
    let Some(chunk) = files
        .get(pos.file_index)
        .and_then(|f| f.borrow().chunks.get(pos.chunk_index))
    else {
        return false;
    };
    if let Some((_, block)) = conflict_at_line(chunk, pos.line_index) {
        return pos.side == CommentSide::New && is_resolved_conflict_line(block, pos.line_index);
    }
    chunk.lines.get(pos.line_index).is_some()
}

/// Adjusts `pos.side` when a split-pane row only has content on the opposite side.
#[must_use]
pub fn normalize_cursor_side<F: Borrow<DiffFile>>(
    mut pos: CursorPosition,
    files: &[F],
) -> CursorPosition {
    if let Some(chunk) = files
        .get(pos.file_index)
        .and_then(|f| f.borrow().chunks.get(pos.chunk_index))
    {
        if let Some((_, block)) = conflict_at_line(chunk, pos.line_index) {
            if is_resolved_conflict_line(block, pos.line_index) {
                pos.side = CommentSide::New;
            }
            return pos;
        }
        if let Some(line) = chunk.lines.get(pos.line_index) {
            match line.kind {
                DiffLineKind::Add => pos.side = CommentSide::New,
                DiffLineKind::Delete => pos.side = CommentSide::Old,
                DiffLineKind::Context => {}
            }
        }
    }
    pos
}

fn has_content_on_side<F: Borrow<DiffFile>>(pos: CursorPosition, files: &[F]) -> bool {
    let Some(chunk) = files
        .get(pos.file_index)
        .and_then(|f| f.borrow().chunks.get(pos.chunk_index))
    else {
        return false;
    };
    if let Some((_, block)) = conflict_at_line(chunk, pos.line_index) {
        return pos.side == CommentSide::New && is_resolved_conflict_line(block, pos.line_index);
    }
    let Some(line) = chunk.lines.get(pos.line_index) else {
        return false;
    };
    match pos.side {
        CommentSide::Old => line.old_line_number.is_some(),
        CommentSide::New => line.new_line_number.is_some(),
    }
}

fn is_unhydrated_navigable_file(file: &DiffFile) -> bool {
    !file.chunks_loaded
        && (file.additions > 0 || file.deletions > 0)
        && !state::is_image_file(&file.path)
}

fn is_file_skipped(
    file: &DiffFile,
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> bool {
    let has_navigable_lines = !file.chunks.is_empty() || is_unhydrated_navigable_file(file);
    !has_navigable_lines
        || reviewed_files.contains(&file.path)
        || collapsed_files.contains(&file.path)
}

fn next_unskipped_file_from<F: Borrow<DiffFile>>(
    mut file_idx: usize,
    dir: NavigationDirection,
    files: &[F],
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> Option<usize> {
    let total = files.len();
    for _ in 0..total {
        if !is_file_skipped(files[file_idx].borrow(), reviewed_files, collapsed_files) {
            return Some(file_idx);
        }
        file_idx = match dir {
            NavigationDirection::Next => (file_idx + 1) % total,
            NavigationDirection::Prev => (file_idx + total - 1) % total,
        };
    }
    None
}

fn last_line_in_file(file: &DiffFile) -> Option<(usize, usize)> {
    if is_unhydrated_navigable_file(file) {
        return Some((0, 0));
    }
    for (ci, chunk) in file.chunks.iter().enumerate().rev() {
        if !chunk.lines.is_empty() {
            return Some((ci, chunk.lines.len() - 1));
        }
    }
    None
}

fn first_line_in_file(file: &DiffFile) -> Option<(usize, usize)> {
    if is_unhydrated_navigable_file(file) {
        return Some((0, 0));
    }
    for (ci, chunk) in file.chunks.iter().enumerate() {
        if !chunk.lines.is_empty() {
            return Some((ci, 0));
        }
    }
    None
}

/// Steps one line forward or backward while skipping reviewed and collapsed files in `O(1)` per file.
fn advance_cursor<F: Borrow<DiffFile>>(
    pos: CursorPosition,
    dir: NavigationDirection,
    files: &[F],
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> Option<CursorPosition> {
    let total_files = files.len();
    if total_files == 0 {
        return None;
    }

    let cur_file_idx = pos.file_index.min(total_files - 1);
    let cur_file = files[cur_file_idx].borrow();

    // If the cursor sits on a skipped file, jump directly to the next open file without
    // scanning any lines inside skipped files.
    if is_file_skipped(cur_file, reviewed_files, collapsed_files) {
        let start_search = match dir {
            NavigationDirection::Next => (cur_file_idx + 1) % total_files,
            NavigationDirection::Prev => (cur_file_idx + total_files - 1) % total_files,
        };
        let next_file_idx =
            next_unskipped_file_from(start_search, dir, files, reviewed_files, collapsed_files)?;
        let target_file = files[next_file_idx].borrow();
        let (ci, li) = match dir {
            NavigationDirection::Next => first_line_in_file(target_file)?,
            NavigationDirection::Prev => last_line_in_file(target_file)?,
        };
        return Some(CursorPosition {
            file_index: next_file_idx,
            chunk_index: ci,
            line_index: li,
            side: pos.side,
        });
    }

    match dir {
        NavigationDirection::Next => {
            if let Some(chunk) = cur_file.chunks.get(pos.chunk_index)
                && pos.line_index + 1 < chunk.lines.len()
            {
                return Some(CursorPosition {
                    file_index: cur_file_idx,
                    chunk_index: pos.chunk_index,
                    line_index: pos.line_index + 1,
                    side: pos.side,
                });
            }
            for ci in (pos.chunk_index + 1)..cur_file.chunks.len() {
                if !cur_file.chunks[ci].lines.is_empty() {
                    return Some(CursorPosition {
                        file_index: cur_file_idx,
                        chunk_index: ci,
                        line_index: 0,
                        side: pos.side,
                    });
                }
            }
            let next_file_idx = next_unskipped_file_from(
                (cur_file_idx + 1) % total_files,
                NavigationDirection::Next,
                files,
                reviewed_files,
                collapsed_files,
            )?;
            let (ci, li) = first_line_in_file(files[next_file_idx].borrow())?;
            Some(CursorPosition {
                file_index: next_file_idx,
                chunk_index: ci,
                line_index: li,
                side: pos.side,
            })
        }
        NavigationDirection::Prev => {
            if pos.line_index > 0
                && cur_file
                    .chunks
                    .get(pos.chunk_index)
                    .is_some_and(|c| pos.line_index - 1 < c.lines.len())
            {
                return Some(CursorPosition {
                    file_index: cur_file_idx,
                    chunk_index: pos.chunk_index,
                    line_index: pos.line_index - 1,
                    side: pos.side,
                });
            }
            for ci in (0..pos.chunk_index.min(cur_file.chunks.len())).rev() {
                if !cur_file.chunks[ci].lines.is_empty() {
                    return Some(CursorPosition {
                        file_index: cur_file_idx,
                        chunk_index: ci,
                        line_index: cur_file.chunks[ci].lines.len() - 1,
                        side: pos.side,
                    });
                }
            }
            let prev_file_idx = next_unskipped_file_from(
                (cur_file_idx + total_files - 1) % total_files,
                NavigationDirection::Prev,
                files,
                reviewed_files,
                collapsed_files,
            )?;
            let (ci, li) = last_line_in_file(files[prev_file_idx].borrow())?;
            Some(CursorPosition {
                file_index: prev_file_idx,
                chunk_index: ci,
                line_index: li,
                side: pos.side,
            })
        }
    }
}

fn matches_target<F: Borrow<DiffFile>>(
    pos: CursorPosition,
    target: NavigationTarget,
    files: &[F],
    mode: DiffViewMode,
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> bool {
    let Some(file) = files.get(pos.file_index).map(Borrow::borrow) else {
        return false;
    };
    match target {
        NavigationTarget::File => pos.chunk_index == 0 && pos.line_index == 0,
        NavigationTarget::Line => {
            if is_file_skipped(file, reviewed_files, collapsed_files) {
                return false;
            }
            if is_unhydrated_navigable_file(file) {
                return pos.chunk_index == 0 && pos.line_index == 0;
            }
            let Some(chunk) = file.chunks.get(pos.chunk_index) else {
                return false;
            };
            if let Some((_, block)) = conflict_at_line(chunk, pos.line_index) {
                return match block.resolved.as_deref() {
                    Some(resolved) if !resolved.is_empty() => {
                        is_resolved_conflict_line(block, pos.line_index)
                            && (mode == DiffViewMode::Unified || pos.side == CommentSide::New)
                    }
                    _ => pos.line_index == block.line_start,
                };
            }
            mode == DiffViewMode::Unified || has_content_on_side(pos, files)
        }
        NavigationTarget::Chunk => {
            if is_file_skipped(file, reviewed_files, collapsed_files) {
                return false;
            }
            if is_unhydrated_navigable_file(file) {
                return pos.chunk_index == 0 && pos.line_index == 0;
            }
            let Some(chunk) = file.chunks.get(pos.chunk_index) else {
                return false;
            };
            if let Some((_, block)) = conflict_at_line(chunk, pos.line_index) {
                return is_conflict_primary_stop(block, pos.line_index);
            }
            let Some(line) = chunk.lines.get(pos.line_index) else {
                return false;
            };
            if line.kind == DiffLineKind::Context {
                return false;
            }
            pos.line_index == 0
                || conflict_at_line(chunk, pos.line_index - 1).is_some()
                || chunk
                    .lines
                    .get(pos.line_index - 1)
                    .is_none_or(|prev| prev.kind == DiffLineKind::Context)
        }
    }
}

/// Computes the next [`CursorPosition`] matching `target` in `dir`, skipping collapsed and
/// reviewed files in `O(1)` per file and wrapping around cleanly.
#[must_use]
pub fn find_next_position<F: Borrow<DiffFile>>(
    start: Option<CursorPosition>,
    dir: NavigationDirection,
    target: NavigationTarget,
    files: &[F],
    mode: DiffViewMode,
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> Option<CursorPosition> {
    if files.is_empty() {
        return None;
    }

    if target == NavigationTarget::File {
        let cur_file = start.map_or_else(
            || match dir {
                NavigationDirection::Next => files.len() - 1,
                NavigationDirection::Prev => 0,
            },
            |s| s.file_index.min(files.len() - 1),
        );
        let next_file = match dir {
            NavigationDirection::Next => (cur_file + 1) % files.len(),
            NavigationDirection::Prev => (cur_file + files.len() - 1) % files.len(),
        };
        let default_side = if mode == DiffViewMode::Split {
            CommentSide::Old
        } else {
            CommentSide::New
        };
        return Some(normalize_cursor_side(
            CursorPosition {
                file_index: next_file,
                chunk_index: 0,
                line_index: 0,
                side: default_side,
            },
            files,
        ));
    }

    let origin = match start {
        Some(pos) => pos,
        None => {
            let start_idx = match dir {
                NavigationDirection::Next => 0,
                NavigationDirection::Prev => 0,
            };
            let first_open =
                next_unskipped_file_from(start_idx, dir, files, reviewed_files, collapsed_files)?;
            let first_file = files[first_open].borrow();
            let (ci, li) = match dir {
                NavigationDirection::Next => first_line_in_file(first_file)?,
                NavigationDirection::Prev => {
                    if first_open == 0 {
                        first_line_in_file(first_file)?
                    } else {
                        last_line_in_file(first_file)?
                    }
                }
            };
            let candidate = CursorPosition {
                file_index: first_open,
                chunk_index: ci,
                line_index: li,
                side: CommentSide::New,
            };
            if matches_target(
                candidate,
                target,
                files,
                mode,
                reviewed_files,
                collapsed_files,
            ) {
                return Some(normalize_cursor_side(candidate, files));
            }
            candidate
        }
    };

    let mut current = origin;
    let budget = open_line_budget(files, reviewed_files, collapsed_files);
    for _ in 0..budget {
        let next = advance_cursor(current, dir, files, reviewed_files, collapsed_files)?;
        if next.file_index == origin.file_index
            && next.chunk_index == origin.chunk_index
            && next.line_index == origin.line_index
            && start.is_some()
        {
            break;
        }
        current = next;
        if matches_target(
            current,
            target,
            files,
            mode,
            reviewed_files,
            collapsed_files,
        ) {
            return Some(normalize_cursor_side(current, files));
        }
    }

    None
}

fn open_line_budget<F: Borrow<DiffFile>>(
    files: &[F],
    reviewed_files: &HashSet<String>,
    collapsed_files: &HashSet<String>,
) -> usize {
    files
        .iter()
        .map(Borrow::borrow)
        .filter(|f| !is_file_skipped(f, reviewed_files, collapsed_files))
        .map(|f| {
            if is_unhydrated_navigable_file(f) {
                1
            } else {
                f.chunks.iter().map(|c| c.lines.len()).sum::<usize>()
            }
        })
        .sum::<usize>()
        .saturating_add(1)
}

/// Returns the adjacent file index in `0..total` without wrapping (for single-file stepping).
#[must_use]
pub fn adjacent_file_index(
    current: usize,
    total: usize,
    dir: NavigationDirection,
) -> Option<usize> {
    if total == 0 || current >= total {
        return None;
    }
    match dir {
        NavigationDirection::Next => (current + 1 < total).then_some(current + 1),
        NavigationDirection::Prev => current.checked_sub(1),
    }
}

/// Returns the first unviewed file index strictly following `after_index`, wrapping around.
#[must_use]
pub fn next_unviewed_file_index<F: Borrow<DiffFile>>(
    after_index: usize,
    files: &[F],
    reviewed_files: &HashSet<String>,
) -> Option<usize> {
    let total = files.len();
    for offset in 1..total {
        let idx = (after_index + offset) % total;
        if !reviewed_files.contains(&files[idx].borrow().path) {
            return Some(idx);
        }
    }
    None
}

/// Switches `cursor` between `Old` (left) and `New` (right) in split view across paired lines.
#[must_use]
pub fn switch_split_side<F: Borrow<DiffFile>>(
    cursor: CursorPosition,
    side: CommentSide,
    files: &[F],
) -> CursorPosition {
    let Some(chunk) = files
        .get(cursor.file_index)
        .and_then(|f| f.borrow().chunks.get(cursor.chunk_index))
    else {
        return cursor;
    };
    let lines = chunk.lines.as_slice();
    let Some(cur_line) = lines.get(cursor.line_index) else {
        return cursor;
    };

    if side == CommentSide::Old
        && cur_line.kind == DiffLineKind::Add
        && let Some(prev_idx) = cursor.line_index.checked_sub(1)
        && conflict_at_line(chunk, prev_idx).is_none()
        && lines
            .get(prev_idx)
            .is_some_and(|l| l.kind == DiffLineKind::Delete)
    {
        return CursorPosition {
            line_index: prev_idx,
            side,
            ..cursor
        };
    }

    if side == CommentSide::New
        && cur_line.kind == DiffLineKind::Delete
        && conflict_at_line(chunk, cursor.line_index + 1).is_none()
        && lines
            .get(cursor.line_index + 1)
            .is_some_and(|l| l.kind == DiffLineKind::Add)
    {
        return CursorPosition {
            line_index: cursor.line_index + 1,
            side,
            ..cursor
        };
    }

    let candidate = CursorPosition { side, ..cursor };
    if has_content_on_side(candidate, files) {
        return candidate;
    }

    for i in (cursor.line_index + 1)..lines.len() {
        let probe = CursorPosition {
            line_index: i,
            side,
            ..cursor
        };
        if has_content_on_side(probe, files) {
            return probe;
        }
    }
    for i in (0..cursor.line_index).rev() {
        let probe = CursorPosition {
            line_index: i,
            side,
            ..cursor
        };
        if has_content_on_side(probe, files) {
            return probe;
        }
    }

    cursor
}

/// Computes the DOM element ID to scroll to for a given [`CursorPosition`].
#[must_use]
pub fn cursor_scroll_id<F: Borrow<DiffFile>>(
    pos: CursorPosition,
    files: &[F],
    mode: DiffViewMode,
) -> Option<String> {
    let file = files.get(pos.file_index)?.borrow();
    let chunk = file.chunks.get(pos.chunk_index)?;
    if let Some((conflict_idx, block)) = conflict_at_line(chunk, pos.line_index) {
        if is_resolved_conflict_line(block, pos.line_index) {
            return Some(state::diff_line_element_id(
                &file.path,
                pos.chunk_index,
                pos.line_index,
                CommentSide::New,
            ));
        }
        return Some(state::conflict_block_element_id(
            &file.path,
            pos.chunk_index,
            conflict_idx,
        ));
    }
    let line = chunk.lines.get(pos.line_index)?;
    let side = if mode == DiffViewMode::Unified {
        if line.kind == DiffLineKind::Delete {
            CommentSide::Old
        } else {
            CommentSide::New
        }
    } else {
        pos.side
    };
    Some(state::diff_line_element_id(
        &file.path,
        pos.chunk_index,
        pos.line_index,
        side,
    ))
}

fn full_conflict_span_containing(line: u32, conflict_ranges: &[(u32, u32)]) -> Option<(u32, u32)> {
    if line == 0 || conflict_ranges.is_empty() {
        return None;
    }
    let idx = conflict_ranges.partition_point(|&(_, end)| end < line);
    let &(start, end) = conflict_ranges.get(idx)?;
    (line >= start && line <= end).then_some((start, end))
}

/// Returns `true` when 1-based `line_number` lies inside any parsed full-file conflict span.
#[must_use]
pub fn is_full_line_in_conflict(line_number: u32, conflict_ranges: &[(u32, u32)]) -> bool {
    full_conflict_span_containing(line_number, conflict_ranges).is_some()
}

/// Steps to the next or previous diff hunk start line inside `file` when viewing in `Full` mode.
///
/// Uses `chunk.old_start` for [`FileStatus::Deleted`] files and `chunk.new_start` otherwise
/// (clamping pure-deletion `0` anchors to `1`), snapping any hunk anchor inside a conflict span to
/// that conflict's starting line and advancing past the current conflict span so navigation never
/// stalls on a conflict card.
#[must_use]
pub fn step_full_mode_hunk_line(
    file: &DiffFile,
    current_line: Option<u32>,
    dir: NavigationDirection,
    conflict_ranges: &[(u32, u32)],
) -> Option<u32> {
    if file.chunks.is_empty() {
        return None;
    }
    let is_deleted = file.status == FileStatus::Deleted;
    let mut starts: Vec<u32> = file
        .chunks
        .iter()
        .map(|chunk| {
            let raw = if is_deleted {
                chunk.old_start
            } else {
                chunk.new_start
            }
            .max(1);
            full_conflict_span_containing(raw, conflict_ranges)
                .map_or(raw, |(span_start, _)| span_start)
        })
        .collect();
    starts.sort_unstable();
    starts.dedup();
    if starts.is_empty() {
        return None;
    }

    let effective_cur = current_line.map(|cur| {
        full_conflict_span_containing(cur, conflict_ranges)
            .map_or(cur, |(span_start, _)| span_start)
    });

    match (dir, effective_cur) {
        (NavigationDirection::Next, None) => starts.first().copied(),
        (NavigationDirection::Prev, None) => starts.last().copied(),
        (NavigationDirection::Next, Some(cur)) => starts
            .iter()
            .copied()
            .find(|&line| line > cur)
            .or_else(|| starts.first().copied()),
        (NavigationDirection::Prev, Some(cur)) => starts
            .iter()
            .rev()
            .copied()
            .find(|&line| line < cur)
            .or_else(|| starts.last().copied()),
    }
}

/// Steps line-by-line within `1..=total_lines` when navigating a full-file code view with `j`/`k`,
/// treating each conflict span in `conflict_ranges` as a single atomic stop at its `start_line`.
#[must_use]
pub fn step_full_mode_line(
    total_lines: u32,
    current_line: Option<u32>,
    dir: NavigationDirection,
    conflict_ranges: &[(u32, u32)],
) -> Option<u32> {
    if total_lines == 0 {
        return None;
    }
    let snap_to_stop = |line: u32| -> u32 {
        let clamped = line.clamp(1, total_lines);
        full_conflict_span_containing(clamped, conflict_ranges)
            .map_or(clamped, |(span_start, _)| span_start.max(1))
    };

    match (dir, current_line) {
        (NavigationDirection::Next, None) => Some(snap_to_stop(1)),
        (NavigationDirection::Prev, None) => Some(snap_to_stop(total_lines)),
        (NavigationDirection::Next, Some(cur)) => {
            if let Some((span_start, span_end)) =
                full_conflict_span_containing(cur, conflict_ranges)
            {
                if span_end >= total_lines {
                    Some(span_start.max(1))
                } else {
                    Some(snap_to_stop(span_end.saturating_add(1)))
                }
            } else if cur >= total_lines {
                Some(snap_to_stop(total_lines))
            } else {
                Some(snap_to_stop(cur.saturating_add(1)))
            }
        }
        (NavigationDirection::Prev, Some(cur)) => {
            if let Some((span_start, _)) = full_conflict_span_containing(cur, conflict_ranges) {
                if cur > span_start {
                    Some(span_start.max(1))
                } else if span_start <= 1 {
                    Some(1)
                } else {
                    Some(snap_to_stop(span_start.saturating_sub(1)))
                }
            } else if cur <= 1 {
                Some(snap_to_stop(1))
            } else {
                Some(snap_to_stop(cur.saturating_sub(1)))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tellit_types::{DiffChunk, DiffLine, FileStatus};

    fn mk_line(kind: DiffLineKind, old_n: Option<u32>, new_n: Option<u32>) -> DiffLine {
        DiffLine {
            kind,
            content: String::from("line"),
            old_line_number: old_n,
            new_line_number: new_n,
            syntax_spans: Vec::new(),
            word_diff: Vec::new(),
        }
    }

    fn mk_file(path: &str, lines: alloc::vec::Vec<DiffLine>) -> DiffFile {
        let len = u32::try_from(lines.len()).unwrap_or(u32::MAX);
        DiffFile {
            path: String::from(path),
            old_path: None,
            status: FileStatus::Modified,
            additions: len,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: len,
                new_start: 1,
                new_lines: len,
                header: String::from("@@ -1,1 +1,1 @@"),
                lines,
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        }
    }

    #[test]
    fn navigates_lines_chunks_and_skips_reviewed_files() {
        let files = alloc::vec![
            DiffFile {
                path: String::from("a.rs"),
                old_path: None,
                status: FileStatus::Modified,
                additions: 1,
                deletions: 1,
                is_generated: false,
                chunks: alloc::vec![DiffChunk {
                    old_start: 1,
                    old_lines: 2,
                    new_start: 1,
                    new_lines: 2,
                    header: String::from("@@ -1,2 +1,2 @@"),
                    lines: alloc::vec![
                        mk_line(DiffLineKind::Context, Some(1), Some(1)),
                        mk_line(DiffLineKind::Delete, Some(2), None),
                        mk_line(DiffLineKind::Add, None, Some(2)),
                    ],
                    conflicts: Vec::new(),
                }],
                chunks_loaded: true,
                conflict_state: None,
            },
            DiffFile {
                path: String::from("b.rs"),
                old_path: None,
                status: FileStatus::Added,
                additions: 1,
                deletions: 0,
                is_generated: false,
                chunks: alloc::vec![DiffChunk {
                    old_start: 0,
                    old_lines: 0,
                    new_start: 1,
                    new_lines: 1,
                    header: String::from("@@ -0,0 +1,1 @@"),
                    lines: alloc::vec![mk_line(DiffLineKind::Add, None, Some(1))],
                    conflicts: Vec::new(),
                }],
                chunks_loaded: true,
                conflict_state: None,
            },
        ];

        let mut reviewed = HashSet::new();
        let collapsed = HashSet::new();
        let first = find_next_position(
            None,
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(first.file_index, 0);
        assert_eq!(first.line_index, 0);

        let chunk = find_next_position(
            Some(first),
            NavigationDirection::Next,
            NavigationTarget::Chunk,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(chunk.line_index, 1);
        assert_eq!(chunk.side, CommentSide::Old);

        // Switching from Delete (line_index 1) to New hops directly to paired Add (line_index 2).
        let switched = switch_split_side(chunk, CommentSide::New, &files);
        assert_eq!(switched.line_index, 2);
        assert_eq!(switched.side, CommentSide::New);

        // Reviewed file "b.rs" is skipped when advancing lines.
        reviewed.insert(String::from("b.rs"));
        let wrapped = find_next_position(
            Some(switched),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(wrapped.file_index, 0);
        assert_eq!(wrapped.line_index, 0);
    }

    #[test]
    fn skips_collapsed_files_in_both_directions_and_returns_none_when_all_collapsed() {
        let huge_lines: alloc::vec::Vec<DiffLine> = (1..=500)
            .map(|n| mk_line(DiffLineKind::Add, None, Some(n)))
            .collect();
        let files = alloc::vec![
            mk_file(
                "a.rs",
                alloc::vec![mk_line(DiffLineKind::Add, None, Some(1))]
            ),
            mk_file("big_collapsed.rs", huge_lines),
            mk_file(
                "c.rs",
                alloc::vec![mk_line(DiffLineKind::Add, None, Some(1))]
            ),
        ];

        let reviewed = HashSet::new();
        let mut collapsed = HashSet::new();
        collapsed.insert(String::from("big_collapsed.rs"));

        let at_a = CursorPosition {
            file_index: 0,
            chunk_index: 0,
            line_index: 0,
            side: CommentSide::New,
        };
        let next = find_next_position(
            Some(at_a),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(next.file_index, 2);

        let prev = find_next_position(
            Some(next),
            NavigationDirection::Prev,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(prev.file_index, 0);

        // Collapsing every file returns None immediately.
        collapsed.insert(String::from("a.rs"));
        collapsed.insert(String::from("c.rs"));
        assert_eq!(
            find_next_position(
                None,
                NavigationDirection::Next,
                NavigationTarget::Line,
                &files,
                DiffViewMode::Unified,
                &reviewed,
                &collapsed,
            ),
            None
        );
    }

    #[test]
    fn advances_onto_uncollapsed_unhydrated_text_files_instead_of_wrapping() {
        let mk_summary = |path: &str, additions: u32, deletions: u32| DiffFile {
            path: String::from(path),
            old_path: None,
            status: FileStatus::Modified,
            additions,
            deletions,
            is_generated: false,
            chunks: Vec::new(),
            chunks_loaded: false,
            conflict_state: None,
        };

        let files = alloc::vec![
            mk_file(
                "Commit Message",
                alloc::vec![mk_line(DiffLineKind::Add, None, Some(1))],
            ),
            mk_summary("logo.png", 1, 0),
            mk_summary("src/lazy_collapsed.rs", 10, 2),
            mk_summary("src/lazy_open.rs", 5, 0),
        ];

        let reviewed = HashSet::new();
        let mut collapsed = HashSet::new();
        collapsed.insert(String::from("src/lazy_collapsed.rs"));

        let at_commit_msg = CursorPosition {
            file_index: 0,
            chunk_index: 0,
            line_index: 0,
            side: CommentSide::New,
        };

        // `j` (Line) skips image + collapsed summary and lands on virtual (0, 0) of `src/lazy_open.rs`.
        let next_line = find_next_position(
            Some(at_commit_msg),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Split,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(next_line.file_index, 3);
        assert_eq!(next_line.chunk_index, 0);
        assert_eq!(next_line.line_index, 0);

        // `n` (Chunk) also lands on `src/lazy_open.rs` instead of wrapping to file 0.
        let next_chunk = find_next_position(
            Some(at_commit_msg),
            NavigationDirection::Next,
            NavigationTarget::Chunk,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(next_chunk.file_index, 3);
        assert_eq!(next_chunk.chunk_index, 0);
        assert_eq!(next_chunk.line_index, 0);

        // Pressing `j` again from the unhydrated file wraps cleanly back to file 0.
        let wrapped = find_next_position(
            Some(next_line),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Split,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(wrapped.file_index, 0);
    }

    #[test]
    fn adjacent_file_index_and_next_unviewed_cover_single_file_transitions() {
        assert_eq!(adjacent_file_index(0, 0, NavigationDirection::Next), None);
        assert_eq!(adjacent_file_index(0, 3, NavigationDirection::Prev), None);
        assert_eq!(
            adjacent_file_index(0, 3, NavigationDirection::Next),
            Some(1)
        );
        assert_eq!(
            adjacent_file_index(2, 3, NavigationDirection::Prev),
            Some(1)
        );
        assert_eq!(adjacent_file_index(2, 3, NavigationDirection::Next), None);

        let files = alloc::vec![
            mk_file("Commit Message", Vec::new()),
            mk_file("src/a.rs", Vec::new()),
            mk_file("src/b.rs", Vec::new()),
        ];
        let mut reviewed = HashSet::new();
        reviewed.insert(String::from("Commit Message"));
        assert_eq!(next_unviewed_file_index(0, &files, &reviewed), Some(1));
        reviewed.insert(String::from("src/a.rs"));
        assert_eq!(next_unviewed_file_index(1, &files, &reviewed), Some(2));
        reviewed.insert(String::from("src/b.rs"));
        // All viewed -> returns None so Shift+V returns cleanly to Change Overview.
        assert_eq!(next_unviewed_file_index(2, &files, &reviewed), None);
    }

    /// Verifies `step_full_mode_hunk_line` steps across hunk starts on modified and deleted files
    /// and wraps cleanly at file boundaries.
    #[test]
    fn step_full_mode_hunk_line_navigates_modified_and_deleted_hunks() {
        let modified = DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 3,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![
                DiffChunk {
                    old_start: 10,
                    old_lines: 2,
                    new_start: 12,
                    new_lines: 3,
                    header: String::from("@@ -10,2 +12,3 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 80,
                    old_lines: 1,
                    new_start: 85,
                    new_lines: 2,
                    header: String::from("@@ -80,1 +85,2 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 200,
                    old_lines: 2,
                    new_start: 210,
                    new_lines: 3,
                    header: String::from("@@ -200,2 +210,3 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
            ],
            chunks_loaded: true,
            conflict_state: None,
        };

        // Initial next/prev land on first and last hunk starts respectively.
        assert_eq!(
            step_full_mode_hunk_line(&modified, None, NavigationDirection::Next, &[]),
            Some(12)
        );
        assert_eq!(
            step_full_mode_hunk_line(&modified, None, NavigationDirection::Prev, &[]),
            Some(210)
        );
        // Forward stepping advances and wraps back to 12.
        assert_eq!(
            step_full_mode_hunk_line(&modified, Some(12), NavigationDirection::Next, &[]),
            Some(85)
        );
        assert_eq!(
            step_full_mode_hunk_line(&modified, Some(90), NavigationDirection::Next, &[]),
            Some(210)
        );
        assert_eq!(
            step_full_mode_hunk_line(&modified, Some(210), NavigationDirection::Next, &[]),
            Some(12)
        );
        // Backward stepping retreats and wraps back to 210.
        assert_eq!(
            step_full_mode_hunk_line(&modified, Some(85), NavigationDirection::Prev, &[]),
            Some(12)
        );
        assert_eq!(
            step_full_mode_hunk_line(&modified, Some(12), NavigationDirection::Prev, &[]),
            Some(210)
        );

        // Deleted files step using `old_start` (ignoring `new_start = 0`).
        let deleted = DiffFile {
            path: String::from("src/old.rs"),
            old_path: None,
            status: FileStatus::Deleted,
            additions: 0,
            deletions: 40,
            is_generated: false,
            chunks: alloc::vec![
                DiffChunk {
                    old_start: 5,
                    old_lines: 20,
                    new_start: 0,
                    new_lines: 0,
                    header: String::from("@@ -5,20 +0,0 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 50,
                    old_lines: 20,
                    new_start: 0,
                    new_lines: 0,
                    header: String::from("@@ -50,20 +0,0 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
            ],
            chunks_loaded: true,
            conflict_state: None,
        };
        assert_eq!(
            step_full_mode_hunk_line(&deleted, None, NavigationDirection::Next, &[]),
            Some(5)
        );
        assert_eq!(
            step_full_mode_hunk_line(&deleted, Some(5), NavigationDirection::Next, &[]),
            Some(50)
        );
        assert_eq!(
            step_full_mode_hunk_line(&deleted, Some(5), NavigationDirection::Prev, &[]),
            Some(50)
        );

        // Empty chunk list returns None.
        let empty = DiffFile {
            path: String::from("src/empty.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 0,
            deletions: 0,
            is_generated: false,
            chunks: Vec::new(),
            chunks_loaded: true,
            conflict_state: None,
        };
        assert_eq!(
            step_full_mode_hunk_line(&empty, None, NavigationDirection::Next, &[]),
            None
        );
    }

    /// Verifies `step_full_mode_line` clamps line-by-line stepping within `1..=total_lines`.
    #[test]
    fn step_full_mode_line_clamps_within_file_bounds() {
        assert_eq!(
            step_full_mode_line(0, None, NavigationDirection::Next, &[]),
            None
        );
        assert_eq!(
            step_full_mode_line(10, None, NavigationDirection::Next, &[]),
            Some(1)
        );
        assert_eq!(
            step_full_mode_line(10, None, NavigationDirection::Prev, &[]),
            Some(10)
        );
        assert_eq!(
            step_full_mode_line(10, Some(1), NavigationDirection::Prev, &[]),
            Some(1)
        );
        assert_eq!(
            step_full_mode_line(10, Some(1), NavigationDirection::Next, &[]),
            Some(2)
        );
        assert_eq!(
            step_full_mode_line(10, Some(10), NavigationDirection::Next, &[]),
            Some(10)
        );
        assert_eq!(
            step_full_mode_line(10, Some(10), NavigationDirection::Prev, &[]),
            Some(9)
        );
    }

    /// Verifies Full-mode `j`/`k`/`n`/`p` navigation and commentability guard treat each
    /// conflict span as an atomic stop across start-of-file, mid-file, adjacent, and EOF spans.
    #[test]
    fn full_mode_navigation_treats_conflict_spans_as_atomic_stops() {
        // Start-of-file (1..=3), adjacent mid-file (5..=8, 9..=12), and end-of-file (15..=20).
        let spans = [(1, 3), (5, 8), (9, 12), (15, 20)];
        let total = 20;

        // `is_full_line_in_conflict` guards `c` on every line inside a conflict span.
        assert!(is_full_line_in_conflict(1, &spans));
        assert!(is_full_line_in_conflict(3, &spans));
        assert!(!is_full_line_in_conflict(4, &spans));
        assert!(is_full_line_in_conflict(5, &spans));
        assert!(is_full_line_in_conflict(12, &spans));
        assert!(!is_full_line_in_conflict(13, &spans));
        assert!(is_full_line_in_conflict(20, &spans));

        // Initial Next / Prev land on start-of-file conflict (1) and EOF conflict start (15).
        assert_eq!(
            step_full_mode_line(total, None, NavigationDirection::Next, &spans),
            Some(1)
        );
        assert_eq!(
            step_full_mode_line(total, None, NavigationDirection::Prev, &spans),
            Some(15)
        );

        // Forward stepping skips shadowed interiors and handles adjacent and EOF conflicts.
        assert_eq!(
            step_full_mode_line(total, Some(1), NavigationDirection::Next, &spans),
            Some(4)
        );
        assert_eq!(
            step_full_mode_line(total, Some(4), NavigationDirection::Next, &spans),
            Some(5)
        );
        assert_eq!(
            step_full_mode_line(total, Some(5), NavigationDirection::Next, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_line(total, Some(7), NavigationDirection::Next, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_line(total, Some(9), NavigationDirection::Next, &spans),
            Some(13)
        );
        assert_eq!(
            step_full_mode_line(total, Some(15), NavigationDirection::Next, &spans),
            Some(15)
        );

        // Backward stepping lands on conflict start lines and clamps at start-of-file conflict.
        assert_eq!(
            step_full_mode_line(total, Some(15), NavigationDirection::Prev, &spans),
            Some(14)
        );
        assert_eq!(
            step_full_mode_line(total, Some(18), NavigationDirection::Prev, &spans),
            Some(15)
        );
        assert_eq!(
            step_full_mode_line(total, Some(13), NavigationDirection::Prev, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_line(total, Some(9), NavigationDirection::Prev, &spans),
            Some(5)
        );
        assert_eq!(
            step_full_mode_line(total, Some(5), NavigationDirection::Prev, &spans),
            Some(4)
        );
        assert_eq!(
            step_full_mode_line(total, Some(4), NavigationDirection::Prev, &spans),
            Some(1)
        );
        assert_eq!(
            step_full_mode_line(total, Some(1), NavigationDirection::Prev, &spans),
            Some(1)
        );

        // `step_full_mode_hunk_line` snaps hunk anchors inside a conflict to `start_line` and
        // advances cleanly without getting stuck when `current_line` is on or inside that span.
        let file = DiffFile {
            path: String::from("src/conflicted.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 10,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![
                DiffChunk {
                    old_start: 6,
                    old_lines: 2,
                    new_start: 7, // inside conflict (5..=8) -> snaps to 5
                    new_lines: 2,
                    header: String::from("@@ -6,2 +7,2 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 10,
                    old_lines: 2,
                    new_start: 11, // inside adjacent conflict (9..=12) -> snaps to 9
                    new_lines: 2,
                    header: String::from("@@ -10,2 +11,2 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
                DiffChunk {
                    old_start: 13,
                    old_lines: 1,
                    new_start: 14, // normal line outside conflicts
                    new_lines: 1,
                    header: String::from("@@ -13,1 +14,1 @@"),
                    lines: Vec::new(),
                    conflicts: Vec::new(),
                },
            ],
            chunks_loaded: true,
            conflict_state: Some(tellit_types::FileConflictState::Unresolved),
        };

        assert_eq!(
            step_full_mode_hunk_line(&file, None, NavigationDirection::Next, &spans),
            Some(5)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(5), NavigationDirection::Next, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(7), NavigationDirection::Next, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(9), NavigationDirection::Next, &spans),
            Some(14)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(14), NavigationDirection::Prev, &spans),
            Some(9)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(11), NavigationDirection::Prev, &spans),
            Some(5)
        );
        assert_eq!(
            step_full_mode_hunk_line(&file, Some(5), NavigationDirection::Prev, &spans),
            Some(14)
        );
    }

    /// Verifies keyboard line and chunk navigation skips shadowed conflict markers, lands on
    /// resolved lines or unresolved conflict blocks, and avoids synthetic lines when switching sides.
    #[test]
    fn keyboard_navigation_skips_shadowed_conflict_lines_and_targets_blocks_or_resolved_rows() {
        use tellit_types::{ConflictOutcome, ConflictResolvedLine, FileConflictState};

        let resolved_file = DiffFile {
            path: String::from("src/resolved.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 2,
            deletions: 4,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 6,
                new_start: 1,
                new_lines: 4,
                header: String::from("@@ -1,6 +1,4 @@"),
                lines: alloc::vec![
                    mk_line(DiffLineKind::Context, Some(1), Some(1)),
                    // Shadowed conflict lines: 1..7 (indices 1..5 are deleted markers/sides, 5..7 resolved adds)
                    mk_line(DiffLineKind::Delete, Some(2), None),
                    mk_line(DiffLineKind::Delete, Some(3), None),
                    mk_line(DiffLineKind::Delete, Some(4), None),
                    mk_line(DiffLineKind::Delete, Some(5), None),
                    mk_line(DiffLineKind::Add, None, Some(2)),
                    mk_line(DiffLineKind::Add, None, Some(3)),
                    mk_line(DiffLineKind::Context, Some(6), Some(4)),
                ],
                conflicts: alloc::vec![ConflictBlock {
                    line_start: 1,
                    line_end: 7,
                    conflict_index: 1,
                    conflict_total: 1,
                    outcome: ConflictOutcome::ManualMerge,
                    sections: Vec::new(),
                    resolved: Some(alloc::vec![
                        ConflictResolvedLine {
                            new_line_number: 2,
                            orig_line_idx: 5,
                            content: String::from("resolved 1"),
                            syntax_spans: Vec::new(),
                        },
                        ConflictResolvedLine {
                            new_line_number: 3,
                            orig_line_idx: 6,
                            content: String::from("resolved 2"),
                            syntax_spans: Vec::new(),
                        },
                    ]),
                }],
            }],
            chunks_loaded: true,
            conflict_state: Some(FileConflictState::Resolved),
        };

        let unresolved_file = DiffFile {
            path: String::from("src/unresolved.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 3,
            deletions: 0,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 1,
                old_lines: 2,
                new_start: 1,
                new_lines: 5,
                header: String::from("@@ -1,2 +1,5 @@"),
                lines: alloc::vec![
                    mk_line(DiffLineKind::Context, Some(1), Some(1)),
                    mk_line(DiffLineKind::Add, None, Some(2)),
                    mk_line(DiffLineKind::Add, None, Some(3)),
                    mk_line(DiffLineKind::Add, None, Some(4)),
                    mk_line(DiffLineKind::Context, Some(2), Some(5)),
                ],
                conflicts: alloc::vec![ConflictBlock {
                    line_start: 1,
                    line_end: 4,
                    conflict_index: 1,
                    conflict_total: 1,
                    outcome: ConflictOutcome::Unresolved,
                    sections: Vec::new(),
                    resolved: None,
                }],
            }],
            chunks_loaded: true,
            conflict_state: Some(FileConflictState::Unresolved),
        };

        let files = alloc::vec![resolved_file, unresolved_file];
        let reviewed = HashSet::new();
        let collapsed = HashSet::new();

        // Stepping `j` from line 0 of resolved.rs skips shadowed lines 1..=4 and lands on resolved line 5.
        let start = CursorPosition {
            file_index: 0,
            chunk_index: 0,
            line_index: 0,
            side: CommentSide::New,
        };
        let step1 = find_next_position(
            Some(start),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(step1.line_index, 5);
        assert_eq!(step1.side, CommentSide::New);
        assert!(is_cursor_commentable(step1, &files));
        assert_eq!(
            cursor_scroll_id(step1, &files, DiffViewMode::Split).as_deref(),
            Some("diffline-src_resolved_rs-0-5-new")
        );

        // Switching to Old side in Split mode from resolved line 5 must NOT jump into shadowed line 4.
        let switched_old = switch_split_side(step1, CommentSide::Old, &files);
        assert_eq!(switched_old.line_index, 7);
        assert_eq!(switched_old.side, CommentSide::Old);

        // Chunk jump (`n`) lands on resolved line 5, then directly on unresolved conflict block 1.
        let chunk1 = find_next_position(
            Some(start),
            NavigationDirection::Next,
            NavigationTarget::Chunk,
            &files,
            DiffViewMode::Split,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(chunk1.file_index, 0);
        assert_eq!(chunk1.line_index, 5);
        assert_eq!(chunk1.side, CommentSide::New);

        let chunk2 = find_next_position(
            Some(chunk1),
            NavigationDirection::Next,
            NavigationTarget::Chunk,
            &files,
            DiffViewMode::Split,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(chunk2.file_index, 1);
        assert_eq!(chunk2.line_index, 1);
        assert!(!is_cursor_commentable(chunk2, &files));
        assert_eq!(
            cursor_scroll_id(chunk2, &files, DiffViewMode::Split).as_deref(),
            Some("conflict-src_unresolved_rs-0-0")
        );

        // Stepping `j` past unresolved conflict block 1 skips shadowed lines 2..=3 and lands on line 4.
        let after_unresolved = find_next_position(
            Some(chunk2),
            NavigationDirection::Next,
            NavigationTarget::Line,
            &files,
            DiffViewMode::Unified,
            &reviewed,
            &collapsed,
        )
        .unwrap();
        assert_eq!(after_unresolved.file_index, 1);
        assert_eq!(after_unresolved.line_index, 4);
    }
}
