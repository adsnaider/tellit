//! Structured Jujutsu snapshot conflict block layout and rendering across Unified, Split, and Full views.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use leptos::prelude::*;
use tellit_types::{
    CommentSide, ConflictBlock, ConflictOutcome, ConflictResolvedLine, ConflictSection,
    ConflictSideKind,
};

use crate::components::comments::{CommentComposer, CommentSubmitEvent, CommentThreadCard};
use crate::components::text_diff::expanded::MergedChunk;
use crate::components::text_diff::word_highlight::render_highlighted_code_line;
use crate::components::text_diff::{
    ChunkRenderCtx, CreateThreadEvent, extract_snippet_across_merged, format_composer_title,
    render_line_actions,
};
use crate::state;

/// Maximum display length in Unicode scalar values for shortened conflict section labels.
const MAX_SECTION_LABEL_CHARS: usize = 64;

/// Single renderable row in unified diff view, collapsing each parsed [`ConflictBlock`] into one
/// atomic entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnifiedRow {
    /// Regular diff or expanded context line at the given index inside [`MergedChunk::lines`].
    Line(usize),
    /// Atomic snapshot conflict block at `file.chunks[chunk_idx].conflicts[conflict_idx]`.
    Conflict {
        /// Index into [`tellit_types::DiffFile::chunks`].
        chunk_idx: usize,
        /// Index into [`tellit_types::DiffChunk::conflicts`].
        conflict_idx: usize,
    },
}

/// Container layout mode controlling how [`ConflictBlockView`] arranges input and resolved bands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictLayoutMode {
    /// Stacked full-width card inside a unified diff table.
    Unified,
    /// Two-column 50/50 grid when resolved (inputs left, resolution right), stacked when unresolved.
    Split,
    /// Stacked full-width card inside a full-file code table (always unresolved).
    Full,
}

/// Contiguous slice of a [`MergedChunk`] shadowed by one [`ConflictBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MatchedConflictSpan {
    /// Index into [`tellit_types::DiffFile::chunks`].
    pub chunk_idx: usize,
    /// Index into [`tellit_types::DiffChunk::conflicts`].
    pub conflict_idx: usize,
    /// Exclusive end index in [`MergedChunk::lines`] immediately after the shadowed span.
    pub merged_end_idx: usize,
}

/// Returns the [`MatchedConflictSpan`] when `mc.lines[start]` belongs to a [`ConflictBlock`],
/// advancing `merged_end_idx` past all contiguous lines in `mc.lines` shadowed by that block.
#[must_use]
pub(crate) fn match_conflict_span_at(
    mc: &MergedChunk,
    start: usize,
) -> Option<MatchedConflictSpan> {
    let (ci, li) = mc.line_source(start)?;
    let conflicts = &mc.file.chunks.get(ci)?.conflicts;
    if conflicts.is_empty() {
        return None;
    }
    let conflict_idx = conflicts.partition_point(|b| b.line_end <= li);
    let block = conflicts.get(conflict_idx)?;
    if li < block.line_start {
        return None;
    }

    let mut end = start + 1;
    while end < mc.lines.len() {
        match mc.line_source(end) {
            Some((next_ci, next_li))
                if next_ci == ci && next_li >= block.line_start && next_li < block.line_end =>
            {
                end += 1;
            }
            _ => break,
        }
    }
    Some(MatchedConflictSpan {
        chunk_idx: ci,
        conflict_idx,
        merged_end_idx: end,
    })
}

/// Builds unified diff rows for `mc`, collapsing each contiguous conflict span into a single
/// [`UnifiedRow::Conflict`] while preserving all surrounding and expanded lines.
#[must_use]
pub fn build_unified_rows(mc: &MergedChunk) -> Vec<UnifiedRow> {
    let total = mc.lines.len();
    let mut rows = Vec::with_capacity(total);
    let mut i = 0usize;

    while i < total {
        if let Some(span) = match_conflict_span_at(mc, i) {
            rows.push(UnifiedRow::Conflict {
                chunk_idx: span.chunk_idx,
                conflict_idx: span.conflict_idx,
            });
            i = span.merged_end_idx;
        } else {
            rows.push(UnifiedRow::Line(i));
            i += 1;
        }
    }

    rows
}

