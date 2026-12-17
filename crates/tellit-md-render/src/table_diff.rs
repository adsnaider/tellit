//! Diff-aware GFM table rendering for Unified and Split (Before / After) views.
//!
//! [`TableDiffBlock`] renders row-level table diffs using parsed [`MdNode::TableCell`] nodes so
//! inline Markdown formatting, links, images, and column alignments remain intact while supporting
//! optional per-row [`LeafDecorator`] annotations and `scroll_anchor`-compatible `data-md-line`
//! spans.

use alloc::string::String;
use alloc::vec::Vec;

use leptos::prelude::*;

use crate::parser::{MdNode, TableAlignment};
use crate::reactive_class::merge_reactive_class;
use crate::render::{
    AnnotationSide, LeafDecoration, LeafDecorator, LeafTarget, MarkdownLeafKind, RenderOptions,
};
use crate::table_cell::{render_empty_table_cell, render_table_cell};
use crate::{SourceLineAttrs, SourceLineRange};

/// Diff status of one row inside a [`TableDiffSection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableDiffRowKind {
    /// Unchanged row present in both revisions (or a borrowed contextual header).
    Context,
    /// Added or replacement row from the target revision.
    Add,
    /// Removed or replaced row from the base revision.
    Delete,
}

impl TableDiffRowKind {
    const fn row_class(self, is_contextual: bool, decorated: bool) -> &'static str {
        match (self, is_contextual, decorated) {
            (Self::Context, true, _) => {
                "md-diff-table-row md-diff-table-row--ctx md-diff-table-row--contextual"
            }
            (Self::Add, true, _) => {
                "md-diff-table-row md-diff-table-row--add md-diff-table-row--contextual"
            }
            (Self::Delete, true, _) => {
                "md-diff-table-row md-diff-table-row--del md-diff-table-row--contextual"
            }
            (Self::Context, false, false) => "md-diff-table-row md-diff-table-row--ctx",
            (Self::Add, false, false) => "md-diff-table-row md-diff-table-row--add",
            (Self::Delete, false, false) => "md-diff-table-row md-diff-table-row--del",
            (Self::Context, false, true) => "md-diff-table-row md-diff-table-row--ctx md-leaf-wrap",
            (Self::Add, false, true) => "md-diff-table-row md-diff-table-row--add md-leaf-wrap",
            (Self::Delete, false, true) => "md-diff-table-row md-diff-table-row--del md-leaf-wrap",
        }
    }
}

/// One header or body row rendered inside a [`TableDiffSection`].
///
/// # Examples
///
/// ```
/// use tellit_md_render::{MdNode, TableDiffRow, TableDiffRowKind};
///
/// let row = TableDiffRow {
///     kind: TableDiffRowKind::Context,
///     cells: vec![MdNode::TableCell {
///         is_header: false,
///         children: vec![MdNode::Text(String::from("value"))],
///     }],
///     old_line: Some(12),
///     new_line: Some(14),
///     is_contextual: false,
/// };
/// assert_eq!(row.display_line(), Some(14));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDiffRow {
    /// Diff status controlling row tinting, border accent, and annotation side.
    pub kind: TableDiffRowKind,
    /// Parsed cells in column order (typically [`MdNode::TableCell`] nodes).
    pub cells: Vec<MdNode>,
    /// 1-based source line number in the base revision, when present.
    pub old_line: Option<u32>,
    /// 1-based source line number in the target revision, when present.
    pub new_line: Option<u32>,
    /// `true` when this row is a borrowed contextual header for a mid-table hunk.
    ///
    /// Contextual headers render with muted styling, omit `data-md-line` attributes, and never
    /// invoke [`LeafDecorator`] so multiple hunks in one table cannot duplicate leaf IDs.
    pub is_contextual: bool,
}

impl TableDiffRow {
    /// Returns the preferred 1-based display line (`new_line` if present, otherwise `old_line`).
    #[must_use]
    pub const fn display_line(&self) -> Option<u32> {
        match self.new_line {
            Some(line) => Some(line),
            None => self.old_line,
        }
    }
}

