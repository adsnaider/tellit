//! Full-document structural indexing and diff-aware block grouping for Markdown Preview.
//!
//! Parses full base/target Markdown blobs once into [`DocStructure`] (frontmatter line count,
//! fenced/indented code blocks, and GFM tables with parsed inline cells) so Preview hunks never
//! misparse mid-table edits, mid-fence hunks, edited fence delimiters, mid-frontmatter hunks, or
//! 4-space-indented list continuations. When blobs are still loading, falls back to running the
//! same extractor on the chunk's reconstructed old and new sides.

use alloc::string::String;
use alloc::vec::Vec;

use tellit_md_render::{
    LineMapper, MdNode, MdTableRow, SourceLineRange, TableAlignment, TableDiffMode, TableDiffRow,
    TableDiffRowKind, TableDiffSection, extract_frontmatter, is_mermaid_lang, parse_markdown,
    range_from_line_numbers,
};
use tellit_types::DiffLineKind;

use crate::components::text_diff::expanded::MergedChunk;

/// Diff status of a grouped Preview block or code diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewBlockKind {
    /// Purely added lines from the target revision.
    Add,
    /// Deleted lines from the base revision.
    Delete,
    /// Replacement lines added immediately after a deletion run.
    Change,
    /// Unchanged context lines present in both revisions.
    Context,
}

/// One raw source line belonging to a [`PreviewBlock`] or [`PreviewRenderBlock::Markdown`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewSourceLine {
    /// Raw line text without trailing `\n`.
    pub content: String,
    /// 1-based line number in the base revision, when present.
    pub old_line: Option<u32>,
    /// 1-based line number in the target revision, when present.
    pub new_line: Option<u32>,
}

/// Homogeneous run of diff lines within a single [`MergedChunk`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewBlock {
    /// Zero-based index of the originating [`MergedChunk`].
    pub chunk_index: usize,
    /// Diff kind shared by every line in this block.
    pub kind: PreviewBlockKind,
    /// Ordered source lines in this block.
    pub lines: Vec<PreviewSourceLine>,
}

/// One line inside a [`PreviewRenderBlock::FencedCode`] block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewCodeLine {
    /// Diff status of this code line.
    pub kind: PreviewBlockKind,
    /// Code line content (with block indentation stripped when appropriate).
    pub content: String,
    /// 1-based line number in the base revision, when present.
    pub old_line: Option<u32>,
    /// 1-based line number in the target revision, when present.
    pub new_line: Option<u32>,
}

impl PreviewCodeLine {
    /// Returns the preferred 1-based display line (`new_line` if present, otherwise `old_line`).
    #[must_use]
    pub const fn display_line(&self) -> Option<u32> {
        match self.new_line {
            Some(line) => Some(line),
            None => self.old_line,
        }
    }
}

/// Render-ready structural block emitted by [`build_render_blocks_with_context`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreviewRenderBlock {
    /// Standard Markdown block rendered via `render_markdown_with_table_annotated` (or `.md-plain-def`).
    Markdown {
        /// Diff kind controlling border and side attribution.
        kind: PreviewBlockKind,
        /// Source lines (already dedented when non-code).
        lines: Vec<PreviewSourceLine>,
        /// When `true`, render verbatim as `.md-plain-def` (e.g. deleted unwrapped fence markers).
        force_plain: bool,
    },
    /// Diff-annotated fenced or indented code block (including Mermaid diagrams).
    FencedCode {
        /// Optional language tag borrowed from the enclosing [`DocCodeBlock`].
        lang: Option<String>,
        /// Diff lines inside the code block (fence markers stripped).
        lines: Vec<PreviewCodeLine>,
        /// 1-based line span covering this hunk's old-side code lines (including fences).
        old_line_range: Option<SourceLineRange>,
        /// 1-based line span covering this hunk's new-side code lines (including fences).
        new_line_range: Option<SourceLineRange>,
        /// Full base-revision code body for mid-hunk Mermaid diagram rendering.
        full_old_source: Option<String>,
        /// Full target-revision code body for mid-hunk Mermaid diagram rendering.
        full_new_source: Option<String>,
    },
    /// Diff-aware GFM table rendered via `TableDiffBlock`.
    TableDiff {
        /// Unified or Before/After table diff payload.
        mode: TableDiffMode,
        /// 1-based line span attached to the outer wrapper for scroll-anchor restoration.
        line_range: Option<SourceLineRange>,
    },
}

/// Controls whether same-column-count table diffs stay unified or emit Before / After Split panes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableDiffPreference {
    /// Emit `TableDiffMode::Unified` when column counts match, splitting only on column-count
    /// changes.
    #[default]
    UnifiedWhenCompatible,
    /// Emit `TableDiffMode::Split` whenever both base and target tables exist (used in Split
    /// Markdown Preview).
    PreferSplit,
}

/// Render-ready Preview block paired with its originating [`MergedChunk`] index so Split pairing
/// never crosses hidden gaps between diff hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRenderItem {
    /// Zero-based index of the originating [`MergedChunk`].
    pub chunk_index: usize,
    /// Structural block to render.
    pub block: PreviewRenderBlock,
}

/// Structural metadata for one fenced or indented code block in a parsed Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocCodeBlock {
    /// `true` for fenced code blocks (` ``` ` / `~~~`), `false` for 4-space indented code blocks.
    pub is_fenced: bool,
    /// Optional language info token (such as `"rust"` or `"mermaid"`).
    pub lang: Option<String>,
    /// Inclusive 1-based line span covering the code block (including fence lines).
    pub line_range: SourceLineRange,
    /// 1-based opening fence line number for fenced blocks.
    pub open_fence_line: Option<u32>,
    /// 1-based closing fence line number when a closing fence is present.
    pub close_fence_line: Option<u32>,
    /// Leading indent column width on the opening fence line (used for list-indented fences).
    pub open_indent: usize,
    /// Normalized raw code body (single trailing newline stripped).
    pub code: String,
}

impl DocCodeBlock {
    fn contains_line(&self, line: u32) -> bool {
        self.line_range.start <= line && line <= self.line_range.end
    }

    fn is_fence_line(&self, line: Option<u32>) -> bool {
        let Some(ln) = line else {
            return false;
        };
        self.open_fence_line == Some(ln) || self.close_fence_line == Some(ln)
    }
}

/// Structural metadata for one GFM table in a parsed Markdown document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocTable {
    /// Inclusive 1-based line span covering header, delimiter, and body rows.
    pub line_range: SourceLineRange,
    /// 1-based source line number of the table header row.
    pub head_line: u32,
    /// 1-based source line number of the table delimiter (`| --- |`) row.
    pub delimiter_line: u32,
    /// Per-column alignments parsed from the delimiter row.
    pub alignments: Vec<TableAlignment>,
    /// Parsed header cell nodes (`MdNode::TableCell`).
    pub head: Vec<MdNode>,
    /// Parsed body rows with exact 1-based source line ranges.
    pub body: Vec<MdTableRow>,
}

impl DocTable {
    fn contains_line(&self, line: u32) -> bool {
        self.line_range.start <= line && line <= self.line_range.end
    }

    /// Returns the column count of this table (at least `1`).
    #[must_use]
    pub fn col_count(&self) -> usize {
        let body_max = self.body.iter().map(|r| r.cells.len()).max().unwrap_or(0);
        self.alignments
            .len()
            .max(self.head.len())
            .max(body_max)
            .max(1)
    }

    fn body_row_at(&self, line: u32) -> Option<&MdTableRow> {
        self.body.iter().find(|r| {
            r.line_range
                .is_some_and(|lr| lr.start <= line && line <= lr.end)
        })
    }
}

/// Structural index of a parsed Markdown document used to ground diff hunks in full context.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocStructure {
    /// Number of leading lines belonging to YAML frontmatter (0 when absent).
    pub frontmatter_lines: u32,
    /// All fenced and indented code blocks in document order (including nested containers).
    pub code_blocks: Vec<DocCodeBlock>,
    /// All GFM tables in document order (including nested containers).
    pub tables: Vec<DocTable>,
}

impl DocStructure {
    fn find_code_block(&self, line: u32, allow_indented: bool) -> Option<usize> {
        self.code_blocks
            .iter()
            .position(|cb| (allow_indented || cb.is_fenced) && cb.contains_line(line))
    }

    fn find_table(&self, line: u32) -> Option<usize> {
        self.tables.iter().position(|t| t.contains_line(line))
    }
}

/// Line-count and content-prefix inputs for stripping leading YAML frontmatter from Preview blocks.
#[derive(Debug, Clone, Copy)]
pub struct FrontmatterStripInput<'a> {
    /// Number of base-revision lines belonging to YAML frontmatter (`0` when absent).
    pub base_fm_lines: u32,
    /// Number of target-revision lines belonging to YAML frontmatter (`0` when absent).
    pub target_fm_lines: u32,
    /// Whether the base document frontmatter count is known (from loaded blob).
    pub base_known: bool,
    /// Whether the target document frontmatter count is known (from loaded blob).
    pub target_known: bool,
    /// Raw base frontmatter lines used only for fallback content-prefix stripping.
    pub base_raw_lines: &'a [String],
    /// Raw target frontmatter lines used only for fallback content-prefix stripping.
    pub target_raw_lines: &'a [String],
}

fn append_preview_line(
    blocks: &mut Vec<PreviewBlock>,
    chunk_index: usize,
    kind: PreviewBlockKind,
    line: PreviewSourceLine,
) {
    if let Some(last) = blocks.last_mut()
        && last.chunk_index == chunk_index
        && last.kind == kind
    {
        last.lines.push(line);
        return;
    }
    blocks.push(PreviewBlock {
        chunk_index,
        kind,
        lines: alloc::vec![line],
    });
}

fn flush_deletes(
    blocks: &mut Vec<PreviewBlock>,
    chunk_index: usize,
    pending: &mut Vec<PreviewSourceLine>,
) {
    for line in pending.drain(..) {
        append_preview_line(blocks, chunk_index, PreviewBlockKind::Delete, line);
    }
}

/// Groups diff lines from [`MergedChunk`]s into homogeneous [`PreviewBlock`] runs without merging
/// across chunk boundaries.
#[must_use]
pub fn build_preview_blocks(chunks: &[MergedChunk]) -> Vec<PreviewBlock> {
    let mut blocks = Vec::new();
    let mut pending_deletes = Vec::new();
    let mut in_change = false;

    for (chunk_index, chunk) in chunks.iter().enumerate() {
        for line in chunk.iter_lines() {
            let src_line = PreviewSourceLine {
                content: line.content.clone(),
                old_line: line.old_line_number,
                new_line: line.new_line_number,
            };
            match line.kind {
                DiffLineKind::Delete => {
                    pending_deletes.push(src_line);
                }
                DiffLineKind::Add => {
                    if !pending_deletes.is_empty() {
                        flush_deletes(&mut blocks, chunk_index, &mut pending_deletes);
                        in_change = true;
                    }
                    let kind = if in_change {
                        PreviewBlockKind::Change
                    } else {
                        PreviewBlockKind::Add
                    };
                    append_preview_line(&mut blocks, chunk_index, kind, src_line);
                }
                DiffLineKind::Context => {
                    flush_deletes(&mut blocks, chunk_index, &mut pending_deletes);
                    in_change = false;
                    append_preview_line(
                        &mut blocks,
                        chunk_index,
                        PreviewBlockKind::Context,
                        src_line,
                    );
                }
            }
        }
        flush_deletes(&mut blocks, chunk_index, &mut pending_deletes);
        in_change = false;
    }

    blocks
}

