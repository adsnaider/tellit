//! Pure side-by-side (`DiffViewMode::Split`) pairing and alignment for Markdown Preview blocks.
//!
//! Pairs adjacent `Delete` and `Add`/`Change` blocks within the same diff chunk, mirrors
//! unchanged `Context` blocks across Left (`Before`) and Right (`After`) columns, pairs
//! non-Mermaid code diff lines row-by-row, and enforces the `data-md-line` and disjoint-side
//! invariants required by `scroll_anchor` and `comments`.

use alloc::string::String;
use alloc::vec::Vec;

use tellit_md_render::{
    AnnotationSide, MermaidDiffLine, MermaidDiffLineKind, MermaidDiffStatus, SourceLineRange,
    TableDiffMode, TableDiffRowKind, is_mermaid_lang, reconstruct_mermaid_diff_sources,
};

use super::structure::{
    PreviewBlockKind, PreviewCodeLine, PreviewRenderBlock, PreviewRenderItem, PreviewSourceLine,
};

/// One side (`Before` or `After`) of a paired or mirrored Markdown row in Split Preview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SplitMarkdownPane {
    /// Diff styling kind (`Context`, `Delete`, `Add`, or `Change`).
    pub kind: PreviewBlockKind,
    /// Source lines rendered in this pane.
    pub lines: Vec<PreviewSourceLine>,
    /// When `true`, render verbatim as `.md-plain-def`.
    pub force_plain: bool,
    /// Revision side attributed to leaves in this pane.
    pub side: AnnotationSide,
    /// When `true`, use `context_old_decorator` (suppressing `+` while hosting existing `Old`
    /// threads on mirrored Left `Context` panes).
    pub use_context_old_decorator: bool,
    /// Whether to emit `data-md-line` / `data-md-line-end` HTML attributes on this pane.
    pub emit_line_attrs: bool,
}

/// One side-by-side paired row inside a non-Mermaid Split code block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairedCodeRow {
    /// Base-revision line rendered in the Left (`Before`) column, if any.
    pub left: Option<PreviewCodeLine>,
    /// Target-revision line rendered in the Right (`After`) column, if any.
    pub right: Option<PreviewCodeLine>,
}

/// Column placement for a [`TableDiffMode`] block inside Split Markdown Preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitTablePlacement {
    /// Spans both columns (side-by-side `TableDiffMode::Split` or rare mixed added-delimiter table).
    FullWidth,
    /// Single-side deleted table placed in the Left (`Before`) column with empty Right placeholder.
    LeftOnly,
    /// Single-side added table placed in the Right (`After`) column with empty Left placeholder.
    RightOnly,
}

/// Render-ready row in the 2-column Split Markdown Preview grid.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitPreviewRow {
    /// Paired or mirrored Markdown row (empty placeholder rendered wherever a side is `None`).
    Markdown {
        /// Left (`Before`) pane, if any.
        left: Option<SplitMarkdownPane>,
        /// Right (`After`) pane, if any.
        right: Option<SplitMarkdownPane>,
    },
    /// Non-Mermaid code diff block with line-by-line paired rows.
    Code {
        /// Optional language tag borrowed from the enclosing code block.
        lang: Option<String>,
        /// Line-by-line paired Before/After rows.
        rows: Vec<PairedCodeRow>,
        /// 1-based line span covering this block's outer wrapper (prefers target side).
        line_range: Option<SourceLineRange>,
    },
    /// Modified Mermaid diagram spanning full width via `MermaidDiffBlock`.
    MermaidDiff {
        /// Complete base-revision Mermaid diagram source.
        old_source: String,
        /// Complete target-revision Mermaid diagram source.
        new_source: String,
        /// Hunk diff lines for the `Source Diff` tab.
        diff_lines: Vec<MermaidDiffLine>,
        /// Base-revision line span.
        old_line_range: Option<SourceLineRange>,
        /// Target-revision line span.
        new_line_range: Option<SourceLineRange>,
    },
    /// Unchanged Mermaid diagram mirrored across Left (`context_old_decorator`, no `data-md-line`)
    /// and Right (`decorator`, with `data-md-line`).
    MermaidMirrored {
        /// Complete Mermaid diagram source.
        source: String,
        /// Base-revision line span.
        old_line_range: Option<SourceLineRange>,
        /// Target-revision line span.
        new_line_range: Option<SourceLineRange>,
    },
    /// Single-side Added (Right) or Deleted (Left) Mermaid diagram paired with an empty placeholder.
    MermaidSingle {
        /// Revision side (`Old` renders in Left column, `New` renders in Right column).
        side: AnnotationSide,
        /// Complete Mermaid diagram source.
        source: String,
        /// Diff badge (`Added` or `Deleted`).
        diff_status: Option<MermaidDiffStatus>,
        /// Source line span on `side`.
        line_range: Option<SourceLineRange>,
    },
    /// Diff-aware GFM table block.
    Table {
        /// Table diff payload (`Split` or `Unified`).
        mode: TableDiffMode,
        /// 1-based line span attached to the outer wrapper.
        line_range: Option<SourceLineRange>,
        /// Full-width or single-side column placement.
        placement: SplitTablePlacement,
    },
}

