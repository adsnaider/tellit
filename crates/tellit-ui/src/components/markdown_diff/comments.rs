//! Pure thread filtering, leaf assignment, Shift+click range extension, and source snippet
//! extraction for inline commenting on rendered Markdown previews.

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use std::collections::HashMap;

use tellit_md_render::{AnnotationSide, LeafTarget, SourceLineRange};
use tellit_types::{CommentSide, FileStatus, JjCommentThread, LineRangeSpec};

use crate::components::markdown_diff::MarkdownRenderMode;
use crate::components::text_diff::expanded::MergedChunk;
use crate::components::text_diff::{
    ActiveComposer, commit_oid_matches, extract_snippet_across_merged,
};
use crate::state::ContentViewMode;

/// Partitioned review threads eligible to render on the active Markdown tab.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilteredMarkdownThreads {
    /// Whole-file (`line_range: None`) threads displayed above the Markdown preview stack.
    pub whole_file: Vec<JjCommentThread>,
    /// Line-anchored (`line_range: Some(_)`) threads eligible to attach beneath rendered leaves.
    pub inline: Vec<JjCommentThread>,
}

/// Registered Markdown leaf eligible to host inline comment threads or a comment composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MarkdownLeafSlot {
    /// Unique monotonic leaf identifier assigned within one Markdown render pass.
    pub leaf_id: usize,
    /// Coordinates identifying the leaf's kind, revision side, and line span(s).
    pub target: LeafTarget,
}

/// Target diff side and inclusive 1-based line span for a Markdown comment composer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ComposerTarget {
    /// Diff side (`Old` or `New`) where the comment attaches.
    pub side: CommentSide,
    /// Inclusive 1-based source line span covered by the comment.
    pub range: LineRangeSpec,
}

/// Converts a `tellit-md-render` [`AnnotationSide`] into a `tellit-types` [`CommentSide`].
#[must_use]
pub const fn annotation_side_to_comment_side(side: AnnotationSide) -> CommentSide {
    match side {
        AnnotationSide::New => CommentSide::New,
        AnnotationSide::Old => CommentSide::Old,
    }
}

/// Returns the 1-based line span of `target` corresponding to `side`, if that side exists on the leaf.
///
/// Unchanged `Context` leaves have `target.side == AnnotationSide::New` and populate `target.old_range`
/// so `CommentSide::Old` threads can match them without losing `CommentSide::New` placement.
#[must_use]
pub const fn leaf_range_for_side(target: LeafTarget, side: CommentSide) -> Option<SourceLineRange> {
    match (side, target.side) {
        (CommentSide::New, AnnotationSide::New) | (CommentSide::Old, AnnotationSide::Old) => {
            target.range
        }
        (CommentSide::Old, AnnotationSide::New) => target.old_range,
        (CommentSide::New, AnnotationSide::Old) => None,
    }
}

/// Formats a compact 1-based line label for a leaf hover tooltip and `aria-label` (`"L12"` or `"L12-L15"`).
#[must_use]
pub fn format_leaf_action_label(range: SourceLineRange) -> String {
    if range.start == range.end {
        alloc::format!("L{}", range.start)
    } else {
        alloc::format!("L{}-L{}", range.start, range.end)
    }
}

