//! Snapshot-style Jujutsu conflict marker grammar, section classification, and wire types.
//!
//! Jujutsu emits snapshot conflict blocks (`ui.conflict-marker-style=snapshot`) delimited by runs
//! of at least 7 `<`, `+`, `-`, and `>` bytes. This module parses those markers, classifies sides
//! into upstream/previous/base/extra roles, infers resolution outcomes, and scans plain file lines
//! for unresolved conflict spans.

use alloc::string::String;
use alloc::vec::Vec;

use serde::{Deserialize, Serialize};

use crate::{HighlightedLine, SyntaxSpan};

/// Minimum length of a Jujutsu conflict marker run (`<<<<<<<`, `+++++++`, `-------`, `>>>>>>>`).
pub const MIN_CONFLICT_MARKER_LEN: usize = 7;

/// Semantic role of a section inside a parsed [`ConflictBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictSideKind {
    /// Target/destination side (for example, `(new parents)` or `(rebase destination)`).
    Upstream,
    /// Original/rebased revision side (for example, `(original revision)` or `(rebased revision)`).
    Previous,
    /// Common ancestor base (`-------`) section.
    Base,
    /// Additional positive side in a 3-way or larger conflict.
    ExtraSide,
}

/// Resolution status of a parsed [`ConflictBlock`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ConflictOutcome {
    /// Resolution matches the [`ConflictSideKind::Upstream`] section verbatim.
    KeptUpstream,
    /// Resolution matches the [`ConflictSideKind::Previous`] section verbatim.
    KeptPrevious,
    /// Resolution differs from both upstream and previous sides.
    ManualMerge,
    /// Conflict remains unresolved on the target side.
    Unresolved,
}

/// One classified side or base section inside a [`ConflictBlock`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictSection {
    /// Semantic role assigned to this section.
    pub kind: ConflictSideKind,
    /// Raw header label text following the marker prefix (empty if unlabeled).
    pub label: String,
    /// Content lines belonging to this section, with optional syntax highlighting spans.
    pub lines: Vec<HighlightedLine>,
}

/// Single target-side line produced by resolving a [`ConflictBlock`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictResolvedLine {
    /// 1-based line number in the target file.
    pub new_line_number: u32,
    /// Index of the corresponding raw [`crate::DiffLine`] in [`crate::DiffChunk::lines`].
    pub orig_line_idx: usize,
    /// Raw line text without diff prefixes.
    pub content: String,
    /// Syntax-highlighted spans covering `content`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub syntax_spans: Vec<SyntaxSpan>,
}

/// Parsed Jujutsu snapshot conflict block shadowing `line_start..line_end` in [`crate::DiffChunk::lines`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConflictBlock {
    /// Inclusive start index in [`crate::DiffChunk::lines`] (or plain file lines).
    pub line_start: usize,
    /// Exclusive end index in [`crate::DiffChunk::lines`] (or plain file lines).
    pub line_end: usize,
    /// 1-based conflict number (`M` in `conflict M of N`).
    pub conflict_index: u32,
    /// Total conflicts reported by the marker (`N` in `conflict M of N`).
    pub conflict_total: u32,
    /// Whether the conflict was resolved (and how) or remains unresolved.
    pub outcome: ConflictOutcome,
    /// Ordered sections (`Upstream`, `Previous`, `ExtraSide`s, deduplicated `Base`s).
    pub sections: Vec<ConflictSection>,
    /// Target-side lines for resolved conflicts (`None` when [`ConflictOutcome::Unresolved`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Vec<ConflictResolvedLine>>,
}

/// Unresolved snapshot conflict span detected inside plain file lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlainConflictSpan {
    /// Inclusive start line index in the plain file slice.
    pub start_idx: usize,
    /// Exclusive end line index in the plain file slice.
    pub end_idx: usize,
    /// Parsed unresolved [`ConflictBlock`] with `line_start == start_idx` and `line_end == end_idx`.
    pub block: ConflictBlock,
}

/// Lightweight line range and marker metadata for a valid plain-text snapshot conflict block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlainConflictRange {
    /// Inclusive start line index of the opening marker.
    pub start_idx: usize,
    /// Exclusive end line index (one past the closing marker).
    pub end_idx: usize,
    /// Exact length of the conflict marker run (`>= MIN_CONFLICT_MARKER_LEN`).
    pub marker_len: usize,
    /// 0-based index among section headers inside this block that resolves to
    /// [`ConflictSideKind::Upstream`], if any.
    pub upstream_section_idx: Option<usize>,
}

/// Parsed opening conflict marker (`<<<<<<< conflict M of N`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictStart {
    /// Exact length of the leading `<` marker run (`>= 7`).
    pub marker_len: usize,
    /// 1-based conflict index (`M`).
    pub conflict_index: u32,
    /// Total conflict count (`N`).
    pub conflict_total: u32,
}

/// Parsed closing conflict marker (`>>>>>>> conflict M of N ends`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConflictEnd {
    /// Exact length of the leading `>` marker run (`>= 7`).
    pub marker_len: usize,
    /// 1-based conflict index (`M`).
    pub conflict_index: u32,
    /// Total conflict count (`N`).
    pub conflict_total: u32,
}

