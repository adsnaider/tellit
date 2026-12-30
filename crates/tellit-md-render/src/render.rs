//! Leptos view rendering for parsed [`MdNode`] trees and full Markdown documents.
//!
//! Use [`MarkdownDocument`] to render a complete Markdown document (including leading YAML
//! frontmatter, syntax-highlighted code blocks, and interactive Mermaid diagrams), or call
//! [`render_markdown_with_offset`], [`render_markdown_with_table`], or
//! [`render_markdown_with_table_annotated`] for custom layouts such as diff hunks.
//!
//! Host applications can optionally pass a [`LeafDecorator`] to attach interactive controls,
//! reactive highlights, and inline content beneath individual Markdown leaves without coupling
//! `tellit-md-render` to any review or commenting domain.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use leptos::prelude::*;

use crate::frontmatter::{FrontmatterSnapshotTable, extract_frontmatter};
use crate::mermaid::{MermaidDiagramBlock, is_mermaid_lang};
use crate::parser::{
    LineMapper, MdNode, TableAlignment, parse_markdown, range_from_line_numbers,
    tight_list_item_leading_range,
};
use crate::reactive_class::merge_reactive_class;
use crate::syntax::{highlight_code_block, render_tokens_view};
use crate::table_cell::render_table_cell;
use crate::url::{UrlKind, is_external_http_url, resolve_url};
use crate::{SourceLineAttrs, SourceLineRange};

/// Structural category of an annotatable Markdown leaf passed to a [`LeafDecorator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarkdownLeafKind {
    /// ATX or Setext heading (`h1`..`h6`).
    Heading,
    /// Paragraph block.
    Paragraph,
    /// Tight list item or the leading inline line(s) before a nested block inside a tight item.
    ListItem,
    /// GFM table header row (`<thead><tr>`).
    TableHeadRow,
    /// GFM table body row (`<tbody><tr>`).
    TableBodyRow,
    /// Single source line inside a non-Mermaid code block or Mermaid source diff.
    CodeLine,
    /// Rendered Mermaid diagram block or Before/After comparison pane.
    MermaidDiagram,
    /// Horizontal thematic break (`<hr>`).
    Rule,
    /// Footnote definition block.
    FootnoteDef,
    /// Single YAML frontmatter key row (or one side of a frontmatter diff row).
    FrontmatterRow,
}

/// Revision side represented by an annotated Markdown leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum AnnotationSide {
    /// Target / head revision (or standalone document in single-file viewers).
    #[default]
    New,
    /// Base / parent revision (deleted blocks, Before panes, or deleted file snapshots).
    Old,
}

/// Source coordinates identifying one annotatable Markdown leaf passed to a [`LeafDecorator`].
///
/// # Examples
///
/// ```
/// use tellit_md_render::{AnnotationSide, LeafTarget, MarkdownLeafKind, SourceLineRange};
///
/// let target = LeafTarget {
///     kind: MarkdownLeafKind::Paragraph,
///     side: AnnotationSide::New,
///     range: Some(SourceLineRange::new(10, 12)),
///     old_range: Some(SourceLineRange::new(8, 10)),
/// };
/// assert_eq!(target.range, Some(SourceLineRange::new(10, 12)));
/// assert_eq!(target.old_range, Some(SourceLineRange::new(8, 10)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LeafTarget {
    /// Structural category of the leaf.
    pub kind: MarkdownLeafKind,
    /// Primary revision side for new annotations created on this leaf.
    pub side: AnnotationSide,
    /// Primary 1-based source line span for this leaf on `side`, when available.
    pub range: Option<SourceLineRange>,
    /// Optional 1-based base-revision line span for unchanged `Context` leaves present on both sides.
    pub old_range: Option<SourceLineRange>,
}

/// Reactive closure rendering optional inline content beneath a decorated leaf.
///
/// Evaluated inside a fine-grained reactive scope per leaf so host UI state changes never re-parse
/// Markdown or re-render Mermaid SVGs. Returning `None` omits the surrounding wrapper (including
/// sibling `<tr class="md-inline-comment-row">` elements in tables and frontmatter).
pub type BelowRenderer = Arc<dyn Fn() -> Option<AnyView> + Send + Sync>;