/// Filters visible file threads to those eligible for the active Markdown `(content_mode, render_mode)`.
///
/// Only threads whose `commit_id` matches `target_commit` or `base_commit` (via
/// [`commit_oid_matches`]) are eligible:
/// - In [`MarkdownRenderMode::Code`], returns empty sets (the diff table or full code view renders threads).
/// - In [`ContentViewMode::Full`] + [`MarkdownRenderMode::Preview`], keeps only `base_commit` line
///   threads when `file_status` is [`FileStatus::Deleted`], and only `target_commit` threads otherwise.
/// - In [`ContentViewMode::Diff`] + [`MarkdownRenderMode::Preview`], keeps `target_commit` (`New`)
///   and `base_commit` (`Old`) line-range threads.
/// - Whole-file (`line_range: None`) threads match `target_commit` on non-deleted files and
///   either `target_commit` (authored on the deletion revision via the card header) or
///   `base_commit` on deleted files.
#[must_use]
pub fn filter_markdown_threads(
    threads: &[JjCommentThread],
    content_mode: ContentViewMode,
    render_mode: MarkdownRenderMode,
    file_status: FileStatus,
    base_commit: &str,
    target_commit: &str,
) -> FilteredMarkdownThreads {
    if render_mode == MarkdownRenderMode::Code {
        return FilteredMarkdownThreads::default();
    }

    let is_deleted = file_status == FileStatus::Deleted;
    let mut out = FilteredMarkdownThreads::default();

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

        let matches_inline = match content_mode {
            ContentViewMode::Full => {
                if is_deleted {
                    is_base && thread.side == CommentSide::Old
                } else {
                    is_target && thread.side == CommentSide::New
                }
            }
            ContentViewMode::Diff => {
                (thread.side == CommentSide::New && is_target)
                    || (thread.side == CommentSide::Old && is_base)
            }
        };
        if matches_inline {
            out.inline.push(thread.clone());
        }
    }

    out
}

/// Finds the single best leaf in `leaves` to host an annotation anchored at `(side, anchor_line)`.
///
/// Picks the leaf on the matching side whose span contains `anchor_line` and has the narrowest
/// width (`end - start`), breaking ties by earliest `leaf_id` (DOM order).
#[must_use]
pub fn best_leaf_id_for_line(
    leaves: &[MarkdownLeafSlot],
    side: CommentSide,
    anchor_line: u32,
) -> Option<usize> {
    let mut best: Option<(u32, usize)> = None;
    for slot in leaves {
        let Some(span) = leaf_range_for_side(slot.target, side) else {
            continue;
        };
        if anchor_line < span.start || anchor_line > span.end {
            continue;
        }
        let width = span.end.saturating_sub(span.start);
        let better = match best {
            None => true,
            Some((best_width, best_id)) => {
                width < best_width || (width == best_width && slot.leaf_id < best_id)
            }
        };
        if better {
            best = Some((width, slot.leaf_id));
        }
    }
    best.map(|(_, leaf_id)| leaf_id)
}

/// Maps each eligible line-range thread to at most one rendered Markdown leaf.
///
/// Guarantees no thread is placed on two leaves, preserving globally unique
/// `id="comment-thread-<uuid>"` DOM anchors. Threads whose `line_range` is `None` or whose `end`
/// line falls outside all rendered leaves are omitted.
#[must_use]
pub fn assign_threads_to_leaves(
    threads: &[JjCommentThread],
    leaves: &[MarkdownLeafSlot],
) -> HashMap<usize, Vec<JjCommentThread>> {
    let mut assigned: HashMap<usize, Vec<JjCommentThread>> = HashMap::new();
    for thread in threads {
        let Some(lr) = thread.line_range else {
            continue;
        };
        if let Some(leaf_id) = best_leaf_id_for_line(leaves, thread.side, lr.end) {
            assigned.entry(leaf_id).or_default().push(thread.clone());
        }
    }
    assigned
}

/// Returns the single leaf ID that should mount `composer`, if its ending line falls in `leaves`.
#[must_use]
pub fn composer_host_leaf_id(
    composer: Option<&ActiveComposer>,
    leaves: &[MarkdownLeafSlot],
) -> Option<usize> {
    let comp = composer?;
    best_leaf_id_for_line(leaves, comp.side, comp.range.end)
}

/// Returns `true` when `target` overlaps the active comment composer's selected side and range.
#[must_use]
pub fn is_leaf_selected_by_composer(target: LeafTarget, composer: Option<&ActiveComposer>) -> bool {
    let Some(comp) = composer else {
        return false;
    };
    let Some(span) = leaf_range_for_side(target, comp.side) else {
        return false;
    };
    span.start <= comp.range.end && span.end >= comp.range.start
}

