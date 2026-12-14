//! Pure `core`/`alloc` GFM Markdown parser producing line-annotated [`MdNode`] trees.
//!
//! Wraps `pulldown-cmark` with tables, strikethrough, task lists, and footnotes enabled, maps
//! block byte ranges back to 1-based [`SourceLineRange`] spans, strips HTML comments, keeps raw
//! HTML as plain text, and optionally computes GitHub-style deduplicated heading slugs.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec::Vec;
use core::ops::Range;

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

use crate::SourceLineRange;

/// Column text alignment parsed from a GFM table separator row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlignment {
    /// No explicit alignment marker.
    None,
    /// Left-aligned column (`:---`).
    Left,
    /// Center-aligned column (`:---:`).
    Center,
    /// Right-aligned column (`---:`).
    Right,
}

impl From<Alignment> for TableAlignment {
    fn from(value: Alignment) -> Self {
        match value {
            Alignment::None => Self::None,
            Alignment::Left => Self::Left,
            Alignment::Center => Self::Center,
            Alignment::Right => Self::Right,
        }
    }
}

/// One body row inside a parsed [`MdNode::Table`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MdTableRow {
    /// Table cells in column order.
    pub cells: Vec<MdNode>,
    /// 1-based source line span covering this row, when available.
    pub line_range: Option<SourceLineRange>,
}

/// XSS-safe GFM Markdown AST node annotated with optional source line spans.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdNode {
    /// ATX or Setext heading (`h1`..`h6`).
    Heading {
        /// Heading level in `1..=6`.
        level: u8,
        /// Optional GitHub-style deduplicated slug ID for `#anchor` navigation.
        id: Option<String>,
        /// Inline child nodes inside the heading.
        children: Vec<MdNode>,
        /// 1-based source line span covering this heading.
        line_range: Option<SourceLineRange>,
    },
    /// Paragraph block.
    Paragraph {
        /// Inline child nodes.
        children: Vec<MdNode>,
        /// 1-based source line span covering this paragraph.
        line_range: Option<SourceLineRange>,
    },
    /// Block quote container.
    BlockQuote {
        /// Nested block nodes inside the quote.
        children: Vec<MdNode>,
        /// 1-based source line span covering this quote.
        line_range: Option<SourceLineRange>,
    },
    /// Fenced or indented code block.
    CodeBlock {
        /// `true` for fenced code blocks (` ``` ` / `~~~`), `false` for indented code blocks.
        is_fenced: bool,
        /// First whitespace-delimited info-string token (such as `"rust"` or `"mermaid"`), if any.
        lang: Option<String>,
        /// Raw code text inside the block.
        code: String,
        /// Per-line 1-based source line numbers aligned with each line of `code` (excluding a
        /// single trailing newline).
        code_line_numbers: Vec<Option<u32>>,
        /// 1-based source line span covering this block.
        line_range: Option<SourceLineRange>,
    },
    /// Ordered or unordered list.
    List {
        /// Starting index for ordered lists, or `None` for bullet lists.
        ordered_start: Option<u64>,
        /// [`MdNode::ListItem`] children.
        items: Vec<MdNode>,
        /// 1-based source line span covering this list.
        line_range: Option<SourceLineRange>,
    },
    /// Single item inside a [`MdNode::List`].
    ListItem {
        /// Task-list checkbox state (`Some(true)` for `[x]`, `Some(false)` for `[ ]`), if present.
        checked: Option<bool>,
        /// Block or inline children of this item.
        children: Vec<MdNode>,
        /// 1-based source line span covering this item.
        line_range: Option<SourceLineRange>,
    },
    /// GFM table with header row and body rows.
    Table {
        /// Per-column alignments parsed from the delimiter row.
        alignments: Vec<TableAlignment>,
        /// Header cell nodes.
        head: Vec<MdNode>,
        /// 1-based source line span of the header row.
        head_line_range: Option<SourceLineRange>,
        /// Body rows.
        body: Vec<MdTableRow>,
        /// 1-based source line span covering the whole table.
        line_range: Option<SourceLineRange>,
    },
    /// Individual header or body table cell.
    TableCell {
        /// Whether this cell belongs to `<thead>`.
        is_header: bool,
        /// Inline child nodes inside the cell.
        children: Vec<MdNode>,
    },
    /// Horizontal thematic break (`---`, `***`, `___`).
    Rule {
        /// 1-based source line span covering the rule.
        line_range: Option<SourceLineRange>,
    },
    /// Literal text run (never interpreted as raw HTML).
    Text(String),
    /// Inline code span.
    InlineCode(String),
    /// Strong emphasis (`**...**`).
    Strong(Vec<MdNode>),
    /// Emphasis (`*...*`).
    Emphasis(Vec<MdNode>),
    /// GFM strikethrough (`~~...~~`).
    Strikethrough(Vec<MdNode>),
    /// Hyperlink with raw destination URL and title.
    Link {
        /// Unvalidated destination URL as written in Markdown.
        url: String,
        /// Optional link title text.
        title: String,
        /// Inline label children.
        children: Vec<MdNode>,
    },
    /// Embedded image with raw destination URL, flattened alt text, and title.
    Image {
        /// Unvalidated image URL as written in Markdown.
        url: String,
        /// Flattened alternative text.
        alt: String,
        /// Optional title attribute text.
        title: String,
    },
    /// Footnote definition block.
    FootnoteDef {
        /// Footnote label identifier.
        label: String,
        /// Block children inside the footnote definition.
        children: Vec<MdNode>,
        /// 1-based source line span covering the definition.
        line_range: Option<SourceLineRange>,
    },
    /// Inline footnote reference (`[^label]`).
    FootnoteRef(String),
    /// Soft line break rendered as a space.
    SoftBreak,
    /// Hard line break rendered as `<br />`.
    HardBreak,
}