/// One complete table fragment (alignments, header rows, and body rows) for [`TableDiffBlock`].
///
/// # Examples
///
/// ```
/// use tellit_md_render::{MdNode, TableAlignment, TableDiffRow, TableDiffRowKind, TableDiffSection};
///
/// let section = TableDiffSection {
///     alignments: vec![TableAlignment::Left, TableAlignment::Right],
///     head_rows: vec![TableDiffRow {
///         kind: TableDiffRowKind::Context,
///         cells: vec![MdNode::TableCell {
///             is_header: true,
///             children: vec![MdNode::Text(String::from("Col"))],
///         }],
///         old_line: Some(1),
///         new_line: Some(1),
///         is_contextual: true,
///     }],
///     body_rows: Vec::new(),
/// };
/// assert_eq!(section.col_count(), 2);
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDiffSection {
    /// Per-column alignments parsed from the table delimiter row.
    pub alignments: Vec<TableAlignment>,
    /// Header rows rendered inside `<thead>`.
    pub head_rows: Vec<TableDiffRow>,
    /// Body rows rendered inside `<tbody>`.
    pub body_rows: Vec<TableDiffRow>,
}

impl TableDiffSection {
    /// Returns the rendered column count (at least `1`), covering both `alignments` and every row.
    #[must_use]
    pub fn col_count(&self) -> usize {
        let head_max = self
            .head_rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0);
        let body_max = self
            .body_rows
            .iter()
            .map(|row| row.cells.len())
            .max()
            .unwrap_or(0);
        self.alignments.len().max(head_max).max(body_max).max(1)
    }
}

/// Visual arrangement for [`TableDiffMode::Split`] panes inside [`TableDiffBlock`].
///
/// # Examples
///
/// ```
/// use tellit_md_render::TableSplitLayout;
///
/// assert_eq!(TableSplitLayout::default(), TableSplitLayout::Stacked);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableSplitLayout {
    /// Full-width Before pane stacked vertically above the After pane (used in Unified mode when
    /// column counts differ).
    #[default]
    Stacked,
    /// Side-by-side Before and After panes in a 2-column grid (collapses to 1 column on narrow
    /// viewports).
    SideBySide,
}