impl ConflictEnd {
    /// Returns `true` when this closing marker matches `start`'s length and numbering.
    #[must_use]
    pub const fn matches_start(self, start: ConflictStart) -> bool {
        self.marker_len == start.marker_len
            && self.conflict_index == start.conflict_index
            && self.conflict_total == start.conflict_total
    }
}

/// Polarity of a snapshot conflict section header (`+` side vs `-` base).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictSectionKind {
    /// Positive side marker (`+++++++ ...`).
    Added,
    /// Negative base marker (`------- ...`).
    Removed,
}

/// Parsed section header line inside a snapshot conflict block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConflictSectionHeader {
    /// Whether this header introduces a positive side (`+`) or a base (`-`).
    pub kind: ConflictSectionKind,
    /// Trimmed label text after the marker prefix.
    pub label: String,
}

/// Unclassified section collected while scanning a snapshot conflict block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawConflictSection {
    /// Polarity of the section header.
    pub kind: ConflictSectionKind,
    /// Trimmed header label text.
    pub label: String,
    /// Lines contained in this section.
    pub lines: Vec<HighlightedLine>,
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Parses a snapshot conflict opening line (`<<<<<<< conflict M of N`).
///
/// Requires a leading run of at least [`MIN_CONFLICT_MARKER_LEN`] `<` bytes followed by
/// `" conflict M of N"` (ASCII case-insensitive) with positive `u32` numbers.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::{ConflictStart, parse_conflict_start};
///
/// assert_eq!(
///     parse_conflict_start("<<<<<<< conflict 1 of 2"),
///     Some(ConflictStart { marker_len: 7, conflict_index: 1, conflict_total: 2 }),
/// );
/// assert_eq!(parse_conflict_start("<<<<<< conflict 1 of 2"), None);
/// ```
#[must_use]
pub fn parse_conflict_start(line: &str) -> Option<ConflictStart> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let marker_len = line.bytes().take_while(|&b| b == b'<').count();
    if marker_len < MIN_CONFLICT_MARKER_LEN {
        return None;
    }
    let rest = line[marker_len..].strip_prefix(' ')?;
    let (kw_conflict, rest) = rest.split_once(' ')?;
    if !kw_conflict.eq_ignore_ascii_case("conflict") {
        return None;
    }
    let (idx_str, rest) = rest.split_once(' ')?;
    let (kw_of, total_str) = rest.split_once(' ')?;
    if !kw_of.eq_ignore_ascii_case("of") {
        return None;
    }
    if !is_ascii_digits(idx_str) || !is_ascii_digits(total_str) {
        return None;
    }
    let conflict_index: u32 = idx_str.parse().ok()?;
    let conflict_total: u32 = total_str.parse().ok()?;
    if conflict_index == 0 || conflict_total == 0 || conflict_index > conflict_total {
        return None;
    }
    Some(ConflictStart {
        marker_len,
        conflict_index,
        conflict_total,
    })
}

/// Parses a snapshot conflict closing line (`>>>>>>> conflict M of N ends`) of any marker length
/// `>= MIN_CONFLICT_MARKER_LEN`.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::{ConflictEnd, parse_any_conflict_end};
///
/// assert_eq!(
///     parse_any_conflict_end(">>>>>>> conflict 2 of 3 ends"),
///     Some(ConflictEnd { marker_len: 7, conflict_index: 2, conflict_total: 3 }),
/// );
/// ```
#[must_use]
pub fn parse_any_conflict_end(line: &str) -> Option<ConflictEnd> {
    let line = line.strip_suffix('\r').unwrap_or(line);
    let marker_len = line.bytes().take_while(|&b| b == b'>').count();
    if marker_len < MIN_CONFLICT_MARKER_LEN {
        return None;
    }
    let rest = line[marker_len..].strip_prefix(' ')?;
    let (kw_conflict, rest) = rest.split_once(' ')?;
    if !kw_conflict.eq_ignore_ascii_case("conflict") {
        return None;
    }
    let (idx_str, rest) = rest.split_once(' ')?;
    let (kw_of, rest) = rest.split_once(' ')?;
    if !kw_of.eq_ignore_ascii_case("of") {
        return None;
    }
    let (total_str, kw_ends) = rest.split_once(' ')?;
    if !kw_ends.eq_ignore_ascii_case("ends") {
        return None;
    }
    if !is_ascii_digits(idx_str) || !is_ascii_digits(total_str) {
        return None;
    }
    let conflict_index: u32 = idx_str.parse().ok()?;
    let conflict_total: u32 = total_str.parse().ok()?;
    if conflict_index == 0 || conflict_total == 0 || conflict_index > conflict_total {
        return None;
    }
    Some(ConflictEnd {
        marker_len,
        conflict_index,
        conflict_total,
    })
}