fn leading_indent_columns(line: &str) -> usize {
    let mut cols = 0usize;
    for ch in line.chars() {
        match ch {
            ' ' => cols += 1,
            '\t' => cols += 4 - (cols % 4),
            _ => break,
        }
    }
    cols
}

fn strip_indent_columns(line: &str, cols_to_strip: usize) -> String {
    if cols_to_strip == 0 {
        return String::from(line);
    }
    let mut cols = 0usize;
    let mut byte_idx = 0usize;
    for (idx, ch) in line.char_indices() {
        if cols >= cols_to_strip {
            byte_idx = idx;
            return String::from(&line[byte_idx..]);
        }
        match ch {
            ' ' => {
                cols += 1;
                byte_idx = idx + 1;
            }
            '\t' => {
                let next_cols = cols + (4 - (cols % 4));
                byte_idx = idx + 1;
                if next_cols > cols_to_strip {
                    let remainder = next_cols - cols_to_strip;
                    let mut out = String::with_capacity(remainder + line.len() - byte_idx);
                    for _ in 0..remainder {
                        out.push(' ');
                    }
                    out.push_str(&line[byte_idx..]);
                    return out;
                }
                cols = next_cols;
            }
            _ => {
                byte_idx = idx;
                return String::from(&line[byte_idx..]);
            }
        }
    }
    String::from(&line[byte_idx..])
}

fn strip_blockquote_prefixes(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if let Some(rest) = trimmed.strip_prefix('>') {
            line = rest;
        } else {
            return trimmed;
        }
    }
}

fn strip_leading_list_marker(line: &str) -> &str {
    let trimmed = line.trim_start_matches([' ', '\t']);
    for marker in ['-', '*', '+'] {
        if let Some(rest) = trimmed.strip_prefix(marker)
            && (rest.is_empty() || rest.starts_with([' ', '\t']))
        {
            return rest.trim_start_matches([' ', '\t']);
        }
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let after_digits = &trimmed[digits..];
        if let Some(rest) = after_digits
            .strip_prefix('.')
            .or_else(|| after_digits.strip_prefix(')'))
            && (rest.is_empty() || rest.starts_with([' ', '\t']))
        {
            return rest.trim_start_matches([' ', '\t']);
        }
    }
    trimmed
}

#[derive(Clone, Copy)]
struct FenceSpec {
    marker: char,
    len: usize,
}

fn extract_fence_spec(raw_line: &str) -> Option<FenceSpec> {
    let stripped = strip_leading_list_marker(strip_blockquote_prefixes(raw_line));
    let first = stripped.chars().next()?;
    if first != '`' && first != '~' {
        return None;
    }
    let len = stripped.chars().take_while(|&c| c == first).count();
    if len < 3 {
        return None;
    }
    if first == '`' && stripped[len..].contains('`') {
        return None;
    }
    Some(FenceSpec { marker: first, len })
}

fn is_closing_fence_line(raw_line: &str, spec: FenceSpec) -> bool {
    let stripped = strip_blockquote_prefixes(raw_line).trim_end();
    if stripped.is_empty() {
        return false;
    }
    let count = stripped.chars().count();
    count >= spec.len && stripped.chars().all(|c| c == spec.marker)
}

fn collect_structure_nodes(
    nodes: Vec<MdNode>,
    raw_lines: &[&str],
    out_code: &mut Vec<DocCodeBlock>,
    out_tables: &mut Vec<DocTable>,
) {
    for node in nodes {
        match node {
            MdNode::CodeBlock {
                is_fenced,
                lang,
                code,
                code_line_numbers,
                line_range,
            } => {
                let Some(lr) = line_range else {
                    continue;
                };
                let normalized_code = code
                    .strip_suffix("\r\n")
                    .or_else(|| code.strip_suffix('\n'))
                    .unwrap_or(&code);
                let (open_fence_line, close_fence_line, open_indent) = if is_fenced {
                    let open_raw = lr
                        .start
                        .checked_sub(1)
                        .and_then(|idx| raw_lines.get(idx as usize))
                        .copied()
                        .unwrap_or("");
                    let open_indent = leading_indent_columns(open_raw);
                    let close_line = if lr.end > lr.start {
                        let end_raw = lr
                            .end
                            .checked_sub(1)
                            .and_then(|idx| raw_lines.get(idx as usize))
                            .copied()
                            .unwrap_or("");
                        match extract_fence_spec(open_raw) {
                            Some(spec) => is_closing_fence_line(end_raw, spec).then_some(lr.end),
                            None => code_line_numbers
                                .last()
                                .copied()
                                .flatten()
                                .is_none_or(|last| last < lr.end)
                                .then_some(lr.end),
                        }
                    } else {
                        None
                    };
                    (Some(lr.start), close_line, open_indent)
                } else {
                    (None, None, 0)
                };
                out_code.push(DocCodeBlock {
                    is_fenced,
                    lang,
                    line_range: lr,
                    open_fence_line,
                    close_fence_line,
                    open_indent,
                    code: String::from(normalized_code),
                });
            }
            MdNode::Table {
                alignments,
                head,
                head_line_range,
                body,
                line_range,
            } => {
                let Some(lr) = line_range else {
                    continue;
                };
                let head_line = head_line_range.map_or(lr.start, |r| r.start);
                let delimiter_line = head_line_range
                    .map_or(lr.start, |r| r.end)
                    .saturating_add(1);
                out_tables.push(DocTable {
                    line_range: lr,
                    head_line,
                    delimiter_line,
                    alignments,
                    head,
                    body,
                });
            }
            MdNode::BlockQuote { children, .. }
            | MdNode::ListItem { children, .. }
            | MdNode::FootnoteDef { children, .. } => {
                collect_structure_nodes(children, raw_lines, out_code, out_tables);
            }
            MdNode::List { items, .. } => {
                collect_structure_nodes(items, raw_lines, out_code, out_tables);
            }
            _ => {}
        }
    }
}

fn extract_doc_structure_body(body: &str, full_raw_lines: &[&str], offset: u32) -> DocStructure {
    let nodes = parse_markdown(body, LineMapper::Offset(offset), false);
    let mut code_blocks = Vec::new();
    let mut tables = Vec::new();
    collect_structure_nodes(nodes, full_raw_lines, &mut code_blocks, &mut tables);
    DocStructure {
        frontmatter_lines: offset,
        code_blocks,
        tables,
    }
}

/// Parses a full Markdown document (including optional YAML frontmatter) into a [`DocStructure`].
#[must_use]
pub fn extract_doc_structure(content: &str) -> DocStructure {
    let extracted = extract_frontmatter(content);
    let fm_lines = u32::try_from(extracted.raw_lines.len()).unwrap_or(u32::MAX);
    let raw_lines: Vec<&str> = content.lines().collect();
    extract_doc_structure_body(&extracted.content, &raw_lines, fm_lines)
}

/// Strips YAML frontmatter lines from Preview blocks using exact line counts when full document
/// metadata is available, falling back to content-prefix matching otherwise.
#[must_use]
pub fn strip_frontmatter_blocks_with_counts(
    blocks: Vec<PreviewBlock>,
    input: FrontmatterStripInput<'_>,
) -> Vec<PreviewBlock> {
    let has_line_counts = (input.base_known && input.base_fm_lines > 0)
        || (input.target_known && input.target_fm_lines > 0);
    if has_line_counts {
        let mut out = Vec::with_capacity(blocks.len());
        for block in blocks {
            let kept: Vec<PreviewSourceLine> = block
                .lines
                .into_iter()
                .filter(|line| {
                    let is_fm = match block.kind {
                        PreviewBlockKind::Delete => {
                            input.base_known
                                && input.base_fm_lines > 0
                                && line.old_line.is_some_and(|n| n <= input.base_fm_lines)
                        }
                        PreviewBlockKind::Add | PreviewBlockKind::Change => {
                            input.target_known
                                && input.target_fm_lines > 0
                                && line.new_line.is_some_and(|n| n <= input.target_fm_lines)
                        }
                        PreviewBlockKind::Context => {
                            let in_base = input.base_fm_lines > 0
                                && line.old_line.is_some_and(|n| n <= input.base_fm_lines);
                            let in_target = input.target_fm_lines > 0
                                && line.new_line.is_some_and(|n| n <= input.target_fm_lines);
                            match (input.base_known, input.target_known) {
                                (true, true) => in_base && in_target,
                                (true, false) => in_base,
                                (false, true) => in_target,
                                (false, false) => false,
                            }
                        }
                    };
                    !is_fm
                })
                .collect();
            if !kept.is_empty() {
                out.push(PreviewBlock {
                    chunk_index: block.chunk_index,
                    kind: block.kind,
                    lines: kept,
                });
            }
        }
        return out;
    }

    strip_frontmatter_by_content_prefix(blocks, input.base_raw_lines, input.target_raw_lines)
}

fn strip_frontmatter_by_content_prefix(
    blocks: Vec<PreviewBlock>,
    base_lines: &[String],
    target_lines: &[String],
) -> Vec<PreviewBlock> {
    if base_lines.is_empty() && target_lines.is_empty() {
        return blocks;
    }

    let mut base_idx = 0usize;
    let mut target_idx = 0usize;
    let mut stripping = true;
    let mut result = Vec::new();

    for block in blocks {
        if !stripping {
            result.push(block);
            continue;
        }

        let mut kept = Vec::new();
        for src_line in block.lines {
            if !stripping {
                kept.push(src_line);
                continue;
            }
            let line = src_line
                .content
                .strip_suffix('\r')
                .unwrap_or(&src_line.content);
            let base_matches = base_lines.get(base_idx).is_some_and(|b| b == line);
            let target_matches = target_lines.get(target_idx).is_some_and(|t| t == line);

            let matched = match block.kind {
                PreviewBlockKind::Delete => {
                    if base_matches {
                        base_idx += 1;
                    }
                    base_matches
                }
                PreviewBlockKind::Add | PreviewBlockKind::Change => {
                    if target_matches {
                        target_idx += 1;
                    }
                    target_matches
                }
                PreviewBlockKind::Context => {
                    let ok = (base_lines.is_empty() || base_matches)
                        && (target_lines.is_empty() || target_matches);
                    if ok {
                        if base_matches {
                            base_idx += 1;
                        }
                        if target_matches {
                            target_idx += 1;
                        }
                    }
                    ok
                }
            };

            if !matched {
                stripping = false;
                kept.push(src_line);
                continue;
            }

            if base_idx >= base_lines.len() && target_idx >= target_lines.len() {
                stripping = false;
            }
        }

        if !kept.is_empty() {
            result.push(PreviewBlock {
                chunk_index: block.chunk_index,
                kind: block.kind,
                lines: kept,
            });
        }
    }

    result
}

fn list_marker_width(trimmed: &str) -> Option<usize> {
    for marker in ['-', '*', '+'] {
        if let Some(rest) = trimmed.strip_prefix(marker) {
            if rest.is_empty() {
                return Some(2);
            }
            if let Some(first_ws) = rest.chars().next()
                && (first_ws == ' ' || first_ws == '\t')
            {
                let ws_cols = leading_indent_columns(rest).max(1);
                return Some(1 + ws_cols);
            }
        }
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let after_digits = &trimmed[digits..];
        if let Some(rest) = after_digits
            .strip_prefix('.')
            .or_else(|| after_digits.strip_prefix(')'))
        {
            if rest.is_empty() {
                return Some(digits + 2);
            }
            if let Some(first_ws) = rest.chars().next()
                && (first_ws == ' ' || first_ws == '\t')
            {
                let ws_cols = leading_indent_columns(rest).max(1);
                return Some(digits + 1 + ws_cols);
            }
        }
    }
    None
}

