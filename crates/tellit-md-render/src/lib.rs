//! Standalone GFM Markdown, YAML frontmatter, syntax, and Mermaid renderer for Leptos.
//!
//! `tellit-md-render` provides a self-contained Markdown rendering stack with zero dependencies on
//! any host application crate:
//!
//! - [`parser`] parses GitHub Flavored Markdown into a line-annotated [`MdNode`] tree with
//!   optional deduplicated heading slugs.
//! - [`frontmatter`] extracts and diffs leading YAML frontmatter into Leptos table components.
//! - [`syntax`] tokenizes fenced code blocks for lightweight syntax highlighting.
//! - [`mermaid`] renders Mermaid code fences via `mermaid-svg` through a defensive SVG sanitizer
//!   and interactive `Diagram | Source` toggle components.
//! - [`url`] validates URLs and safely resolves local relative assets with optional cache-busting.
//! - [`render`] turns Markdown documents into Leptos views via [`MarkdownDocument`].
//! - [`table_diff`] renders diff-aware GFM tables in Unified or stacked Before / After mode via
//!   [`TableDiffBlock`].
//! - [`MARKDOWN_CSS`] and [`MarkdownStyles`] ship the default stylesheet with zero-specificity
//!   `:where(:root)` / `:where([data-theme="light"])` fallback theme tokens.
//!
//! # Examples
//!
//! ```
//! use tellit_md_render::{
//!     LineMapper, MarkdownTheme, UrlKind, extract_frontmatter, parse_markdown, resolve_url,
//! };
//!
//! let doc = "---\ntitle: Notes\n---\n# Intro\n";
//! let extracted = extract_frontmatter(doc);
//! let nodes = parse_markdown(
//!     &extracted.content,
//!     LineMapper::Offset(extracted.raw_lines.len() as u32),
//!     true,
//! );
//! assert_eq!(nodes.len(), 1);
//! assert_eq!(MarkdownTheme::Dark.as_str(), "dark");
//! assert_eq!(
//!     resolve_url("img/a.png", UrlKind::Image, Some("/api/assets/"), Some("2")),
//!     Some(String::from("/api/assets/img/a.png?v=2"))
//! );
//! ```

extern crate alloc;

pub mod frontmatter;
pub mod mermaid;
pub mod parser;
pub mod render;
pub mod syntax;
pub mod table_diff;
pub mod url;

use alloc::string::{String, ToString};

use leptos::prelude::*;

pub use frontmatter::{
    ExtractedFrontmatter, FrontmatterDiffEntry, FrontmatterDiffStatus, FrontmatterDiffTable,
    FrontmatterEntries, FrontmatterSnapshotTable, FrontmatterValue, compute_frontmatter_diff,
    extract_frontmatter,
};
pub use mermaid::{
    MAX_MERMAID_SOURCE_BYTES, MermaidDiagramBlock, MermaidDiffBlock, MermaidDiffLine,
    MermaidDiffLineKind, MermaidDiffSources, MermaidDiffStatus, MermaidRenderResult,
    SvgSanitizeError, is_mermaid_lang, reconstruct_mermaid_diff_sources, render_mermaid_svg,
    sanitize_svg,
};
pub use parser::{
    LineMapper, MdNode, MdTableRow, TableAlignment, heading_slug, parse_markdown,
    range_from_line_numbers, tight_list_item_leading_range,
};
pub use render::{
    AnnotatedTableRender, AnnotationSide, BelowRenderer, LeafDecoration, LeafDecorator, LeafTarget,
    MarkdownDocument, MarkdownLeafKind, RenderOptions, render_markdown_annotated,
    render_markdown_nodes, render_markdown_with_offset, render_markdown_with_table,
    render_markdown_with_table_annotated,
};
pub use syntax::{
    CodeHighlighter, CodeToken, DiffCodeHighlighter, MAX_HIGHLIGHT_LINE_BYTES, PaletteColor,
    TokenStyle, TokenizedCodeLine, highlight_code_block, render_tokens_view, tokenize_code_line,
};
pub use table_diff::{
    TableDiffBlock, TableDiffMode, TableDiffRow, TableDiffRowKind, TableDiffSection,
    TableSplitLayout,
};
pub use url::{UrlKind, is_external_http_url, is_safe_url, resolve_url};