/// Parses a snapshot conflict closing line whose leading `>` run has exact length `marker_len`.
///
/// Rejects markers with `marker_len + 1` or fewer `>` bytes so nested literal markers inside a
/// custom-length conflict block do not close the outer block.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::{ConflictEnd, parse_conflict_end};
///
/// assert_eq!(
///     parse_conflict_end(">>>>>>> conflict 1 of 1 ends", 7),
///     Some(ConflictEnd { marker_len: 7, conflict_index: 1, conflict_total: 1 }),
/// );
/// assert_eq!(parse_conflict_end(">>>>>>>> conflict 1 of 1 ends", 7), None);
/// ```
#[must_use]
pub fn parse_conflict_end(line: &str, marker_len: usize) -> Option<ConflictEnd> {
    if marker_len < MIN_CONFLICT_MARKER_LEN {
        return None;
    }
    let parsed = parse_any_conflict_end(line)?;
    (parsed.marker_len == marker_len).then_some(parsed)
}

/// Parses a snapshot section header (`+++++++ [label]` or `------- [label]`) with exact run
/// length `marker_len`.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::{
///     ConflictSectionHeader, ConflictSectionKind, parse_section_header,
/// };
///
/// assert_eq!(
///     parse_section_header("+++++++ side #1 (new parents)", 7),
///     Some(ConflictSectionHeader {
///         kind: ConflictSectionKind::Added,
///         label: String::from("side #1 (new parents)"),
///     }),
/// );
/// assert_eq!(parse_section_header("++++++++ too long", 7), None);
/// ```
#[must_use]
pub fn parse_section_header(line: &str, marker_len: usize) -> Option<ConflictSectionHeader> {
    if marker_len < MIN_CONFLICT_MARKER_LEN {
        return None;
    }
    let line = line.strip_suffix('\r').unwrap_or(line);
    let (marker_byte, kind) = match *line.as_bytes().first()? {
        b'+' => (b'+', ConflictSectionKind::Added),
        b'-' => (b'-', ConflictSectionKind::Removed),
        _ => return None,
    };
    let run = line.bytes().take_while(|&b| b == marker_byte).count();
    if run != marker_len {
        return None;
    }
    let rest = &line[marker_len..];
    let label = if rest.is_empty() {
        String::new()
    } else {
        let after_space = rest.strip_prefix(' ')?;
        String::from(after_space.trim())
    };
    Some(ConflictSectionHeader { kind, label })
}

/// Returns `true` when `line` starts with a `diff`-style conflict section marker (`%%%%%%%` or
/// `\\\\\\\`) of exact length `marker_len`.
///
/// Parsers reject blocks containing these markers so non-snapshot conflicts fall back to raw lines.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::is_diff_style_section_marker;
///
/// assert!(is_diff_style_section_marker("%%%%%%% diff from base", 7));
/// assert!(is_diff_style_section_marker("\\\\\\\\\\\\\\", 7));
/// assert!(!is_diff_style_section_marker("%%%%%%%% too long", 7));
/// ```
#[must_use]
pub fn is_diff_style_section_marker(line: &str, marker_len: usize) -> bool {
    if marker_len < MIN_CONFLICT_MARKER_LEN {
        return false;
    }
    let line = line.strip_suffix('\r').unwrap_or(line);
    let Some(&first) = line.as_bytes().first() else {
        return false;
    };
    if first != b'%' && first != b'\\' {
        return false;
    }
    let run = line.bytes().take_while(|&b| b == first).count();
    if run != marker_len {
        return false;
    }
    let rest = &line[marker_len..];
    rest.is_empty() || rest.starts_with(' ')
}

fn highlighted_line_contents_equal(a: &[HighlightedLine], b: &[HighlightedLine]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.content == y.content)
}

fn strip_no_newline_suffix(label: &str) -> &str {
    let trimmed = label.trim_end();
    trimmed
        .strip_suffix("(no terminating newline)")
        .map_or(trimmed, str::trim_end)
}

fn assign_added_section_roles(labels: &[&str]) -> Vec<ConflictSideKind> {
    let mut assigned: Vec<Option<ConflictSideKind>> = alloc::vec![None; labels.len()];
    let mut has_upstream = false;
    let mut has_previous = false;

    // Pass 1: match Jujutsu's trailing role annotations (ignoring commit-description text).
    for (idx, label) in labels.iter().enumerate() {
        let role_label = strip_no_newline_suffix(label);
        if role_label.ends_with("(new parents)") || role_label.ends_with("(rebase destination)") {
            if !has_upstream {
                assigned[idx] = Some(ConflictSideKind::Upstream);
                has_upstream = true;
            } else {
                assigned[idx] = Some(ConflictSideKind::ExtraSide);
            }
        } else if role_label.ends_with("(original revision)")
            || role_label.ends_with("(rebased revision)")
        {
            if !has_previous {
                assigned[idx] = Some(ConflictSideKind::Previous);
                has_previous = true;
            } else {
                assigned[idx] = Some(ConflictSideKind::ExtraSide);
            }
        }
    }

    // Pass 2: assign remaining positive sections positionally into open slots.
    assigned
        .into_iter()
        .map(|slot| {
            if let Some(kind) = slot {
                kind
            } else if !has_upstream {
                has_upstream = true;
                ConflictSideKind::Upstream
            } else if !has_previous {
                has_previous = true;
                ConflictSideKind::Previous
            } else {
                ConflictSideKind::ExtraSide
            }
        })
        .collect()
}