struct PendingMarkdownBlock {
    kind: PreviewBlockKind,
    lines: Vec<PreviewSourceLine>,
    force_plain: bool,
}

fn is_whitespace_only_markdown(lines: &[PreviewSourceLine], force_plain: bool) -> bool {
    !force_plain && lines.iter().all(|l| l.content.trim().is_empty())
}

fn flush_markdown_runs(
    pending_deletes: &mut Vec<PendingMarkdownBlock>,
    pending_adds: &mut Vec<PendingMarkdownBlock>,
    out: &mut Vec<SplitPreviewRow>,
) {
    if pending_deletes.is_empty() && pending_adds.is_empty() {
        return;
    }
    let count = pending_deletes.len().max(pending_adds.len());
    let mut del_iter = pending_deletes.drain(..);
    let mut add_iter = pending_adds.drain(..);
    for _ in 0..count {
        let del = del_iter.next();
        let add = add_iter.next();
        let has_right = add.is_some();
        let left = del.map(|d| SplitMarkdownPane {
            kind: d.kind,
            lines: d.lines,
            force_plain: d.force_plain,
            side: AnnotationSide::Old,
            use_context_old_decorator: false,
            emit_line_attrs: !has_right,
        });
        let right = add.map(|a| SplitMarkdownPane {
            kind: a.kind,
            lines: a.lines,
            force_plain: a.force_plain,
            side: AnnotationSide::New,
            use_context_old_decorator: false,
            emit_line_attrs: true,
        });
        out.push(SplitPreviewRow::Markdown { left, right });
    }
}

fn classify_table_placement(mode: &TableDiffMode) -> SplitTablePlacement {
    match mode {
        TableDiffMode::Split { .. } => SplitTablePlacement::FullWidth,
        TableDiffMode::Unified { section, .. } => {
            let mut has_any = false;
            let mut all_delete = true;
            let mut all_add = true;
            for row in section
                .head_rows
                .iter()
                .chain(section.body_rows.iter())
                .filter(|r| !r.is_contextual)
            {
                has_any = true;
                match row.kind {
                    TableDiffRowKind::Delete => all_add = false,
                    TableDiffRowKind::Add => all_delete = false,
                    TableDiffRowKind::Context => {
                        all_delete = false;
                        all_add = false;
                    }
                }
            }
            if has_any && all_delete {
                SplitTablePlacement::LeftOnly
            } else if has_any && all_add {
                SplitTablePlacement::RightOnly
            } else {
                SplitTablePlacement::FullWidth
            }
        }
    }
}

