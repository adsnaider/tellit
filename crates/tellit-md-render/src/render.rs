//! Leptos view rendering for parsed [`MdNode`] trees and full Markdown documents.
//!
//! Use [`MarkdownDocument`] to render a complete Markdown document (including leading YAML
//! frontmatter, syntax-highlighted code blocks, and interactive Mermaid diagrams), or call
//! [`render_markdown_with_offset`] / [`render_markdown_with_table`] for custom layouts such as
//! diff hunks.

use alloc::string::{String, ToString};
use alloc::vec::Vec;

use leptos::prelude::*;

use crate::SourceLineAttrs;
use crate::frontmatter::{FrontmatterSnapshotTable, extract_frontmatter};
use crate::mermaid::{MermaidDiagramBlock, is_mermaid_lang};
use crate::parser::{LineMapper, MdNode, TableAlignment, parse_markdown};
use crate::syntax::{render_tokens_view, tokenize_code_block};
use crate::url::{UrlKind, is_external_http_url, resolve_url};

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

fn alignment_class(align: TableAlignment) -> &'static str {
    match align {
        TableAlignment::None => "",
        TableAlignment::Left => "md-align-left",
        TableAlignment::Center => "md-align-center",
        TableAlignment::Right => "md-align-right",
    }
}

/// Renders a pre-parsed [`MdNode`] slice into Leptos views using `options`.
#[must_use]
pub fn render_markdown_nodes(nodes: Vec<MdNode>, options: &RenderOptions) -> AnyView {
    nodes
        .into_iter()
        .map(|node| render_single_node(node, options))
        .collect_view()
        .into_any()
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
    let nodes = parse_markdown(
        markdown,
        LineMapper::Table(line_numbers),
        options.heading_ids,
    );
    render_markdown_nodes(nodes, options)
}