/// Shortens a raw Jujutsu snapshot section label for compact display next to the role badge.
///
/// Strips redundant trailing role and newline annotations already conveyed by the band header,
/// collapses internal whitespace, and truncates long labels safely at a UTF-8 character boundary.
#[must_use]
pub fn format_conflict_section_label(label: &str) -> String {
    const STRIP_SUFFIXES: [&str; 5] = [
        "(no terminating newline)",
        "(new parents)",
        "(rebase destination)",
        "(original revision)",
        "(rebased revision)",
    ];

    let mut s = label.trim();
    loop {
        let mut stripped = false;
        for suffix in STRIP_SUFFIXES {
            if let Some(prefix) = s.strip_suffix(suffix) {
                s = prefix.trim_end();
                stripped = true;
                break;
            }
        }
        if !stripped {
            break;
        }
    }

    let mut collapsed = String::with_capacity(s.len());
    for (idx, part) in s.split_whitespace().enumerate() {
        if idx > 0 {
            collapsed.push(' ');
        }
        collapsed.push_str(part);
    }

    if collapsed.chars().count() <= MAX_SECTION_LABEL_CHARS {
        return collapsed;
    }

    let mut truncated: String = collapsed
        .chars()
        .take(MAX_SECTION_LABEL_CHARS.saturating_sub(1))
        .collect();
    while truncated.ends_with(' ') {
        truncated.pop();
    }
    truncated.push('…');
    truncated
}

const fn outcome_pill_meta(outcome: ConflictOutcome) -> (&'static str, &'static str) {
    match outcome {
        ConflictOutcome::KeptUpstream => ("conflict-pill conflict-pill--upstream", "Kept parent"),
        ConflictOutcome::KeptPrevious => ("conflict-pill conflict-pill--previous", "Kept previous"),
        ConflictOutcome::ManualMerge => ("conflict-pill conflict-pill--merged", "Manual merge"),
        ConflictOutcome::Unresolved => ("conflict-pill conflict-pill--unresolved", "Unresolved"),
    }
}

const fn section_band_classes(kind: ConflictSideKind) -> (&'static str, &'static str) {
    match kind {
        ConflictSideKind::Upstream => (
            "conflict-band conflict-band--upstream",
            "conflict-band__role conflict-band__role--upstream",
        ),
        ConflictSideKind::Previous => (
            "conflict-band conflict-band--previous",
            "conflict-band__role conflict-band__role--previous",
        ),
        ConflictSideKind::Base => (
            "conflict-band conflict-band--base",
            "conflict-band__role conflict-band__role--base",
        ),
        ConflictSideKind::ExtraSide => (
            "conflict-band conflict-band--extra",
            "conflict-band__role conflict-band__role--extra",
        ),
    }
}