/// Computes the next [`ComposerTarget`] when clicking or Shift+clicking a Markdown leaf.
///
/// - Plain click (`shift_key == false`) replaces the selection with `clicked`.
/// - Shift+click (`shift_key == true`) extends `min(start)..=max(end)` when `existing` is on the
///   same diff side, or replaces with `clicked` when on the opposite side or when no composer is
///   open.
#[must_use]
pub const fn extend_composer_range_on_shift_click(
    existing: Option<ComposerTarget>,
    clicked: ComposerTarget,
    shift_key: bool,
) -> ComposerTarget {
    if shift_key && let Some(prev) = existing {
        let same_side = matches!(
            (prev.side, clicked.side),
            (CommentSide::Old, CommentSide::Old) | (CommentSide::New, CommentSide::New)
        );
        if same_side {
            let start = if prev.range.start < clicked.range.start {
                prev.range.start
            } else {
                clicked.range.start
            };
            let end = if prev.range.end > clicked.range.end {
                prev.range.end
            } else {
                clicked.range.end
            };
            return ComposerTarget {
                side: clicked.side,
                range: LineRangeSpec { start, end },
            };
        }
    }
    clicked
}

fn slice_source_lines(source: &str, range: LineRangeSpec) -> String {
    if range.start == 0 || range.end < range.start {
        return String::new();
    }
    let skip = usize::try_from(range.start - 1).unwrap_or(usize::MAX);
    let count = usize::try_from(range.end.saturating_sub(range.start).saturating_add(1))
        .unwrap_or(usize::MAX);
    let lines: Vec<&str> = source.lines().skip(skip).take(count).collect();
    lines.join("\n")
}

/// Extracts raw Markdown source lines for `range` on `side` to power `+ Suggestion` blocks and
/// prompt copying on inline thread cards.
///
/// Prefers slicing the loaded full-file blob (`base_content` for [`CommentSide::Old`],
/// `target_content` for [`CommentSide::New`]) so raw Markdown syntax is preserved verbatim,
/// falling back to `merged_chunks` when the blob is unavailable.
#[must_use]
pub fn extract_markdown_source_snippet(
    base_content: Option<&str>,
    target_content: Option<&str>,
    merged_chunks: &[MergedChunk],
    side: CommentSide,
    range: LineRangeSpec,
) -> String {
    let blob = match side {
        CommentSide::Old => base_content,
        CommentSide::New => target_content,
    };
    if let Some(text) = blob {
        let sliced = slice_source_lines(text, range);
        if !sliced.is_empty() {
            return sliced;
        }
    }
    extract_snippet_across_merged(merged_chunks, side, range)
}

/// Returns `true` when `line` on `side` appears in any diff chunk of `chunks`.
#[must_use]
pub fn is_thread_line_in_chunks(chunks: &[MergedChunk], side: CommentSide, line: u32) -> bool {
    chunks.iter().any(|chunk| {
        chunk.iter_lines().any(|dl| match side {
            CommentSide::Old => dl.old_line_number == Some(line),
            CommentSide::New => dl.new_line_number == Some(line),
        })
    })
}

/// Target content scope and Markdown render mode selected when jumping to a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarkdownJumpTarget {
    /// Global [`ContentViewMode`] override required to make the thread visible, or `None` to keep the current scope.
    pub content_mode: Option<ContentViewMode>,
    /// Destination [`MarkdownRenderMode`] for the Markdown card.
    pub render_mode: MarkdownRenderMode,
}