impl MdNode {
    /// Returns `true` when this node is a block-level Markdown element.
    #[must_use]
    pub const fn is_block(&self) -> bool {
        matches!(
            self,
            Self::Heading { .. }
                | Self::Paragraph { .. }
                | Self::BlockQuote { .. }
                | Self::CodeBlock { .. }
                | Self::List { .. }
                | Self::ListItem { .. }
                | Self::Table { .. }
                | Self::Rule { .. }
                | Self::FootnoteDef { .. }
        )
    }

    /// Returns the 1-based source line span attached to this node, if it is a block element.
    #[must_use]
    pub const fn line_range(&self) -> Option<SourceLineRange> {
        match self {
            Self::Heading { line_range, .. }
            | Self::Paragraph { line_range, .. }
            | Self::BlockQuote { line_range, .. }
            | Self::CodeBlock { line_range, .. }
            | Self::List { line_range, .. }
            | Self::ListItem { line_range, .. }
            | Self::Table { line_range, .. }
            | Self::Rule { line_range }
            | Self::FootnoteDef { line_range, .. } => *line_range,
            Self::TableCell { .. }
            | Self::Text(_)
            | Self::InlineCode(_)
            | Self::Strong(_)
            | Self::Emphasis(_)
            | Self::Strikethrough(_)
            | Self::Link { .. }
            | Self::Image { .. }
            | Self::FootnoteRef(_)
            | Self::SoftBreak
            | Self::HardBreak => None,
        }
    }
}

/// Computes the 1-based leading line span of a tight [`MdNode::ListItem`], or `None` for loose
/// list items whose children start with a block node (such as [`MdNode::Paragraph`]).
///
/// When a tight list item contains leading inline content followed by a nested block (such as a
/// nested [`MdNode::List`]), the returned span stops on the line immediately before the first
/// nested block so the parent item and its sub-items can be annotated independently.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{
///     LineMapper, MdNode, SourceLineRange, parse_markdown, tight_list_item_leading_range,
/// };
///
/// let md = "- Parent\n  - Child 1\n  - Child 2\n";
/// let nodes = parse_markdown(md, LineMapper::Offset(0), false);
/// let MdNode::List { items, .. } = &nodes[0] else {
///     panic!("expected list");
/// };
/// let MdNode::ListItem {
///     children,
///     line_range,
///     ..
/// } = &items[0]
/// else {
///     panic!("expected list item");
/// };
/// assert_eq!(
///     tight_list_item_leading_range(children, *line_range),
///     Some(SourceLineRange::new(1, 1)),
/// );
/// ```
#[must_use]
pub fn tight_list_item_leading_range(
    children: &[MdNode],
    item_range: Option<SourceLineRange>,
) -> Option<SourceLineRange> {
    let range = item_range?;
    let first_block_idx = children.iter().position(MdNode::is_block);
    match first_block_idx {
        Some(0) => None,
        Some(idx) => {
            let next_start = children[idx..]
                .iter()
                .find_map(MdNode::line_range)
                .map(|r| r.start);
            let end = next_start.map_or(range.end, |s| {
                s.saturating_sub(1).max(range.start).min(range.end)
            });
            Some(SourceLineRange::new(range.start, end))
        }
        None => Some(range),
    }
}

/// Strategy for translating 0-based line indices within parsed Markdown back to 1-based file lines.
#[derive(Debug, Clone, Copy)]
pub enum LineMapper<'a> {
    /// Contiguous document slice starting after `offset` preceding lines (such as stripped frontmatter).
    Offset(u32),
    /// Explicit per-line mapping table (used for diff chunks whose lines have sparse file numbers).
    Table(&'a [Option<u32>]),
}

/// Inclusive 0-based line index span within a parsed Markdown source string.
#[derive(Clone, Copy)]
struct LineIndexRange {
    start: usize,
    end: usize,
}