/// Optional visual and interactive decorations attached to one rendered Markdown leaf.
#[derive(Default)]
pub struct LeafDecoration {
    /// Optional trigger element (such as a hover `+` button) placed in the leaf's action slot.
    pub action: Option<AnyView>,
    /// Optional reactive content rendered immediately below the leaf.
    pub below: Option<BelowRenderer>,
    /// Optional reactive CSS class string appended to the leaf wrapper.
    pub extra_class: Option<Signal<String>>,
}

/// Host-supplied callback decorating annotatable Markdown leaves without coupling `tellit-md-render`
/// to any host application crate.
pub type LeafDecorator = Arc<dyn Fn(LeafTarget) -> Option<LeafDecoration> + Send + Sync>;

/// Configuration controlling URL rewriting and heading anchor generation during Markdown rendering.
///
/// # Examples
///
/// ```
/// use tellit_md_render::RenderOptions;
///
/// let opts = RenderOptions {
///     asset_base_url: Some(String::from("/api/assets/")),
///     asset_cache_bust: Some(String::from("4")),
///     heading_ids: true,
/// };
/// assert!(opts.heading_ids);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderOptions {
    /// Optional base URL prefix (such as `"/api/assets/"`) for rewriting local relative links and images.
    pub asset_base_url: Option<String>,
    /// Optional cache-busting token appended as `v=<token>` to resolved local image URLs.
    pub asset_cache_bust: Option<String>,
    /// Whether to emit deduplicated GitHub-style `id` attributes on rendered headings.
    pub heading_ids: bool,
}

/// Parameters for [`render_markdown_annotated`] when rendering line-mapped Markdown diff slices.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{AnnotatedTableRender, AnnotationSide, RenderOptions};
///
/// let lines = [Some(10), Some(11)];
/// let opts = RenderOptions::default();
/// let params = AnnotatedTableRender {
///     markdown: "Hello\nworld",
///     line_numbers: &lines,
///     old_line_numbers: None,
///     side: AnnotationSide::Old,
///     options: &opts,
///     decorator: None,
///     emit_line_attrs: false,
/// };
/// assert!(!params.emit_line_attrs);
/// ```
pub struct AnnotatedTableRender<'a> {
    /// Markdown source slice to parse and render.
    pub markdown: &'a str,
    /// Per-line 1-based source line numbers mapped to `side`.
    pub line_numbers: &'a [Option<u32>],
    /// Optional parallel base-revision line numbers for `Context` blocks present on both sides.
    pub old_line_numbers: Option<&'a [Option<u32>]>,
    /// Primary revision side for leaf annotations.
    pub side: AnnotationSide,
    /// URL rewriting and heading slug options.
    pub options: &'a RenderOptions,
    /// Optional host leaf decorator callback.
    pub decorator: Option<LeafDecorator>,
    /// Whether to emit `data-md-line` / `data-md-line-end` HTML attributes on rendered blocks.
    ///
    /// Set to `false` on mirrored or split Left (`Before`) panes so scroll-anchor restoration
    /// deterministically tracks Right (`After`) target lines while preserving [`LeafTarget::range`].
    pub emit_line_attrs: bool,
}

#[derive(Clone, Copy)]
struct RenderContext<'a> {
    options: &'a RenderOptions,
    side: AnnotationSide,
    primary_lines: Option<&'a [Option<u32>]>,
    old_lines: Option<&'a [Option<u32>]>,
    decorator: Option<&'a LeafDecorator>,
    emit_line_attrs: bool,
}

impl<'a> RenderContext<'a> {
    fn plain(options: &'a RenderOptions) -> Self {
        Self {
            options,
            side: AnnotationSide::New,
            primary_lines: None,
            old_lines: None,
            decorator: None,
            emit_line_attrs: true,
        }
    }

    fn without_decorator(self) -> Self {
        Self {
            decorator: None,
            ..self
        }
    }

    fn line_attrs(self, range: Option<SourceLineRange>) -> SourceLineAttrs {
        if self.emit_line_attrs {
            SourceLineAttrs::from_range(range)
        } else {
            SourceLineAttrs::from_range(None)
        }
    }

    fn map_old_range(self, primary: Option<SourceLineRange>) -> Option<SourceLineRange> {
        let primary_lines = self.primary_lines?;
        let old_lines = self.old_lines?;
        map_primary_range_to_old(primary, primary_lines, old_lines)
    }