/// Classifies raw snapshot conflict sections into semantic roles, deduplicates identical bases,
/// and orders sections as `Upstream`, `Previous`, `ExtraSide`s, then `Base`s.
///
/// # Examples
///
/// ```
/// use tellit_types::HighlightedLine;
/// use tellit_types::conflict::{
///     ConflictSectionKind, ConflictSideKind, RawConflictSection, classify_and_order_sections,
/// };
///
/// let ordered = classify_and_order_sections(vec![
///     RawConflictSection {
///         kind: ConflictSectionKind::Added,
///         label: String::from("rev (original revision)"),
///         lines: vec![HighlightedLine { content: String::from("prev"), syntax_spans: Vec::new() }],
///     },
///     RawConflictSection {
///         kind: ConflictSectionKind::Removed,
///         label: String::from("base"),
///         lines: vec![HighlightedLine { content: String::from("base"), syntax_spans: Vec::new() }],
///     },
///     RawConflictSection {
///         kind: ConflictSectionKind::Added,
///         label: String::from("up (new parents)"),
///         lines: vec![HighlightedLine { content: String::from("up"), syntax_spans: Vec::new() }],
///     },
/// ]);
/// assert_eq!(ordered[0].kind, ConflictSideKind::Upstream);
/// assert_eq!(ordered[1].kind, ConflictSideKind::Previous);
/// assert_eq!(ordered[2].kind, ConflictSideKind::Base);
/// ```
#[must_use]
pub fn classify_and_order_sections(raw_sections: Vec<RawConflictSection>) -> Vec<ConflictSection> {
    let mut added_sections: Vec<RawConflictSection> = Vec::new();
    let mut removed_sections: Vec<RawConflictSection> = Vec::new();

    for sec in raw_sections {
        match sec.kind {
            ConflictSectionKind::Added => added_sections.push(sec),
            ConflictSectionKind::Removed => removed_sections.push(sec),
        }
    }

    let added_labels: Vec<&str> = added_sections.iter().map(|s| s.label.as_str()).collect();
    let assigned = assign_added_section_roles(&added_labels);

    let mut upstream: Option<ConflictSection> = None;
    let mut previous: Option<ConflictSection> = None;
    let mut extras: Vec<ConflictSection> = Vec::new();

    for (sec, kind) in added_sections.into_iter().zip(assigned) {
        let built = ConflictSection {
            kind,
            label: sec.label,
            lines: sec.lines,
        };
        match kind {
            ConflictSideKind::Upstream => upstream = Some(built),
            ConflictSideKind::Previous => previous = Some(built),
            ConflictSideKind::ExtraSide | ConflictSideKind::Base => extras.push(built),
        }
    }

    let mut bases: Vec<ConflictSection> = Vec::new();
    for sec in removed_sections {
        if bases
            .iter()
            .any(|existing| highlighted_line_contents_equal(&existing.lines, &sec.lines))
        {
            continue;
        }
        bases.push(ConflictSection {
            kind: ConflictSideKind::Base,
            label: sec.label,
            lines: sec.lines,
        });
    }

    let mut ordered = Vec::with_capacity(
        usize::from(upstream.is_some())
            + usize::from(previous.is_some())
            + extras.len()
            + bases.len(),
    );
    if let Some(up) = upstream {
        ordered.push(up);
    }
    if let Some(prev) = previous {
        ordered.push(prev);
    }
    ordered.extend(extras);
    ordered.extend(bases);
    ordered
}

fn resolved_matches_section(
    section_lines: &[HighlightedLine],
    resolved: &[ConflictResolvedLine],
) -> bool {
    section_lines.len() == resolved.len()
        && section_lines
            .iter()
            .zip(resolved)
            .all(|(s, r)| s.content == r.content)
}

/// Classifies a resolved conflict outcome by comparing `resolved` against `Upstream` and `Previous`.
///
/// # Examples
///
/// ```
/// use tellit_types::HighlightedLine;
/// use tellit_types::conflict::{
///     ConflictOutcome, ConflictResolvedLine, ConflictSection, ConflictSideKind,
///     classify_conflict_outcome,
/// };
///
/// let sections = vec![
///     ConflictSection {
///         kind: ConflictSideKind::Upstream,
///         label: String::new(),
///         lines: vec![HighlightedLine { content: String::from("up"), syntax_spans: Vec::new() }],
///     },
///     ConflictSection {
///         kind: ConflictSideKind::Previous,
///         label: String::new(),
///         lines: vec![HighlightedLine { content: String::from("prev"), syntax_spans: Vec::new() }],
///     },
/// ];
/// let resolved = vec![ConflictResolvedLine {
///     new_line_number: 1,
///     orig_line_idx: 2,
///     content: String::from("prev"),
///     syntax_spans: Vec::new(),
/// }];
/// assert_eq!(classify_conflict_outcome(&sections, &resolved), ConflictOutcome::KeptPrevious);
/// ```
#[must_use]
pub fn classify_conflict_outcome(
    sections: &[ConflictSection],
    resolved: &[ConflictResolvedLine],
) -> ConflictOutcome {
    if sections
        .iter()
        .find(|sec| sec.kind == ConflictSideKind::Upstream)
        .is_some_and(|sec| resolved_matches_section(&sec.lines, resolved))
    {
        return ConflictOutcome::KeptUpstream;
    }
    if sections
        .iter()
        .find(|sec| sec.kind == ConflictSideKind::Previous)
        .is_some_and(|sec| resolved_matches_section(&sec.lines, resolved))
    {
        return ConflictOutcome::KeptPrevious;
    }
    ConflictOutcome::ManualMerge
}