/// Default CSS stylesheet for Markdown content, frontmatter tables, code tokens, and Mermaid blocks.
///
/// Fallback theme custom properties live inside `:where(:root)` and `:where([data-theme="light"])`
/// (zero specificity), so host stylesheets overriding `:root`, `[data-theme="light"]`, or
/// accessibility selectors always take precedence regardless of load order.
pub const MARKDOWN_CSS: &str = include_str!("../styles/markdown.css");

/// Mounts [`MARKDOWN_CSS`] inside a `<style>` element.
///
/// Mount this component once near the root of a document or Shadow DOM root so rendered Markdown
/// blocks, frontmatter tables, and Mermaid diagrams share a single stylesheet.
#[component]
pub fn MarkdownStyles() -> impl IntoView {
    view! { <style>{MARKDOWN_CSS}</style> }
}

/// Concrete light or dark palette used when rendering theme-sensitive Markdown blocks such as Mermaid.
///
/// Provide a `Signal<MarkdownTheme>` in Leptos context (or pass the `theme` prop directly to
/// [`MermaidDiagramBlock`] / [`MermaidDiffBlock`]) to keep diagrams synchronized with the host UI.
///
/// # Examples
///
/// ```
/// use tellit_md_render::MarkdownTheme;
///
/// assert_eq!(MarkdownTheme::Dark.as_str(), "dark");
/// assert_eq!(MarkdownTheme::Light.as_str(), "light");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MarkdownTheme {
    /// Dark color palette.
    #[default]
    Dark,
    /// Light color palette.
    Light,
}

impl MarkdownTheme {
    /// Returns the `data-theme` attribute value (`"dark"` or `"light"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dark => "dark",
            Self::Light => "light",
        }
    }
}

/// Inclusive 1-based source line span attached to rendered Markdown blocks as `data-md-line` / `data-md-line-end`.
///
/// # Examples
///
/// ```
/// use tellit_md_render::SourceLineRange;
///
/// let span = SourceLineRange::new(4, 7);
/// assert_eq!(span.start, 4);
/// assert_eq!(span.end, 7);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceLineRange {
    /// Inclusive 1-based starting line number.
    pub start: u32,
    /// Inclusive 1-based ending line number.
    pub end: u32,
}

impl SourceLineRange {
    /// Creates an inclusive 1-based line range from `start` through `end`.
    #[must_use]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }
}

/// Formatted `data-md-line` and `data-md-line-end` HTML attribute values for a [`SourceLineRange`].
///
/// # Examples
///
/// ```
/// use tellit_md_render::{SourceLineAttrs, SourceLineRange};
///
/// let attrs = SourceLineAttrs::from_range(Some(SourceLineRange::new(4, 7)));
/// assert_eq!(attrs.start.as_deref(), Some("4"));
/// assert_eq!(attrs.end.as_deref(), Some("7"));
/// assert_eq!(SourceLineAttrs::from_range(None), SourceLineAttrs { start: None, end: None });
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLineAttrs {
    /// Stringified 1-based start line for `data-md-line`.
    pub start: Option<String>,
    /// Stringified 1-based end line for `data-md-line-end`.
    pub end: Option<String>,
}

impl SourceLineAttrs {
    /// Formats an optional [`SourceLineRange`] into `data-md-line` and `data-md-line-end` values.
    #[must_use]
    pub fn from_range(range: Option<SourceLineRange>) -> Self {
        match range {
            Some(lr) => Self {
                start: Some(lr.start.to_string()),
                end: Some(lr.end.to_string()),
            },
            None => Self {
                start: None,
                end: None,
            },
        }
    }
}

mod reactive_class {
    use alloc::string::String;
    use leptos::prelude::{Get, Signal};