impl LineMapper<'_> {
    fn map_single_index(self, line_idx: usize) -> Option<u32> {
        match self {
            Self::Offset(offset) => Some(
                offset
                    .saturating_add(u32::try_from(line_idx).unwrap_or(u32::MAX))
                    .saturating_add(1),
            ),
            Self::Table(lines) => lines.get(line_idx).copied().flatten(),
        }
    }

    fn map_indices(self, indices: LineIndexRange) -> Option<SourceLineRange> {
        match self {
            Self::Offset(offset) => {
                let start = offset
                    .saturating_add(u32::try_from(indices.start).unwrap_or(u32::MAX))
                    .saturating_add(1);
                let end = offset
                    .saturating_add(u32::try_from(indices.end).unwrap_or(u32::MAX))
                    .saturating_add(1);
                Some(SourceLineRange {
                    start,
                    end: end.max(start),
                })
            }
            Self::Table(lines) => {
                if lines.is_empty() || indices.start >= lines.len() {
                    return None;
                }
                let clamped_end = indices.end.min(lines.len() - 1);
                range_from_line_numbers(&lines[indices.start..=clamped_end])
            }
        }
    }
}

/// Computes the inclusive min..=max [`SourceLineRange`] across a slice of optional 1-based line numbers.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{SourceLineRange, range_from_line_numbers};
///
/// assert_eq!(
///     range_from_line_numbers(&[None, Some(10), Some(14), Some(12)]),
///     Some(SourceLineRange::new(10, 14))
/// );
/// assert_eq!(range_from_line_numbers(&[None, None]), None);
/// ```
#[must_use]
pub fn range_from_line_numbers(lines: &[Option<u32>]) -> Option<SourceLineRange> {
    let mut min_line: Option<u32> = None;
    let mut max_line: Option<u32> = None;
    for &line_opt in lines {
        if let Some(n) = line_opt {
            min_line = Some(min_line.map_or(n, |cur| cur.min(n)));
            max_line = Some(max_line.map_or(n, |cur| cur.max(n)));
        }
    }
    match (min_line, max_line) {
        (Some(start), Some(end)) => Some(SourceLineRange { start, end }),
        _ => None,
    }
}

/// Converts heading text into a GitHub-style lowercase anchor slug.
///
/// Preserves Unicode alphanumeric characters, underscores, and hyphens, converts ASCII spaces to
/// hyphens, and drops punctuation.
///
/// # Examples
///
/// ```
/// use tellit_md_render::heading_slug;
///
/// assert_eq!(heading_slug("Hello, World!"), "hello-world");
/// assert_eq!(heading_slug("API v2.0 (Beta)"), "api-v20-beta");
/// assert_eq!(heading_slug("foo_bar-baz"), "foo_bar-baz");
/// ```
#[must_use]
pub fn heading_slug(text: &str) -> String {
    let trimmed = text.trim();
    let mut slug = String::with_capacity(trimmed.len());
    for ch in trimmed.chars().flat_map(char::to_lowercase) {
        if ch.is_alphanumeric() || ch == '_' || ch == '-' {
            slug.push(ch);
        } else if ch == ' ' {
            slug.push('-');
        }
    }
    slug
}

#[derive(Default)]
struct SlugRegistry {
    used: BTreeSet<String>,
    next_suffix: BTreeMap<String, usize>,
}

impl SlugRegistry {
    fn assign(&mut self, text: &str) -> Option<String> {
        let base = heading_slug(text);
        if base.is_empty() {
            return None;
        }
        if !self.used.contains(&base) {
            self.used.insert(base.clone());
            self.next_suffix.entry(base.clone()).or_insert(1);
            return Some(base);
        }

        let mut suffix = *self.next_suffix.get(&base).unwrap_or(&1);
        loop {
            let candidate = alloc::format!("{base}-{suffix}");
            suffix += 1;
            if !self.used.contains(&candidate) {
                self.next_suffix.insert(base, suffix);
                self.used.insert(candidate.clone());
                return Some(candidate);
            }
        }
    }
}

fn collect_plain_text(nodes: &[MdNode], out: &mut String) {
    for node in nodes {
        match node {
            MdNode::Text(t) | MdNode::InlineCode(t) | MdNode::FootnoteRef(t) => out.push_str(t),
            MdNode::Strong(children)
            | MdNode::Emphasis(children)
            | MdNode::Strikethrough(children)
            | MdNode::Link { children, .. } => collect_plain_text(children, out),
            MdNode::Image { alt, .. } => out.push_str(alt),
            MdNode::SoftBreak | MdNode::HardBreak => out.push(' '),
            _ => {}
        }
    }
}