fn render_synthetic_section_band(role_name: String, section: &ConflictSection) -> AnyView {
    let (band_cls, role_cls) = section_band_classes(section.kind);
    let raw_label = section.label.trim();
    let short_label = format_conflict_section_label(raw_label);
    let strip_title =
        (!raw_label.is_empty() && short_label.is_empty()).then(|| raw_label.to_owned());
    let label_title = (!raw_label.is_empty()).then(|| raw_label.to_owned());
    let empty_text = if section.kind == ConflictSideKind::Base {
        "(empty)"
    } else {
        "(deleted)"
    };

    let body_view = if section.lines.is_empty() {
        view! { <div class="conflict-band__placeholder">{empty_text}</div> }.into_any()
    } else {
        let rows = section
            .lines
            .iter()
            .map(|hl| {
                view! {
                    <tr class="conflict-synthetic-row">
                        <td class="conflict-synthetic-gutter" aria-hidden="true"></td>
                        <td class="diff-code-cell">
                            <div class="diff-code-inner">
                                {render_highlighted_code_line(&hl.content, &hl.syntax_spans)}
                            </div>
                        </td>
                    </tr>
                }
            })
            .collect_view();
        view! {
            <div class="conflict-band__body">
                <table class="conflict-synthetic-table">
                    <colgroup>
                        <col class="conflict-col-num" />
                        <col class="conflict-col-code" />
                    </colgroup>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    };

    view! {
        <section class=band_cls>
            <div class="conflict-band__strip" title=strip_title>
                <span class=role_cls>{role_name}</span>
                {(!short_label.is_empty()).then(|| view! {
                    <span class="conflict-band__label" title=label_title>{short_label}</span>
                })}
            </div>
            {body_view}
        </section>
    }
    .into_any()
}

fn render_resolved_band(
    resolved: &[ConflictResolvedLine],
    layout: ConflictLayoutMode,
    file_path: &str,
    chunk_idx: usize,
    submit_new_path: &str,
    chunk_ctx: Option<ChunkRenderCtx>,
) -> AnyView {
    let is_split = layout == ConflictLayoutMode::Split;
    let body_view = if resolved.is_empty() {
        view! { <div class="conflict-band__placeholder">"(removed)"</div> }.into_any()
    } else {
        let rows = resolved
            .iter()
            .map(|line| {
                let ln = line.new_line_number;
                let line_str = ln.to_string();
                let row_id = state::diff_line_element_id(
                    file_path,
                    chunk_idx,
                    line.orig_line_idx,
                    CommentSide::New,
                );
                let tr_id = (!is_split).then(|| row_id.clone());
                let td_id = is_split.then_some(row_id);
                let editor_line = chunk_ctx.is_some_and(|c| !c.is_commit_msg).then_some(ln);
                let code_view = render_highlighted_code_line(&line.content, &line.syntax_spans);

                let thread_views = chunk_ctx.map(|ctx| {
                    move || {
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
                        Some(
                            threads
                                .into_iter()
                                .map(|thread| {
                                    let snippet = thread.line_range.and_then(|lr| {
                                        ctx.merged_chunks.try_with_untracked(|chunks| {
                                            extract_snippet_across_merged(
                                                chunks,
                                                CommentSide::New,
                                                lr,
                                            )
                                        })
                                    });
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
                    }
                });

                let composer_view = chunk_ctx.map(|ctx| {
                    let submit_target = String::from(submit_new_path);
                    let is_composer_here = move || {
                        ctx.composer_selector
                            .with_value(|sel| sel.selected(&Some((CommentSide::New, ln))))
                    };
                    move || {
                        if !is_composer_here() {
                            return None;
                        }
                        ctx.active_composer.get().map(|comp| {
                            let sp = submit_target.clone();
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
                    }
                });

                view! {
                    <>
                        <tr
                            id=tr_id
                            class="diff-row diff-row--resolved"
                            data-new-line=line_str.clone()
                        >
                            <td
                                id=td_id
                                class="diff-gutter diff-gutter--num diff-gutter--actions"
                                title="Click or drag to comment on resolved line"
                                data-gutter-side="new"
                                data-gutter-line=line_str.clone()
                                data-split-side=is_split.then_some("new")
                                data-split-line=is_split.then(|| line_str.clone())
                            >
                                <span>{line_str.clone()}</span>
                                {render_line_actions(CommentSide::New, ln, editor_line)}
                            </td>
                            <td
                                class="diff-code-cell"
                                data-split-side=is_split.then_some("new")
                                data-split-line=is_split.then(|| line_str.clone())
                            >
                                <div class="diff-code-inner">{code_view}</div>
                            </td>
                        </tr>
                        {thread_views}
                        {composer_view}
                    </>
                }
            })
            .collect_view();

        view! {
            <div class="conflict-band__body">
                <table class="diff-table conflict-resolved-table">
                    <colgroup>
                        <col class="conflict-col-num" />
                        <col class="conflict-col-code" />
                    </colgroup>
                    <tbody>{rows}</tbody>
                </table>
            </div>
        }
        .into_any()
    };

    view! {
        <section class="conflict-band conflict-band--resolved">
            <div class="conflict-band__strip">
                <span class="conflict-band__role conflict-band__role--resolved">"Resolved"</span>
            </div>
            {body_view}
        </section>
    }
    .into_any()
}

/// Structured 3-color Jujutsu conflict card rendered inside Unified, Split, and Full code tables.
#[component]
pub(super) fn ConflictBlockView(
    block: ConflictBlock,
    layout: ConflictLayoutMode,
    file_path: String,
    chunk_idx: usize,
    conflict_idx: usize,
    submit_new_path: String,
    #[prop(optional)] chunk_ctx: Option<ChunkRenderCtx>,
    #[prop(optional)] element_id: Option<String>,
) -> impl IntoView {
    let show_base = RwSignal::new(false);

    let title = if block.conflict_total > 1 {
        alloc::format!(
            "Conflict {} of {}",
            block.conflict_index,
            block.conflict_total
        )
    } else {
        String::from("Conflict")
    };
    let (pill_cls, pill_label) = outcome_pill_meta(block.outcome);

    let base_sections: Vec<ConflictSection> = block
        .sections
        .iter()
        .filter(|s| s.kind == ConflictSideKind::Base)
        .cloned()
        .collect();
    let base_line_count: usize = base_sections.iter().map(|s| s.lines.len()).sum();

    let has_non_empty_upstream = block
        .sections
        .iter()
        .any(|s| s.kind == ConflictSideKind::Upstream && !s.lines.is_empty());
    let has_non_empty_previous = block
        .sections
        .iter()
        .any(|s| s.kind == ConflictSideKind::Previous && !s.lines.is_empty());
    let is_add_add = base_line_count == 0 && has_non_empty_upstream && has_non_empty_previous;

    let mut added_pos = 0usize;
    let primary_input_views = block
        .sections
        .iter()
        .filter(|s| s.kind != ConflictSideKind::Base)
        .map(|sec| {
            added_pos += 1;
            let role_name = match sec.kind {
                ConflictSideKind::Upstream => String::from("Parent"),
                ConflictSideKind::Previous => String::from("Previous"),
                ConflictSideKind::ExtraSide => alloc::format!("Side {added_pos}"),
                ConflictSideKind::Base => String::from("Previous Parent"),
            };
            render_synthetic_section_band(role_name, sec)
        })
        .collect_view();

    let base_views = move || {
        if !show_base.get() || base_line_count == 0 {
            return None;
        }
        let multi_base = base_sections.len() > 1;
        Some(
            base_sections
                .iter()
                .enumerate()
                .map(|(idx, sec)| {
                    let role = if multi_base {
                        alloc::format!("Previous Parent {}", idx + 1)
                    } else {
                        String::from("Previous Parent")
                    };
                    render_synthetic_section_band(role, sec)
                })
                .collect_view(),
        )
    };

    let resolved_view = block.resolved.as_ref().map(|resolved| {
        render_resolved_band(
            resolved,
            layout,
            &file_path,
            chunk_idx,
            &submit_new_path,
            chunk_ctx,
        )
    });

    let use_split_grid = layout == ConflictLayoutMode::Split && resolved_view.is_some();
    let block_id = element_id
        .unwrap_or_else(|| state::conflict_block_element_id(&file_path, chunk_idx, conflict_idx));

    view! {
        <div id=block_id class="conflict-block">
            <div class="conflict-block__header">
                <div class="conflict-block__header-left">
                    <span class="conflict-block__title">{title}</span>
                    <span class=pill_cls>{pill_label}</span>
                    {is_add_add.then(|| view! {
                        <span class="conflict-tag">"Add/add"</span>
                    })}
                </div>
                <div class="conflict-block__header-right">
                    {(base_line_count > 0).then(|| view! {
                        <button
                            type="button"
                            class="conflict-base-toggle"
                            aria-expanded=move || show_base.get()
                            on:click=move |_| show_base.update(|v| *v = !*v)
                        >
                            {move || if show_base.get() {
                                String::from("Hide previous parent")
                            } else {
                                alloc::format!("Show previous parent ({base_line_count})")
                            }}
                        </button>
                    })}
                </div>
            </div>

            {if use_split_grid {
                view! {
                    <div class="conflict-split-grid">
                        <div class="conflict-split-pane conflict-split-pane--inputs">
                            {primary_input_views}
                            {base_views}
                        </div>
                        <div class="conflict-split-pane conflict-split-pane--resolved">
                            {resolved_view}
                        </div>
                    </div>
                }
                .into_any()
            } else {
                view! {
                    <div class="conflict-stack">
                        {primary_input_views}
                        {base_views}
                        {resolved_view}
                    </div>
                }
                .into_any()
            }}
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::sync::Arc;
    use tellit_types::{DiffChunk, DiffFile, DiffLine, DiffLineKind, FileStatus, HighlightedLine};

    use crate::components::text_diff::expanded::ChunkLineRef;

    /// Constructs a synthetic `DiffLine` for conflict row-building unit tests.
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

    /// Constructs a minimal `ConflictBlock` spanning `line_start..line_end` for unit tests.
    fn mk_block(line_start: usize, line_end: usize, idx: u32, total: u32) -> ConflictBlock {
        ConflictBlock {
            line_start,
            line_end,
            conflict_index: idx,
            conflict_total: total,
            outcome: ConflictOutcome::KeptUpstream,
            sections: alloc::vec![ConflictSection {
                kind: ConflictSideKind::Upstream,
                label: String::from("side #1 (new parents)"),
                lines: alloc::vec![HighlightedLine {
                    content: String::from("up"),
                    syntax_spans: Vec::new(),
                }],
            }],
            resolved: Some(alloc::vec![ConflictResolvedLine {
                new_line_number: 2,
                orig_line_idx: line_end - 1,
                content: String::from("up"),
                syntax_spans: Vec::new(),
            }]),
        }
    }

    /// Verifies `build_unified_rows` collapses multiple conflicts atomically while preserving expanded lines.
    #[test]
    fn build_unified_rows_collapses_conflicts_and_preserves_surrounding_and_expanded_lines() {
        let lines = alloc::vec![
            mk_line(DiffLineKind::Context, Some(10), Some(10), "before"),
            mk_line(
                DiffLineKind::Delete,
                Some(11),
                None,
                "<<<<<<< conflict 1 of 2"
            ),
            mk_line(DiffLineKind::Delete, Some(12), None, "+++++++ up"),
            mk_line(DiffLineKind::Add, None, Some(11), "resolved 1"),
            mk_line(DiffLineKind::Context, Some(13), Some(12), "middle"),
            mk_line(
                DiffLineKind::Delete,
                Some(14),
                None,
                "<<<<<<< conflict 2 of 2"
            ),
            mk_line(
                DiffLineKind::Delete,
                Some(15),
                None,
                ">>>>>>> conflict 2 of 2 ends"
            ),
            mk_line(DiffLineKind::Context, Some(16), Some(13), "after"),
        ];
        let file = Arc::new(DiffFile {
            path: String::from("src/lib.rs"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 4,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start: 10,
                old_lines: 7,
                new_start: 10,
                new_lines: 4,
                header: String::from("@@ -10,7 +10,4 @@"),
                lines,
                conflicts: alloc::vec![mk_block(1, 4, 1, 2), mk_block(5, 7, 2, 2)],
            }],
            chunks_loaded: true,
            conflict_state: Some(tellit_types::FileConflictState::Resolved),
        });
        let mc = MergedChunk {
            file,
            old_start: 9,
            old_lines: 8,
            new_start: 9,
            new_lines: 5,
            header: String::from("@@ -9,8 +9,5 @@"),
            lines: alloc::vec![
                ChunkLineRef::Expanded(Arc::new(mk_line(
                    DiffLineKind::Context,
                    Some(9),
                    Some(9),
                    "expanded top"
                ))),
                ChunkLineRef::Original(0, 0),
                ChunkLineRef::Original(0, 1),
                ChunkLineRef::Original(0, 2),
                ChunkLineRef::Original(0, 3),
                ChunkLineRef::Original(0, 4),
                ChunkLineRef::Original(0, 5),
                ChunkLineRef::Original(0, 6),
                ChunkLineRef::Original(0, 7),
                ChunkLineRef::Expanded(Arc::new(mk_line(
                    DiffLineKind::Context,
                    Some(17),
                    Some(14),
                    "expanded bottom"
                ))),
            ],
            original_indices: alloc::vec![0],
            hidden_lines_before: 0,
            before_gap: None,
            hidden_lines_after: Some(0),
            after_gap: None,
        };

        let rows = build_unified_rows(&mc);
        assert_eq!(
            rows,
            alloc::vec![
                UnifiedRow::Line(0),
                UnifiedRow::Line(1),
                UnifiedRow::Conflict {
                    chunk_idx: 0,
                    conflict_idx: 0,
                },
                UnifiedRow::Line(5),
                UnifiedRow::Conflict {
                    chunk_idx: 0,
                    conflict_idx: 1,
                },
                UnifiedRow::Line(8),
                UnifiedRow::Line(9),
            ]
        );
    }

    /// Verifies `format_conflict_section_label` strips redundant role and newline suffixes and truncates UTF-8 safely.
    #[test]
    fn format_conflict_section_label_strips_suffixes_and_truncates_utf8_safely() {
        assert_eq!(
            format_conflict_section_label("abcd1234 \"Fix parser\" (new parents)"),
            "abcd1234 \"Fix parser\""
        );
        assert_eq!(
            format_conflict_section_label(
                "ef567890   \"Refactor\"  (rebased revision) (no terminating newline)"
            ),
            "ef567890 \"Refactor\""
        );
        assert_eq!(
            format_conflict_section_label("side #1 (rebase destination)"),
            "side #1"
        );
        assert_eq!(
            format_conflict_section_label("side #2 (original revision) (no terminating newline)"),
            "side #2"
        );
        assert_eq!(format_conflict_section_label("(new parents)"), "");
        assert_eq!(format_conflict_section_label("plain label"), "plain label");

        let multibyte = alloc::format!("rev {}", "é🦀".repeat(40));
        let shortened = format_conflict_section_label(&multibyte);
        assert!(shortened.ends_with('…'));
        assert!(shortened.chars().count() <= MAX_SECTION_LABEL_CHARS);
    }
}