    pub fn merge_reactive_class(
        base_class: &'static str,
        extra_class: Option<Signal<String>>,
    ) -> impl Fn() -> String + Send + Sync + 'static {
        move || match extra_class {
            Some(sig) => {
                let extra = sig.get();
                if extra.is_empty() {
                    String::from(base_class)
                } else {
                    alloc::format!("{base_class} {extra}")
                }
            }
            None => String::from(base_class),
        }
    }
}

mod table_cell {
    use leptos::prelude::*;

    use crate::parser::{MdNode, TableAlignment};
    use crate::render::{RenderOptions, render_markdown_nodes};

    pub fn alignment_class(align: TableAlignment) -> &'static str {
        match align {
            TableAlignment::None => "",
            TableAlignment::Left => "md-align-left",
            TableAlignment::Center => "md-align-center",
            TableAlignment::Right => "md-align-right",
        }
    }

    pub fn render_table_cell(
        cell: MdNode,
        is_header: bool,
        align: Option<TableAlignment>,
        action: Option<AnyView>,
        options: &RenderOptions,
    ) -> AnyView {
        let children = match cell {
            MdNode::TableCell { children, .. } => children,
            other => alloc::vec![other],
        };
        let cls = alignment_class(align.unwrap_or(TableAlignment::None));
        let inner = render_markdown_nodes(children, options);
        let action_view = action.map(|a| view! { <span class="md-leaf-action">{a}</span> });
        if is_header {
            view! { <th class=cls>{inner}{action_view}</th> }.into_any()
        } else {
            view! { <td class=cls>{inner}{action_view}</td> }.into_any()
        }
    }

    pub fn render_empty_table_cell(
        is_header: bool,
        align: Option<TableAlignment>,
        action: Option<AnyView>,
    ) -> AnyView {
        let cls = alignment_class(align.unwrap_or(TableAlignment::None));
        let action_view = action.map(|a| view! { <span class="md-leaf-action">{a}</span> });
        if is_header {
            view! { <th class=cls>{action_view}</th> }.into_any()
        } else {
            view! { <td class=cls>{action_view}</td> }.into_any()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies `MARKDOWN_CSS` includes fallback zero-specificity theme rules and core markdown selectors.
    #[test]
    fn markdown_css_contains_fallback_tokens_and_core_rules() {
        assert!(MARKDOWN_CSS.contains(":where(:root)"));
        assert!(MARKDOWN_CSS.contains(":where([data-theme=\"light\"])"));
        assert!(MARKDOWN_CSS.contains(".md-align-center"));
        assert!(MARKDOWN_CSS.contains(".md-footnote-def"));
        assert!(MARKDOWN_CSS.contains(".fm-inline-code"));
        assert!(MARKDOWN_CSS.contains(".md-mermaid .segmented__btn"));
        assert!(MARKDOWN_CSS.contains(".md-leaf-wrap"));
        assert!(MARKDOWN_CSS.contains(".md-leaf-action"));
        assert!(MARKDOWN_CSS.contains(".md-table tr.md-leaf-wrap > th:first-child"));
        assert!(MARKDOWN_CSS.contains(".md-inline-comment-row"));
        assert!(MARKDOWN_CSS.contains(".md-diff-table"));
        assert!(MARKDOWN_CSS.contains(":where(.md-table tr.md-diff-table-row--add)"));
        assert!(MARKDOWN_CSS.contains(":where(.md-table tr.md-diff-table-row--del)"));
        assert!(MARKDOWN_CSS.contains(".md-diff-table-row--contextual"));
        assert!(MARKDOWN_CSS.contains(".md-diff-table__notice"));
        assert!(MARKDOWN_CSS.contains(".md-diff-table__pane"));
        assert!(MARKDOWN_CSS.contains(".md-diff-table__grid"));
        assert!(MARKDOWN_CSS.contains("@media (prefers-color-scheme: light)"));
        for idx in 1..=19 {
            assert!(MARKDOWN_CSS.contains(&alloc::format!("--syn-{idx}:")));
            assert!(MARKDOWN_CSS.contains(&alloc::format!(".md-syn-{idx}")));
        }
    }
}