struct ValidatedPlainBlock {
    start: ConflictStart,
    close_idx: usize,
    upstream_section_idx: Option<usize>,
}

fn validate_plain_conflict_at<'a, F>(
    len: usize,
    start_idx: usize,
    line_at: &F,
) -> Option<ValidatedPlainBlock>
where
    F: Fn(usize) -> &'a str,
{
    let start = parse_conflict_start(line_at(start_idx))?;

    let mut close_idx = None;
    for j in (start_idx + 1)..len {
        let content = line_at(j);
        if let Some(end) = parse_conflict_end(content, start.marker_len) {
            if end.matches_start(start) {
                close_idx = Some(j);
            }
            break;
        }
        if let Some(nested) = parse_conflict_start(content)
            && nested.marker_len == start.marker_len
        {
            break;
        }
    }
    let close_idx = close_idx?;

    let mut section_count = 0usize;
    let mut added_entries: Vec<(usize, String)> = Vec::new();

    for j in (start_idx + 1)..close_idx {
        let content = line_at(j);
        if is_diff_style_section_marker(content, start.marker_len) {
            return None;
        }
        if let Some(hdr) = parse_section_header(content, start.marker_len) {
            if hdr.kind == ConflictSectionKind::Added {
                added_entries.push((section_count, hdr.label));
            }
            section_count += 1;
        } else if section_count == 0 {
            return None;
        }
    }

    if added_entries.is_empty() {
        return None;
    }

    let added_labels: Vec<&str> = added_entries.iter().map(|(_, l)| l.as_str()).collect();
    let roles = assign_added_section_roles(&added_labels);
    let upstream_section_idx = added_entries
        .iter()
        .zip(roles)
        .find_map(|((sec_idx, _), role)| (role == ConflictSideKind::Upstream).then_some(*sec_idx));

    Some(ValidatedPlainBlock {
        start,
        close_idx,
        upstream_section_idx,
    })
}

/// Scans borrowed plain-text lines for non-overlapping, well-formed snapshot conflict ranges
/// without cloning line content.
///
/// # Examples
///
/// ```
/// use tellit_types::conflict::find_plain_snapshot_conflict_ranges;
///
/// let lines = [
///     "<<<<<<< conflict 1 of 1",
///     "+++++++ rev (original revision)",
///     "prev",
///     "------- base",
///     "base",
///     "+++++++ up (new parents)",
///     "upstream",
///     ">>>>>>> conflict 1 of 1 ends",
/// ];
/// let ranges = find_plain_snapshot_conflict_ranges(&lines);
/// assert_eq!(ranges.len(), 1);
/// assert_eq!(ranges[0].start_idx, 0);
/// assert_eq!(ranges[0].end_idx, lines.len());
/// assert_eq!(ranges[0].upstream_section_idx, Some(2));
/// ```
#[must_use]
pub fn find_plain_snapshot_conflict_ranges(lines: &[&str]) -> Vec<PlainConflictRange> {
    let mut ranges = Vec::new();
    let mut i = 0usize;
    let line_at = |idx: usize| lines[idx];

    while i < lines.len() {
        let Some(validated) = validate_plain_conflict_at(lines.len(), i, &line_at) else {
            i += 1;
            continue;
        };
        let end_idx = validated.close_idx + 1;
        ranges.push(PlainConflictRange {
            start_idx: i,
            end_idx,
            marker_len: validated.start.marker_len,
            upstream_section_idx: validated.upstream_section_idx,
        });
        i = end_idx;
    }

    ranges
}