fn render_single_node(node: MdNode, options: &RenderOptions) -> AnyView {
    match node {
        MdNode::Heading {
            level,
            id,
            children,
            line_range,
        } => {
            let inner = render_markdown_nodes(children, options);
            let attrs = SourceLineAttrs::from_range(line_range);
            match level {
                1 => view! { <h1 class="md-h md-h1" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h1> }.into_any(),
                2 => view! { <h2 class="md-h md-h2" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h2> }.into_any(),
                3 => view! { <h3 class="md-h md-h3" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h3> }.into_any(),
                4 => view! { <h4 class="md-h md-h4" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h4> }.into_any(),
                5 => view! { <h5 class="md-h md-h5" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h5> }.into_any(),
                _ => view! { <h6 class="md-h md-h6" id=id data-md-line=attrs.start data-md-line-end=attrs.end>{inner}</h6> }.into_any(),
            }
        }
        MdNode::Paragraph {
            children,
            line_range,
        } => {
            let attrs = SourceLineAttrs::from_range(line_range);
            view! {
                <p class="md-p" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {render_markdown_nodes(children, options)}
                </p>
            }
            .into_any()
        }
        MdNode::BlockQuote {
            children,
            line_range,
        } => {
            let attrs = SourceLineAttrs::from_range(line_range);
            view! {
                <blockquote class="md-blockquote" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {render_markdown_nodes(children, options)}
                </blockquote>
            }
            .into_any()
        }
        MdNode::CodeBlock {
            lang,
            code,
            line_range,
        } => {
            let normalized = code.strip_suffix('\n').unwrap_or(&code);
            if is_mermaid_lang(lang.as_deref()) {
                return view! {
                    <MermaidDiagramBlock
                        source=normalized.to_owned()
                        line_range=line_range
                    />
                }
                .into_any();
            }
            let lines = tokenize_code_block(normalized, lang.as_deref());
            let attrs = SourceLineAttrs::from_range(line_range);
            view! {
                <pre class="md-pre" data-md-line=attrs.start data-md-line-end=attrs.end>
                    {lang.map(|l| view! { <div class="md-code-lang">{l}</div> })}
                    <code class="md-pre-code">
                        {lines.into_iter().map(|toks| view! {
                            <div class="md-code-line">{render_tokens_view(toks)}</div>
                        }).collect_view()}
                    </code>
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
                .map(|item| render_single_node(item, options))
                .collect_view();
            let attrs = SourceLineAttrs::from_range(line_range);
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
            let attrs = SourceLineAttrs::from_range(line_range);
            view! {
                <li class=cls data-md-line=attrs.start data-md-line-end=attrs.end>
                    {checked.map(|is_done| view! {
                        <input
                            type="checkbox"
                            class="md-task-box"
                            checked=is_done
                            disabled=true
                        />
                    })}
                    {render_markdown_nodes(children, options)}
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
            let table_attrs = SourceLineAttrs::from_range(line_range);
            let head_attrs = SourceLineAttrs::from_range(head_line_range);
            let head_cells = head
                .into_iter()
                .enumerate()
                .map(|(idx, cell)| render_table_cell(cell, alignments.get(idx).copied(), options))
                .collect_view();
            let body_rows = body
                .into_iter()
                .map(|row| {
                    let row_attrs = SourceLineAttrs::from_range(row.line_range);
                    let cells = row
                        .cells
                        .into_iter()
                        .enumerate()
                        .map(|(idx, cell)| {
                            render_table_cell(cell, alignments.get(idx).copied(), options)
                        })
                        .collect_view();
                    view! { <tr data-md-line=row_attrs.start data-md-line-end=row_attrs.end>{cells}</tr> }
                })
                .collect_view();
            view! {
                <div class="md-table-wrap" data-md-line=table_attrs.start data-md-line-end=table_attrs.end>
                    <table class="md-table">
                        <thead><tr data-md-line=head_attrs.start data-md-line-end=head_attrs.end>{head_cells}</tr></thead>
                        <tbody>{body_rows}</tbody>
                    </table>
                </div>
            }
            .into_any()
        }
        MdNode::TableCell { .. } => ().into_any(),
        MdNode::Rule { line_range } => {
            let attrs = SourceLineAttrs::from_range(line_range);
            view! { <hr class="md-hr" data-md-line=attrs.start data-md-line-end=attrs.end /> }
                .into_any()
        }
        MdNode::Text(text) => view! { <>{text}</> }.into_any(),
        MdNode::InlineCode(code) => view! { <code class="md-inline-code">{code}</code> }.into_any(),
        MdNode::Strong(children) => {
            view! { <strong>{render_markdown_nodes(children, options)}</strong> }.into_any()
        }
        MdNode::Emphasis(children) => {
            view! { <em>{render_markdown_nodes(children, options)}</em> }.into_any()
        }
        MdNode::Strikethrough(children) => {
            view! { <del>{render_markdown_nodes(children, options)}</del> }.into_any()
        }
        MdNode::Link {
            url,
            title,
            children,
        } => {
            let inner = render_markdown_nodes(children, options);
            let Some(resolved) = resolve_url(
                &url,
                UrlKind::Link,
                options.asset_base_url.as_deref(),
                options.asset_cache_bust.as_deref(),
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
                options.asset_base_url.as_deref(),
                options.asset_cache_bust.as_deref(),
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
            let attrs = SourceLineAttrs::from_range(line_range);
            view! {
                <div class="md-footnote-def" data-md-line=attrs.start data-md-line-end=attrs.end>
                    <span class="md-footnote-label">{alloc::format!("[^{label}]:")}</span>
                    <div>{render_markdown_nodes(children, options)}</div>
                </div>
            }
            .into_any()
        }
        MdNode::FootnoteRef(label) => {
            view! { <sup class="md-footnote-ref">{alloc::format!("[{label}]")}</sup> }.into_any()
        }
        MdNode::SoftBreak => view! { <>" "</> }.into_any(),
        MdNode::HardBreak => view! { <br /> }.into_any(),
    }
}

fn render_table_cell(
    cell: MdNode,
    align: Option<TableAlignment>,
    options: &RenderOptions,
) -> AnyView {
    let MdNode::TableCell {
        is_header,
        children,
    } = cell
    else {
        return ().into_any();
    };
    let cls = alignment_class(align.unwrap_or(TableAlignment::None));
    let inner = render_markdown_nodes(children, options);
    if is_header {
        view! { <th class=cls>{inner}</th> }.into_any()
    } else {
        view! { <td class=cls>{inner}</td> }.into_any()
    }
}

/// Renders a complete Markdown document including optional YAML frontmatter and GFM body.
///
/// Leading YAML frontmatter is extracted and shown via [`FrontmatterSnapshotTable`], while source
/// line numbers on body blocks are shifted by the stripped frontmatter line count so
/// `data-md-line` and `data-md-line-end` stay aligned with the original file.
#[component]
pub fn MarkdownDocument(
    content: String,
    #[prop(optional)] options: RenderOptions,
) -> impl IntoView {
    let extracted = extract_frontmatter(&content);
    let fm_offset = u32::try_from(extracted.raw_lines.len()).unwrap_or(u32::MAX);
    let fm_line_end = (fm_offset > 0).then_some(fm_offset);
    view! {
        <div class="md-preview-stack">
            {extracted.data.map(|d| view! {
                <FrontmatterSnapshotTable entries=d line_end=fm_line_end />
            })}
            <div class="md-rendered">
                {render_markdown_with_offset(&extracted.content, fm_offset, &options)}
            </div>
        </div>
    }
}