fn starts_with_list_or_blockquote_marker(trimmed: &str) -> bool {
    trimmed.starts_with('>') || list_marker_width(trimmed).is_some()
}

/// Normalizes leading indentation on non-code Markdown lines 1-to-1 so isolated 4-space-indented
/// list items and continuation paragraphs do not trigger CommonMark indented code blocks.
///
/// When `full_doc_verified` is `false` (pre-load fallback before full blobs arrive), dedenting is
/// restricted to lines anchored by a list or blockquote marker so genuine 4-space indented code
/// blocks are not flattened.
#[must_use]
pub fn dedent_non_code_lines(lines: &[String], full_doc_verified: bool) -> Vec<String> {
    let mut out = Vec::with_capacity(lines.len());
    let mut strip_base: Option<usize> = None;
    let mut in_list = false;
    let mut active_list_content_col = 0usize;
    let mut after_blank = false;

    for line in lines {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if trimmed.is_empty() {
            out.push(String::new());
            after_blank = true;
            if !full_doc_verified || !in_list {
                strip_base = None;
                in_list = false;
                active_list_content_col = 0;
            }
            continue;
        }

        let indent = leading_indent_columns(line);
        let marker_w = list_marker_width(trimmed);
        let is_container_marker = starts_with_list_or_blockquote_marker(trimmed);

        if !full_doc_verified {
            match strip_base {
                None => {
                    if indent >= 4 && is_container_marker {
                        strip_base = Some(indent);
                        in_list = marker_w.is_some();
                        out.push(strip_indent_columns(line, indent));
                    } else {
                        out.push(line.clone());
                    }
                }
                Some(base) => {
                    if indent < base {
                        if indent >= 4 && is_container_marker {
                            strip_base = Some(indent);
                            in_list = marker_w.is_some();
                            out.push(strip_indent_columns(line, indent));
                        } else {
                            strip_base = None;
                            in_list = marker_w.is_some();
                            out.push(line.clone());
                        }
                    } else {
                        out.push(strip_indent_columns(line, base));
                    }
                }
            }
            after_blank = false;
            continue;
        }

        let normalized = match strip_base {
            None => {
                if indent >= 4 {
                    if in_list && !after_blank {
                        // Lazy continuation line directly after a list line.
                        line.clone()
                    } else if in_list && indent < active_list_content_col + 4 {
                        // Valid indented continuation inside an active top-level list item.
                        line.clone()
                    } else {
                        strip_base = Some(indent);
                        strip_indent_columns(line, indent)
                    }
                } else {
                    line.clone()
                }
            }
            Some(base) => {
                if indent < base {
                    if indent == 0 {
                        strip_base = None;
                        line.clone()
                    } else {
                        strip_base = Some(indent);
                        strip_indent_columns(line, indent)
                    }
                } else {
                    let candidate = strip_indent_columns(line, base);
                    let cand_indent = leading_indent_columns(&candidate);
                    if after_blank
                        && in_list
                        && marker_w.is_none()
                        && cand_indent >= active_list_content_col + 4
                    {
                        // Prevent over-indented list continuations after a blank line from
                        // turning into indented code blocks inside the list item.
                        strip_indent_columns(
                            &candidate,
                            cand_indent.saturating_sub(active_list_content_col),
                        )
                    } else {
                        candidate
                    }
                }
            }
        };

        let out_indent = leading_indent_columns(&normalized);
        if let Some(w) = marker_w {
            in_list = true;
            active_list_content_col = out_indent + w;
        } else if after_blank && out_indent == 0 {
            in_list = false;
            active_list_content_col = 0;
        }

        out.push(normalized);
        after_blank = false;
    }

    out
}

#[derive(Clone)]
struct ChunkLine {
    kind: PreviewBlockKind,
    content: String,
    old_line: Option<u32>,
    new_line: Option<u32>,
    old_lookup: Option<u32>,
    new_lookup: Option<u32>,
}