/// Layout mode for [`TableDiffBlock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableDiffMode {
    /// Single unified diff table when base and target share the same column count (or only one
    /// side is present).
    Unified {
        /// Unified table rows and column alignments.
        section: TableDiffSection,
        /// Optional banner text (for example, alignment or delimiter formatting changes).
        notice: Option<String>,
    },
    /// Before and After tables arranged according to [`TableSplitLayout`].
    Split {
        /// Base revision rows scoped to the diff hunk.
        before: TableDiffSection,
        /// Target revision rows scoped to the diff hunk.
        after: TableDiffSection,
        /// Optional banner text describing the structural change.
        notice: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowRenderMode {
    Unified,
    SplitBefore,
    SplitAfter,
}

fn single_line_range(line: u32) -> SourceLineRange {
    SourceLineRange::new(line, line)
}

fn row_data_line_range(row: &TableDiffRow, mode: RowRenderMode) -> Option<SourceLineRange> {
    if row.is_contextual {
        return None;
    }
    match mode {
        RowRenderMode::Unified => row.display_line().map(single_line_range),
        RowRenderMode::SplitBefore => None,
        RowRenderMode::SplitAfter => row.new_line.map(single_line_range),
    }
}

fn row_leaf_target(
    row: &TableDiffRow,
    kind: MarkdownLeafKind,
    mode: RowRenderMode,
) -> Option<LeafTarget> {
    if row.is_contextual {
        return None;
    }
    match mode {
        RowRenderMode::Unified => match row.kind {
            TableDiffRowKind::Delete => Some(LeafTarget {
                kind,
                side: AnnotationSide::Old,
                range: row.old_line.map(single_line_range),
                old_range: None,
            }),
            TableDiffRowKind::Add => Some(LeafTarget {
                kind,
                side: AnnotationSide::New,
                range: row.new_line.map(single_line_range),
                old_range: None,
            }),
            TableDiffRowKind::Context => Some(LeafTarget {
                kind,
                side: AnnotationSide::New,
                range: row.new_line.map(single_line_range),
                old_range: row.old_line.map(single_line_range),
            }),
        },
        RowRenderMode::SplitBefore => Some(LeafTarget {
            kind,
            side: AnnotationSide::Old,
            range: row.old_line.map(single_line_range),
            old_range: None,
        }),
        RowRenderMode::SplitAfter => Some(LeafTarget {
            kind,
            side: AnnotationSide::New,
            range: row.new_line.map(single_line_range),
            old_range: None,
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SplitPaneLabels {
    before: String,
    after: String,
}

fn format_pane_label(prefix: &str, col_count: usize) -> String {
    let unit = if col_count == 1 { "column" } else { "columns" };
    alloc::format!("{prefix} ({col_count} {unit})")
}

fn format_split_pane_labels(
    before_cols: usize,
    after_cols: usize,
    split_layout: TableSplitLayout,
) -> SplitPaneLabels {
    if split_layout == TableSplitLayout::SideBySide && before_cols == after_cols {
        SplitPaneLabels {
            before: String::from("Before"),
            after: String::from("After"),
        }
    } else {
        SplitPaneLabels {
            before: format_pane_label("Before", before_cols),
            after: format_pane_label("After", after_cols),
        }
    }
}

fn select_row_decorator<'a>(
    row_kind: TableDiffRowKind,
    mode: RowRenderMode,
    decorator: Option<&'a LeafDecorator>,
    context_old_decorator: Option<&'a LeafDecorator>,
) -> Option<&'a LeafDecorator> {
    if mode == RowRenderMode::SplitBefore && row_kind == TableDiffRowKind::Context {
        context_old_decorator.or(decorator)
    } else {
        decorator
    }
}

#[derive(Clone, Copy)]
struct DiffSectionCtx<'a> {
    alignments: &'a [TableAlignment],
    col_count: usize,
    mode: RowRenderMode,
    options: &'a RenderOptions,
    decorator: Option<&'a LeafDecorator>,
    context_old_decorator: Option<&'a LeafDecorator>,
}

fn render_diff_row(row: TableDiffRow, is_header: bool, ctx: DiffSectionCtx<'_>) -> AnyView {
    let leaf_kind = if is_header {
        MarkdownLeafKind::TableHeadRow
    } else {
        MarkdownLeafKind::TableBodyRow
    };
    let row_attrs = SourceLineAttrs::from_range(row_data_line_range(&row, ctx.mode));
    let active_decorator =
        select_row_decorator(row.kind, ctx.mode, ctx.decorator, ctx.context_old_decorator);
    let decoration = active_decorator
        .and_then(|dec| row_leaf_target(&row, leaf_kind, ctx.mode).and_then(|target| dec(target)));

    let Some(LeafDecoration {
        action,
        below,
        extra_class,
    }) = decoration
    else {
        let row_cls = row.kind.row_class(row.is_contextual, false);
        let mut cells_iter = row.cells.into_iter();
        let rendered_cells = (0..ctx.col_count)
            .map(|idx| {
                let align = ctx.alignments.get(idx).copied();
                match cells_iter.next() {
                    Some(cell) => render_table_cell(cell, is_header, align, None, ctx.options),
                    None => render_empty_table_cell(is_header, align, None),
                }
            })
            .collect_view();
        return view! {
            <tr class=row_cls data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                {rendered_cells}
            </tr>
        }
        .into_any();
    };

    let mut action_slot = action;
    let mut cells_iter = row.cells.into_iter();
    let rendered_cells = (0..ctx.col_count)
        .map(|idx| {
            let align = ctx.alignments.get(idx).copied();
            let cell_action = if idx == 0 { action_slot.take() } else { None };
            match cells_iter.next() {
                Some(cell) => render_table_cell(cell, is_header, align, cell_action, ctx.options),
                None => render_empty_table_cell(is_header, align, cell_action),
            }
        })
        .collect_view();

    let base_cls = row.kind.row_class(row.is_contextual, true);
    let row_cls = merge_reactive_class(base_cls, extra_class);
    let col_count = ctx.col_count;
    view! {
        <>
            <tr class=row_cls data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                {rendered_cells}
            </tr>
            {below.map(|render_below| {
                move || {
                    render_below().map(|content| {
                        view! {
                            <tr class="md-inline-comment-row">
                                <td colspan=col_count>{content}</td>
                            </tr>
                        }
                    })
                }
            })}
        </>
    }
    .into_any()
}

fn render_diff_section(
    section: TableDiffSection,
    mode: RowRenderMode,
    options: &RenderOptions,
    decorator: Option<&LeafDecorator>,
    context_old_decorator: Option<&LeafDecorator>,
) -> AnyView {
    let col_count = section.col_count();
    let alignments = section.alignments;
    let has_head = !section.head_rows.is_empty();
    let has_body = !section.body_rows.is_empty();
    let ctx = DiffSectionCtx {
        alignments: &alignments,
        col_count,
        mode,
        options,
        decorator,
        context_old_decorator,
    };

    let head_view = has_head.then(|| {
        let rows = section
            .head_rows
            .into_iter()
            .map(|row| render_diff_row(row, true, ctx))
            .collect_view();
        view! { <thead>{rows}</thead> }
    });

    let body_view = has_body.then(|| {
        let rows = section
            .body_rows
            .into_iter()
            .map(|row| render_diff_row(row, false, ctx))
            .collect_view();
        view! { <tbody>{rows}</tbody> }
    });

    view! {
        <div class="md-table-wrap">
            <table class="md-table md-diff-table">
                {head_view}
                {body_view}
            </table>
        </div>
    }
    .into_any()
}

/// Renders a diff-aware GFM table in unified row-diff mode or Before / After split mode.
///
/// Contextual headers (`is_contextual: true`) and Split `Before` rows omit `data-md-line`
/// attributes so scroll-anchor restoration tracks target-side positions cleanly. Contextual
/// headers also skip `decorator` so multiple hunks within one table never register duplicate leaf
/// IDs, and Split `After` rows pass `old_range: None` so unchanged rows never duplicate base-side
/// leaf coordinates across both panes.
///
/// When `context_old_decorator` is provided, `Split` `Before` `Context` rows use it instead of
/// `decorator` (allowing hosts to render existing `Old` threads on unchanged Left rows without
/// showing a duplicate `+` button).
#[component]
pub fn TableDiffBlock(
    mode: TableDiffMode,
    #[prop(optional)] options: RenderOptions,
    #[prop(default = None)] decorator: Option<LeafDecorator>,
    #[prop(default = None)] context_old_decorator: Option<LeafDecorator>,
    #[prop(default = TableSplitLayout::Stacked)] split_layout: TableSplitLayout,
    #[prop(default = None)] line_range: Option<SourceLineRange>,
) -> impl IntoView {
    let wrap_attrs = SourceLineAttrs::from_range(line_range);
    let dec_ref = decorator.as_ref();
    let ctx_old_dec_ref = context_old_decorator.as_ref();

    match mode {
        TableDiffMode::Unified { section, notice } => {
            let table_view =
                render_diff_section(section, RowRenderMode::Unified, &options, dec_ref, None);
            view! {
                <div
                    class="md-diff-table-wrap"
                    data-md-line=wrap_attrs.start
                    data-md-line-end=wrap_attrs.end
                >
                    {notice.map(|msg| view! { <div class="md-diff-table__notice">{msg}</div> })}
                    {table_view}
                </div>
            }
            .into_any()
        }
        TableDiffMode::Split {
            before,
            after,
            notice,
        } => {
            let labels =
                format_split_pane_labels(before.col_count(), after.col_count(), split_layout);
            let before_view = render_diff_section(
                before,
                RowRenderMode::SplitBefore,
                &options,
                dec_ref,
                ctx_old_dec_ref,
            );
            let after_view =
                render_diff_section(after, RowRenderMode::SplitAfter, &options, dec_ref, None);
            let panes = view! {
                <>
                    <div class="md-diff-table__pane md-diff-table__pane--before">
                        <div class="md-diff-table__pane-label">{labels.before}</div>
                        {before_view}
                    </div>
                    <div class="md-diff-table__pane md-diff-table__pane--after">
                        <div class="md-diff-table__pane-label">{labels.after}</div>
                        {after_view}
                    </div>
                </>
            };
            let body = match split_layout {
                TableSplitLayout::Stacked => panes.into_any(),
                TableSplitLayout::SideBySide => {
                    view! { <div class="md-diff-table__grid">{panes}</div> }.into_any()
                }
            };
            view! {
                <div
                    class="md-diff-table-wrap md-diff-table-wrap--split"
                    data-md-line=wrap_attrs.start
                    data-md-line-end=wrap_attrs.end
                >
                    {notice.map(|msg| view! { <div class="md-diff-table__notice">{msg}</div> })}
                    {body}
                </div>
            }
            .into_any()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cell(is_header: bool, text: &str) -> MdNode {
        MdNode::TableCell {
            is_header,
            children: alloc::vec![MdNode::Text(String::from(text))],
        }
    }

    /// Verifies `col_count` spans alignments, header rows, and body rows with a minimum of 1.
    #[test]
    fn section_col_count_covers_alignments_and_rows() {
        let empty = TableDiffSection {
            alignments: Vec::new(),
            head_rows: Vec::new(),
            body_rows: Vec::new(),
        };
        assert_eq!(empty.col_count(), 1);

        let wider_body = TableDiffSection {
            alignments: alloc::vec![TableAlignment::Left, TableAlignment::Center],
            head_rows: alloc::vec![TableDiffRow {
                kind: TableDiffRowKind::Context,
                cells: alloc::vec![sample_cell(true, "A")],
                old_line: Some(1),
                new_line: Some(1),
                is_contextual: false,
            }],
            body_rows: alloc::vec![TableDiffRow {
                kind: TableDiffRowKind::Add,
                cells: alloc::vec![
                    sample_cell(false, "1"),
                    sample_cell(false, "2"),
                    sample_cell(false, "3"),
                ],
                old_line: None,
                new_line: Some(3),
                is_contextual: false,
            }],
        };
        assert_eq!(wider_body.col_count(), 3);

        let wider_alignments = TableDiffSection {
            alignments: alloc::vec![
                TableAlignment::None,
                TableAlignment::Left,
                TableAlignment::Right,
                TableAlignment::Center,
            ],
            head_rows: Vec::new(),
            body_rows: Vec::new(),
        };
        assert_eq!(wider_alignments.col_count(), 4);
    }

    /// Verifies `display_line` prefers `new_line` and falls back to `old_line`.
    #[test]
    fn row_display_line_prefers_new_then_old() {
        let both = TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: Vec::new(),
            old_line: Some(5),
            new_line: Some(7),
            is_contextual: false,
        };
        assert_eq!(both.display_line(), Some(7));

        let deleted = TableDiffRow {
            kind: TableDiffRowKind::Delete,
            cells: Vec::new(),
            old_line: Some(5),
            new_line: None,
            is_contextual: false,
        };
        assert_eq!(deleted.display_line(), Some(5));

        let unmapped = TableDiffRow {
            kind: TableDiffRowKind::Add,
            cells: Vec::new(),
            old_line: None,
            new_line: None,
            is_contextual: false,
        };
        assert_eq!(unmapped.display_line(), None);
    }

    /// Verifies Unified mode assigns exact leaf targets and omits `data-md-line` / decorator on
    /// contextual headers.
    #[test]
    fn unified_row_targets_and_data_lines_respect_contextual_and_diff_kinds() {
        let contextual = TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: alloc::vec![sample_cell(true, "Key")],
            old_line: Some(1),
            new_line: Some(1),
            is_contextual: true,
        };
        assert_eq!(
            row_data_line_range(&contextual, RowRenderMode::Unified),
            None
        );
        assert_eq!(
            row_leaf_target(
                &contextual,
                MarkdownLeafKind::TableHeadRow,
                RowRenderMode::Unified
            ),
            None
        );

        let ctx_row = TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: alloc::vec![sample_cell(false, "a")],
            old_line: Some(10),
            new_line: Some(12),
            is_contextual: false,
        };
        assert_eq!(
            row_data_line_range(&ctx_row, RowRenderMode::Unified),
            Some(SourceLineRange::new(12, 12))
        );
        assert_eq!(
            row_leaf_target(
                &ctx_row,
                MarkdownLeafKind::TableBodyRow,
                RowRenderMode::Unified
            ),
            Some(LeafTarget {
                kind: MarkdownLeafKind::TableBodyRow,
                side: AnnotationSide::New,
                range: Some(SourceLineRange::new(12, 12)),
                old_range: Some(SourceLineRange::new(10, 10)),
            })
        );

        let del_row = TableDiffRow {
            kind: TableDiffRowKind::Delete,
            cells: alloc::vec![sample_cell(false, "old")],
            old_line: Some(11),
            new_line: None,
            is_contextual: false,
        };
        assert_eq!(
            row_data_line_range(&del_row, RowRenderMode::Unified),
            Some(SourceLineRange::new(11, 11))
        );
        assert_eq!(
            row_leaf_target(
                &del_row,
                MarkdownLeafKind::TableBodyRow,
                RowRenderMode::Unified
            ),
            Some(LeafTarget {
                kind: MarkdownLeafKind::TableBodyRow,
                side: AnnotationSide::Old,
                range: Some(SourceLineRange::new(11, 11)),
                old_range: None,
            })
        );

        let add_row = TableDiffRow {
            kind: TableDiffRowKind::Add,
            cells: alloc::vec![sample_cell(false, "new")],
            old_line: None,
            new_line: Some(13),
            is_contextual: false,
        };
        assert_eq!(
            row_data_line_range(&add_row, RowRenderMode::Unified),
            Some(SourceLineRange::new(13, 13))
        );
        assert_eq!(
            row_leaf_target(
                &add_row,
                MarkdownLeafKind::TableBodyRow,
                RowRenderMode::Unified
            ),
            Some(LeafTarget {
                kind: MarkdownLeafKind::TableBodyRow,
                side: AnnotationSide::New,
                range: Some(SourceLineRange::new(13, 13)),
                old_range: None,
            })
        );
    }

    /// Verifies Split panes omit `data-md-line` on Before rows and never duplicate `old_range` on
    /// After rows.
    #[test]
    fn split_panes_enforce_scroll_anchor_and_unique_leaf_invariants() {
        let ctx_row = TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: alloc::vec![sample_cell(false, "same")],
            old_line: Some(4),
            new_line: Some(6),
            is_contextual: false,
        };
        assert_eq!(
            row_data_line_range(&ctx_row, RowRenderMode::SplitBefore),
            None
        );
        assert_eq!(
            row_leaf_target(
                &ctx_row,
                MarkdownLeafKind::TableBodyRow,
                RowRenderMode::SplitBefore
            ),
            Some(LeafTarget {
                kind: MarkdownLeafKind::TableBodyRow,
                side: AnnotationSide::Old,
                range: Some(SourceLineRange::new(4, 4)),
                old_range: None,
            })
        );

        assert_eq!(
            row_data_line_range(&ctx_row, RowRenderMode::SplitAfter),
            Some(SourceLineRange::new(6, 6))
        );
        assert_eq!(
            row_leaf_target(
                &ctx_row,
                MarkdownLeafKind::TableBodyRow,
                RowRenderMode::SplitAfter
            ),
            Some(LeafTarget {
                kind: MarkdownLeafKind::TableBodyRow,
                side: AnnotationSide::New,
                range: Some(SourceLineRange::new(6, 6)),
                old_range: None,
            })
        );

        let contextual = TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: alloc::vec![sample_cell(true, "Header")],
            old_line: Some(1),
            new_line: Some(1),
            is_contextual: true,
        };
        assert_eq!(
            row_data_line_range(&contextual, RowRenderMode::SplitBefore),
            None
        );
        assert_eq!(
            row_data_line_range(&contextual, RowRenderMode::SplitAfter),
            None
        );
        assert_eq!(
            row_leaf_target(
                &contextual,
                MarkdownLeafKind::TableHeadRow,
                RowRenderMode::SplitBefore
            ),
            None
        );
        assert_eq!(
            row_leaf_target(
                &contextual,
                MarkdownLeafKind::TableHeadRow,
                RowRenderMode::SplitAfter
            ),
            None
        );
    }

    /// Verifies row CSS classes and singular/plural Split pane labels.
    #[test]
    fn formats_row_classes_and_split_pane_labels() {
        assert_eq!(
            TableDiffRowKind::Context.row_class(true, false),
            "md-diff-table-row md-diff-table-row--ctx md-diff-table-row--contextual"
        );
        assert_eq!(
            TableDiffRowKind::Add.row_class(false, true),
            "md-diff-table-row md-diff-table-row--add md-leaf-wrap"
        );
        assert_eq!(
            TableDiffRowKind::Delete.row_class(false, false),
            "md-diff-table-row md-diff-table-row--del"
        );
        assert_eq!(format_pane_label("Before", 1), "Before (1 column)");
        assert_eq!(format_pane_label("After", 4), "After (4 columns)");
        assert_eq!(
            format_split_pane_labels(3, 3, TableSplitLayout::SideBySide),
            SplitPaneLabels {
                before: String::from("Before"),
                after: String::from("After"),
            }
        );
        assert_eq!(
            format_split_pane_labels(2, 3, TableSplitLayout::SideBySide),
            SplitPaneLabels {
                before: String::from("Before (2 columns)"),
                after: String::from("After (3 columns)"),
            }
        );
        assert_eq!(
            format_split_pane_labels(2, 2, TableSplitLayout::Stacked),
            SplitPaneLabels {
                before: String::from("Before (2 columns)"),
                after: String::from("After (2 columns)"),
            }
        );
    }

    /// Verifies `context_old_decorator` applies exclusively to `SplitBefore` `Context` rows and
    /// falls back to `decorator` when absent.
    #[test]
    fn selects_context_old_decorator_only_for_split_before_context_rows() {
        use alloc::sync::Arc;
        use core::sync::atomic::{AtomicUsize, Ordering};

        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ctx_hits = Arc::new(AtomicUsize::new(0));

        let p_counter = primary_hits.clone();
        let primary: LeafDecorator = Arc::new(move |_| {
            p_counter.fetch_add(1, Ordering::Relaxed);
            None
        });
        let c_counter = ctx_hits.clone();
        let ctx_old: LeafDecorator = Arc::new(move |_| {
            c_counter.fetch_add(1, Ordering::Relaxed);
            None
        });

        let dummy_target = LeafTarget {
            kind: MarkdownLeafKind::TableBodyRow,
            side: AnnotationSide::Old,
            range: Some(SourceLineRange::new(1, 1)),
            old_range: None,
        };

        // SplitBefore + Context routes to context_old_decorator when provided.
        let picked = select_row_decorator(
            TableDiffRowKind::Context,
            RowRenderMode::SplitBefore,
            Some(&primary),
            Some(&ctx_old),
        );
        let _ = picked.unwrap()(dummy_target);
        assert_eq!(ctx_hits.load(Ordering::Relaxed), 1);
        assert_eq!(primary_hits.load(Ordering::Relaxed), 0);

        // SplitBefore + Context falls back to primary when context_old_decorator is None.
        let fallback = select_row_decorator(
            TableDiffRowKind::Context,
            RowRenderMode::SplitBefore,
            Some(&primary),
            None,
        );
        let _ = fallback.unwrap()(dummy_target);
        assert_eq!(primary_hits.load(Ordering::Relaxed), 1);

        // SplitBefore + Delete, SplitAfter + Context, and Unified + Context always use primary.
        for (kind, mode) in [
            (TableDiffRowKind::Delete, RowRenderMode::SplitBefore),
            (TableDiffRowKind::Context, RowRenderMode::SplitAfter),
            (TableDiffRowKind::Add, RowRenderMode::SplitAfter),
            (TableDiffRowKind::Context, RowRenderMode::Unified),
        ] {
            let dec = select_row_decorator(kind, mode, Some(&primary), Some(&ctx_old));
            let _ = dec.unwrap()(dummy_target);
        }
        assert_eq!(primary_hits.load(Ordering::Relaxed), 5);
        assert_eq!(ctx_hits.load(Ordering::Relaxed), 1);
    }
}