/// Selects the best `(content_mode, render_mode)` to display `thread` on a Markdown card when
/// jumping from the Comments Drawer or Unresolved Jump Menu.
///
/// Routing rules:
/// - Whole-file threads (`line_range: None`) stay on the current view when eligible (`target_commit`
///   on non-deleted files; `target_commit` or `base_commit` on deleted files), switching to
///   `Diff + Code` otherwise.
/// - Threads on older evolog commits (matching neither `base_commit` nor `target_commit`) switch
///   to `Diff + Code`.
/// - `target_commit` (`New`) line threads on non-deleted files (and `base_commit` (`Old`) line
///   threads on deleted files) stay on `Code` when already in `Code`, stay on `Full + Preview`
///   when already in `Full`, stay on `Diff + Preview` when `in_preview_hunk` is `true`, and
///   switch to `Full + Preview` when out of hunk in `Diff`.
/// - `base_commit` (`Old`) line threads on non-deleted files require `ContentViewMode::Diff`,
///   staying on `Code` when already in `Code`, using `Diff + Preview` when `in_preview_hunk` is
///   `true`, and falling back to `Diff + Code` when out of hunk.
#[must_use]
pub fn preferred_markdown_view_for_thread(
    thread: &JjCommentThread,
    current_content_mode: ContentViewMode,
    current_render_mode: MarkdownRenderMode,
    file_status: FileStatus,
    base_commit: &str,
    target_commit: &str,
    in_preview_hunk: bool,
) -> MarkdownJumpTarget {
    let force_diff =
        (current_content_mode != ContentViewMode::Diff).then_some(ContentViewMode::Diff);
    let diff_code = MarkdownJumpTarget {
        content_mode: force_diff,
        render_mode: MarkdownRenderMode::Code,
    };

    let is_deleted = file_status == FileStatus::Deleted;
    let is_base = commit_oid_matches(&thread.commit_id, base_commit);
    let is_target = commit_oid_matches(&thread.commit_id, target_commit);

    if thread.line_range.is_none() {
        let eligible = if is_deleted {
            is_target || is_base
        } else {
            is_target
        };
        return if eligible {
            MarkdownJumpTarget {
                content_mode: None,
                render_mode: current_render_mode,
            }
        } else {
            diff_code
        };
    }

    if !is_base && !is_target {
        return diff_code;
    }

    let is_primary_full_side = if is_deleted {
        is_base && thread.side == CommentSide::Old
    } else {
        is_target && thread.side == CommentSide::New
    };

    if is_primary_full_side {
        return match (current_content_mode, current_render_mode) {
            (_, MarkdownRenderMode::Code) => MarkdownJumpTarget {
                content_mode: None,
                render_mode: MarkdownRenderMode::Code,
            },
            (ContentViewMode::Full, MarkdownRenderMode::Preview) => MarkdownJumpTarget {
                content_mode: None,
                render_mode: MarkdownRenderMode::Preview,
            },
            (ContentViewMode::Diff, MarkdownRenderMode::Preview) if in_preview_hunk => {
                MarkdownJumpTarget {
                    content_mode: None,
                    render_mode: MarkdownRenderMode::Preview,
                }
            }
            (ContentViewMode::Diff, MarkdownRenderMode::Preview) => MarkdownJumpTarget {
                content_mode: Some(ContentViewMode::Full),
                render_mode: MarkdownRenderMode::Preview,
            },
        };
    }

    if !is_deleted && is_base && thread.side == CommentSide::Old {
        return match current_render_mode {
            MarkdownRenderMode::Code => diff_code,
            MarkdownRenderMode::Preview if in_preview_hunk => MarkdownJumpTarget {
                content_mode: force_diff,
                render_mode: MarkdownRenderMode::Preview,
            },
            MarkdownRenderMode::Preview => diff_code,
        };
    }

    diff_code
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use tellit_md_render::MarkdownLeafKind;
    use tellit_types::{DiffChunk, DiffFile, DiffLine, DiffLineKind};

    const BASE_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const TARGET_OID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const OLDER_OID: &str = "cccccccccccccccccccccccccccccccccccccccc";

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
            file_path: String::from("docs/guide.md"),
            side,
            line_range,
            resolved: false,
            comments: alloc::vec![String::from("note")],
        }
    }

    fn mk_slot(
        leaf_id: usize,
        kind: MarkdownLeafKind,
        side: AnnotationSide,
        range: Option<(u32, u32)>,
        old_range: Option<(u32, u32)>,
    ) -> MarkdownLeafSlot {
        MarkdownLeafSlot {
            leaf_id,
            target: LeafTarget {
                kind,
                side,
                range: range.map(|(s, e)| SourceLineRange::new(s, e)),
                old_range: old_range.map(|(s, e)| SourceLineRange::new(s, e)),
            },
        }
    }

    #[test]
    fn filter_markdown_threads_enforces_commit_matching_tab_and_deleted_file_rules() {
        let threads = alloc::vec![
            mk_thread(
                "t-new-line",
                TARGET_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 4, end: 5 }),
            ),
            mk_thread(
                "t-old-line",
                BASE_OID,
                CommentSide::Old,
                Some(LineRangeSpec { start: 3, end: 3 }),
            ),
            mk_thread(
                "t-evolog-line",
                OLDER_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 4, end: 4 }),
            ),
            mk_thread("t-head-file", TARGET_OID, CommentSide::New, None),
            mk_thread("t-base-file", BASE_OID, CommentSide::Old, None),
            mk_thread("t-evolog-file", OLDER_OID, CommentSide::New, None),
        ];

        // Modified file on Diff + Preview: both target New and base Old inline threads + target whole-file.
        let preview_mod = filter_markdown_threads(
            &threads,
            ContentViewMode::Diff,
            MarkdownRenderMode::Preview,
            FileStatus::Modified,
            BASE_OID,
            TARGET_OID,
        );
        let preview_whole: Vec<&str> = preview_mod
            .whole_file
            .iter()
            .map(|t| t.id.as_str())
            .collect();
        let preview_inline: Vec<&str> = preview_mod.inline.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(preview_whole, alloc::vec!["t-head-file"]);
        assert_eq!(preview_inline, alloc::vec!["t-new-line", "t-old-line"]);

        // Modified file on Full + Preview: target commit only (no base Old threads, no older evolog).
        let full_mod = filter_markdown_threads(
            &threads,
            ContentViewMode::Full,
            MarkdownRenderMode::Preview,
            FileStatus::Modified,
            BASE_OID,
            TARGET_OID,
        );
        assert_eq!(
            full_mod
                .whole_file
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-head-file"],
        );
        assert_eq!(
            full_mod
                .inline
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-new-line"],
        );

        // Deleted file on Full + Preview: base commit line threads + both target and base whole-file threads
        // (excluding older evolog commits).
        let full_del = filter_markdown_threads(
            &threads,
            ContentViewMode::Full,
            MarkdownRenderMode::Preview,
            FileStatus::Deleted,
            BASE_OID,
            TARGET_OID,
        );
        assert_eq!(
            full_del
                .whole_file
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-head-file", "t-base-file"],
        );
        assert_eq!(
            full_del
                .inline
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-old-line"],
        );

        // Deleted file on Diff + Preview also keeps target whole-file threads created from the card header.
        let preview_del = filter_markdown_threads(
            &threads,
            ContentViewMode::Diff,
            MarkdownRenderMode::Preview,
            FileStatus::Deleted,
            BASE_OID,
            TARGET_OID,
        );
        assert_eq!(
            preview_del
                .whole_file
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            alloc::vec!["t-head-file", "t-base-file"],
        );

        // Code render mode returns empty in both Diff and Full so MarkdownPreviewBody never duplicates Code view thread IDs.
        for cm in [ContentViewMode::Diff, ContentViewMode::Full] {
            let code_res = filter_markdown_threads(
                &threads,
                cm,
                MarkdownRenderMode::Code,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
            );
            assert!(code_res.whole_file.is_empty());
            assert!(code_res.inline.is_empty());
        }
    }

    #[test]
    fn assign_threads_to_leaves_picks_narrowest_matching_leaf_and_supports_context_old_range() {
        let leaves = alloc::vec![
            // Broad frontmatter flow fallback on two rows (ties must break by earliest leaf_id).
            mk_slot(
                0,
                MarkdownLeafKind::FrontmatterRow,
                AnnotationSide::New,
                Some((1, 3)),
                None,
            ),
            mk_slot(
                1,
                MarkdownLeafKind::FrontmatterRow,
                AnnotationSide::New,
                Some((1, 3)),
                None,
            ),
            // Unchanged Context paragraph: New 10..=12, Old 8..=10.
            mk_slot(
                2,
                MarkdownLeafKind::Paragraph,
                AnnotationSide::New,
                Some((10, 12)),
                Some((8, 10)),
            ),
            // Deleted paragraph: Old 11..=12.
            mk_slot(
                3,
                MarkdownLeafKind::Paragraph,
                AnnotationSide::Old,
                Some((11, 12)),
                None,
            ),
            // Narrower single code line inside a wider block range.
            mk_slot(
                4,
                MarkdownLeafKind::MermaidDiagram,
                AnnotationSide::New,
                Some((20, 25)),
                None,
            ),
            mk_slot(
                5,
                MarkdownLeafKind::CodeLine,
                AnnotationSide::New,
                Some((22, 22)),
                None,
            ),
        ];

        let threads = alloc::vec![
            mk_thread(
                "t-fm",
                TARGET_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 2, end: 2 }),
            ),
            mk_thread(
                "t-ctx-old",
                BASE_OID,
                CommentSide::Old,
                Some(LineRangeSpec { start: 9, end: 10 }),
            ),
            mk_thread(
                "t-del-old",
                BASE_OID,
                CommentSide::Old,
                Some(LineRangeSpec { start: 11, end: 11 }),
            ),
            mk_thread(
                "t-code-narrow",
                TARGET_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 22, end: 22 }),
            ),
            // Out-of-hunk thread: no leaf contains line 99 -> omitted.
            mk_thread(
                "t-out-of-hunk",
                TARGET_OID,
                CommentSide::New,
                Some(LineRangeSpec { start: 99, end: 99 }),
            ),
        ];

        let assigned = assign_threads_to_leaves(&threads, &leaves);
        assert_eq!(assigned.len(), 4);
        assert_eq!(assigned[&0][0].id, "t-fm");
        assert!(!assigned.contains_key(&1));
        assert_eq!(assigned[&2][0].id, "t-ctx-old");
        assert_eq!(assigned[&3][0].id, "t-del-old");
        assert_eq!(assigned[&5][0].id, "t-code-narrow");
        assert!(!assigned.contains_key(&4));
    }

    #[test]
    fn extend_composer_range_on_shift_click_spans_same_side_and_replaces_opposite() {
        let initial = ComposerTarget {
            side: CommentSide::New,
            range: LineRangeSpec { start: 5, end: 6 },
        };
        let lower = ComposerTarget {
            side: CommentSide::New,
            range: LineRangeSpec { start: 10, end: 12 },
        };
        let upper = ComposerTarget {
            side: CommentSide::New,
            range: LineRangeSpec { start: 2, end: 3 },
        };
        let opposite = ComposerTarget {
            side: CommentSide::Old,
            range: LineRangeSpec { start: 8, end: 9 },
        };

        // Plain click always replaces.
        assert_eq!(
            extend_composer_range_on_shift_click(Some(initial), lower, false),
            lower,
        );
        // Shift+click downward extends min..=max.
        assert_eq!(
            extend_composer_range_on_shift_click(Some(initial), lower, true),
            ComposerTarget {
                side: CommentSide::New,
                range: LineRangeSpec { start: 5, end: 12 },
            },
        );
        // Shift+click upward extends min..=max.
        assert_eq!(
            extend_composer_range_on_shift_click(Some(initial), upper, true),
            ComposerTarget {
                side: CommentSide::New,
                range: LineRangeSpec { start: 2, end: 6 },
            },
        );
        // Shift+click on opposite side replaces cleanly.
        assert_eq!(
            extend_composer_range_on_shift_click(Some(initial), opposite, true),
            opposite,
        );
        // Shift+click with no open composer selects clicked target.
        assert_eq!(
            extend_composer_range_on_shift_click(None, lower, true),
            lower,
        );
    }

    #[test]
    fn selection_highlight_and_action_labels_cover_single_and_multi_line_leaves() {
        assert_eq!(
            format_leaf_action_label(SourceLineRange::new(12, 12)),
            "L12"
        );
        assert_eq!(
            format_leaf_action_label(SourceLineRange::new(12, 15)),
            "L12-L15"
        );

        let composer = ActiveComposer {
            side: CommentSide::New,
            range: LineRangeSpec { start: 5, end: 12 },
            code_snippet: String::new(),
        };
        let leaf_inside = LeafTarget {
            kind: MarkdownLeafKind::Paragraph,
            side: AnnotationSide::New,
            range: Some(SourceLineRange::new(8, 9)),
            old_range: None,
        };
        let leaf_outside = LeafTarget {
            kind: MarkdownLeafKind::Paragraph,
            side: AnnotationSide::New,
            range: Some(SourceLineRange::new(14, 15)),
            old_range: None,
        };
        let leaf_old_side = LeafTarget {
            kind: MarkdownLeafKind::Paragraph,
            side: AnnotationSide::Old,
            range: Some(SourceLineRange::new(8, 9)),
            old_range: None,
        };

        assert!(is_leaf_selected_by_composer(leaf_inside, Some(&composer)));
        assert!(!is_leaf_selected_by_composer(leaf_outside, Some(&composer)));
        assert!(!is_leaf_selected_by_composer(
            leaf_old_side,
            Some(&composer)
        ));
    }

    #[test]
    fn extract_markdown_source_snippet_prefers_blobs_and_falls_back_to_chunks() {
        let base_blob = "# Old\r\n\r\n- Old bullet\r\n";
        let target_blob = "# New\n\n- **Bold** bullet\n- Second\n";
        let file = Arc::new(DiffFile {
            path: String::from("README.md"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 3,
                old_lines: 1,
                new_start: 3,
                new_lines: 1,
                header: String::from("@@ -3,1 +3,1 @@"),
                lines: alloc::vec![
                    DiffLine {
                        kind: DiffLineKind::Delete,
                        content: String::from("- Old chunk line"),
                        old_line_number: Some(3),
                        new_line_number: None,
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        content: String::from("- New chunk line"),
                        old_line_number: None,
                        new_line_number: Some(3),
                        syntax_spans: Vec::new(),
                        word_diff: Vec::new(),
                    },
                ],
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunks = crate::components::text_diff::expanded::merge_chunks_for_file(&file, None);

        // Target blob slices raw Markdown syntax verbatim.
        assert_eq!(
            extract_markdown_source_snippet(
                Some(base_blob),
                Some(target_blob),
                &chunks,
                CommentSide::New,
                LineRangeSpec { start: 3, end: 4 },
            ),
            "- **Bold** bullet\n- Second",
        );
        // Base blob slices CRLF lines cleanly.
        assert_eq!(
            extract_markdown_source_snippet(
                Some(base_blob),
                Some(target_blob),
                &chunks,
                CommentSide::Old,
                LineRangeSpec { start: 1, end: 3 },
            ),
            "# Old\n\n- Old bullet",
        );
        // Falls back to merged chunks when the corresponding blob is not loaded.
        assert_eq!(
            extract_markdown_source_snippet(
                None,
                None,
                &chunks,
                CommentSide::New,
                LineRangeSpec { start: 3, end: 3 },
            ),
            "- New chunk line",
        );
        assert_eq!(
            extract_markdown_source_snippet(
                None,
                None,
                &chunks,
                CommentSide::Old,
                LineRangeSpec { start: 3, end: 3 },
            ),
            "- Old chunk line",
        );

        assert!(is_thread_line_in_chunks(&chunks, CommentSide::Old, 3));
        assert!(is_thread_line_in_chunks(&chunks, CommentSide::New, 3));
        assert!(!is_thread_line_in_chunks(&chunks, CommentSide::New, 99));
    }

    /// Verifies `preferred_markdown_view_for_thread` across Diff/Full and Preview/Code combinations.
    #[test]
    fn preferred_markdown_view_for_thread_covers_all_routing_branches() {
        let new_line = mk_thread(
            "t-new",
            TARGET_OID,
            CommentSide::New,
            Some(LineRangeSpec { start: 10, end: 12 }),
        );
        let old_line = mk_thread(
            "t-old",
            BASE_OID,
            CommentSide::Old,
            Some(LineRangeSpec { start: 4, end: 5 }),
        );
        let evolog_line = mk_thread(
            "t-evo",
            OLDER_OID,
            CommentSide::New,
            Some(LineRangeSpec { start: 10, end: 10 }),
        );
        let mismatched_side = mk_thread(
            "t-mismatch",
            BASE_OID,
            CommentSide::New,
            Some(LineRangeSpec { start: 4, end: 4 }),
        );
        let head_whole = mk_thread("t-head-file", TARGET_OID, CommentSide::New, None);
        let base_whole = mk_thread("t-base-file", BASE_OID, CommentSide::Old, None);
        let evolog_whole = mk_thread("t-evo-file", OLDER_OID, CommentSide::New, None);

        let target = |cm: Option<ContentViewMode>, rm: MarkdownRenderMode| MarkdownJumpTarget {
            content_mode: cm,
            render_mode: rm,
        };

        // 1. Target-commit New line thread on modified file:
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(Some(ContentViewMode::Full), MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Code,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Code),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Code,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Code),
        );

        // 2. Base-commit Old line thread on modified file (requires Diff scope):
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(Some(ContentViewMode::Diff), MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Code),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(Some(ContentViewMode::Diff), MarkdownRenderMode::Code),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Code,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(Some(ContentViewMode::Diff), MarkdownRenderMode::Code),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Code,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Code),
        );

        // 3. Deleted file line threads:
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(Some(ContentViewMode::Full), MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &old_line,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &new_line,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                true,
            ),
            target(None, MarkdownRenderMode::Code),
        );

        // 4. Older evolog and mismatched side/commit always fall back to Diff + Code:
        for (cm, rm) in [
            (ContentViewMode::Diff, MarkdownRenderMode::Preview),
            (ContentViewMode::Full, MarkdownRenderMode::Preview),
            (ContentViewMode::Diff, MarkdownRenderMode::Code),
            (ContentViewMode::Full, MarkdownRenderMode::Code),
        ] {
            let expected_cm = (cm != ContentViewMode::Diff).then_some(ContentViewMode::Diff);
            assert_eq!(
                preferred_markdown_view_for_thread(
                    &evolog_line,
                    cm,
                    rm,
                    FileStatus::Modified,
                    BASE_OID,
                    TARGET_OID,
                    true,
                ),
                target(expected_cm, MarkdownRenderMode::Code),
            );
            assert_eq!(
                preferred_markdown_view_for_thread(
                    &mismatched_side,
                    cm,
                    rm,
                    FileStatus::Modified,
                    BASE_OID,
                    TARGET_OID,
                    true,
                ),
                target(expected_cm, MarkdownRenderMode::Code),
            );
        }

        // 5. Whole-file threads:
        assert_eq!(
            preferred_markdown_view_for_thread(
                &head_whole,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &base_whole,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Code),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &head_whole,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &base_whole,
                ContentViewMode::Diff,
                MarkdownRenderMode::Preview,
                FileStatus::Deleted,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(None, MarkdownRenderMode::Preview),
        );
        assert_eq!(
            preferred_markdown_view_for_thread(
                &evolog_whole,
                ContentViewMode::Full,
                MarkdownRenderMode::Preview,
                FileStatus::Modified,
                BASE_OID,
                TARGET_OID,
                false,
            ),
            target(Some(ContentViewMode::Diff), MarkdownRenderMode::Code),
        );
    }
}