impl ChunkLine {
    fn to_source_line(&self) -> PreviewSourceLine {
        PreviewSourceLine {
            content: self.content.clone(),
            old_line: self.old_line,
            new_line: self.new_line,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LineClass {
    CodeBlock {
        old_id: Option<usize>,
        new_id: Option<usize>,
    },
    Table {
        old_id: Option<usize>,
        new_id: Option<usize>,
    },
    Markdown,
}

enum LineGroup {
    Markdown {
        kind: PreviewBlockKind,
        lines: Vec<ChunkLine>,
    },
    CodeBlock {
        old_id: Option<usize>,
        new_id: Option<usize>,
        lines: Vec<ChunkLine>,
    },
    Table {
        old_id: Option<usize>,
        new_id: Option<usize>,
        lines: Vec<ChunkLine>,
    },
}

fn ids_compatible(group_id: Option<usize>, line_id: Option<usize>) -> bool {
    match (group_id, line_id) {
        (Some(a), Some(b)) => a == b,
        _ => true,
    }
}

fn to_table_row_kind(kind: PreviewBlockKind) -> TableDiffRowKind {
    match kind {
        PreviewBlockKind::Context => TableDiffRowKind::Context,
        PreviewBlockKind::Add | PreviewBlockKind::Change => TableDiffRowKind::Add,
        PreviewBlockKind::Delete => TableDiffRowKind::Delete,
    }
}

fn build_chunk_local_doc(lines: &[&str]) -> DocStructure {
    let joined = lines.join("\n");
    extract_doc_structure_body(&joined, lines, 0)
}

fn emit_markdown_run(
    out: &mut Vec<PreviewRenderBlock>,
    kind: PreviewBlockKind,
    lines: Vec<ChunkLine>,
    force_plain: bool,
    full_doc_verified: bool,
) {
    if lines.is_empty() {
        return;
    }
    let src_lines: Vec<PreviewSourceLine> = if force_plain {
        lines.iter().map(ChunkLine::to_source_line).collect()
    } else {
        let raw_contents: Vec<String> = lines.iter().map(|l| l.content.clone()).collect();
        let dedented = dedent_non_code_lines(&raw_contents, full_doc_verified);
        lines
            .into_iter()
            .zip(dedented)
            .map(|(l, content)| PreviewSourceLine {
                content,
                old_line: l.old_line,
                new_line: l.new_line,
            })
            .collect()
    };

    if let Some(PreviewRenderBlock::Markdown {
        kind: prev_kind,
        lines: prev_lines,
        force_plain: prev_plain,
    }) = out.last_mut()
        && *prev_kind == kind
        && *prev_plain == force_plain
    {
        prev_lines.extend(src_lines);
        return;
    }

    out.push(PreviewRenderBlock::Markdown {
        kind,
        lines: src_lines,
        force_plain,
    });
}

fn flush_markdown_chunk_lines(
    out: &mut Vec<PreviewRenderBlock>,
    lines: Vec<ChunkLine>,
    base_verified: bool,
    target_verified: bool,
) {
    let mut cur_kind: Option<PreviewBlockKind> = None;
    let mut cur_lines: Vec<ChunkLine> = Vec::new();

    for line in lines {
        if cur_kind == Some(line.kind) {
            cur_lines.push(line);
        } else {
            if let Some(k) = cur_kind.take() {
                let verified = side_verified(k, base_verified, target_verified);
                emit_markdown_run(out, k, core::mem::take(&mut cur_lines), false, verified);
            }
            cur_kind = Some(line.kind);
            cur_lines.push(line);
        }
    }
    if let Some(k) = cur_kind {
        let verified = side_verified(k, base_verified, target_verified);
        emit_markdown_run(out, k, cur_lines, false, verified);
    }
}

fn side_verified(kind: PreviewBlockKind, base_verified: bool, target_verified: bool) -> bool {
    match kind {
        PreviewBlockKind::Delete => base_verified,
        PreviewBlockKind::Add | PreviewBlockKind::Change => target_verified,
        PreviewBlockKind::Context => target_verified || base_verified,
    }
}

fn emit_code_group(
    out: &mut Vec<PreviewRenderBlock>,
    old_cb: Option<&DocCodeBlock>,
    new_cb: Option<&DocCodeBlock>,
    lines: Vec<ChunkLine>,
    base_verified: bool,
    target_verified: bool,
) {
    if lines.is_empty() {
        return;
    }

    // Unwrapped fence: old code block was unwrapped into normal Markdown on the new side.
    if let Some(old_block) = old_cb
        && new_cb.is_none()
        && lines.iter().any(|l| l.kind == PreviewBlockKind::Context)
    {
        let mut cur_kind: Option<PreviewBlockKind> = None;
        let mut cur_plain = false;
        let mut cur_lines: Vec<ChunkLine> = Vec::new();
        for line in lines {
            let is_deleted_fence =
                line.kind == PreviewBlockKind::Delete && old_block.is_fence_line(line.old_lookup);
            if cur_kind == Some(line.kind) && cur_plain == is_deleted_fence {
                cur_lines.push(line);
            } else {
                if let Some(k) = cur_kind.take() {
                    let verified = side_verified(k, base_verified, target_verified);
                    emit_markdown_run(out, k, core::mem::take(&mut cur_lines), cur_plain, verified);
                }
                cur_kind = Some(line.kind);
                cur_plain = is_deleted_fence;
                cur_lines.push(line);
            }
        }
        if let Some(k) = cur_kind {
            let verified = side_verified(k, base_verified, target_verified);
            emit_markdown_run(out, k, cur_lines, cur_plain, verified);
        }
        return;
    }

    // Uniform complete top-level fenced block (< 4 leading spaces, both fences in chunk)
    // passes through to PreviewRenderBlock::Markdown unchanged.
    let first_kind = lines[0].kind;
    let is_uniform = lines.iter().all(|l| l.kind == first_kind);
    if is_uniform {
        let active_cb = if first_kind == PreviewBlockKind::Delete {
            old_cb
        } else {
            new_cb.or(old_cb)
        };
        if let Some(cb) = active_cb
            && cb.is_fenced
            && cb.open_indent < 4
            && !(first_kind != PreviewBlockKind::Context && is_mermaid_lang(cb.lang.as_deref()))
            && let (Some(open_ln), Some(close_ln)) = (cb.open_fence_line, cb.close_fence_line)
        {
            let has_open = lines.iter().any(|l| {
                let ln = if first_kind == PreviewBlockKind::Delete {
                    l.old_lookup
                } else {
                    l.new_lookup.or(l.old_lookup)
                };
                ln == Some(open_ln)
            });
            let has_close = lines.iter().any(|l| {
                let ln = if first_kind == PreviewBlockKind::Delete {
                    l.old_lookup
                } else {
                    l.new_lookup.or(l.old_lookup)
                };
                ln == Some(close_ln)
            });
            if has_open && has_close {
                let raw_src: Vec<PreviewSourceLine> =
                    lines.iter().map(ChunkLine::to_source_line).collect();
                out.push(PreviewRenderBlock::Markdown {
                    kind: first_kind,
                    lines: raw_src,
                    force_plain: false,
                });
                return;
            }
        }
    }

    let lang = new_cb
        .and_then(|c| c.lang.clone())
        .or_else(|| old_cb.and_then(|c| c.lang.clone()));
    let old_nums: Vec<Option<u32>> = lines.iter().map(|l| l.old_line).collect();
    let new_nums: Vec<Option<u32>> = lines.iter().map(|l| l.new_line).collect();
    let old_line_range = range_from_line_numbers(&old_nums);
    let new_line_range = range_from_line_numbers(&new_nums);

    let mut code_lines = Vec::with_capacity(lines.len());
    let mut stripped_fence_lines = Vec::new();
    for line in lines {
        let is_fence = match line.kind {
            PreviewBlockKind::Delete => old_cb.is_some_and(|c| c.is_fence_line(line.old_lookup)),
            PreviewBlockKind::Add | PreviewBlockKind::Change => {
                new_cb.is_some_and(|c| c.is_fence_line(line.new_lookup))
            }
            PreviewBlockKind::Context => {
                new_cb.is_some_and(|c| c.is_fence_line(line.new_lookup))
                    || old_cb.is_some_and(|c| c.is_fence_line(line.old_lookup))
            }
        };
        if is_fence {
            stripped_fence_lines.push(line);
            continue;
        }
        let line_cb = if line.kind == PreviewBlockKind::Delete {
            old_cb.or(new_cb)
        } else {
            new_cb.or(old_cb)
        };
        let content = match line_cb {
            Some(cb) if !cb.is_fenced => strip_indent_columns(&line.content, 4),
            Some(cb) if cb.open_indent > 0 => strip_indent_columns(&line.content, cb.open_indent),
            _ => line.content,
        };
        code_lines.push(PreviewCodeLine {
            kind: line.kind,
            content,
            old_line: line.old_line,
            new_line: line.new_line,
        });
    }

    // If a hunk modified only fence delimiter lines (0 body lines in the hunk), show the fence
    // lines verbatim as plain diff blocks so the edit remains visible. If the hunk only grazed an
    // unchanged opening/closing fence boundary, omit the empty block altogether.
    if code_lines.is_empty() {
        if !stripped_fence_lines.is_empty()
            && stripped_fence_lines
                .iter()
                .any(|l| l.kind != PreviewBlockKind::Context)
        {
            for fence_line in stripped_fence_lines {
                emit_markdown_run(out, fence_line.kind, alloc::vec![fence_line], true, false);
            }
        }
        return;
    }

    out.push(PreviewRenderBlock::FencedCode {
        lang,
        lines: code_lines,
        old_line_range,
        new_line_range,
        full_old_source: old_cb.map(|c| c.code.clone()),
        full_new_source: new_cb.map(|c| c.code.clone()),
    });
}

fn build_split_table_section(
    table: &DocTable,
    lines: &[ChunkLine],
    is_before: bool,
) -> TableDiffSection {
    let mut head_rows = Vec::new();
    let mut body_rows = Vec::new();

    for line in lines {
        let include = if is_before {
            matches!(
                line.kind,
                PreviewBlockKind::Context | PreviewBlockKind::Delete
            )
        } else {
            matches!(
                line.kind,
                PreviewBlockKind::Context | PreviewBlockKind::Add | PreviewBlockKind::Change
            )
        };
        if !include {
            continue;
        }
        let Some(lookup) = (if is_before {
            line.old_lookup
        } else {
            line.new_lookup
        }) else {
            continue;
        };
        if lookup == table.delimiter_line {
            continue;
        }
        let row_kind = to_table_row_kind(line.kind);
        if lookup == table.head_line {
            head_rows.push(TableDiffRow {
                kind: row_kind,
                cells: table.head.clone(),
                old_line: line.old_line,
                new_line: line.new_line,
                is_contextual: false,
            });
        } else if let Some(body_row) = table.body_row_at(lookup) {
            body_rows.push(TableDiffRow {
                kind: row_kind,
                cells: body_row.cells.clone(),
                old_line: line.old_line,
                new_line: line.new_line,
                is_contextual: false,
            });
        }
    }

    if head_rows.is_empty() && !table.head.is_empty() {
        head_rows.push(TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: table.head.clone(),
            old_line: None,
            new_line: None,
            is_contextual: true,
        });
    }

    TableDiffSection {
        alignments: table.alignments.clone(),
        head_rows,
        body_rows,
    }
}

#[derive(Clone, Copy)]
struct TableEmitFlags {
    base_verified: bool,
    target_verified: bool,
    table_pref: TableDiffPreference,
}

fn compute_dual_table_notice(
    old_t: &DocTable,
    new_t: &DocTable,
    lines: &[ChunkLine],
) -> Option<String> {
    if old_t.alignments != new_t.alignments {
        return Some(String::from("Column alignment updated"));
    }
    let mut delimiter_changed = false;
    let mut has_row_edits = false;
    for line in lines {
        if line.kind == PreviewBlockKind::Context {
            continue;
        }
        let is_delim = match line.kind {
            PreviewBlockKind::Delete => line.old_lookup == Some(old_t.delimiter_line),
            PreviewBlockKind::Add | PreviewBlockKind::Change => {
                line.new_lookup == Some(new_t.delimiter_line)
            }
            PreviewBlockKind::Context => false,
        };
        if is_delim {
            delimiter_changed = true;
        } else {
            has_row_edits = true;
        }
    }
    if delimiter_changed && !has_row_edits {
        Some(String::from("Table separator formatting updated"))
    } else {
        None
    }
}

fn emit_table_group(
    out: &mut Vec<PreviewRenderBlock>,
    old_table: Option<&DocTable>,
    new_table: Option<&DocTable>,
    lines: Vec<ChunkLine>,
    flags: TableEmitFlags,
) {
    if lines.is_empty() {
        return;
    }

    // Broken-delimiter edit: base was a table, target is no longer a table, and Context lines
    // remain. Fall through to Markdown so the user sees the removed delimiter and plain text.
    if old_table.is_some()
        && new_table.is_none()
        && lines.iter().any(|l| l.kind == PreviewBlockKind::Context)
    {
        flush_markdown_chunk_lines(out, lines, flags.base_verified, flags.target_verified);
        return;
    }

    // Uniform complete table (single PreviewBlockKind with header + delimiter present in chunk)
    // passes through to PreviewRenderBlock::Markdown.
    let first_kind = lines[0].kind;
    let is_uniform = lines.iter().all(|l| l.kind == first_kind);
    if is_uniform {
        let active_table = if first_kind == PreviewBlockKind::Delete {
            old_table
        } else {
            new_table.or(old_table)
        };
        if let Some(table) = active_table {
            let has_head = lines.iter().any(|l| {
                let ln = if first_kind == PreviewBlockKind::Delete {
                    l.old_lookup
                } else {
                    l.new_lookup.or(l.old_lookup)
                };
                ln == Some(table.head_line)
            });
            let has_delim = lines.iter().any(|l| {
                let ln = if first_kind == PreviewBlockKind::Delete {
                    l.old_lookup
                } else {
                    l.new_lookup.or(l.old_lookup)
                };
                ln == Some(table.delimiter_line)
            });
            if has_head && has_delim {
                let verified =
                    side_verified(first_kind, flags.base_verified, flags.target_verified);
                emit_markdown_run(out, first_kind, lines, false, verified);
                return;
            }
        }
    }

    let new_nums: Vec<Option<u32>> = lines.iter().map(|l| l.new_line).collect();
    let old_nums: Vec<Option<u32>> = lines.iter().map(|l| l.old_line).collect();
    let line_range =
        range_from_line_numbers(&new_nums).or_else(|| range_from_line_numbers(&old_nums));

    // Emit Before / After Split mode whenever column count changed, or when Split Preview
    // prefers side-by-side tables and both sides exist.
    if let (Some(old_t), Some(new_t)) = (old_table, new_table)
        && (flags.table_pref == TableDiffPreference::PreferSplit
            || old_t.col_count() != new_t.col_count())
    {
        let before = build_split_table_section(old_t, &lines, true);
        let after = build_split_table_section(new_t, &lines, false);
        let notice = if old_t.col_count() == new_t.col_count() {
            compute_dual_table_notice(old_t, new_t, &lines)
        } else {
            None
        };
        let has_real_rows = |section: &TableDiffSection| {
            !section.body_rows.is_empty() || section.head_rows.iter().any(|r| !r.is_contextual)
        };
        if !has_real_rows(&before) && !has_real_rows(&after) && notice.is_none() {
            return;
        }
        out.push(PreviewRenderBlock::TableDiff {
            mode: TableDiffMode::Split {
                before,
                after,
                notice,
            },
            line_range,
        });
        return;
    }

    // Unified table diff (same column count, or single-side mid-table / added-delimiter table).
    let primary_table = new_table.or(old_table);
    let alignments = primary_table
        .map(|t| t.alignments.clone())
        .unwrap_or_default();

    let mut head_rows = Vec::new();
    let mut body_rows = Vec::new();
    let mut delimiter_changed = false;
    let mut has_row_edits = false;

    for line in &lines {
        let (table_opt, lookup_opt) = match line.kind {
            PreviewBlockKind::Delete => (old_table, line.old_lookup),
            PreviewBlockKind::Add | PreviewBlockKind::Change => (new_table, line.new_lookup),
            PreviewBlockKind::Context => {
                if let Some(nt) = new_table {
                    (Some(nt), line.new_lookup)
                } else {
                    (old_table, line.old_lookup)
                }
            }
        };
        let (Some(table), Some(lookup)) = (table_opt, lookup_opt) else {
            continue;
        };

        if lookup == table.delimiter_line {
            if line.kind != PreviewBlockKind::Context {
                delimiter_changed = true;
            }
            continue;
        }

        let row_kind = to_table_row_kind(line.kind);
        if lookup == table.head_line {
            if line.kind != PreviewBlockKind::Context {
                has_row_edits = true;
            }
            head_rows.push(TableDiffRow {
                kind: row_kind,
                cells: table.head.clone(),
                old_line: line.old_line,
                new_line: line.new_line,
                is_contextual: false,
            });
        } else if let Some(body_row) = table.body_row_at(lookup) {
            if line.kind != PreviewBlockKind::Context {
                has_row_edits = true;
            }
            body_rows.push(TableDiffRow {
                kind: row_kind,
                cells: body_row.cells.clone(),
                old_line: line.old_line,
                new_line: line.new_line,
                is_contextual: false,
            });
        }
    }

    if head_rows.is_empty()
        && let Some(table) = primary_table
        && !table.head.is_empty()
    {
        head_rows.push(TableDiffRow {
            kind: TableDiffRowKind::Context,
            cells: table.head.clone(),
            old_line: None,
            new_line: None,
            is_contextual: true,
        });
    }

    let alignments_changed = match (old_table, new_table) {
        (Some(old_t), Some(new_t)) => old_t.alignments != new_t.alignments,
        _ => false,
    };
    let notice = if alignments_changed {
        Some(String::from("Column alignment updated"))
    } else if delimiter_changed && !has_row_edits {
        Some(String::from("Table separator formatting updated"))
    } else {
        None
    };

    if body_rows.is_empty() && head_rows.iter().all(|r| r.is_contextual) && notice.is_none() {
        return;
    }

    out.push(PreviewRenderBlock::TableDiff {
        mode: TableDiffMode::Unified {
            section: TableDiffSection {
                alignments,
                head_rows,
                body_rows,
            },
            notice,
        },
        line_range,
    });
}

fn process_chunk(
    chunk_index: usize,
    chunk_blocks: Vec<PreviewBlock>,
    base_doc: Option<&DocStructure>,
    target_doc: Option<&DocStructure>,
    table_pref: TableDiffPreference,
    out: &mut Vec<PreviewRenderItem>,
) {
    let mut raw_old_lines: Vec<&str> = Vec::new();
    let mut raw_new_lines: Vec<&str> = Vec::new();
    let mut chunk_lines: Vec<ChunkLine> = Vec::new();

    for block in &chunk_blocks {
        for line in &block.lines {
            let local_old = matches!(
                block.kind,
                PreviewBlockKind::Context | PreviewBlockKind::Delete
            )
            .then(|| {
                raw_old_lines.push(line.content.as_str());
                u32::try_from(raw_old_lines.len()).unwrap_or(u32::MAX)
            });
            let local_new = matches!(
                block.kind,
                PreviewBlockKind::Context | PreviewBlockKind::Add | PreviewBlockKind::Change
            )
            .then(|| {
                raw_new_lines.push(line.content.as_str());
                u32::try_from(raw_new_lines.len()).unwrap_or(u32::MAX)
            });

            let old_lookup = if base_doc.is_some() {
                line.old_line
            } else {
                local_old
            };
            let new_lookup = if target_doc.is_some() {
                line.new_line
            } else {
                local_new
            };

            chunk_lines.push(ChunkLine {
                kind: block.kind,
                content: line.content.clone(),
                old_line: line.old_line,
                new_line: line.new_line,
                old_lookup,
                new_lookup,
            });
        }
    }

    let local_base = base_doc
        .is_none()
        .then(|| build_chunk_local_doc(&raw_old_lines));
    let local_target = target_doc
        .is_none()
        .then(|| build_chunk_local_doc(&raw_new_lines));

    let eff_base = base_doc.or(local_base.as_ref());
    let eff_target = target_doc.or(local_target.as_ref());
    let base_verified = base_doc.is_some();
    let target_verified = target_doc.is_some();

    let mut groups: Vec<LineGroup> = Vec::new();

    for line in chunk_lines {
        let on_old = matches!(
            line.kind,
            PreviewBlockKind::Context | PreviewBlockKind::Delete
        );
        let on_new = matches!(
            line.kind,
            PreviewBlockKind::Context | PreviewBlockKind::Add | PreviewBlockKind::Change
        );

        let old_cb = if on_old {
            line.old_lookup
                .and_then(|ln| eff_base.and_then(|d| d.find_code_block(ln, base_verified)))
        } else {
            None
        };
        let new_cb = if on_new {
            line.new_lookup
                .and_then(|ln| eff_target.and_then(|d| d.find_code_block(ln, target_verified)))
        } else {
            None
        };
        let old_tbl = if on_old {
            line.old_lookup
                .and_then(|ln| eff_base.and_then(|d| d.find_table(ln)))
        } else {
            None
        };
        let new_tbl = if on_new {
            line.new_lookup
                .and_then(|ln| eff_target.and_then(|d| d.find_table(ln)))
        } else {
            None
        };

        // Classify with new-side priority, then old-side.
        let class = if new_cb.is_some() {
            LineClass::CodeBlock {
                old_id: old_cb,
                new_id: new_cb,
            }
        } else if new_tbl.is_some() {
            LineClass::Table {
                old_id: old_tbl,
                new_id: new_tbl,
            }
        } else if old_cb.is_some() {
            LineClass::CodeBlock {
                old_id: old_cb,
                new_id: None,
            }
        } else if old_tbl.is_some() {
            LineClass::Table {
                old_id: old_tbl,
                new_id: None,
            }
        } else {
            LineClass::Markdown
        };

        match class {
            LineClass::Markdown => {
                if let Some(LineGroup::Markdown {
                    kind: g_kind,
                    lines: g_lines,
                }) = groups.last_mut()
                    && *g_kind == line.kind
                {
                    g_lines.push(line);
                } else {
                    groups.push(LineGroup::Markdown {
                        kind: line.kind,
                        lines: alloc::vec![line],
                    });
                }
            }
            LineClass::CodeBlock { old_id, new_id } => {
                if let Some(LineGroup::CodeBlock {
                    old_id: g_old,
                    new_id: g_new,
                    lines: g_lines,
                }) = groups.last_mut()
                    && ids_compatible(*g_old, old_id)
                    && ids_compatible(*g_new, new_id)
                {
                    *g_old = g_old.or(old_id);
                    *g_new = g_new.or(new_id);
                    g_lines.push(line);
                } else {
                    groups.push(LineGroup::CodeBlock {
                        old_id,
                        new_id,
                        lines: alloc::vec![line],
                    });
                }
            }
            LineClass::Table { old_id, new_id } => {
                if let Some(LineGroup::Table {
                    old_id: g_old,
                    new_id: g_new,
                    lines: g_lines,
                }) = groups.last_mut()
                    && ids_compatible(*g_old, old_id)
                    && ids_compatible(*g_new, new_id)
                {
                    *g_old = g_old.or(old_id);
                    *g_new = g_new.or(new_id);
                    g_lines.push(line);
                } else {
                    groups.push(LineGroup::Table {
                        old_id,
                        new_id,
                        lines: alloc::vec![line],
                    });
                }
            }
        }
    }

    let mut chunk_out = Vec::new();
    for group in groups {
        match group {
            LineGroup::Markdown { kind, lines } => {
                let verified = side_verified(kind, base_verified, target_verified);
                emit_markdown_run(&mut chunk_out, kind, lines, false, verified);
            }
            LineGroup::CodeBlock {
                old_id,
                new_id,
                lines,
            } => {
                let old_cb = old_id.and_then(|id| eff_base.and_then(|d| d.code_blocks.get(id)));
                let new_cb = new_id.and_then(|id| eff_target.and_then(|d| d.code_blocks.get(id)));
                emit_code_group(
                    &mut chunk_out,
                    old_cb,
                    new_cb,
                    lines,
                    base_verified,
                    target_verified,
                );
            }
            LineGroup::Table {
                old_id,
                new_id,
                lines,
            } => {
                let old_t = old_id.and_then(|id| eff_base.and_then(|d| d.tables.get(id)));
                let new_t = new_id.and_then(|id| eff_target.and_then(|d| d.tables.get(id)));
                emit_table_group(
                    &mut chunk_out,
                    old_t,
                    new_t,
                    lines,
                    TableEmitFlags {
                        base_verified,
                        target_verified,
                        table_pref,
                    },
                );
            }
        }
    }

    out.extend(
        chunk_out
            .into_iter()
            .map(|block| PreviewRenderItem { chunk_index, block }),
    );
}

/// Transforms Preview blocks into render-ready items tagged with `chunk_index` and grounded in
/// full-document [`DocStructure`] context (with chunk-local fallback while blobs are loading).
#[must_use]
pub fn build_render_items_with_context(
    blocks: Vec<PreviewBlock>,
    base_doc: Option<&DocStructure>,
    target_doc: Option<&DocStructure>,
    table_pref: TableDiffPreference,
) -> Vec<PreviewRenderItem> {
    let mut out = Vec::new();
    let mut current_chunk_id: Option<usize> = None;
    let mut current_chunk_blocks: Vec<PreviewBlock> = Vec::new();

    for block in blocks {
        if let Some(prev) = current_chunk_id
            && prev != block.chunk_index
        {
            process_chunk(
                prev,
                core::mem::take(&mut current_chunk_blocks),
                base_doc,
                target_doc,
                table_pref,
                &mut out,
            );
        }
        current_chunk_id = Some(block.chunk_index);
        current_chunk_blocks.push(block);
    }

    if let Some(chunk_id) = current_chunk_id
        && !current_chunk_blocks.is_empty()
    {
        process_chunk(
            chunk_id,
            current_chunk_blocks,
            base_doc,
            target_doc,
            table_pref,
            &mut out,
        );
    }

    out
}

/// Transforms Preview blocks into render-ready Markdown, Code, and Table diff blocks grounded in
/// full-document [`DocStructure`] context (using unified tables when column counts match).
#[cfg(test)]
#[must_use]
pub fn build_render_blocks_with_context(
    blocks: Vec<PreviewBlock>,
    base_doc: Option<&DocStructure>,
    target_doc: Option<&DocStructure>,
) -> Vec<PreviewRenderBlock> {
    build_render_items_with_context(
        blocks,
        base_doc,
        target_doc,
        TableDiffPreference::UnifiedWhenCompatible,
    )
    .into_iter()
    .map(|item| item.block)
    .collect()
}

#[cfg(test)]
mod tests {
    use alloc::sync::Arc;

    use tellit_types::{DiffChunk, DiffFile, DiffLine, FileStatus};

    use super::*;
    use crate::components::text_diff::expanded::merge_chunks_for_file;

    fn mk_line(
        kind: DiffLineKind,
        content: &str,
        old_n: Option<u32>,
        new_n: Option<u32>,
    ) -> DiffLine {
        DiffLine {
            kind,
            content: String::from(content),
            old_line_number: old_n,
            new_line_number: new_n,
            syntax_spans: Vec::new(),
            word_diff: Vec::new(),
        }
    }

    fn build_from_chunk(
        lines: Vec<DiffLine>,
        base_content: Option<&str>,
        target_content: Option<&str>,
    ) -> Vec<PreviewRenderBlock> {
        let old_start = lines.iter().find_map(|l| l.old_line_number).unwrap_or(1);
        let new_start = lines.iter().find_map(|l| l.new_line_number).unwrap_or(1);
        let file = Arc::new(DiffFile {
            path: String::from("DOC.md"),
            old_path: None,
            status: FileStatus::Modified,
            additions: 1,
            deletions: 1,
            is_generated: false,
            chunks: alloc::vec![DiffChunk {
                old_start,
                old_lines: lines.len() as u32,
                new_start,
                new_lines: lines.len() as u32,
                header: String::from("@@"),
                lines,
                conflicts: Vec::new(),
            }],
            chunks_loaded: true,
            conflict_state: None,
        });
        let chunks = merge_chunks_for_file(&file, None);
        let raw = build_preview_blocks(&chunks);
        let base_doc = base_content.map(extract_doc_structure);
        let target_doc = target_content.map(extract_doc_structure);
        let stripped = strip_frontmatter_blocks_with_counts(
            raw,
            FrontmatterStripInput {
                base_fm_lines: base_doc.as_ref().map_or(0, |d| d.frontmatter_lines),
                target_fm_lines: target_doc.as_ref().map_or(0, |d| d.frontmatter_lines),
                base_known: base_doc.is_some(),
                target_known: target_doc.is_some(),
                base_raw_lines: &[],
                target_raw_lines: &[],
            },
        );
        build_render_blocks_with_context(stripped, base_doc.as_ref(), target_doc.as_ref())
    }

    fn cell_plain_text(node: &MdNode) -> String {
        fn walk(n: &MdNode, out: &mut String) {
            match n {
                MdNode::Text(t) | MdNode::InlineCode(t) => out.push_str(t),
                MdNode::TableCell { children, .. }
                | MdNode::Strong(children)
                | MdNode::Emphasis(children)
                | MdNode::Strikethrough(children)
                | MdNode::Link { children, .. } => {
                    for c in children {
                        walk(c, out);
                    }
                }
                _ => {}
            }
        }
        let mut s = String::new();
        walk(node, &mut s);
        s
    }

    /// 1. Partial table edit: header + delimiter in Context, body row edited -> Unified diff table.
    #[test]
    fn partial_table_body_edit_renders_unified_table_diff() {
        let base = "| Key | Value |\n| --- | ---: |\n| a | 1 |\n| b | 2 |\n";
        let target = "| Key | Value |\n| --- | ---: |\n| a | 1 |\n| b | 99 |\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| Key | Value |", Some(1), Some(1)),
                mk_line(DiffLineKind::Context, "| --- | ---: |", Some(2), Some(2)),
                mk_line(DiffLineKind::Context, "| a | 1 |", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "| b | 2 |", Some(4), None),
                mk_line(DiffLineKind::Add, "| b | 99 |", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::TableDiff {
            mode: TableDiffMode::Unified { section, notice },
            line_range,
        } = &rendered[0]
        else {
            panic!("expected Unified TableDiff, got {:?}", rendered[0]);
        };
        assert_eq!(notice, &None);
        assert_eq!(*line_range, Some(SourceLineRange::new(1, 4)));
        assert_eq!(
            section.alignments,
            alloc::vec![TableAlignment::None, TableAlignment::Right]
        );
        assert_eq!(section.head_rows.len(), 1);
        assert!(!section.head_rows[0].is_contextual);
        assert_eq!(section.head_rows[0].old_line, Some(1));
        assert_eq!(section.head_rows[0].new_line, Some(1));
        assert_eq!(section.body_rows.len(), 3);
        assert_eq!(section.body_rows[0].kind, TableDiffRowKind::Context);
        assert_eq!(section.body_rows[1].kind, TableDiffRowKind::Delete);
        assert_eq!(section.body_rows[1].old_line, Some(4));
        assert_eq!(section.body_rows[2].kind, TableDiffRowKind::Add);
        assert_eq!(section.body_rows[2].new_line, Some(4));
        assert_eq!(cell_plain_text(&section.body_rows[2].cells[1]), "99");
    }

    /// 2. Mid-table hunk without header/delimiter borrows contextual header from full DocStructure.
    #[test]
    fn mid_table_hunk_borrows_contextual_header() {
        let base = "| Name | Score |\n| :--- | ---: |\n| r1 | 1 |\n| r2 | 2 |\n| r3 | 3 |\n";
        let target = "| Name | Score |\n| :--- | ---: |\n| r1 | 1 |\n| r2 | 20 |\n| r3 | 3 |\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| r1 | 1 |", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "| r2 | 2 |", Some(4), None),
                mk_line(DiffLineKind::Add, "| r2 | 20 |", None, Some(4)),
                mk_line(DiffLineKind::Context, "| r3 | 3 |", Some(5), Some(5)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::TableDiff {
            mode: TableDiffMode::Unified { section, notice },
            ..
        } = &rendered[0]
        else {
            panic!("expected Unified TableDiff");
        };
        assert_eq!(notice, &None);
        assert_eq!(section.head_rows.len(), 1);
        assert!(section.head_rows[0].is_contextual);
        assert_eq!(section.head_rows[0].old_line, None);
        assert_eq!(section.head_rows[0].new_line, None);
        assert_eq!(cell_plain_text(&section.head_rows[0].cells[0]), "Name");
        assert_eq!(cell_plain_text(&section.head_rows[0].cells[1]), "Score");
        assert_eq!(section.body_rows.len(), 4);
    }

    /// 3. Header row edit with same column count emits deleted + added thead rows.
    #[test]
    fn header_row_edit_emits_deleted_and_added_thead_rows() {
        let base = "| Old Col | Value |\n| --- | --- |\n| a | 1 |\n";
        let target = "| New Col | Value |\n| --- | --- |\n| a | 1 |\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "| Old Col | Value |", Some(1), None),
                mk_line(DiffLineKind::Add, "| New Col | Value |", None, Some(1)),
                mk_line(DiffLineKind::Context, "| --- | --- |", Some(2), Some(2)),
                mk_line(DiffLineKind::Context, "| a | 1 |", Some(3), Some(3)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::TableDiff {
            mode: TableDiffMode::Unified { section, notice },
            ..
        } = &rendered[0]
        else {
            panic!("expected Unified TableDiff");
        };
        assert_eq!(notice, &None);
        assert_eq!(section.head_rows.len(), 2);
        assert_eq!(section.head_rows[0].kind, TableDiffRowKind::Delete);
        assert!(!section.head_rows[0].is_contextual);
        assert_eq!(cell_plain_text(&section.head_rows[0].cells[0]), "Old Col");
        assert_eq!(section.head_rows[1].kind, TableDiffRowKind::Add);
        assert!(!section.head_rows[1].is_contextual);
        assert_eq!(cell_plain_text(&section.head_rows[1].cells[0]), "New Col");
    }

    /// 4 & 5. Delimiter alignment change vs separator formatting-only change emit compact notices.
    #[test]
    fn delimiter_alignment_and_separator_only_edits_show_notices() {
        let base = "| A | B |\n| --- | --- |\n| 1 | 2 |\n";
        let align_target = "| A | B |\n| :--- | ---: |\n| 1 | 2 |\n";
        let rendered_align = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(1), Some(1)),
                mk_line(DiffLineKind::Delete, "| --- | --- |", Some(2), None),
                mk_line(DiffLineKind::Add, "| :--- | ---: |", None, Some(2)),
                mk_line(DiffLineKind::Context, "| 1 | 2 |", Some(3), Some(3)),
            ],
            Some(base),
            Some(align_target),
        );
        assert!(matches!(
            &rendered_align[0],
            PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified { section, notice: Some(msg) },
                ..
            } if msg == "Column alignment updated"
                && section.alignments == [TableAlignment::Left, TableAlignment::Right]
        ));