/// Scans plain file lines for non-overlapping, well-formed snapshot conflict blocks.
///
/// Unclosed, malformed, or `diff`-style blocks are skipped cleanly without consuming following
/// lines.
///
/// # Examples
///
/// ```
/// use tellit_types::HighlightedLine;
/// use tellit_types::conflict::{ConflictOutcome, parse_plain_snapshot_conflicts};
///
/// let lines: Vec<HighlightedLine> = [
///     "<<<<<<< conflict 1 of 1",
///     "+++++++ side #1 (new parents)",
///     "upstream",
///     "------- base",
///     "base",
///     "+++++++ side #2 (original revision)",
///     "previous",
///     ">>>>>>> conflict 1 of 1 ends",
/// ]
/// .into_iter()
/// .map(|s| HighlightedLine { content: String::from(s), syntax_spans: Vec::new() })
/// .collect();
///
/// let spans = parse_plain_snapshot_conflicts(&lines);
/// assert_eq!(spans.len(), 1);
/// assert_eq!(spans[0].start_idx, 0);
/// assert_eq!(spans[0].end_idx, lines.len());
/// assert_eq!(spans[0].block.outcome, ConflictOutcome::Unresolved);
/// ```
#[must_use]
pub fn parse_plain_snapshot_conflicts(lines: &[HighlightedLine]) -> Vec<PlainConflictSpan> {
    let mut spans = Vec::new();
    let mut i = 0usize;
    let line_at = |idx: usize| lines[idx].content.as_str();

    while i < lines.len() {
        let Some(validated) = validate_plain_conflict_at(lines.len(), i, &line_at) else {
            i += 1;
            continue;
        };

        let mut raw_sections: Vec<RawConflictSection> = Vec::new();
        let mut current: Option<RawConflictSection> = None;

        for line in &lines[i + 1..validated.close_idx] {
            if let Some(hdr) = parse_section_header(&line.content, validated.start.marker_len) {
                if let Some(finished) = current.take() {
                    raw_sections.push(finished);
                }
                current = Some(RawConflictSection {
                    kind: hdr.kind,
                    label: hdr.label,
                    lines: Vec::new(),
                });
            } else if let Some(ref mut sec) = current {
                sec.lines.push(line.clone());
            }
        }
        if let Some(finished) = current.take() {
            raw_sections.push(finished);
        }

        let end_idx = validated.close_idx + 1;
        let sections = classify_and_order_sections(raw_sections);
        spans.push(PlainConflictSpan {
            start_idx: i,
            end_idx,
            block: ConflictBlock {
                line_start: i,
                line_end: end_idx,
                conflict_index: validated.start.conflict_index,
                conflict_total: validated.start.conflict_total,
                outcome: ConflictOutcome::Unresolved,
                sections,
                resolved: None,
            },
        });
        i = end_idx;
    }

    spans
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DiffChunk;

    fn hl(text: &str) -> HighlightedLine {
        HighlightedLine {
            content: String::from(text),
            syntax_spans: Vec::new(),
        }
    }

    fn resolved_line(idx: usize, line_no: u32, text: &str) -> ConflictResolvedLine {
        ConflictResolvedLine {
            new_line_number: line_no,
            orig_line_idx: idx,
            content: String::from(text),
            syntax_spans: Vec::new(),
        }
    }

    /// Verifies start, end, section, and diff-style marker parsing across standard and custom
    /// marker lengths, case insensitivity, CRLF endings, and `L + 1` non-matches.
    #[test]
    fn parses_marker_grammar_with_custom_lengths_and_strict_length_matching() {
        assert_eq!(
            parse_conflict_start("<<<<<<< conflict 1 of 2"),
            Some(ConflictStart {
                marker_len: 7,
                conflict_index: 1,
                conflict_total: 2,
            })
        );
        assert_eq!(
            parse_conflict_start("<<<<<<<<<<< Conflict 3 OF 5\r"),
            Some(ConflictStart {
                marker_len: 11,
                conflict_index: 3,
                conflict_total: 5,
            })
        );
        assert_eq!(parse_conflict_start("<<<<<< conflict 1 of 1"), None);
        assert_eq!(parse_conflict_start("<<<<<<< conflict 0 of 1"), None);
        assert_eq!(parse_conflict_start("<<<<<<< conflict 3 of 2"), None);
        assert_eq!(parse_conflict_start("<<<<<<< conflict +1 of 1"), None);
        assert_eq!(parse_conflict_start("<<<<<<< conflict 1 of 2 extra"), None);

        assert_eq!(
            parse_conflict_end(">>>>>>> conflict 1 of 2 ends\r", 7),
            Some(ConflictEnd {
                marker_len: 7,
                conflict_index: 1,
                conflict_total: 2,
            })
        );
        assert_eq!(parse_conflict_end(">>>>>>> conflict 3 of 2 ends", 7), None);
        assert_eq!(
            parse_conflict_end(">>>>>>>>>>> Conflict 3 Of 5 ENDS", 11),
            Some(ConflictEnd {
                marker_len: 11,
                conflict_index: 3,
                conflict_total: 5,
            })
        );
        // `L + 1` must not match an `L`-length conflict.
        assert_eq!(parse_conflict_end(">>>>>>>> conflict 1 of 2 ends", 7), None);
        assert_eq!(parse_conflict_end(">>>>>>> conflict 1 of 2", 7), None);

        assert_eq!(
            parse_section_header("+++++++ rev1 (new parents) (no terminating newline)\r", 7),
            Some(ConflictSectionHeader {
                kind: ConflictSectionKind::Added,
                label: String::from("rev1 (new parents) (no terminating newline)"),
            })
        );
        assert_eq!(
            parse_section_header("-------", 7),
            Some(ConflictSectionHeader {
                kind: ConflictSectionKind::Removed,
                label: String::new(),
            })
        );
        assert_eq!(parse_section_header("++++++++ rev1", 7), None);
        assert_eq!(parse_section_header("-------- base", 7), None);
        assert_eq!(parse_section_header("+++++++nospace", 7), None);

        assert!(is_diff_style_section_marker("%%%%%%% diff from base\r", 7));
        assert!(is_diff_style_section_marker("\\\\\\\\\\\\\\", 7));
        assert!(!is_diff_style_section_marker("%%%%%%%% too long", 7));
        assert!(!is_diff_style_section_marker("%%%%%%%nospace", 7));
        assert!(!is_diff_style_section_marker("+++++++ snapshot", 7));
    }

    /// Verifies section classification handles reversed merge-rebase side order, trailing
    /// `(no terminating newline)` suffixes, 3-way+ extra sides, and duplicate base deduplication.
    #[test]
    fn classifies_and_orders_reversed_no_newline_and_octo_merge_sections() {
        let reversed = classify_and_order_sections(alloc::vec![
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from("abc \"feat\" (original revision) (no terminating newline)"),
                lines: alloc::vec![hl("prev line")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Removed,
                label: String::from("base #1"),
                lines: alloc::vec![hl("base line")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from("def \"main\" (new parents) (no terminating newline)"),
                lines: alloc::vec![hl("upstream line")],
            },
        ]);
        assert_eq!(reversed.len(), 3);
        assert_eq!(reversed[0].kind, ConflictSideKind::Upstream);
        assert_eq!(reversed[0].lines, alloc::vec![hl("upstream line")]);
        assert_eq!(reversed[1].kind, ConflictSideKind::Previous);
        assert_eq!(reversed[1].lines, alloc::vec![hl("prev line")]);
        assert_eq!(reversed[2].kind, ConflictSideKind::Base);

        // 3-way octo-merge with 2 identical bases and 1 distinct base.
        let octo = classify_and_order_sections(alloc::vec![
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from("side #1 (rebase destination)"),
                lines: alloc::vec![hl("s1")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Removed,
                label: String::from("base A"),
                lines: alloc::vec![hl("common base")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from("side #2 (rebased revision)"),
                lines: alloc::vec![hl("s2")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Removed,
                label: String::from("base B (dup)"),
                lines: alloc::vec![hl("common base")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from("side #3"),
                lines: alloc::vec![hl("s3")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Removed,
                label: String::from("base C (distinct)"),
                lines: alloc::vec![hl("other base")],
            },
        ]);
        assert_eq!(octo.len(), 5);
        assert_eq!(octo[0].kind, ConflictSideKind::Upstream);
        assert_eq!(octo[1].kind, ConflictSideKind::Previous);
        assert_eq!(octo[2].kind, ConflictSideKind::ExtraSide);
        assert_eq!(octo[2].label, "side #3");
        assert_eq!(octo[3].kind, ConflictSideKind::Base);
        assert_eq!(octo[3].label, "base A");
        assert_eq!(octo[4].kind, ConflictSideKind::Base);
        assert_eq!(octo[4].label, "base C (distinct)");

        // Commit descriptions containing `(new parents)` must not override the trailing role tag.
        let desc_with_tag = classify_and_order_sections(alloc::vec![
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from(r#"abc "fix (new parents) bug" (rebased revision)"#),
                lines: alloc::vec![hl("from rebased")],
            },
            RawConflictSection {
                kind: ConflictSectionKind::Added,
                label: String::from(
                    r#"def "fix (original revision) bug" (new parents) (no terminating newline)"#,
                ),
                lines: alloc::vec![hl("from upstream")],
            },
        ]);
        assert_eq!(desc_with_tag[0].kind, ConflictSideKind::Upstream);
        assert_eq!(desc_with_tag[0].lines, alloc::vec![hl("from upstream")]);
        assert_eq!(desc_with_tag[1].kind, ConflictSideKind::Previous);
        assert_eq!(desc_with_tag[1].lines, alloc::vec![hl("from rebased")]);
    }

    /// Verifies outcome classification for kept upstream, kept previous, manual merge, and
    /// modify/delete empty resolutions.
    #[test]
    fn classifies_conflict_outcomes_including_modify_delete() {
        let sections = alloc::vec![
            ConflictSection {
                kind: ConflictSideKind::Upstream,
                label: String::from("up"),
                lines: alloc::vec![hl("alpha"), hl("beta")],
            },
            ConflictSection {
                kind: ConflictSideKind::Previous,
                label: String::from("prev"),
                lines: alloc::vec![hl("gamma")],
            },
        ];

        assert_eq!(
            classify_conflict_outcome(
                &sections,
                &[resolved_line(1, 1, "alpha"), resolved_line(2, 2, "beta")],
            ),
            ConflictOutcome::KeptUpstream
        );
        assert_eq!(
            classify_conflict_outcome(&sections, &[resolved_line(5, 1, "gamma")]),
            ConflictOutcome::KeptPrevious
        );
        assert_eq!(
            classify_conflict_outcome(&sections, &[resolved_line(7, 1, "merged")]),
            ConflictOutcome::ManualMerge
        );
        assert_eq!(
            classify_conflict_outcome(&sections, &[]),
            ConflictOutcome::ManualMerge
        );

        let modify_delete = alloc::vec![
            ConflictSection {
                kind: ConflictSideKind::Upstream,
                label: String::from("up (deleted)"),
                lines: Vec::new(),
            },
            ConflictSection {
                kind: ConflictSideKind::Previous,
                label: String::from("prev (modified)"),
                lines: alloc::vec![hl("edited")],
            },
        ];
        assert_eq!(
            classify_conflict_outcome(&modify_delete, &[]),
            ConflictOutcome::KeptUpstream
        );
    }

    /// Verifies `parse_plain_snapshot_conflicts` extracts valid blocks, skips malformed/unclosed
    /// or diff-style blocks, and preserves nested shorter markers inside custom-length blocks.
    #[test]
    fn parses_plain_snapshot_conflicts_and_skips_invalid_blocks() {
        let lines = alloc::vec![
            hl("before"),
            // Unclosed opener that should be skipped.
            hl("<<<<<<< conflict 1 of 9"),
            hl("stray line"),
            // Diff-style conflict that should be skipped cleanly.
            hl("<<<<<<< conflict 1 of 2"),
            hl("%%%%%%% diff from base"),
            hl("-old"),
            hl("+new"),
            hl("+++++++ side #2"),
            hl("other"),
            hl(">>>>>>> conflict 1 of 2 ends"),
            // Valid custom-length block containing literal 7-char markers inside.
            hl("<<<<<<<<<<< conflict 2 of 2"),
            hl("+++++++++++ side #1 (new parents)"),
            hl("<<<<<<< conflict 1 of 1"),
            hl(">>>>>>> conflict 1 of 1 ends"),
            hl("----------- base"),
            hl("old"),
            hl("+++++++++++ side #2 (original revision)"),
            hl("mine"),
            hl(">>>>>>>>>>> conflict 2 of 2 ends"),
            hl("after"),
        ];

        let spans = parse_plain_snapshot_conflicts(&lines);
        assert_eq!(spans.len(), 1);
        let span = &spans[0];
        assert_eq!(span.start_idx, 10);
        assert_eq!(span.end_idx, 19);
        assert_eq!(span.block.line_start, 10);
        assert_eq!(span.block.line_end, 19);
        assert_eq!(span.block.conflict_index, 2);
        assert_eq!(span.block.conflict_total, 2);
        assert_eq!(span.block.outcome, ConflictOutcome::Unresolved);
        assert_eq!(span.block.resolved, None);
        assert_eq!(span.block.sections.len(), 3);
        assert_eq!(
            span.block.sections[0].lines,
            alloc::vec![
                hl("<<<<<<< conflict 1 of 1"),
                hl(">>>>>>> conflict 1 of 1 ends"),
            ]
        );
    }

    /// Verifies serde camelCase serialization, roundtrip, and omission of empty `DiffChunk::conflicts`
    /// and `ConflictBlock::resolved`.
    #[test]
    fn conflict_wire_types_serde_roundtrip_and_skip_empty() {
        let unresolved_block = ConflictBlock {
            line_start: 1,
            line_end: 8,
            conflict_index: 1,
            conflict_total: 1,
            outcome: ConflictOutcome::Unresolved,
            sections: alloc::vec![ConflictSection {
                kind: ConflictSideKind::ExtraSide,
                label: String::from("side #3"),
                lines: alloc::vec![hl("x")],
            }],
            resolved: None,
        };
        let unresolved_json = serde_json::to_string(&unresolved_block).unwrap();
        assert!(!unresolved_json.contains(r#""resolved""#));
        assert!(unresolved_json.contains(r#""outcome":"unresolved""#));
        assert!(unresolved_json.contains(r#""kind":"extraSide""#));
        assert_eq!(
            serde_json::from_str::<ConflictBlock>(&unresolved_json).unwrap(),
            unresolved_block
        );

        let chunk_empty = DiffChunk {
            header: String::from("@@ -1,1 +1,1 @@"),
            old_start: 1,
            old_lines: 1,
            new_start: 1,
            new_lines: 1,
            lines: Vec::new(),
            conflicts: Vec::new(),
        };
        let empty_chunk_json = serde_json::to_string(&chunk_empty).unwrap();
        assert!(!empty_chunk_json.contains("conflicts"));
        assert_eq!(
            serde_json::from_str::<DiffChunk>(&empty_chunk_json).unwrap(),
            chunk_empty
        );

        let resolved_block = ConflictBlock {
            outcome: ConflictOutcome::KeptUpstream,
            resolved: Some(alloc::vec![ConflictResolvedLine {
                new_line_number: 4,
                orig_line_idx: 2,
                content: String::from("let x = 1;"),
                syntax_spans: alloc::vec![SyntaxSpan { len: 3, style: 14 }],
            }]),
            ..unresolved_block
        };
        let chunk_with_conflict = DiffChunk {
            conflicts: alloc::vec![resolved_block],
            ..chunk_empty
        };
        let with_json = serde_json::to_string(&chunk_with_conflict).unwrap();
        assert!(with_json.contains(r#""conflicts":["#));
        assert!(with_json.contains(r#""outcome":"keptUpstream""#));
        assert!(with_json.contains(r#""newLineNumber":4"#));
        assert!(with_json.contains(r#""origLineIdx":2"#));
        assert_eq!(
            serde_json::from_str::<DiffChunk>(&with_json).unwrap(),
            chunk_with_conflict
        );
    }
}