    fn decorate(
        self,
        kind: MarkdownLeafKind,
        range: Option<SourceLineRange>,
    ) -> Option<LeafDecoration> {
        let dec = self.decorator?;
        let old_range = self.map_old_range(range);
        dec(LeafTarget {
            kind,
            side: self.side,
            range,
            old_range,
        })
    }
}

fn map_primary_range_to_old(
    primary: Option<SourceLineRange>,
    primary_lines: &[Option<u32>],
    old_lines: &[Option<u32>],
) -> Option<SourceLineRange> {
    let range = primary?;
    if old_lines.is_empty() {
        return None;
    }
    let mut first_idx: Option<usize> = None;
    let mut last_idx: Option<usize> = None;
    for (idx, line_opt) in primary_lines.iter().enumerate() {
        if let Some(n) = line_opt
            && *n >= range.start
            && *n <= range.end
        {
            if first_idx.is_none() {
                first_idx = Some(idx);
            }
            last_idx = Some(idx);
        }
    }
    let (start_idx, end_idx) = (first_idx?, last_idx?);
    let clamped_end = end_idx.min(old_lines.len() - 1);
    if start_idx > clamped_end {
        return None;
    }
    range_from_line_numbers(&old_lines[start_idx..=clamped_end])
}

fn wrap_decorated_block(leaf: AnyView, decoration: Option<LeafDecoration>) -> AnyView {
    let Some(LeafDecoration {
        action,
        below,
        extra_class,
    }) = decoration
    else {
        return leaf;
    };
    let wrap_class = merge_reactive_class("md-leaf-wrap", extra_class);
    view! {
        <>
            <div class=wrap_class>
                {leaf}
                {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
            </div>
            {below.map(|render_below| {
                move || render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
            })}
        </>
    }
    .into_any()
}

/// Renders a pre-parsed [`MdNode`] slice into Leptos views using `options`.
#[must_use]
pub fn render_markdown_nodes(nodes: Vec<MdNode>, options: &RenderOptions) -> AnyView {
    render_nodes_with_ctx(nodes, RenderContext::plain(options))
}

/// Parses and renders a contiguous Markdown document slice starting after `line_offset` lines.
#[must_use]
pub fn render_markdown_with_offset(
    markdown: &str,
    line_offset: u32,
    options: &RenderOptions,
) -> AnyView {
    let nodes = parse_markdown(
        markdown,
        LineMapper::Offset(line_offset),
        options.heading_ids,
    );
    render_markdown_nodes(nodes, options)
}

/// Parses and renders a Markdown slice whose lines map to explicit 1-based numbers in `line_numbers`.
#[must_use]
pub fn render_markdown_with_table(
    markdown: &str,
    line_numbers: &[Option<u32>],
    options: &RenderOptions,
) -> AnyView {
    render_markdown_with_table_annotated(
        markdown,
        line_numbers,
        None,
        AnnotationSide::New,
        options,
        None,
    )
}

/// Parses and renders a line-mapped Markdown slice with configurable leaf annotations and
/// optional `data-md-line` attribute emission.
#[must_use]
pub fn render_markdown_annotated(params: AnnotatedTableRender<'_>) -> AnyView {
    let nodes = parse_markdown(
        params.markdown,
        LineMapper::Table(params.line_numbers),
        params.options.heading_ids,
    );
    let ctx = RenderContext {
        options: params.options,
        side: params.side,
        primary_lines: Some(params.line_numbers),
        old_lines: params.old_line_numbers,
        decorator: params.decorator.as_ref(),
        emit_line_attrs: params.emit_line_attrs,
    };
    render_nodes_with_ctx(nodes, ctx)
}

/// Parses and renders a Markdown slice whose lines map to explicit 1-based numbers in
/// `line_numbers`, optionally invoking `decorator` on every structural leaf.
///
/// For unchanged `Context` diff blocks that exist in both revisions, pass the parallel base
/// revision line numbers in `old_line_numbers` so each [`LeafTarget`] also receives
/// [`LeafTarget::old_range`].
#[must_use]
pub fn render_markdown_with_table_annotated(
    markdown: &str,
    line_numbers: &[Option<u32>],
    old_line_numbers: Option<&[Option<u32>]>,
    side: AnnotationSide,
    options: &RenderOptions,
    decorator: Option<LeafDecorator>,
) -> AnyView {
    render_markdown_annotated(AnnotatedTableRender {
        markdown,
        line_numbers,
        old_line_numbers,
        side,
        options,
        decorator,
        emit_line_attrs: true,
    })
}

fn render_nodes_with_ctx(nodes: Vec<MdNode>, ctx: RenderContext<'_>) -> AnyView {
    nodes
        .into_iter()
        .map(|node| render_single_node(node, ctx))
        .collect_view()
        .into_any()
}

fn render_single_node(node: MdNode, ctx: RenderContext<'_>) -> AnyView {
    match node {
        MdNode::Heading {
            level,
            id,
            children,
            line_range,
        } => {
            let inner = render_nodes_with_ctx(children, ctx.without_decorator());
            let attrs = ctx.line_attrs(line_range);
            let heading = match level {
                1 => view! { <h1 class="md-h md-h1" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h1> }.into_any(),
                2 => view! { <h2 class="md-h md-h2" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h2> }.into_any(),
                3 => view! { <h3 class="md-h md-h3" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h3> }.into_any(),
                4 => view! { <h4 class="md-h md-h4" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h4> }.into_any(),
                5 => view! { <h5 class="md-h md-h5" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h5> }.into_any(),
                _ => view! { <h6 class="md-h md-h6" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h6> }.into_any(),
            };
            wrap_decorated_block(heading, ctx.decorate(MarkdownLeafKind::Heading, line_range))
        }
        MdNode::Paragraph {
            children,
            line_range,
        } => {
            let attrs = ctx.line_attrs(line_range);
            let para = view! {
                <p class="md-p" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {render_nodes_with_ctx(children, ctx.without_decorator())}
                </p>
            }
            .into_any();
            wrap_decorated_block(para, ctx.decorate(MarkdownLeafKind::Paragraph, line_range))
        }
        MdNode::BlockQuote {
            children,
            line_range,
        } => {
            let attrs = ctx.line_attrs(line_range);
            view! {
                <blockquote class="md-blockquote" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {render_nodes_with_ctx(children, ctx)}
                </blockquote>
            }
            .into_any()
        }
        MdNode::CodeBlock {
            is_fenced: _,
            lang,
            code,
            code_line_numbers,
            line_range,
        } => {
            let normalized = code
                .strip_suffix("\r\n")
                .or_else(|| code.strip_suffix('\n'))
                .unwrap_or(&code);
            if is_mermaid_lang(lang.as_deref()) {
                return view! {
                    <MermaidDiagramBlock
                        source=normalized.to_owned()
                        line_range=line_range
                        old_line_range=ctx.map_old_range(line_range)
                        side=ctx.side
                        decorator=ctx.decorator.cloned()
                        emit_line_attrs=ctx.emit_line_attrs
                    />
                }
                .into_any();
            }
            let lines = highlight_code_block(normalized, lang.as_deref());
            let attrs = ctx.line_attrs(line_range);
            let rendered_lines = lines
                .into_iter()
                .enumerate()
                .map(|(idx, toks)| {
                    let line_span = code_line_numbers
                        .get(idx)
                        .copied()
                        .flatten()
                        .map(|n| SourceLineRange::new(n, n));
                    let line_attrs = ctx.line_attrs(line_span);
                    let tokens_view = render_tokens_view(toks);
                    let Some(LeafDecoration {
                        action,
                        below,
                        extra_class,
                    }) = ctx.decorate(MarkdownLeafKind::CodeLine, line_span)
                    else {
                        return view! {
                            <div
                                class="md-code-line"
                                data-md-line=line_attrs.start
                                data-md-line-end=line_attrs.end
                            >
                                {tokens_view}
                            </div>
                        }
                        .into_any();
                    };
                    let line_cls = merge_reactive_class("md-code-line md-leaf-wrap", extra_class);
                    view! {
                        <>
                            <div
                                class=line_cls
                                data-md-line=line_attrs.start
                                data-md-line-end=line_attrs.end
                            >
                                {tokens_view}
                                {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                            </div>
                            {below.map(|render_below| {
                                move || render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
                            })}
                        </>
                    }
                    .into_any()
                })
                .collect_view();
            view! {
                <pre class="md-pre" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {lang.map(|l| view! { <div class="md-code-lang">{l}</div> })}
                    <code class="md-pre-code">{rendered_lines}</code>
                </pre>
            }
            .into_any()
        }
        MdNode::List {
            ordered_start,
            items,
            line_range,
        } => {
            let rendered_items = items
                .into_iter()
                .map(|item| render_single_node(item, ctx))
                .collect_view();
            let attrs = ctx.line_attrs(line_range);
            match ordered_start {
                Some(start) => view! {
                    <ol class="md-list md-ol" start=start.to_string() data-md-line=attrs.start data-md-line-end=attrs.end>
                        {rendered_items}
                    </ol>
                }
                .into_any(),
                None => view! {
                    <ul class="md-list md-ul" data-md-line=attrs.start data-md-line-end=attrs.end>
                        {rendered_items}
                    </ul>
                }
                .into_any(),
            }
        }
        MdNode::ListItem {
            checked,
            children,
            line_range,
        } => {
            let cls = if checked.is_some() {
                "md-li md-li--task"
            } else {
                "md-li"
            };
            let attrs = ctx.line_attrs(line_range);
            let leading_range = if ctx.decorator.is_some() {
                tight_list_item_leading_range(&children, line_range)
            } else {
                None
            };
            let Some(lead_range) = leading_range else {
                return view! {
                    <li class=cls data-md-line=attrs.start data-md-line-end=attrs.end>
                        {checked.map(|is_done| view! {
                            <input
                                type="checkbox"
                                class="md-task-box"
                                checked=is_done
                                disabled=true
                            />
                        })}
                        {render_nodes_with_ctx(children, ctx)}
                    </li>
                }
                .into_any();
            };

            let (leading_children, nested_blocks) = match children.iter().position(MdNode::is_block)
            {
                Some(idx) => {
                    let mut leading = children;
                    let nested = leading.split_off(idx);
                    (leading, nested)
                }
                None => (children, Vec::new()),
            };
            let decoration = ctx.decorate(MarkdownLeafKind::ListItem, Some(lead_range));
            let leading_content = view! {
                <>
                    {checked.map(|is_done| view! {
                        <input
                            type="checkbox"
                            class="md-task-box"
                            checked=is_done
                            disabled=true
                        />
                    })}
                    {render_nodes_with_ctx(leading_children, ctx.without_decorator())}
                </>
            };
            let lead_attrs = if nested_blocks.is_empty() {
                SourceLineAttrs::from_range(None)
            } else {
                ctx.line_attrs(Some(lead_range))
            };
            let leading_view = match decoration {
                Some(LeafDecoration {
                    action,
                    below,
                    extra_class,
                }) => {
                    let wrap_cls = merge_reactive_class("md-leaf-wrap", extra_class);
                    view! {
                        <>
                            <div
                                class=wrap_cls
                                data-md-line=lead_attrs.start
                                data-md-line-end=lead_attrs.end
                            >
                                {leading_content}
                                {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                            </div>
                            {below.map(|render_below| {
                                move || render_below().map(|content| view! { <div class="md-leaf-below">{content}</div> })
                            })}
                        </>
                    }
                    .into_any()
                }
                None => leading_content.into_any(),
            };
            let nested_view =
                (!nested_blocks.is_empty()).then(|| render_nodes_with_ctx(nested_blocks, ctx));
            view! {
                <li class=cls data-md-line=attrs.start data-md-line-end=attrs.end>
                    {leading_view}
                    {nested_view}
                </li>
            }
            .into_any()
        }
        MdNode::Table {
            alignments,
            head,
            head_line_range,
            body,
            line_range,
        } => {
            let table_attrs = ctx.line_attrs(line_range);
            let head_row = render_table_row(
                head,
                &alignments,
                head_line_range,
                MarkdownLeafKind::TableHeadRow,
                ctx,
            );
            let body_rows = body
                .into_iter()
                .map(|row| {
                    render_table_row(
                        row.cells,
                        &alignments,
                        row.line_range,
                        MarkdownLeafKind::TableBodyRow,
                        ctx,
                    )
                })
                .collect_view();
            view! {
                <div class="md-table-wrap" data-md-line=table_attrs.start data-md-line-end=table_attrs.end>
                    <table class="md-table">
                        <thead>{head_row}</thead>
                        <tbody>{body_rows}</tbody>
                    </table>
                </div>
            }
            .into_any()
        }
        MdNode::TableCell { .. } => ().into_any(),
        MdNode::Rule { line_range } => {
            let attrs = ctx.line_attrs(line_range);
            let rule =
                view! { <hr class="md-hr" data-md-line=attrs.start data-md-line-end=attrs.end /> }
                    .into_any();
            wrap_decorated_block(rule, ctx.decorate(MarkdownLeafKind::Rule, line_range))
        }
        MdNode::Text(text) => view! { <>{text}</> }.into_any(),
        MdNode::InlineCode(code) => view! { <code class="md-inline-code">{code}</code> }.into_any(),
        MdNode::Strong(children) => {
            view! { <strong>{render_nodes_with_ctx(children, ctx.without_decorator())}</strong> }
                .into_any()
        }
        MdNode::Emphasis(children) => {
            view! { <em>{render_nodes_with_ctx(children, ctx.without_decorator())}</em> }.into_any()
        }
        MdNode::Strikethrough(children) => {
            view! { <del>{render_nodes_with_ctx(children, ctx.without_decorator())}</del> }
                .into_any()
        }
        MdNode::Link {
            url,
            title,
            children,
        } => {
            let inner = render_nodes_with_ctx(children, ctx.without_decorator());
            let Some(resolved) = resolve_url(
                &url,
                UrlKind::Link,
                ctx.options.asset_base_url.as_deref(),
                ctx.options.asset_cache_bust.as_deref(),
            ) else {
                return view! { <span>{inner}</span> }.into_any();
            };
            let is_external = is_external_http_url(&resolved);
            let title_attr = (!title.is_empty()).then_some(title);
            view! {
                <a
                    href=resolved
                    title=title_attr
                    class="md-link"
                    target=is_external.then_some("_blank")
                    rel=is_external.then_some("noopener noreferrer")
                >
                    {inner}
                </a>
            }
            .into_any()
        }
        MdNode::Image { url, alt, title } => {
            let Some(resolved) = resolve_url(
                &url,
                UrlKind::Image,
                ctx.options.asset_base_url.as_deref(),
                ctx.options.asset_cache_bust.as_deref(),
            ) else {
                return ().into_any();
            };
            let title_attr = (!title.is_empty()).then_some(title);
            view! {
                <img
                    src=resolved
                    alt=alt
                    title=title_attr
                    loading="lazy"
                    class="md-img"
                />
            }
            .into_any()
        }
        MdNode::FootnoteDef {
            label,
            children,
            line_range,
        } => {
            let attrs = ctx.line_attrs(line_range);
            let def = view! {
                <div class="md-footnote-def" data-md-line=attrs.start data-md-line-end=attrs.end>
                    <span class="md-footnote-label">{alloc::format!("[^{label}]:")}</span>
                    <div>{render_nodes_with_ctx(children, ctx.without_decorator())}</div>
                </div>
            }
            .into_any();
            wrap_decorated_block(def, ctx.decorate(MarkdownLeafKind::FootnoteDef, line_range))
        }
        MdNode::FootnoteRef(label) => {
            view! { <sup class="md-footnote-ref">{alloc::format!("[{label}]")}</sup> }.into_any()
        }
        MdNode::SoftBreak => view! { <>" "</> }.into_any(),
        MdNode::HardBreak => view! { <br /> }.into_any(),
    }
}

fn render_table_row(
    cells: Vec<MdNode>,
    alignments: &[TableAlignment],
    range: Option<SourceLineRange>,
    kind: MarkdownLeafKind,
    ctx: RenderContext<'_>,
) -> AnyView {
    let is_header = matches!(kind, MarkdownLeafKind::TableHeadRow);
    let col_count = cells.len().max(alignments.len()).max(1);
    let row_attrs = ctx.line_attrs(range);
    let decoration = ctx.decorate(kind, range);
    let Some(LeafDecoration {
        action,
        below,
        extra_class,
    }) = decoration
    else {
        let rendered_cells = cells
            .into_iter()
            .enumerate()
            .map(|(idx, cell)| {
                render_table_cell(
                    cell,
                    is_header,
                    alignments.get(idx).copied(),
                    None,
                    ctx.options,
                )
            })
            .collect_view();
        return view! {
            <tr data-md-line=row_attrs.start data-md-line-end=row_attrs.end>{rendered_cells}</tr>
        }
        .into_any();
    };

    let mut action_slot = action;
    let rendered_cells = cells
        .into_iter()
        .enumerate()
        .map(|(idx, cell)| {
            let cell_action = if idx == 0 { action_slot.take() } else { None };
            render_table_cell(
                cell,
                is_header,
                alignments.get(idx).copied(),
                cell_action,
                ctx.options,
            )
        })
        .collect_view();
    let row_class = merge_reactive_class("md-leaf-wrap", extra_class);
    view! {
        <>
            <tr class=row_class data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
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

/// Renders a complete Markdown document including optional YAML frontmatter and GFM body.
///
/// Leading YAML frontmatter is extracted and shown via [`FrontmatterSnapshotTable`], while source
/// line numbers on body blocks are shifted by the stripped frontmatter line count so
/// `data-md-line` and `data-md-line-end` stay aligned with the original file.
///
/// Pass `decorator` and `side` to attach interactive host annotations per leaf; when `decorator` is
/// `None`, no extra wrappers or reactive scopes are created.
#[component]
pub fn MarkdownDocument(
    content: String,
    #[prop(optional)] options: RenderOptions,
    #[prop(default = AnnotationSide::New)] side: AnnotationSide,
    #[prop(default = None)] decorator: Option<LeafDecorator>,
) -> impl IntoView {
    let extracted = extract_frontmatter(&content);
    let fm_offset = u32::try_from(extracted.raw_lines.len()).unwrap_or(u32::MAX);
    let fm_line_end = (fm_offset > 0).then_some(fm_offset);
    let fm_key_ranges =
        (!extracted.key_line_ranges.is_empty()).then_some(extracted.key_line_ranges);
    let nodes = parse_markdown(
        &extracted.content,
        LineMapper::Offset(fm_offset),
        options.heading_ids,
    );
    let body_ctx = RenderContext {
        options: &options,
        side,
        primary_lines: None,
        old_lines: None,
        decorator: decorator.as_ref(),
        emit_line_attrs: true,
    };
    let body_view = render_nodes_with_ctx(nodes, body_ctx);
    view! {
        <div class="md-preview-stack">
            {extracted.data.map(|d| view! {
                <FrontmatterSnapshotTable
                    entries=d
                    line_end=fm_line_end
                    key_line_ranges=fm_key_ranges
                    side=side
                    decorator=decorator.clone()
                />
            })}
            <div class="md-rendered">
                {body_view}
            </div>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies context-block primary line ranges map accurately onto parallel old-side line numbers.
    #[test]
    fn maps_primary_line_ranges_onto_parallel_old_line_table() {
        let primary = [Some(10), Some(11), None, Some(13), Some(14)];
        let old = [Some(5), Some(6), Some(7), Some(8), Some(9)];

        assert_eq!(
            map_primary_range_to_old(Some(SourceLineRange::new(10, 10)), &primary, &old),
            Some(SourceLineRange::new(5, 5)),
        );
        assert_eq!(
            map_primary_range_to_old(Some(SourceLineRange::new(10, 13)), &primary, &old),
            Some(SourceLineRange::new(5, 8)),
        );
        assert_eq!(
            map_primary_range_to_old(Some(SourceLineRange::new(20, 22)), &primary, &old),
            None,
        );
        assert_eq!(map_primary_range_to_old(None, &primary, &old), None);
        assert_eq!(
            map_primary_range_to_old(Some(SourceLineRange::new(10, 11)), &primary, &[]),
            None,
        );
    }

    /// Verifies `RenderContext::line_attrs` emits `data-md-line` attributes only when
    /// `emit_line_attrs` is enabled.
    #[test]
    fn render_context_respects_emit_line_attrs_flag() {
        let opts = RenderOptions::default();
        let span = Some(SourceLineRange::new(4, 7));

        let emitting = RenderContext::plain(&opts);
        assert_eq!(
            emitting.line_attrs(span),
            SourceLineAttrs {
                start: Some(String::from("4")),
                end: Some(String::from("7")),
            }
        );

        let suppressed = RenderContext {
            emit_line_attrs: false,
            ..emitting
        };
        assert_eq!(
            suppressed.line_attrs(span),
            SourceLineAttrs {
                start: None,
                end: None,
            }
        );
    }
}