        let sep_target = "| A | B |\n| ----- | ----- |\n| 1 | 2 |\n";
        let rendered_sep = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(1), Some(1)),
                mk_line(DiffLineKind::Delete, "| --- | --- |", Some(2), None),
                mk_line(DiffLineKind::Add, "| ----- | ----- |", None, Some(2)),
                mk_line(DiffLineKind::Context, "| 1 | 2 |", Some(3), Some(3)),
            ],
            Some(base),
            Some(sep_target),
        );
        assert!(matches!(
            &rendered_sep[0],
            PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified { notice: Some(msg), .. },
                ..
            } if msg == "Table separator formatting updated"
        ));
    }

    /// 6. Column count change switches to stacked Split Before/After mode scoped to hunk rows.
    #[test]
    fn column_count_change_renders_split_before_after_tables() {
        let base = "| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n";
        let target = "| A | B | C |\n| --- | --- | ---: |\n| 1 | 2 | x |\n| 3 | 4 | y |\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "| 3 | 4 |", Some(4), None),
                mk_line(DiffLineKind::Add, "| 3 | 4 | y |", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::TableDiff {
            mode:
                TableDiffMode::Split {
                    before,
                    after,
                    notice,
                },
            line_range,
        } = &rendered[0]
        else {
            panic!("expected Split TableDiff");
        };
        assert_eq!(notice, &None);
        assert_eq!(*line_range, Some(SourceLineRange::new(4, 4)));
        assert_eq!(before.col_count(), 2);
        assert_eq!(after.col_count(), 3);
        assert!(before.head_rows[0].is_contextual);
        assert!(after.head_rows[0].is_contextual);
        assert_eq!(before.body_rows.len(), 1);
        assert_eq!(after.body_rows.len(), 1);
        assert_eq!(cell_plain_text(&after.body_rows[0].cells[2]), "y");
    }

    /// 7. Inline formatting, escaped pipes, inline-code pipes, and doc-level reference links survive.
    #[test]
    fn table_cells_preserve_inline_markdown_escaped_pipes_and_reference_links() {
        let base =
            "| Feature | Syntax |\n| --- | --- |\n| old | `x` |\n\n[docs]: https://example.com\n";
        let target = "| Feature | Syntax |\n| --- | --- |\n| **Bold** [link][docs] | `a \\| b` and c\\|d |\n\n[docs]: https://example.com\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "| old | `x` |", Some(3), None),
                mk_line(
                    DiffLineKind::Add,
                    "| **Bold** [link][docs] | `a \\| b` and c\\|d |",
                    None,
                    Some(3),
                ),
            ],
            Some(base),
            Some(target),
        );
        let PreviewRenderBlock::TableDiff {
            mode: TableDiffMode::Unified { section, .. },
            ..
        } = &rendered[0]
        else {
            panic!("expected Unified TableDiff");
        };
        let added = &section.body_rows[1];
        assert_eq!(added.cells.len(), 2);
        let flat = alloc::format!("{:?}", added.cells);
        assert!(flat.contains("Strong("));
        assert!(flat.contains("https://example.com"));
        assert!(flat.contains("InlineCode(\"a | b\")"));
        assert!(cell_plain_text(&added.cells[1]).contains("c|d"));
    }

    /// 8. Deleted delimiter row with Context lines falls through to Markdown instead of TableDiff.
    #[test]
    fn deleted_delimiter_falls_through_to_markdown() {
        let base = "| A | B |\n| --- | --- |\n| 1 | 2 |\n";
        let target = "| A | B |\n| 1 | 2 |\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(1), Some(1)),
                mk_line(DiffLineKind::Delete, "| --- | --- |", Some(2), None),
                mk_line(DiffLineKind::Context, "| 1 | 2 |", Some(3), Some(2)),
            ],
            Some(base),
            Some(target),
        );
        assert!(
            rendered
                .iter()
                .all(|b| matches!(b, PreviewRenderBlock::Markdown { .. })),
            "expected Markdown fallback, got {rendered:?}"
        );
        assert_eq!(rendered.len(), 3);
    }

    /// 9. Split table, merged table, and adjacent tables never cross-contaminate row groups.
    #[test]
    fn split_merged_and_adjacent_tables_group_cleanly() {
        // Split table: one base table split into two target tables by an inserted paragraph.
        let base_split = "| A | B |\n| --- | --- |\n| 1 | 2 |\n| 3 | 4 |\n";
        let target_split =
            "| A | B |\n| --- | --- |\n| 1 | 2 |\n\nBreak\n\n| A | B |\n| --- | --- |\n| 3 | 4 |\n";
        let rendered_split = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| 1 | 2 |", Some(3), Some(3)),
                mk_line(DiffLineKind::Add, "", None, Some(4)),
                mk_line(DiffLineKind::Add, "Break", None, Some(5)),
                mk_line(DiffLineKind::Add, "", None, Some(6)),
                mk_line(DiffLineKind::Add, "| A | B |", None, Some(7)),
                mk_line(DiffLineKind::Add, "| --- | --- |", None, Some(8)),
                mk_line(DiffLineKind::Context, "| 3 | 4 |", Some(4), Some(9)),
            ],
            Some(base_split),
            Some(target_split),
        );
        assert_eq!(rendered_split.len(), 3);
        assert!(matches!(
            rendered_split[0],
            PreviewRenderBlock::TableDiff { .. }
        ));
        assert!(matches!(
            rendered_split[1],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Add,
                ..
            }
        ));
        assert!(matches!(
            rendered_split[2],
            PreviewRenderBlock::TableDiff { .. }
        ));

        // Merged table: two base tables merged into one target table by deleting a paragraph.
        let rendered_merged = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| 1 | 2 |", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "", Some(4), None),
                mk_line(DiffLineKind::Delete, "Break", Some(5), None),
                mk_line(DiffLineKind::Delete, "", Some(6), None),
                mk_line(DiffLineKind::Delete, "| A | B |", Some(7), None),
                mk_line(DiffLineKind::Delete, "| --- | --- |", Some(8), None),
                mk_line(DiffLineKind::Context, "| 3 | 4 |", Some(9), Some(4)),
            ],
            Some(target_split),
            Some(base_split),
        );
        assert_eq!(rendered_merged.len(), 3);
        assert!(matches!(
            rendered_merged[0],
            PreviewRenderBlock::TableDiff { .. }
        ));
        assert!(matches!(
            rendered_merged[1],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Delete,
                ..
            }
        ));
        assert!(matches!(
            rendered_merged[2],
            PreviewRenderBlock::TableDiff { .. }
        ));

        // Adjacent tables (first modified, second unchanged, and both modified) never merge rows.
        let adj_base = "| A | B |\n| - | - |\n| 1 | 2 |\n\n| C | D |\n| - | - |\n| 3 | 4 |\n";
        let adj_target_one = "| A | B |\n| - | - |\n| 1 | 9 |\n\n| C | D |\n| - | - |\n| 3 | 4 |\n";
        let rendered_adj = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(1), Some(1)),
                mk_line(DiffLineKind::Context, "| - | - |", Some(2), Some(2)),
                mk_line(DiffLineKind::Delete, "| 1 | 2 |", Some(3), None),
                mk_line(DiffLineKind::Add, "| 1 | 9 |", None, Some(3)),
                mk_line(DiffLineKind::Context, "", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "| C | D |", Some(5), Some(5)),
                mk_line(DiffLineKind::Context, "| - | - |", Some(6), Some(6)),
                mk_line(DiffLineKind::Context, "| 3 | 4 |", Some(7), Some(7)),
            ],
            Some(adj_base),
            Some(adj_target_one),
        );
        assert_eq!(rendered_adj.len(), 2);
        assert!(matches!(
            rendered_adj[0],
            PreviewRenderBlock::TableDiff { .. }
        ));
        assert!(matches!(
            &rendered_adj[1],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Context,
                lines,
                ..
            } if lines.iter().any(|l| l.content == "| C | D |")
        ));

        let adj_target_both =
            "| A | B |\n| - | - |\n| 1 | 9 |\n\n| C | D |\n| - | - |\n| 3 | 8 |\n";
        let rendered_adj_both = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(1), Some(1)),
                mk_line(DiffLineKind::Context, "| - | - |", Some(2), Some(2)),
                mk_line(DiffLineKind::Delete, "| 1 | 2 |", Some(3), None),
                mk_line(DiffLineKind::Add, "| 1 | 9 |", None, Some(3)),
                mk_line(DiffLineKind::Context, "", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "| C | D |", Some(5), Some(5)),
                mk_line(DiffLineKind::Context, "| - | - |", Some(6), Some(6)),
                mk_line(DiffLineKind::Delete, "| 3 | 4 |", Some(7), None),
                mk_line(DiffLineKind::Add, "| 3 | 8 |", None, Some(7)),
            ],
            Some(adj_base),
            Some(adj_target_both),
        );
        assert_eq!(rendered_adj_both.len(), 3);
        assert!(matches!(
            rendered_adj_both[0],
            PreviewRenderBlock::TableDiff { .. }
        ));
        assert!(matches!(
            rendered_adj_both[1],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Context,
                ..
            }
        ));
        assert!(matches!(
            rendered_adj_both[2],
            PreviewRenderBlock::TableDiff { .. }
        ));
    }

    /// 10. Mid-fence hunk with closing ``` and trailing heading never swallows trailing Markdown.
    #[test]
    fn mid_fence_closing_delimiter_does_not_swallow_trailing_markdown() {
        let base = "```rust\nlet a = 1;\nlet b = 2;\n```\n\n## After\n\nNormal prose.\n";
        let target = "```rust\nlet a = 1;\nlet b = 3;\n```\n\n## After\n\nNormal prose.\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "let b = 2;", Some(3), None),
                mk_line(DiffLineKind::Add, "let b = 3;", None, Some(3)),
                mk_line(DiffLineKind::Context, "```", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "", Some(5), Some(5)),
                mk_line(DiffLineKind::Context, "## After", Some(6), Some(6)),
                mk_line(DiffLineKind::Context, "", Some(7), Some(7)),
                mk_line(DiffLineKind::Context, "Normal prose.", Some(8), Some(8)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 2);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                ..
            } if l == "rust" && lines.len() == 2 && lines[0].content == "let b = 2;" && lines[1].content == "let b = 3;"
        ));
        assert!(matches!(
            &rendered[1],
            PreviewRenderBlock::Markdown { lines, .. }
                if lines.iter().any(|l| l.content == "## After")
                    && lines.iter().any(|l| l.content == "Normal prose.")
        ));
    }

    /// 11. Hunk wholly inside a fenced code block borrows lang and never renders # as headings.
    #[test]
    fn hunk_wholly_inside_fence_renders_as_code_with_borrowed_lang() {
        let base = "```python\n# Header comment\n    indented = 1\nprint(indented)\n```\n";
        let target = "```python\n# Header comment\n    indented = 2\nprint(indented)\n```\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "# Header comment", Some(2), Some(2)),
                mk_line(DiffLineKind::Delete, "    indented = 1", Some(3), None),
                mk_line(DiffLineKind::Add, "    indented = 2", None, Some(3)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                ..
            } if l == "python" && lines.len() == 3 && lines[0].content == "# Header comment"
        ));
    }

    /// 12. Edited opening or closing fence lines stay synchronized in one FencedCode block.
    #[test]
    fn edited_open_and_close_fence_delimiters_stay_synchronized() {
        let base = "```js\nconst x = 1;\n```\n\nTrailing text.\n";
        let target = "````ts\nconst x = 1;\n````\n\nTrailing text.\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "```js", Some(1), None),
                mk_line(DiffLineKind::Add, "````ts", None, Some(1)),
                mk_line(DiffLineKind::Context, "const x = 1;", Some(2), Some(2)),
                mk_line(DiffLineKind::Delete, "```", Some(3), None),
                mk_line(DiffLineKind::Add, "````", None, Some(3)),
                mk_line(DiffLineKind::Context, "", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "Trailing text.", Some(5), Some(5)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 2);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                ..
            } if l == "ts" && lines.len() == 1 && lines[0].content == "const x = 1;"
        ));
        assert!(matches!(
            &rendered[1],
            PreviewRenderBlock::Markdown { lines, .. }
                if lines.iter().any(|l| l.content == "Trailing text.")
        ));
    }

    /// 13. Mid-hunk Mermaid edit preserves full base and target diagram sources for MermaidDiffBlock.
    #[test]
    fn mid_hunk_mermaid_edit_provides_full_diagram_sources() {
        let base = "```mermaid\nflowchart TD\n  A --> B\n  B --> C\n  C --> D\n```\n";
        let target = "```mermaid\nflowchart TD\n  A --> B\n  B --> X\n  C --> D\n```\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "  B --> C", Some(4), None),
                mk_line(DiffLineKind::Add, "  B --> X", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::FencedCode {
            lang,
            lines,
            full_old_source,
            full_new_source,
            ..
        } = &rendered[0]
        else {
            panic!("expected FencedCode");
        };
        assert_eq!(lang.as_deref(), Some("mermaid"));
        assert_eq!(lines.len(), 2);
        assert_eq!(
            full_old_source.as_deref(),
            Some("flowchart TD\n  A --> B\n  B --> C\n  C --> D")
        );
        assert_eq!(
            full_new_source.as_deref(),
            Some("flowchart TD\n  A --> B\n  B --> X\n  C --> D")
        );
    }

    /// 14. Unwrapped fence emits deleted markers as force_plain and lets Context render as Markdown.
    #[test]
    fn unwrapped_fence_emits_plain_deleted_markers_and_markdown_context() {
        let base = "```md\n# Real Heading\n```\n";
        let target = "# Real Heading\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "```md", Some(1), None),
                mk_line(DiffLineKind::Context, "# Real Heading", Some(2), Some(1)),
                mk_line(DiffLineKind::Delete, "```", Some(3), None),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 3);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Delete,
                force_plain: true,
                lines,
            } if lines.len() == 1 && lines[0].content == "```md"
        ));
        assert!(matches!(
            &rendered[1],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Context,
                force_plain: false,
                lines,
            } if lines.len() == 1 && lines[0].content == "# Real Heading"
        ));
        assert!(matches!(
            &rendered[2],
            PreviewRenderBlock::Markdown {
                kind: PreviewBlockKind::Delete,
                force_plain: true,
                lines,
            } if lines.len() == 1 && lines[0].content == "```"
        ));
    }

    /// 15. 4-space nested lists, continuations, and indentation drops never become code blocks.
    #[test]
    fn dedent_non_code_lines_handles_nested_lists_continuations_and_drops() {
        let base = concat!(
            "- Level 1\n",
            "  - Level 2\n",
            "    - Level 3a\n",
            "      - Level 4\n",
            "  - Sibling 2\n",
            "    - Child of Sibling\n",
            "\n",
            "    Multi-para continuation 1.\n",
            "\n",
            "    Multi-para continuation 2.\n",
        );
        let target = base.replace("Level 4", "Level 4 edited");
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "      - Level 4", Some(4), None),
                mk_line(DiffLineKind::Add, "      - Level 4 edited", None, Some(4),),
                mk_line(DiffLineKind::Context, "  - Sibling 2", Some(5), Some(5)),
                mk_line(
                    DiffLineKind::Context,
                    "    - Child of Sibling",
                    Some(6),
                    Some(6),
                ),
                mk_line(DiffLineKind::Context, "", Some(7), Some(7)),
                mk_line(
                    DiffLineKind::Context,
                    "    Multi-para continuation 1.",
                    Some(8),
                    Some(8),
                ),
                mk_line(DiffLineKind::Context, "", Some(9), Some(9)),
                mk_line(
                    DiffLineKind::Context,
                    "    Multi-para continuation 2.",
                    Some(10),
                    Some(10),
                ),
            ],
            Some(base),
            Some(&target),
        );
        assert_eq!(rendered.len(), 3);
        for block in &rendered {
            let PreviewRenderBlock::Markdown { lines, .. } = block else {
                panic!("expected Markdown block, got {block:?}");
            };
            let joined = lines
                .iter()
                .map(|l| l.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let parsed = parse_markdown(&joined, LineMapper::Offset(0), false);
            assert!(
                !parsed.iter().any(|n| matches!(n, MdNode::CodeBlock { .. })),
                "spurious code block parsed from:\n{joined}\nnodes: {parsed:?}"
            );
        }

        // Direct 6 -> 2 indentation drop preserves relative nesting of child under shallow item.
        let drop_lines = alloc::vec![
            String::from("      - deep"),
            String::from("  - shallow"),
            String::from("    - child"),
        ];
        let dedented = dedent_non_code_lines(&drop_lines, true);
        assert_eq!(dedented, alloc::vec!["- deep", "- shallow", "  - child"]);
    }

    /// 16. Genuine 4-space indented code blocks stay code blocks with 4-space block indent stripped.
    #[test]
    fn genuine_indented_code_block_renders_as_code_with_indent_stripped() {
        let base = "Intro\n\n    fn alpha() {}\n    fn beta() {}\n";
        let target = "Intro\n\n    fn alpha() {}\n    fn gamma() {}\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "    fn alpha() {}", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "    fn beta() {}", Some(4), None),
                mk_line(DiffLineKind::Add, "    fn gamma() {}", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered.len(), 1);
        let PreviewRenderBlock::FencedCode { lang, lines, .. } = &rendered[0] else {
            panic!("expected FencedCode for genuine indented code block");
        };
        assert_eq!(*lang, None);
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].content, "fn alpha() {}");
        assert_eq!(lines[1].content, "fn beta() {}");
        assert_eq!(lines[2].content, "fn gamma() {}");
    }

    /// Verifies mid-frontmatter hunks strip YAML cleanly, and pre-load fallback handles
    /// self-contained tables, edited fences, and 4-space nested list markers without flattening
    /// indented code.
    #[test]
    fn mid_frontmatter_strips_yaml_and_preload_fallback_works() {
        // Mid-frontmatter hunk (starts at line 4 inside a 7-line frontmatter block).
        let base = "---\ntitle: Doc\ntags:\n  - a\n  - b\nauthor: Alice\n---\n# Body\n";
        let target = "---\ntitle: Doc\ntags:\n  - a\n  - c\nauthor: Alice\n---\n# Body\n";
        let rendered_fm = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "  - a", Some(4), Some(4)),
                mk_line(DiffLineKind::Delete, "  - b", Some(5), None),
                mk_line(DiffLineKind::Add, "  - c", None, Some(5)),
                mk_line(DiffLineKind::Context, "author: Alice", Some(6), Some(6)),
                mk_line(DiffLineKind::Context, "---", Some(7), Some(7)),
                mk_line(DiffLineKind::Context, "# Body", Some(8), Some(8)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(rendered_fm.len(), 1);
        assert!(matches!(
            &rendered_fm[0],
            PreviewRenderBlock::Markdown { lines, .. }
                if lines.len() == 1 && lines[0].content == "# Body"
        ));

        // Pre-load fallback (blobs None): self-contained table edit works on frame 0.
        let rendered_table = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| A | B |", Some(10), Some(10)),
                mk_line(DiffLineKind::Context, "| - | - |", Some(11), Some(11)),
                mk_line(DiffLineKind::Delete, "| 1 | 2 |", Some(12), None),
                mk_line(DiffLineKind::Add, "| 1 | 3 |", None, Some(12)),
            ],
            None,
            None,
        );
        assert!(matches!(
            &rendered_table[0],
            PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified { section, .. },
                ..
            } if section.body_rows.len() == 2
                && section.body_rows[0].old_line == Some(12)
                && section.body_rows[1].new_line == Some(12)
        ));

        // Pre-load fallback: edited fence delimiter stays synchronized.
        let rendered_fence = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Delete, "```js", Some(5), None),
                mk_line(DiffLineKind::Add, "```ts", None, Some(5)),
                mk_line(DiffLineKind::Context, "x = 1", Some(6), Some(6)),
                mk_line(DiffLineKind::Context, "```", Some(7), Some(7)),
            ],
            None,
            None,
        );
        assert!(matches!(
            &rendered_fence[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                ..
            } if l == "ts" && lines.len() == 1 && lines[0].content == "x = 1"
        ));

        // Pre-load fallback: 4-space nested list marker dedents, plain 4-space code stays untouched.
        let preload_list = alloc::vec![
            String::from("    - nested item"),
            String::from("      - child"),
        ];
        assert_eq!(
            dedent_non_code_lines(&preload_list, false),
            alloc::vec!["- nested item", "  - child"]
        );
        let preload_code = alloc::vec![String::from("    let x = 1;")];
        assert_eq!(
            dedent_non_code_lines(&preload_code, false),
            alloc::vec!["    let x = 1;"]
        );
    }

    /// Verifies list-indented fenced code blocks emit FencedCode (not raw Markdown) so 4-space
    /// indentation never causes pulldown-cmark to render literal backticks.
    #[test]
    fn list_indented_fenced_block_emits_fenced_code_with_indent_stripped() {
        let doc = "- Parent\n\n    ```rust\n    let x = 1;\n    ```\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "    ```rust", Some(3), Some(3)),
                mk_line(DiffLineKind::Context, "    let x = 1;", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "    ```", Some(5), Some(5)),
            ],
            Some(doc),
            Some(doc),
        );
        assert_eq!(rendered.len(), 1);
        assert!(matches!(
            &rendered[0],
            PreviewRenderBlock::FencedCode {
                lang: Some(l),
                lines,
                ..
            } if l == "rust" && lines.len() == 1 && lines[0].content == "let x = 1;"
        ));
    }

    /// Verifies context-only closing/opening fence boundaries do not emit phantom empty code
    /// boxes or unchanged Mermaid diagrams above unrelated edits.
    #[test]
    fn context_only_fence_boundary_does_not_emit_phantom_code_or_mermaid() {
        let base_rust = "```rust\nlet x = 1;\n```\n\nOld prose.\n";
        let target_rust = "```rust\nlet x = 1;\n```\n\nNew prose.\n";
        let rendered_rust = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "```", Some(3), Some(3)),
                mk_line(DiffLineKind::Context, "", Some(4), Some(4)),
                mk_line(DiffLineKind::Delete, "Old prose.", Some(5), None),
                mk_line(DiffLineKind::Add, "New prose.", None, Some(5)),
            ],
            Some(base_rust),
            Some(target_rust),
        );
        assert!(
            rendered_rust
                .iter()
                .all(|b| matches!(b, PreviewRenderBlock::Markdown { .. })),
            "expected no FencedCode block for context-only rust fence boundary, got {rendered_rust:?}"
        );

        let base_mermaid = "```mermaid\nflowchart TD\n  A --> B\n```\n\nOld text.\n";
        let target_mermaid = "```mermaid\nflowchart TD\n  A --> B\n```\n\nNew text.\n";
        let rendered_mermaid = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "```", Some(4), Some(4)),
                mk_line(DiffLineKind::Context, "", Some(5), Some(5)),
                mk_line(DiffLineKind::Delete, "Old text.", Some(6), None),
                mk_line(DiffLineKind::Add, "New text.", None, Some(6)),
            ],
            Some(base_mermaid),
            Some(target_mermaid),
        );
        assert!(
            rendered_mermaid
                .iter()
                .all(|b| matches!(b, PreviewRenderBlock::Markdown { .. })),
            "expected no Mermaid block for context-only fence boundary, got {rendered_mermaid:?}"
        );
    }

    /// Verifies a context-only table delimiter boundary with zero in-hunk rows and no delimiter
    /// change does not emit a phantom contextual-header-only TableDiff.
    #[test]
    fn context_only_table_delimiter_does_not_emit_phantom_table_diff() {
        let base = "| A | B |\n| --- | --- |\n\nOld paragraph.\n";
        let target = "| A | B |\n| --- | --- |\n\nNew paragraph.\n";
        let rendered = build_from_chunk(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| --- | --- |", Some(2), Some(2)),
                mk_line(DiffLineKind::Context, "", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "Old paragraph.", Some(4), None),
                mk_line(DiffLineKind::Add, "New paragraph.", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert!(
            rendered
                .iter()
                .all(|b| matches!(b, PreviewRenderBlock::Markdown { .. })),
            "expected no phantom TableDiff for context-only delimiter, got {rendered:?}"
        );
    }

    /// Verifies `TableDiffPreference::PreferSplit` emits `TableDiffMode::Split` for same-column
    /// table edits, preserves alignment/separator notices, and keeps single-side mid-tables
    /// unified for single-column placement.
    #[test]
    fn prefer_split_emits_split_tables_with_notices_and_preserves_single_side_tables() {
        let build_pref =
            |lines: Vec<DiffLine>, base_content: Option<&str>, target_content: Option<&str>| {
                let file = Arc::new(DiffFile {
                    path: String::from("T.md"),
                    old_path: None,
                    status: FileStatus::Modified,
                    additions: 1,
                    deletions: 1,
                    is_generated: false,
                    chunks: alloc::vec![DiffChunk {
                        old_start: 1,
                        old_lines: lines.len() as u32,
                        new_start: 1,
                        new_lines: lines.len() as u32,
                        header: String::from("@@"),
                        lines,
                        conflicts: Vec::new(),
                    }],
                    chunks_loaded: true,
                    conflict_state: None,
                });
                let chunks = merge_chunks_for_file(&file, None);
                let raw = build_preview_blocks(&chunks);
                let base_doc = base_content.map(extract_doc_structure);
                let target_doc = target_content.map(extract_doc_structure);
                build_render_items_with_context(
                    raw,
                    base_doc.as_ref(),
                    target_doc.as_ref(),
                    TableDiffPreference::PreferSplit,
                )
            };

        // Same-column body edit -> TableDiffMode::Split with notice == None.
        let base = "| K | V |\n| --- | --- |\n| a | 1 |\n| b | 2 |\n";
        let target = "| K | V |\n| --- | --- |\n| a | 1 |\n| b | 9 |\n";
        let items = build_pref(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| K | V |", Some(1), Some(1)),
                mk_line(DiffLineKind::Context, "| --- | --- |", Some(2), Some(2)),
                mk_line(DiffLineKind::Context, "| a | 1 |", Some(3), Some(3)),
                mk_line(DiffLineKind::Delete, "| b | 2 |", Some(4), None),
                mk_line(DiffLineKind::Add, "| b | 9 |", None, Some(4)),
            ],
            Some(base),
            Some(target),
        );
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].chunk_index, 0);
        let PreviewRenderBlock::TableDiff {
            mode:
                TableDiffMode::Split {
                    before,
                    after,
                    notice,
                },
            ..
        } = &items[0].block
        else {
            panic!("expected Split TableDiff, got {:?}", items[0].block);
        };
        assert_eq!(notice, &None);
        assert_eq!(before.col_count(), 2);
        assert_eq!(after.col_count(), 2);
        assert_eq!(before.body_rows.len(), 2);
        assert_eq!(after.body_rows.len(), 2);

        // Alignment edit in PreferSplit preserves "Column alignment updated" notice.
        let aligned_target = "| K | V |\n| :--- | ---: |\n| a | 1 |\n| b | 2 |\n";
        let align_items = build_pref(
            alloc::vec![
                mk_line(DiffLineKind::Context, "| K | V |", Some(1), Some(1)),
                mk_line(DiffLineKind::Delete, "| --- | --- |", Some(2), None),
                mk_line(DiffLineKind::Add, "| :--- | ---: |", None, Some(2)),
                mk_line(DiffLineKind::Context, "| a | 1 |", Some(3), Some(3)),
            ],
            Some(base),
            Some(aligned_target),
        );
        assert!(matches!(
            &align_items[0].block,
            PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Split { notice: Some(msg), .. },
                ..
            } if msg == "Column alignment updated"
        ));

        // Single-side mid-table hunk (added rows only, no old table) stays Unified for single-side
        // Split column placement.
        let added_doc = "| K | V |\n| --- | --- |\n| a | 1 |\n| b | 2 |\n";
        let single_items = build_pref(
            alloc::vec![mk_line(DiffLineKind::Add, "| b | 2 |", None, Some(4))],
            None,
            Some(added_doc),
        );
        assert!(matches!(
            &single_items[0].block,
            PreviewRenderBlock::TableDiff {
                mode: TableDiffMode::Unified { section, .. },
                ..
            } if section.head_rows.len() == 1
                && section.head_rows[0].is_contextual
                && section.body_rows.len() == 1
                && section.body_rows[0].kind == TableDiffRowKind::Add
        ));
    }
}