fn build_mermaid_split_row(
    lines: Vec<PreviewCodeLine>,
    old_line_range: Option<SourceLineRange>,
    new_line_range: Option<SourceLineRange>,
    full_old_source: Option<String>,
    full_new_source: Option<String>,
) -> Option<SplitPreviewRow> {
    let diff_lines: Vec<MermaidDiffLine> = lines
        .iter()
        .map(|l| MermaidDiffLine {
            kind: match l.kind {
                PreviewBlockKind::Context => MermaidDiffLineKind::Context,
                PreviewBlockKind::Add | PreviewBlockKind::Change => MermaidDiffLineKind::Add,
                PreviewBlockKind::Delete => MermaidDiffLineKind::Delete,
            },
            content: l.content.clone(),
            old_line: l.old_line,
            new_line: l.new_line,
        })
        .collect();
    let sources = reconstruct_mermaid_diff_sources(&diff_lines);
    let old_source = full_old_source.or(sources.old_source);
    let new_source = full_new_source.or(sources.new_source);
    let is_modified = sources.is_modified
        || (old_source.is_some() && new_source.is_some() && old_source != new_source);

    match (is_modified, old_source, new_source) {
        (true, Some(old_src), Some(new_src)) => Some(SplitPreviewRow::MermaidDiff {
            old_source: old_src,
            new_source: new_src,
            diff_lines,
            old_line_range,
            new_line_range,
        }),
        (_, _, Some(new_src)) => {
            let has_adds = diff_lines
                .iter()
                .any(|l| l.kind == MermaidDiffLineKind::Add);
            if has_adds {
                Some(SplitPreviewRow::MermaidSingle {
                    side: AnnotationSide::New,
                    source: new_src,
                    diff_status: Some(MermaidDiffStatus::Added),
                    line_range: new_line_range,
                })
            } else {
                Some(SplitPreviewRow::MermaidMirrored {
                    source: new_src,
                    old_line_range,
                    new_line_range,
                })
            }
        }
        (_, Some(old_src), None) => Some(SplitPreviewRow::MermaidSingle {
            side: AnnotationSide::Old,
            source: old_src,
            diff_status: Some(MermaidDiffStatus::Deleted),
            line_range: old_line_range,
        }),
        (_, None, None) => None,
    }
}

/// Pairs non-Mermaid code diff lines into side-by-side Before / After rows, mirroring `Context`
/// lines and zipping contiguous `Delete` runs with following `Add`/`Change` runs.
#[must_use]
pub fn pair_code_diff_lines(lines: &[PreviewCodeLine]) -> Vec<PairedCodeRow> {
    let mut rows = Vec::with_capacity(lines.len());
    let mut pending_deletes: Vec<PreviewCodeLine> = Vec::new();
    let mut pending_adds: Vec<PreviewCodeLine> = Vec::new();

    let flush = |dels: &mut Vec<PreviewCodeLine>,
                 adds: &mut Vec<PreviewCodeLine>,
                 out: &mut Vec<PairedCodeRow>| {
        if dels.is_empty() && adds.is_empty() {
            return;
        }
        let count = dels.len().max(adds.len());
        let mut del_iter = dels.drain(..);
        let mut add_iter = adds.drain(..);
        for _ in 0..count {
            out.push(PairedCodeRow {
                left: del_iter.next(),
                right: add_iter.next(),
            });
        }
    };

    for line in lines {
        match line.kind {
            PreviewBlockKind::Context => {
                flush(&mut pending_deletes, &mut pending_adds, &mut rows);
                rows.push(PairedCodeRow {
                    left: Some(line.clone()),
                    right: Some(line.clone()),
                });
            }
            PreviewBlockKind::Delete => {
                if !pending_adds.is_empty() {
                    flush(&mut pending_deletes, &mut pending_adds, &mut rows);
                }
                pending_deletes.push(line.clone());
            }
            PreviewBlockKind::Add | PreviewBlockKind::Change => {
                pending_adds.push(line.clone());
            }
        }
    }
    flush(&mut pending_deletes, &mut pending_adds, &mut rows);
    rows
}