enum Frame {
    Root(Vec<MdNode>),
    Heading {
        level: u8,
        children: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    Paragraph {
        children: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    BlockQuote {
        children: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    CodeBlock {
        is_fenced: bool,
        lang: Option<String>,
        code: String,
        code_line_numbers: Vec<Option<u32>>,
        at_line_start: bool,
        line_range: Option<SourceLineRange>,
    },
    List {
        ordered_start: Option<u64>,
        items: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    ListItem {
        checked: Option<bool>,
        children: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    Table {
        alignments: Vec<TableAlignment>,
        head: Vec<MdNode>,
        head_line_range: Option<SourceLineRange>,
        body: Vec<MdTableRow>,
        line_range: Option<SourceLineRange>,
    },
    TableHead {
        cells: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    TableRow {
        cells: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
    TableCell {
        is_header: bool,
        children: Vec<MdNode>,
    },
    Strong(Vec<MdNode>),
    Emphasis(Vec<MdNode>),
    Strikethrough(Vec<MdNode>),
    Link {
        url: String,
        title: String,
        children: Vec<MdNode>,
    },
    Image {
        url: String,
        title: String,
        alt: String,
    },
    FootnoteDef {
        label: String,
        children: Vec<MdNode>,
        line_range: Option<SourceLineRange>,
    },
}

impl Frame {
    fn push_node(&mut self, node: MdNode) {
        match self {
            Self::Root(v)
            | Self::Heading { children: v, .. }
            | Self::Paragraph { children: v, .. }
            | Self::BlockQuote { children: v, .. }
            | Self::ListItem { children: v, .. }
            | Self::TableHead { cells: v, .. }
            | Self::TableRow { cells: v, .. }
            | Self::TableCell { children: v, .. }
            | Self::Strong(v)
            | Self::Emphasis(v)
            | Self::Strikethrough(v)
            | Self::Link { children: v, .. }
            | Self::FootnoteDef { children: v, .. } => v.push(node),
            Self::List { items, .. } => items.push(node),
            Self::Table { body, .. } => {
                if let Some(last_row) = body.last_mut() {
                    last_row.cells.push(node);
                }
            }
            Self::CodeBlock { code, .. } => {
                if let MdNode::Text(t) | MdNode::InlineCode(t) = node {
                    code.push_str(&t);
                }
            }
            Self::Image { alt, .. } => {
                if let MdNode::Text(t) | MdNode::InlineCode(t) = node {
                    alt.push_str(&t);
                }
            }
        }
    }

    fn push_text(&mut self, txt: &str) {
        match self {
            Self::CodeBlock { code, .. } => code.push_str(txt),
            Self::Image { alt, .. } => alt.push_str(txt),
            _ => self.push_node(MdNode::Text(String::from(txt))),
        }
    }
}

fn compute_line_starts(src: &str) -> Vec<usize> {
    let mut starts = alloc::vec![0];
    for (idx, b) in src.bytes().enumerate() {
        if b == b'\n' && idx + 1 < src.len() {
            starts.push(idx + 1);
        }
    }
    starts
}

fn byte_offset_to_line_index(line_starts: &[usize], byte_offset: usize) -> usize {
    match line_starts.binary_search(&byte_offset) {
        Ok(idx) => idx,
        Err(insert) => insert.saturating_sub(1),
    }
}

fn byte_range_to_line_indices(
    src: &str,
    line_starts: &[usize],
    range: Range<usize>,
) -> Option<LineIndexRange> {
    if src.is_empty() || range.start >= src.len() {
        return None;
    }
    let start = range.start.min(src.len() - 1);
    let mut end = range.end.min(src.len());
    let bytes = src.as_bytes();
    while end > start && matches!(bytes[end - 1], b'\n' | b'\r') {
        end -= 1;
    }
    let end_inclusive = if end > start { end - 1 } else { start };
    let start_idx = byte_offset_to_line_index(line_starts, start);
    let end_idx = byte_offset_to_line_index(line_starts, end_inclusive).max(start_idx);
    Some(LineIndexRange {
        start: start_idx,
        end: end_idx,
    })
}

struct CodeLineContext<'a> {
    markdown: &'a str,
    line_starts: &'a [usize],
    mapper: LineMapper<'a>,
}

impl CodeLineContext<'_> {
    fn push_chunk(
        &self,
        range: Range<usize>,
        text: &str,
        code: &mut String,
        code_line_numbers: &mut Vec<Option<u32>>,
        at_line_start: &mut bool,
    ) {
        if text.is_empty() {
            return;
        }
        let base_line_idx = if self.markdown.is_empty() {
            0
        } else {
            byte_offset_to_line_index(self.line_starts, range.start.min(self.markdown.len() - 1))
        };
        let mut sub_line_offset = 0usize;
        for part in text.split_inclusive('\n') {
            if *at_line_start {
                code_line_numbers.push(
                    self.mapper
                        .map_single_index(base_line_idx + sub_line_offset),
                );
                *at_line_start = false;
            }
            if part.ends_with('\n') {
                *at_line_start = true;
                sub_line_offset += 1;
            }
        }
        code.push_str(text);
    }
}

fn heading_level_num(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Parses GFM Markdown into an XSS-safe [`MdNode`] tree annotated with source line ranges.
///
/// When `heading_ids` is `true`, each [`MdNode::Heading`] receives a deduplicated GitHub-style
/// slug ID computed from its inline text. Raw HTML comments are stripped and raw HTML tags are
/// preserved as literal [`MdNode::Text`] nodes rather than emitted unescaped.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{LineMapper, MdNode, SourceLineRange, parse_markdown};
///
/// let nodes = parse_markdown("# Setup\n\n## Setup\n", LineMapper::Offset(0), true);
/// assert!(matches!(
///     &nodes[0],
///     MdNode::Heading {
///         level: 1,
///         id: Some(id),
///         line_range: Some(SourceLineRange { start: 1, end: 1 }),
///         ..
///     } if id == "setup"
/// ));
/// assert!(matches!(
///     &nodes[1],
///     MdNode::Heading { level: 2, id: Some(id), .. } if id == "setup-1"
/// ));
/// ```
#[must_use]
pub fn parse_markdown(markdown: &str, mapper: LineMapper<'_>, heading_ids: bool) -> Vec<MdNode> {
    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let line_starts = compute_line_starts(markdown);
    let parser = Parser::new_ext(markdown, options).into_offset_iter();
    let mut stack: Vec<Frame> = alloc::vec![Frame::Root(Vec::new())];
    let mut slugs = SlugRegistry::default();

    let map_range = |range: Range<usize>| {
        byte_range_to_line_indices(markdown, &line_starts, range)
            .and_then(|indices| mapper.map_indices(indices))
    };

    for (event, range) in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => stack.push(Frame::Paragraph {
                    children: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::Heading { level, .. } => stack.push(Frame::Heading {
                    level: heading_level_num(level),
                    children: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::BlockQuote(_) => stack.push(Frame::BlockQuote {
                    children: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::CodeBlock(kind) => {
                    let (is_fenced, lang) = match kind {
                        CodeBlockKind::Fenced(info) => (
                            true,
                            info.split_whitespace()
                                .next()
                                .filter(|s| !s.is_empty())
                                .map(String::from),
                        ),
                        CodeBlockKind::Indented => (false, None),
                    };
                    stack.push(Frame::CodeBlock {
                        is_fenced,
                        lang,
                        code: String::new(),
                        code_line_numbers: Vec::new(),
                        at_line_start: true,
                        line_range: map_range(range),
                    });
                }
                Tag::List(ordered_start) => stack.push(Frame::List {
                    ordered_start,
                    items: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::Item => stack.push(Frame::ListItem {
                    checked: None,
                    children: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::Table(alignments) => stack.push(Frame::Table {
                    alignments: alignments.into_iter().map(TableAlignment::from).collect(),
                    head: Vec::new(),
                    head_line_range: None,
                    body: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::TableHead => stack.push(Frame::TableHead {
                    cells: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::TableRow => stack.push(Frame::TableRow {
                    cells: Vec::new(),
                    line_range: map_range(range),
                }),
                Tag::TableCell => {
                    let is_header = matches!(stack.last(), Some(Frame::TableHead { .. }));
                    stack.push(Frame::TableCell {
                        is_header,
                        children: Vec::new(),
                    });
                }
                Tag::Emphasis => stack.push(Frame::Emphasis(Vec::new())),
                Tag::Strong => stack.push(Frame::Strong(Vec::new())),
                Tag::Strikethrough => stack.push(Frame::Strikethrough(Vec::new())),
                Tag::Link {
                    dest_url, title, ..
                } => stack.push(Frame::Link {
                    url: dest_url.into_string(),
                    title: title.into_string(),
                    children: Vec::new(),
                }),
                Tag::Image {
                    dest_url, title, ..
                } => stack.push(Frame::Image {
                    url: dest_url.into_string(),
                    title: title.into_string(),
                    alt: String::new(),
                }),
                Tag::FootnoteDefinition(label) => stack.push(Frame::FootnoteDef {
                    label: label.into_string(),
                    children: Vec::new(),
                    line_range: map_range(range),
                }),
                _ => {}
            },
            Event::End(end_tag) => {
                if stack.len() <= 1 {
                    continue;
                }
                if !frame_matches_end(stack.last(), end_tag) {
                    continue;
                }
                let Some(popped) = stack.pop() else {
                    continue;
                };
                match popped {
                    Frame::TableHead { cells, line_range } => {
                        if let Some(Frame::Table {
                            head,
                            head_line_range,
                            ..
                        }) = stack.last_mut()
                        {
                            *head = cells;
                            *head_line_range = line_range;
                        }
                    }
                    Frame::TableRow { cells, line_range } => {
                        if let Some(Frame::Table { body, .. }) = stack.last_mut() {
                            body.push(MdTableRow { cells, line_range });
                        }
                    }
                    other => {
                        if let Some(node) = frame_into_node(other, heading_ids, &mut slugs)
                            && let Some(parent) = stack.last_mut()
                        {
                            parent.push_node(node);
                        }
                    }
                }
            }
            Event::Text(text) => {
                if let Some(top) = stack.last_mut() {
                    if let Frame::CodeBlock {
                        code,
                        code_line_numbers,
                        at_line_start,
                        ..
                    } = top
                    {
                        let code_ctx = CodeLineContext {
                            markdown,
                            line_starts: &line_starts,
                            mapper,
                        };
                        code_ctx.push_chunk(range, &text, code, code_line_numbers, at_line_start);
                    } else {
                        top.push_text(&text);
                    }
                }
            }
            Event::Code(code) => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::InlineCode(code.into_string()));
                }
            }
            Event::TaskListMarker(checked) => {
                if let Some(Frame::ListItem { checked: slot, .. }) = stack
                    .iter_mut()
                    .rev()
                    .find(|f| matches!(f, Frame::ListItem { .. }))
                {
                    *slot = Some(checked);
                }
            }
            Event::SoftBreak => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::SoftBreak);
                }
            }
            Event::HardBreak => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::HardBreak);
                }
            }
            Event::Rule => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::Rule {
                        line_range: map_range(range),
                    });
                }
            }
            Event::FootnoteReference(label) => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::FootnoteRef(label.into_string()));
                }
            }
            // Escape inline/block raw HTML safely as plain text unless it's an HTML comment.
            Event::Html(html) | Event::InlineHtml(html) => {
                let trimmed = html.trim();
                if !(trimmed.starts_with("<!--") && trimmed.ends_with("-->"))
                    && let Some(top) = stack.last_mut()
                {
                    top.push_text(&html);
                }
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                if let Some(top) = stack.last_mut() {
                    top.push_node(MdNode::InlineCode(math.into_string()));
                }
            }
        }
    }

    match stack.into_iter().next() {
        Some(Frame::Root(nodes)) => nodes,
        _ => Vec::new(),
    }
}

fn frame_matches_end(frame: Option<&Frame>, end: TagEnd) -> bool {
    matches!(
        (frame, end),
        (Some(Frame::Paragraph { .. }), TagEnd::Paragraph)
            | (Some(Frame::Heading { .. }), TagEnd::Heading(_))
            | (Some(Frame::BlockQuote { .. }), TagEnd::BlockQuote(_))
            | (Some(Frame::CodeBlock { .. }), TagEnd::CodeBlock)
            | (Some(Frame::List { .. }), TagEnd::List(_))
            | (Some(Frame::ListItem { .. }), TagEnd::Item)
            | (Some(Frame::Table { .. }), TagEnd::Table)
            | (Some(Frame::TableHead { .. }), TagEnd::TableHead)
            | (Some(Frame::TableRow { .. }), TagEnd::TableRow)
            | (Some(Frame::TableCell { .. }), TagEnd::TableCell)
            | (Some(Frame::Emphasis(_)), TagEnd::Emphasis)
            | (Some(Frame::Strong(_)), TagEnd::Strong)
            | (Some(Frame::Strikethrough(_)), TagEnd::Strikethrough)
            | (Some(Frame::Link { .. }), TagEnd::Link)
            | (Some(Frame::Image { .. }), TagEnd::Image)
            | (Some(Frame::FootnoteDef { .. }), TagEnd::FootnoteDefinition)
    )
}

fn frame_into_node(frame: Frame, heading_ids: bool, slugs: &mut SlugRegistry) -> Option<MdNode> {
    match frame {
        Frame::Heading {
            level,
            children,
            line_range,
        } => {
            let id = if heading_ids {
                let mut plain = String::new();
                collect_plain_text(&children, &mut plain);
                slugs.assign(&plain)
            } else {
                None
            };
            Some(MdNode::Heading {
                level,
                id,
                children,
                line_range,
            })
        }
        Frame::Paragraph {
            children,
            line_range,
        } => Some(MdNode::Paragraph {
            children,
            line_range,
        }),
        Frame::BlockQuote {
            children,
            line_range,
        } => Some(MdNode::BlockQuote {
            children,
            line_range,
        }),
        Frame::CodeBlock {
            is_fenced,
            lang,
            code,
            code_line_numbers,
            at_line_start: _,
            line_range,
        } => Some(MdNode::CodeBlock {
            is_fenced,
            lang,
            code,
            code_line_numbers,
            line_range,
        }),
        Frame::List {
            ordered_start,
            items,
            line_range,
        } => Some(MdNode::List {
            ordered_start,
            items,
            line_range,
        }),
        Frame::ListItem {
            checked,
            children,
            line_range,
        } => Some(MdNode::ListItem {
            checked,
            children,
            line_range,
        }),
        Frame::Table {
            alignments,
            head,
            head_line_range,
            body,
            line_range,
        } => Some(MdNode::Table {
            alignments,
            head,
            head_line_range,
            body,
            line_range,
        }),
        Frame::TableCell {
            is_header,
            children,
        } => Some(MdNode::TableCell {
            is_header,
            children,
        }),
        Frame::Strong(children) => Some(MdNode::Strong(children)),
        Frame::Emphasis(children) => Some(MdNode::Emphasis(children)),
        Frame::Strikethrough(children) => Some(MdNode::Strikethrough(children)),
        Frame::Link {
            url,
            title,
            children,
        } => Some(MdNode::Link {
            url,
            title,
            children,
        }),
        Frame::Image { url, title, alt } => Some(MdNode::Image { url, alt, title }),
        Frame::FootnoteDef {
            label,
            children,
            line_range,
        } => Some(MdNode::FootnoteDef {
            label,
            children,
            line_range,
        }),
        Frame::Root(_) | Frame::TableHead { .. } | Frame::TableRow { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frontmatter::extract_frontmatter;

    /// Verifies GFM tables, task lists, HTML comment stripping, and literal raw-HTML escaping.
    #[test]
    fn parses_gfm_tables_tasklists_and_ignores_html_comments() {
        let md = "# Title\n\n<!-- hidden -->\n\n- [x] Done\n- [ ] Todo\n\n| A | B |\n| --- | ---: |\n| 1 | ~~old~~ |\n\n<script>bad</script>\n";
        let nodes = parse_markdown(md, LineMapper::Offset(0), false);

        assert!(matches!(
            nodes[0],
            MdNode::Heading {
                level: 1,
                id: None,
                ..
            }
        ));
        assert!(nodes.iter().any(|n| matches!(
            n,
            MdNode::List { items, .. } if matches!(items.first(), Some(MdNode::ListItem { checked: Some(true), .. }))
        )));
        assert!(nodes.iter().any(|n| matches!(
            n,
            MdNode::Table { alignments, .. }
                if alignments.as_slice() == [TableAlignment::None, TableAlignment::Right]
        )));
        let flat = alloc::format!("{nodes:?}");
        assert!(!flat.contains("hidden"));
        assert!(flat.contains("Text(\"<script>bad</script>"));
    }

    /// Verifies frontmatter line offsets and CRLF line endings map to accurate 1-based line ranges.
    #[test]
    fn maps_markdown_blocks_to_source_lines_with_frontmatter_offset_and_crlf() {
        let doc = "---\r\ntitle: Demo\r\n---\r\n# Heading\r\n\r\nPara line 1\r\nPara line 2\r\n\r\n- Item A\r\n- Item B\r\n\r\n```rust\r\nlet x = 1;\r\n```\r\n\r\n| K | V |\r\n| - | - |\r\n| a | b |\r\n\r\n---\r\n";
        let extracted = extract_frontmatter(doc);
        let fm_offset = u32::try_from(extracted.raw_lines.len()).unwrap();
        assert_eq!(fm_offset, 3);

        let nodes = parse_markdown(&extracted.content, LineMapper::Offset(fm_offset), false);
        assert!(matches!(
            nodes[0],
            MdNode::Heading {
                level: 1,
                line_range: Some(SourceLineRange { start: 4, end: 4 }),
                ..
            }
        ));
        assert!(matches!(
            nodes[1],
            MdNode::Paragraph {
                line_range: Some(SourceLineRange { start: 6, end: 7 }),
                ..
            }
        ));
        assert!(matches!(
            &nodes[2],
            MdNode::List {
                items,
                line_range: Some(SourceLineRange { start: 9, end: 10 }),
                ..
            } if matches!(
                items.first(),
                Some(MdNode::ListItem { line_range: Some(SourceLineRange { start: 9, end: 9 }), .. })
            ) && matches!(
                items.get(1),
                Some(MdNode::ListItem { line_range: Some(SourceLineRange { start: 10, end: 10 }), .. })
            )
        ));
        assert!(matches!(
            nodes[3],
            MdNode::CodeBlock {
                is_fenced: true,
                line_range: Some(SourceLineRange { start: 12, end: 14 }),
                ..
            }
        ));
        assert!(matches!(
            &nodes[4],
            MdNode::Table {
                head_line_range: Some(SourceLineRange { start: 16, end: 16 }),
                body,
                line_range: Some(SourceLineRange { start: 16, end: 18 }),
                ..
            } if body.len() == 1 && body[0].line_range == Some(SourceLineRange { start: 18, end: 18 })
        ));
        assert!(matches!(
            nodes[5],
            MdNode::Rule {
                line_range: Some(SourceLineRange { start: 20, end: 20 }),
            }
        ));
    }

    /// Verifies GitHub-style heading slug generation and collision-free deduplication.
    #[test]
    fn deduplicates_heading_slugs_including_explicit_numeric_suffix_collisions() {
        let md = "# Setup 1\n\n# Setup\n\n## `Setup`!\n\n### Setup\n\n#### !!!\n";
        let nodes = parse_markdown(md, LineMapper::Offset(0), true);
        let ids: Vec<Option<&str>> = nodes
            .iter()
            .filter_map(|n| match n {
                MdNode::Heading { id, .. } => Some(id.as_deref()),
                _ => None,
            })
            .collect();
        assert_eq!(
            ids,
            alloc::vec![
                Some("setup-1"),
                Some("setup"),
                Some("setup-2"),
                Some("setup-3"),
                None,
            ]
        );
    }

    /// Verifies `LineMapper::Table` resolves sparse line numbers from diff blocks.
    #[test]
    fn maps_sparse_line_table_ranges() {
        let table = [Some(11), None, Some(15)];
        let nodes = parse_markdown(
            "Line one\nline two\nline three",
            LineMapper::Table(&table),
            false,
        );
        assert!(matches!(
            nodes[0],
            MdNode::Paragraph {
                line_range: Some(SourceLineRange { start: 11, end: 15 }),
                ..
            }
        ));
    }

    /// Verifies per-line source coordinates for fenced, blank-leading, CRLF, blockquote-nested,
    /// indented, and table-mapped code blocks.
    #[test]
    fn maps_per_line_code_block_coordinates_for_fenced_indented_and_crlf() {
        // Fenced block with leading blank line, interior blank line, and CRLF endings.
        let fenced = "Intro\r\n\r\n```rust\r\n\r\nlet a = 1;\r\n\r\nlet b = 2;\r\n```\r\n";
        let nodes = parse_markdown(fenced, LineMapper::Offset(0), false);
        assert!(matches!(
            &nodes[1],
            MdNode::CodeBlock {
                is_fenced: true,
                lang: Some(lang),
                code_line_numbers,
                line_range: Some(SourceLineRange { start: 3, end: 8 }),
                ..
            } if lang == "rust" && code_line_numbers.as_slice() == [Some(4), Some(5), Some(6), Some(7)]
        ));

        // Indented code block with blank middle line and frontmatter offset.
        let indented = "Intro\n\n    line_one()\n\n    line_three()\n";
        let nodes = parse_markdown(indented, LineMapper::Offset(3), false);
        assert!(matches!(
            &nodes[1],
            MdNode::CodeBlock {
                is_fenced: false,
                lang: None,
                code_line_numbers,
                ..
            } if code_line_numbers.as_slice() == [Some(6), Some(7), Some(8)]
        ));

        // Blockquote-nested fenced block preserves each line's exact source row.
        let quoted = "> ```rust\n> fn a() {}\n> fn b() {}\n> ```\n";
        let nodes = parse_markdown(quoted, LineMapper::Offset(0), false);
        let MdNode::BlockQuote { children, .. } = &nodes[0] else {
            panic!("expected blockquote");
        };
        assert!(matches!(
            &children[0],
            MdNode::CodeBlock {
                is_fenced: true,
                code_line_numbers,
                ..
            } if code_line_numbers.as_slice() == [Some(2), Some(3)]
        ));

        // Sparse LineMapper::Table maps each code line via the table.
        let table = [Some(20), Some(21), None, Some(23), Some(24)];
        let nodes = parse_markdown(
            "```rust\nfirst\nsecond\nthird\n```",
            LineMapper::Table(&table),
            false,
        );
        assert!(matches!(
            &nodes[0],
            MdNode::CodeBlock {
                is_fenced: true,
                code_line_numbers,
                line_range: Some(SourceLineRange { start: 20, end: 24 }),
                ..
            } if code_line_numbers.as_slice() == [Some(21), None, Some(23)]
        ));
    }

    /// Verifies tight list items with nested sublists compute leading-only spans while loose items
    /// delegate to their child blocks.
    #[test]
    fn computes_tight_list_item_leading_ranges_and_skips_loose_items() {
        let md = "- Parent line 1\n  parent line 2\n  - Child 1\n  - Child 2\n- Simple sibling\n";
        let nodes = parse_markdown(md, LineMapper::Offset(0), false);
        let MdNode::List { items, .. } = &nodes[0] else {
            panic!("expected list");
        };

        let MdNode::ListItem {
            children: parent_children,
            line_range: parent_range,
            ..
        } = &items[0]
        else {
            panic!("expected first item");
        };
        assert_eq!(*parent_range, Some(SourceLineRange::new(1, 4)));
        assert_eq!(
            tight_list_item_leading_range(parent_children, *parent_range),
            Some(SourceLineRange::new(1, 2)),
        );

        let MdNode::ListItem {
            children: sibling_children,
            line_range: sibling_range,
            ..
        } = &items[1]
        else {
            panic!("expected second item");
        };
        assert_eq!(
            tight_list_item_leading_range(sibling_children, *sibling_range),
            Some(SourceLineRange::new(5, 5)),
        );

        // Loose list items wrap their content in a Paragraph block and delegate to it.
        let loose = "- First paragraph\n\n- Second paragraph\n";
        let loose_nodes = parse_markdown(loose, LineMapper::Offset(0), false);
        let MdNode::List {
            items: loose_items, ..
        } = &loose_nodes[0]
        else {
            panic!("expected loose list");
        };
        let MdNode::ListItem {
            children: loose_children,
            line_range: loose_range,
            ..
        } = &loose_items[0]
        else {
            panic!("expected loose item");
        };
        assert_eq!(
            tight_list_item_leading_range(loose_children, *loose_range),
            None,
        );
    }
}