/// Pairs and aligns [`PreviewRenderItem`]s into 2-column [`SplitPreviewRow`]s without ever
/// crossing chunk boundaries.
#[must_use]
pub fn pair_preview_blocks_for_split(items: Vec<PreviewRenderItem>) -> Vec<SplitPreviewRow> {
    let mut out = Vec::new();
    let mut pending_deletes: Vec<PendingMarkdownBlock> = Vec::new();
    let mut pending_adds: Vec<PendingMarkdownBlock> = Vec::new();
    let mut active_chunk: Option<usize> = None;

    for item in items {
        if active_chunk.is_some_and(|prev| prev != item.chunk_index) {
            flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
        }
        active_chunk = Some(item.chunk_index);

        match item.block {
            PreviewRenderBlock::Markdown {
                kind,
                lines,
                force_plain,
            } => {
                if is_whitespace_only_markdown(&lines, force_plain) {
                    continue;
                }
                match kind {
                    PreviewBlockKind::Context => {
                        flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
                        let left = SplitMarkdownPane {
                            kind: PreviewBlockKind::Context,
                            lines: lines.clone(),
                            force_plain,
                            side: AnnotationSide::Old,
                            use_context_old_decorator: true,
                            emit_line_attrs: false,
                        };
                        let right = SplitMarkdownPane {
                            kind: PreviewBlockKind::Context,
                            lines,
                            force_plain,
                            side: AnnotationSide::New,
                            use_context_old_decorator: false,
                            emit_line_attrs: true,
                        };
                        out.push(SplitPreviewRow::Markdown {
                            left: Some(left),
                            right: Some(right),
                        });
                    }
                    PreviewBlockKind::Delete => {
                        if !pending_adds.is_empty() {
                            flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
                        }
                        pending_deletes.push(PendingMarkdownBlock {
                            kind,
                            lines,
                            force_plain,
                        });
                    }
                    PreviewBlockKind::Add | PreviewBlockKind::Change => {
                        pending_adds.push(PendingMarkdownBlock {
                            kind,
                            lines,
                            force_plain,
                        });
                    }
                }
            }
            PreviewRenderBlock::FencedCode {
                lang,
                lines,
                old_line_range,
                new_line_range,
                full_old_source,
                full_new_source,
            } => {
                flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
                if is_mermaid_lang(lang.as_deref()) {
                    if let Some(row) = build_mermaid_split_row(
                        lines,
                        old_line_range,
                        new_line_range,
                        full_old_source,
                        full_new_source,
                    ) {
                        out.push(row);
                    }
                } else {
                    let paired = pair_code_diff_lines(&lines);
                    out.push(SplitPreviewRow::Code {
                        lang,
                        rows: paired,
                        line_range: new_line_range.or(old_line_range),
                    });
                }
            }
            PreviewRenderBlock::TableDiff { mode, line_range } => {
                flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
                let placement = classify_table_placement(&mode);
                out.push(SplitPreviewRow::Table {
                    mode,
                    line_range,
                    placement,
                });
            }
        }
    }

    flush_markdown_runs(&mut pending_deletes, &mut pending_adds, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use tellit_md_render::{MdNode, TableDiffRow, TableDiffSection};

    use super::*;

    fn md_item(
        chunk_index: usize,
        kind: PreviewBlockKind,
        content: &str,
        old_line: Option<u32>,
        new_line: Option<u32>,
    ) -> PreviewRenderItem {
        PreviewRenderItem {
            chunk_index,
            block: PreviewRenderBlock::Markdown {
                kind,
                lines: alloc::vec![PreviewSourceLine {
                    content: String::from(content),
                    old_line,
                    new_line,
                }],
                force_plain: false,
            },
        }
    }

    fn code_line(
        kind: PreviewBlockKind,
        content: &str,
        old_line: Option<u32>,
        new_line: Option<u32>,
    ) -> PreviewCodeLine {
        PreviewCodeLine {
            kind,
            content: String::from(content),
            old_line,
            new_line,
        }
    }

    fn sample_table_row(kind: TableDiffRowKind, is_contextual: bool) -> TableDiffRow {
        TableDiffRow {
            kind,
            cells: alloc::vec![MdNode::TableCell {
                is_header: is_contextual,
                children: alloc::vec![MdNode::Text(String::from("x"))],
            }],
            old_line: (kind != TableDiffRowKind::Add && !is_contextual).then_some(2),
            new_line: (kind != TableDiffRowKind::Delete && !is_contextual).then_some(2),
            is_contextual,
        }
    }

    /// Verifies unchanged `Context` Markdown mirrors across Left (`context_old_decorator`, no
    /// `data-md-line`) and Right (`decorator`, with `data-md-line`).
    #[test]
    fn mirrors_context_markdown_with_disjoint_sides_and_right_line_attrs() {
        let rows = pair_preview_blocks_for_split(alloc::vec![md_item(
            0,
            PreviewBlockKind::Context,
            "Unchanged paragraph",
            Some(4),
            Some(7),
        )]);
        assert_eq!(rows.len(), 1);
        let SplitPreviewRow::Markdown {
            left: Some(left),
            right: Some(right),
        } = &rows[0]
        else {
            panic!("expected mirrored Markdown row");
        };
        assert_eq!(left.side, AnnotationSide::Old);
        assert!(left.use_context_old_decorator);
        assert!(!left.emit_line_attrs);
        assert_eq!(right.side, AnnotationSide::New);
        assert!(!right.use_context_old_decorator);
        assert!(right.emit_line_attrs);
    }

    /// Verifies adjacent Delete + Change runs pair row-for-row, uneven runs pad with None and keep
    /// `emit_line_attrs: true` on standalone Delete panes, and blank-only blocks are filtered.
    #[test]
    fn pairs_delete_and_add_runs_handles_uneven_padding_and_filters_whitespace() {
        let rows = pair_preview_blocks_for_split(alloc::vec![
            md_item(0, PreviewBlockKind::Delete, "   ", Some(1), None),
            md_item(0, PreviewBlockKind::Delete, "Old 1", Some(2), None),
            md_item(0, PreviewBlockKind::Delete, "Old 2", Some(3), None),
            md_item(0, PreviewBlockKind::Change, "New 1", None, Some(2)),
            md_item(0, PreviewBlockKind::Add, "\t", None, Some(3)),
        ]);
        assert_eq!(rows.len(), 2);

        // Row 0: paired Old 1 | New 1 -> Left suppresses data-md-line, Right emits it.
        let SplitPreviewRow::Markdown {
            left: Some(l0),
            right: Some(r0),
        } = &rows[0]
        else {
            panic!("expected paired row 0");
        };
        assert_eq!(l0.lines[0].content, "Old 1");
        assert!(!l0.emit_line_attrs);
        assert!(!l0.use_context_old_decorator);
        assert_eq!(r0.lines[0].content, "New 1");
        assert!(r0.emit_line_attrs);

        // Row 1: unpaired Old 2 | None -> Left keeps data-md-line for scroll anchor.
        let SplitPreviewRow::Markdown {
            left: Some(l1),
            right: None,
        } = &rows[1]
        else {
            panic!("expected standalone Delete row 1");
        };
        assert_eq!(l1.lines[0].content, "Old 2");
        assert!(l1.emit_line_attrs);
    }

    /// Verifies Delete in Chunk 0 never pairs with Add in Chunk 1, and Added/Deleted-only files
    /// emit single-side rows with `emit_line_attrs: true`.
    #[test]
    fn isolates_chunk_boundaries_and_handles_added_or_deleted_only_files() {
        let cross_chunk = pair_preview_blocks_for_split(alloc::vec![
            md_item(0, PreviewBlockKind::Delete, "Chunk 0 del", Some(5), None),
            md_item(1, PreviewBlockKind::Add, "Chunk 1 add", None, Some(50)),
        ]);
        assert_eq!(cross_chunk.len(), 2);
        assert!(matches!(
            &cross_chunk[0],
            SplitPreviewRow::Markdown {
                left: Some(l),
                right: None,
            } if l.emit_line_attrs && l.lines[0].content == "Chunk 0 del"
        ));
        assert!(matches!(
            &cross_chunk[1],
            SplitPreviewRow::Markdown {
                left: None,
                right: Some(r),
            } if r.emit_line_attrs && r.lines[0].content == "Chunk 1 add"
        ));
    }

    /// Verifies Mermaid blocks route to full-width MermaidDiff, mirrored Context, or single-side
    /// Added/Deleted rows.
    #[test]
    fn routes_mermaid_blocks_for_modified_context_added_and_deleted_states() {
        let modified = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::FencedCode {
                lang: Some(String::from("mermaid")),
                lines: alloc::vec![
                    code_line(PreviewBlockKind::Delete, "A-->B", Some(2), None),
                    code_line(PreviewBlockKind::Add, "A-->C", None, Some(2)),
                ],
                old_line_range: Some(SourceLineRange::new(1, 3)),
                new_line_range: Some(SourceLineRange::new(1, 3)),
                full_old_source: Some(String::from("graph TD\nA-->B")),
                full_new_source: Some(String::from("graph TD\nA-->C")),
            },
        };
        let mirrored = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::FencedCode {
                lang: Some(String::from("mermaid")),
                lines: alloc::vec![code_line(
                    PreviewBlockKind::Context,
                    "A-->B",
                    Some(10),
                    Some(10),
                )],
                old_line_range: Some(SourceLineRange::new(9, 11)),
                new_line_range: Some(SourceLineRange::new(9, 11)),
                full_old_source: Some(String::from("graph TD\nA-->B")),
                full_new_source: Some(String::from("graph TD\nA-->B")),
            },
        };
        let added = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::FencedCode {
                lang: Some(String::from("mermaid")),
                lines: alloc::vec![code_line(PreviewBlockKind::Add, "A-->B", None, Some(20))],
                old_line_range: None,
                new_line_range: Some(SourceLineRange::new(19, 21)),
                full_old_source: None,
                full_new_source: Some(String::from("graph TD\nA-->B")),
            },
        };
        let deleted = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::FencedCode {
                lang: Some(String::from("mermaid")),
                lines: alloc::vec![code_line(PreviewBlockKind::Delete, "A-->B", Some(30), None)],
                old_line_range: Some(SourceLineRange::new(29, 31)),
                new_line_range: None,
                full_old_source: Some(String::from("graph TD\nA-->B")),
                full_new_source: None,
            },
        };

        let rows = pair_preview_blocks_for_split(alloc::vec![modified, mirrored, added, deleted]);
        assert_eq!(rows.len(), 4);
        assert!(matches!(rows[0], SplitPreviewRow::MermaidDiff { .. }));
        assert!(matches!(rows[1], SplitPreviewRow::MermaidMirrored { .. }));
        assert!(matches!(
            rows[2],
            SplitPreviewRow::MermaidSingle {
                side: AnnotationSide::New,
                diff_status: Some(MermaidDiffStatus::Added),
                ..
            }
        ));
        assert!(matches!(
            rows[3],
            SplitPreviewRow::MermaidSingle {
                side: AnnotationSide::Old,
                diff_status: Some(MermaidDiffStatus::Deleted),
                ..
            }
        ));
    }

    /// Verifies dual-side Split tables span full width while single-side Delete/Add Unified tables
    /// place into LeftOnly / RightOnly columns.
    #[test]
    fn classifies_dual_side_and_single_side_tables_correctly() {
        let empty_section = TableDiffSection {
            alignments: Vec::new(),
            head_rows: Vec::new(),
            body_rows: Vec::new(),
        };
        let split_tbl = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Split {
                    before: empty_section.clone(),
                    after: empty_section,
                    notice: None,
                },
                line_range: Some(SourceLineRange::new(1, 3)),
            },
        };
        let del_tbl = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified {
                    section: TableDiffSection {
                        alignments: Vec::new(),
                        head_rows: alloc::vec![sample_table_row(TableDiffRowKind::Context, true)],
                        body_rows: alloc::vec![sample_table_row(TableDiffRowKind::Delete, false)],
                    },
                    notice: None,
                },
                line_range: Some(SourceLineRange::new(5, 5)),
            },
        };
        let add_tbl = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified {
                    section: TableDiffSection {
                        alignments: Vec::new(),
                        head_rows: alloc::vec![sample_table_row(TableDiffRowKind::Context, true)],
                        body_rows: alloc::vec![sample_table_row(TableDiffRowKind::Add, false)],
                    },
                    notice: None,
                },
                line_range: Some(SourceLineRange::new(8, 8)),
            },
        };
        let mixed_tbl = PreviewRenderItem {
            chunk_index: 0,
            block: PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified {
                    section: TableDiffSection {
                        alignments: Vec::new(),
                        head_rows: alloc::vec![sample_table_row(TableDiffRowKind::Context, false)],
                        body_rows: alloc::vec![sample_table_row(TableDiffRowKind::Context, false)],
                    },
                    notice: Some(String::from("Table separator formatting updated")),
                },
                line_range: Some(SourceLineRange::new(10, 12)),
            },
        };

        let rows =
            pair_preview_blocks_for_split(alloc::vec![split_tbl, del_tbl, add_tbl, mixed_tbl]);
        assert!(matches!(
            rows[0],
            SplitPreviewRow::Table {
                placement: SplitTablePlacement::FullWidth,
                ..
            }
        ));
        assert!(matches!(
            rows[1],
            SplitPreviewRow::Table {
                placement: SplitTablePlacement::LeftOnly,
                ..
            }
        ));
        assert!(matches!(
            rows[2],
            SplitPreviewRow::Table {
                placement: SplitTablePlacement::RightOnly,
                ..
            }
        ));
        assert!(matches!(
            rows[3],
            SplitPreviewRow::Table {
                placement: SplitTablePlacement::FullWidth,
                ..
            }
        ));
    }

    /// Verifies line-by-line code pairing mirrors Context and zips uneven Delete/Add runs cleanly.
    #[test]
    fn pairs_code_diff_lines_for_context_and_uneven_runs() {
        let lines = alloc::vec![
            code_line(PreviewBlockKind::Context, "fn main() {", Some(1), Some(1)),
            code_line(PreviewBlockKind::Delete, "let a = 1;", Some(2), None),
            code_line(PreviewBlockKind::Change, "let a = 2;", None, Some(2)),
            code_line(PreviewBlockKind::Change, "let b = 3;", None, Some(3)),
            code_line(PreviewBlockKind::Context, "}", Some(3), Some(4)),
        ];
        let paired = pair_code_diff_lines(&lines);
        assert_eq!(paired.len(), 4);
        assert_eq!(
            paired[0].left.as_ref().map(|l| l.content.as_str()),
            Some("fn main() {")
        );
        assert_eq!(
            paired[0].right.as_ref().map(|l| l.content.as_str()),
            Some("fn main() {")
        );
        assert_eq!(
            paired[1].left.as_ref().map(|l| l.content.as_str()),
            Some("let a = 1;")
        );
        assert_eq!(
            paired[1].right.as_ref().map(|l| l.content.as_str()),
            Some("let a = 2;")
        );
        assert!(paired[2].left.is_none());
        assert_eq!(
            paired[2].right.as_ref().map(|l| l.content.as_str()),
            Some("let b = 3;")
        );
        assert_eq!(
            paired[3].left.as_ref().map(|l| l.content.as_str()),
            Some("}")
        );
        assert_eq!(
            paired[3].right.as_ref().map(|l| l.content.as_str()),
            Some("}")
        );
    }
}
