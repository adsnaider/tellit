//! YAML frontmatter extraction, per-key line mapping, canonical comparison, and Leptos table components.
//!
//! Call [`extract_frontmatter`] to separate leading `--- ... ---` metadata from Markdown body
//! text along with per-key 1-based [`SourceLineRange`] spans, [`compute_frontmatter_diff`] to
//! compare two revisions key-by-key, and render them with [`FrontmatterSnapshotTable`] or
//! [`FrontmatterDiffTable`].

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use leptos::prelude::*;
use yaml_rust::{Yaml, YamlLoader};

use crate::reactive_class::merge_reactive_class;
use crate::render::{AnnotationSide, LeafDecoration, LeafDecorator, LeafTarget, MarkdownLeafKind};
use crate::{SourceLineAttrs, SourceLineRange};

/// Typed representation of a parsed YAML frontmatter value preserving key ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontmatterValue {
    /// YAML null (`~`, `null`, or empty scalar).
    Null,
    /// Boolean scalar.
    Bool(bool),
    /// 64-bit signed integer scalar.
    Integer(i64),
    /// Arbitrary-precision decimal/real representation.
    Real(String),
    /// Text scalar.
    String(String),
    /// Ordered sequence of nested values.
    Array(Vec<FrontmatterValue>),
    /// Ordered mapping of key-value pairs.
    Object(Vec<(String, FrontmatterValue)>),
}

impl FrontmatterValue {
    fn from_yaml(yaml: &Yaml) -> Self {
        match yaml {
            Yaml::Real(s) => Self::Real(s.clone()),
            Yaml::Integer(i) => Self::Integer(*i),
            Yaml::String(s) => Self::String(s.clone()),
            Yaml::Boolean(b) => Self::Bool(*b),
            Yaml::Array(items) => Self::Array(items.iter().map(Self::from_yaml).collect()),
            Yaml::Hash(map) => {
                let entries = map
                    .iter()
                    .map(|(k, v)| (yaml_key_string(k), Self::from_yaml(v)))
                    .collect();
                Self::Object(entries)
            }
            Yaml::Null | Yaml::BadValue | Yaml::Alias(_) => Self::Null,
        }
    }

    /// Returns a canonical representation independent of object key order.
    ///
    /// Two nested mappings with identical key-value pairs in different source orders produce the
    /// same canonical key.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_md_render::FrontmatterValue;
    ///
    /// let a = FrontmatterValue::Object(vec![
    ///     (String::from("x"), FrontmatterValue::Integer(1)),
    ///     (String::from("y"), FrontmatterValue::Integer(2)),
    /// ]);
    /// let b = FrontmatterValue::Object(vec![
    ///     (String::from("y"), FrontmatterValue::Integer(2)),
    ///     (String::from("x"), FrontmatterValue::Integer(1)),
    /// ]);
    /// assert_eq!(a.canonical_key(), b.canonical_key());
    /// ```
    #[must_use]
    pub fn canonical_key(&self) -> String {
        match self {
            Self::Null => String::from("null"),
            Self::Bool(b) => alloc::format!("bool:{b}"),
            Self::Integer(i) => alloc::format!("int:{i}"),
            Self::Real(r) => alloc::format!("real:{r}"),
            Self::String(s) => alloc::format!("str:{s:?}"),
            Self::Array(items) => {
                let joined: Vec<String> = items.iter().map(Self::canonical_key).collect();
                alloc::format!("[{}]", joined.join(","))
            }
            Self::Object(entries) => {
                let mut pairs: Vec<(String, String)> = entries
                    .iter()
                    .map(|(k, v)| (k.clone(), v.canonical_key()))
                    .collect();
                pairs.sort_by(|a, b| a.0.cmp(&b.0));
                let rendered: Vec<String> = pairs
                    .into_iter()
                    .map(|(k, v)| alloc::format!("{k:?}:{v}"))
                    .collect();
                alloc::format!("{{{}}}", rendered.join(","))
            }
        }
    }

    fn format_compact(&self) -> String {
        match self {
            Self::Null => String::from("null"),
            Self::Bool(b) => b.to_string(),
            Self::Integer(i) => i.to_string(),
            Self::Real(r) => r.clone(),
            Self::String(s) => s.clone(),
            Self::Array(items) => {
                let parts: Vec<String> = items.iter().map(Self::format_compact).collect();
                alloc::format!("[{}]", parts.join(", "))
            }
            Self::Object(entries) => {
                let parts: Vec<String> = entries
                    .iter()
                    .map(|(k, v)| alloc::format!("{k}: {}", v.format_compact()))
                    .collect();
                alloc::format!("{{{}}}", parts.join(", "))
            }
        }
    }
}

fn yaml_key_string(yaml: &Yaml) -> String {
    match yaml {
        Yaml::String(s) => s.clone(),
        Yaml::Integer(i) => i.to_string(),
        Yaml::Real(r) => r.clone(),
        Yaml::Boolean(b) => b.to_string(),
        Yaml::Null => String::from("null"),
        other => FrontmatterValue::from_yaml(other).format_compact(),
    }
}

/// Ordered key-value frontmatter entries parsed from leading YAML metadata.
pub type FrontmatterEntries = Vec<(String, FrontmatterValue)>;

/// Output from separating leading YAML frontmatter from Markdown body text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedFrontmatter {
    /// Parsed frontmatter key-value pairs when valid leading YAML exists.
    pub data: Option<FrontmatterEntries>,
    /// Per-key 1-based source line spans matching keys in `data`.
    pub key_line_ranges: Vec<(String, SourceLineRange)>,
    /// Remaining Markdown body after stripping valid frontmatter.
    pub content: String,
    /// Raw frontmatter lines (including `---` fences) without trailing `\r`/`\n`.
    pub raw_lines: Vec<String>,
}

impl ExtractedFrontmatter {
    /// Looks up the 1-based source line span for top-level frontmatter key `key`, if present.
    #[must_use]
    pub fn line_range_for_key(&self, key: &str) -> Option<SourceLineRange> {
        self.key_line_ranges
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, range)| *range)
    }
}

struct SplitFrontmatter<'a> {
    raw_block: &'a str,
    yaml_body: &'a str,
    rest: &'a str,
}

fn no_frontmatter(text: &str) -> ExtractedFrontmatter {
    ExtractedFrontmatter {
        data: None,
        key_line_ranges: Vec::new(),
        content: String::from(text),
        raw_lines: Vec::new(),
    }
}

/// Attempts to parse a column-0 YAML mapping key from a raw frontmatter line.
///
/// Ignores indented lines, blank lines, comments (`#`), unindented block sequence items (`- `),
/// and flow-collection lines (`{`, `[`, `}`, `]`).
fn parse_column0_yaml_key(line: &str) -> Option<String> {
    let first = line.as_bytes().first().copied()?;
    if matches!(
        first,
        b' ' | b'\t' | b'#' | b'{' | b'[' | b'}' | b']' | b'?'
    ) {
        return None;
    }
    if line == "-" || line.starts_with("- ") || line.starts_with("-\t") {
        return None;
    }
    if first == b'"' {
        return parse_double_quoted_key(line);
    }
    if first == b'\'' {
        return parse_single_quoted_key(line);
    }
    parse_unquoted_key(line)
}

fn has_colon_separator(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches([' ', '\t']);
    let Some(after_colon) = trimmed.strip_prefix(':') else {
        return false;
    };
    after_colon.is_empty() || after_colon.starts_with(' ') || after_colon.starts_with('\t')
}

fn parse_double_quoted_key(line: &str) -> Option<String> {
    let mut chars = line[1..].char_indices();
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            let (_, escaped) = chars.next()?;
            match escaped {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => out.push(other),
            }
        } else if ch == '"' {
            let after_quote = &line[1 + idx + 1..];
            return has_colon_separator(after_quote).then_some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn parse_single_quoted_key(line: &str) -> Option<String> {
    let rest = &line[1..];
    let bytes = rest.as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                out.push('\'');
                i += 2;
                continue;
            }
            let after_quote = &rest[i + 1..];
            return has_colon_separator(after_quote).then_some(out);
        }
        let ch = rest[i..].chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn parse_unquoted_key(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b':' {
            let next = bytes.get(idx + 1).copied();
            if next.is_none() || matches!(next, Some(b' ' | b'\t')) {
                let key = line[..idx].trim_end_matches([' ', '\t']);
                return (!key.is_empty()).then(|| String::from(key));
            }
        }
    }
    None
}

/// Scans `raw_lines[1..len - 1]` for column-0 YAML keys and maps each parsed key in `entries` to
/// its inclusive 1-based [`SourceLineRange`], falling back to `1..=raw_lines.len()` when a key
/// comes from flow-style or otherwise unmatched YAML.
fn scan_frontmatter_key_line_ranges(
    raw_lines: &[String],
    entries: &[(String, FrontmatterValue)],
) -> Vec<(String, SourceLineRange)> {
    let total_lines = u32::try_from(raw_lines.len()).unwrap_or(u32::MAX);
    if total_lines == 0 {
        return Vec::new();
    }
    let fallback = SourceLineRange::new(1, total_lines);

    let mut scanned: BTreeMap<String, SourceLineRange> = BTreeMap::new();
    if raw_lines.len() >= 3 {
        let body_end_idx = raw_lines.len() - 1;
        let mut starts: Vec<(String, usize)> = Vec::new();
        for (idx, line) in raw_lines.iter().enumerate().take(body_end_idx).skip(1) {
            if let Some(key) = parse_column0_yaml_key(line) {
                starts.push((key, idx));
            }
        }

        for (pos, (key, start_idx)) in starts.iter().enumerate() {
            let raw_end_idx = starts
                .get(pos + 1)
                .map_or(body_end_idx - 1, |(_, next_idx)| next_idx - 1);
            let mut end_idx = raw_end_idx;
            while end_idx > *start_idx {
                let line = &raw_lines[end_idx];
                if line.trim().is_empty() || line.starts_with('#') {
                    end_idx -= 1;
                } else {
                    break;
                }
            }
            let start_line = u32::try_from(*start_idx + 1).unwrap_or(u32::MAX);
            let end_line = u32::try_from(end_idx + 1).unwrap_or(u32::MAX);
            scanned.insert(key.clone(), SourceLineRange::new(start_line, end_line));
        }
    }

    entries
        .iter()
        .map(|(key, _)| {
            let range = scanned.get(key).copied().unwrap_or(fallback);
            (key.clone(), range)
        })
        .collect()
}

/// Parses optional leading YAML frontmatter (`--- ... ---`) out of `text`.
///
/// Only accepts a top-level YAML mapping at the very start of `text`. Invalid YAML or non-mapping
/// documents (such as a leading horizontal rule) leave `text` untouched with `data: None`.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{FrontmatterValue, SourceLineRange, extract_frontmatter};
///
/// let extracted = extract_frontmatter("---\ntitle: Guide\n---\n# Body\n");
/// assert_eq!(
///     extracted.data,
///     Some(vec![(String::from("title"), FrontmatterValue::String(String::from("Guide")))])
/// );
/// assert_eq!(extracted.line_range_for_key("title"), Some(SourceLineRange::new(2, 2)));
/// assert_eq!(extracted.content, "# Body\n");
/// assert_eq!(extracted.raw_lines.len(), 3);
/// ```
#[must_use]
pub fn extract_frontmatter(text: &str) -> ExtractedFrontmatter {
    let Some(split) = split_leading_frontmatter(text) else {
        return no_frontmatter(text);
    };

    let raw_lines: Vec<String> = split
        .raw_block
        .trim_end_matches(['\r', '\n'])
        .split('\n')
        .map(|line| String::from(line.strip_suffix('\r').unwrap_or(line)))
        .collect();

    if split.yaml_body.trim().is_empty() {
        return ExtractedFrontmatter {
            data: None,
            key_line_ranges: Vec::new(),
            content: String::from(split.rest),
            raw_lines,
        };
    }

    let Ok(docs) = YamlLoader::load_from_str(split.yaml_body) else {
        return no_frontmatter(text);
    };
    let Some(Yaml::Hash(map)) = docs.first() else {
        return no_frontmatter(text);
    };

    let entries: FrontmatterEntries = map
        .iter()
        .map(|(k, v)| (yaml_key_string(k), FrontmatterValue::from_yaml(v)))
        .collect();
    let key_line_ranges = scan_frontmatter_key_line_ranges(&raw_lines, &entries);

    ExtractedFrontmatter {
        data: Some(entries),
        key_line_ranges,
        content: String::from(split.rest),
        raw_lines,
    }
}

fn split_leading_frontmatter(text: &str) -> Option<SplitFrontmatter<'_>> {
    let after_open = text
        .strip_prefix("---\r\n")
        .or_else(|| text.strip_prefix("---\n"))?;

    // Immediate empty frontmatter (`---\n---`).
    if let Some(rest) = after_open.strip_prefix("---")
        && (rest.is_empty() || rest.starts_with('\n') || rest.starts_with("\r\n"))
    {
        let consumed = consume_line_ending(text, text.len() - rest.len());
        return Some(SplitFrontmatter {
            raw_block: &text[..consumed],
            yaml_body: "",
            rest: &text[consumed..],
        });
    }

    let mut offset = text.len() - after_open.len();
    for raw_line in after_open.split_inclusive('\n') {
        let line_no_nl = raw_line.trim_end_matches(['\r', '\n']);
        if line_no_nl == "---" {
            let yaml_start = text.len() - after_open.len();
            let yaml_end = offset.saturating_sub(1);
            let yaml_end = if yaml_end >= yaml_start && text.as_bytes()[yaml_end] == b'\r' {
                yaml_end
            } else {
                offset
            };
            let block_end = offset + raw_line.len();
            return Some(SplitFrontmatter {
                raw_block: &text[..block_end],
                yaml_body: text.get(yaml_start..yaml_end.max(yaml_start)).unwrap_or(""),
                rest: &text[block_end..],
            });
        }
        offset += raw_line.len();
    }

    None
}

fn consume_line_ending(text: &str, idx: usize) -> usize {
    if text[idx..].starts_with("\r\n") {
        idx + 2
    } else if text[idx..].starts_with('\n') {
        idx + 1
    } else {
        idx
    }
}

/// Diff status of a single YAML frontmatter key across base and target revisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrontmatterDiffStatus {
    /// Key added in target frontmatter.
    Added,
    /// Key removed from base frontmatter.
    Removed,
    /// Key present in both with different canonical values.
    Modified,
    /// Key unchanged between base and target.
    Unchanged,
}

/// Single row comparing one frontmatter key across base and target versions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrontmatterDiffEntry {
    /// Top-level YAML key name.
    pub key: String,
    /// Change status for this key.
    pub status: FrontmatterDiffStatus,
    /// Base revision value when present.
    pub old_value: Option<FrontmatterValue>,
    /// Target revision value when present.
    pub new_value: Option<FrontmatterValue>,
    /// 1-based source line span in the base revision's frontmatter, when present.
    pub old_line_range: Option<SourceLineRange>,
    /// 1-based source line span in the target revision's frontmatter, when present.
    pub new_line_range: Option<SourceLineRange>,
}

/// Computes per-key frontmatter differences and source line spans between `old` and `new`.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{
///     FrontmatterDiffStatus, SourceLineRange, compute_frontmatter_diff, extract_frontmatter,
/// };
///
/// let old = extract_frontmatter("---\ntitle: Old\n---\n");
/// let new = extract_frontmatter("---\ntitle: New\ndraft: false\n---\n");
/// let diff = compute_frontmatter_diff(Some(&old), Some(&new));
/// assert_eq!(diff[0].status, FrontmatterDiffStatus::Modified);
/// assert_eq!(diff[0].old_line_range, Some(SourceLineRange::new(2, 2)));
/// assert_eq!(diff[0].new_line_range, Some(SourceLineRange::new(2, 2)));
/// assert_eq!(diff[1].status, FrontmatterDiffStatus::Added);
/// assert_eq!(diff[1].old_line_range, None);
/// assert_eq!(diff[1].new_line_range, Some(SourceLineRange::new(3, 3)));
/// ```
#[must_use]
pub fn compute_frontmatter_diff(
    old: Option<&ExtractedFrontmatter>,
    new: Option<&ExtractedFrontmatter>,
) -> Vec<FrontmatterDiffEntry> {
    let old_data = old.and_then(|e| e.data.as_deref());
    let new_data = new.and_then(|e| e.data.as_deref());

    match (old_data, new_data) {
        (None, None) => Vec::new(),
        (Some(old_entries), None) => old_entries
            .iter()
            .map(|(k, v)| FrontmatterDiffEntry {
                key: k.clone(),
                status: FrontmatterDiffStatus::Removed,
                old_value: Some(v.clone()),
                new_value: None,
                old_line_range: old.and_then(|e| e.line_range_for_key(k)),
                new_line_range: None,
            })
            .collect(),
        (None, Some(new_entries)) => new_entries
            .iter()
            .map(|(k, v)| FrontmatterDiffEntry {
                key: k.clone(),
                status: FrontmatterDiffStatus::Added,
                old_value: None,
                new_value: Some(v.clone()),
                old_line_range: None,
                new_line_range: new.and_then(|e| e.line_range_for_key(k)),
            })
            .collect(),
        (Some(old_entries), Some(new_entries)) => {
            let mut out = Vec::new();
            for (k, new_val) in new_entries {
                let new_line_range = new.and_then(|e| e.line_range_for_key(k));
                if let Some((_, old_val)) = old_entries.iter().find(|(ok, _)| ok == k) {
                    let status = if old_val.canonical_key() == new_val.canonical_key() {
                        FrontmatterDiffStatus::Unchanged
                    } else {
                        FrontmatterDiffStatus::Modified
                    };
                    out.push(FrontmatterDiffEntry {
                        key: k.clone(),
                        status,
                        old_value: Some(old_val.clone()),
                        new_value: Some(new_val.clone()),
                        old_line_range: old.and_then(|e| e.line_range_for_key(k)),
                        new_line_range,
                    });
                } else {
                    out.push(FrontmatterDiffEntry {
                        key: k.clone(),
                        status: FrontmatterDiffStatus::Added,
                        old_value: None,
                        new_value: Some(new_val.clone()),
                        old_line_range: None,
                        new_line_range,
                    });
                }
            }
            for (k, old_val) in old_entries {
                if !new_entries.iter().any(|(nk, _)| nk == k) {
                    out.push(FrontmatterDiffEntry {
                        key: k.clone(),
                        status: FrontmatterDiffStatus::Removed,
                        old_value: Some(old_val.clone()),
                        new_value: None,
                        old_line_range: old.and_then(|e| e.line_range_for_key(k)),
                        new_line_range: None,
                    });
                }
            }
            out
        }
    }
}

fn render_frontmatter_value(value: Option<&FrontmatterValue>, depth: usize) -> AnyView {
    let Some(val) = value else {
        return view! { <span class="fm-empty">""</span> }.into_any();
    };
    match val {
        FrontmatterValue::Null => view! { <span class="fm-muted">"null"</span> }.into_any(),
        FrontmatterValue::Bool(b) => view! { <span>{b.to_string()}</span> }.into_any(),
        FrontmatterValue::Integer(i) => view! { <span>{i.to_string()}</span> }.into_any(),
        FrontmatterValue::Real(r) => view! { <span>{r.clone()}</span> }.into_any(),
        FrontmatterValue::String(s) if s.is_empty() => {
            view! { <span class="fm-muted">r#""""#</span> }.into_any()
        }
        FrontmatterValue::String(s) => view! { <span>{s.clone()}</span> }.into_any(),
        FrontmatterValue::Array(_) => {
            view! { <code class="fm-inline-code">{val.format_compact()}</code> }.into_any()
        }
        FrontmatterValue::Object(entries) if depth == 0 => view! {
            <table class="fm-nested-table">
                <tbody>
                    {entries.iter().map(|(k, v)| {
                        let key = k.clone();
                        let rendered_val = render_frontmatter_value(Some(v), depth + 1);
                        view! {
                            <tr>
                                <td class="fm-nested-key">{key}</td>
                                <td class="fm-nested-val">{rendered_val}</td>
                            </tr>
                        }
                    }).collect_view()}
                </tbody>
            </table>
        }
        .into_any(),
        FrontmatterValue::Object(_) => {
            view! { <code class="fm-inline-code">{val.format_compact()}</code> }.into_any()
        }
    }
}

/// Renders a Before/After diff table for YAML frontmatter entries.
///
/// When `decorator` is provided, Before cells are decorated as [`AnnotationSide::Old`] with
/// [`FrontmatterDiffEntry::old_line_range`], After cells as [`AnnotationSide::New`] with
/// [`FrontmatterDiffEntry::new_line_range`], and any returned `below` content renders in a
/// sibling `<tr class="md-inline-comment-row"><td colspan="3">` row.
#[component]
pub fn FrontmatterDiffTable(
    entries: Vec<FrontmatterDiffEntry>,
    #[prop(optional)] label: Option<String>,
    #[prop(default = None)] line_end: Option<u32>,
    #[prop(default = None)] decorator: Option<LeafDecorator>,
) -> impl IntoView {
    if entries.is_empty() {
        return ().into_any();
    }
    let start_attr = line_end.map(|_| "1");
    let end_attr = line_end.map(|n| n.to_string());

    view! {
        <div class="fm-wrap" data-md-line=start_attr data-md-line-end=end_attr>
            {label.map(|lbl| view! { <div class="fm-label">{lbl}</div> })}
            <table class="fm-table">
                <thead>
                    <tr>
                        <th class="fm-col-key">"Key"</th>
                        <th>"Before"</th>
                        <th>"After"</th>
                    </tr>
                </thead>
                <tbody>
                    {entries.into_iter().map(|entry| {
                        let before_base_cls = match entry.status {
                            FrontmatterDiffStatus::Removed | FrontmatterDiffStatus::Modified => {
                                "fm-cell fm-cell--del"
                            }
                            _ => "fm-cell",
                        };
                        let after_base_cls = match entry.status {
                            FrontmatterDiffStatus::Added | FrontmatterDiffStatus::Modified => {
                                "fm-cell fm-cell--add"
                            }
                            _ => "fm-cell",
                        };
                        let before_val = if entry.status == FrontmatterDiffStatus::Added {
                            None
                        } else {
                            entry.old_value.as_ref()
                        };
                        let after_val = if entry.status == FrontmatterDiffStatus::Removed {
                            None
                        } else {
                            entry.new_value.as_ref()
                        };
                        let rendered_before = render_frontmatter_value(before_val, 0);
                        let rendered_after = render_frontmatter_value(after_val, 0);
                        let row_attrs = SourceLineAttrs::from_range(
                            entry.new_line_range.or(entry.old_line_range),
                        );

                        let Some(dec) = decorator.as_ref() else {
                            return view! {
                                <tr data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                                    <td class="fm-key">{entry.key}</td>
                                    <td class=before_base_cls>{rendered_before}</td>
                                    <td class=after_base_cls>{rendered_after}</td>
                                </tr>
                            }
                            .into_any();
                        };

                        let before_dec = (entry.status != FrontmatterDiffStatus::Added)
                            .then(|| {
                                dec(LeafTarget {
                                    kind: MarkdownLeafKind::FrontmatterRow,
                                    side: AnnotationSide::Old,
                                    range: entry.old_line_range,
                                    old_range: None,
                                })
                            })
                            .flatten();
                        let after_dec = (entry.status != FrontmatterDiffStatus::Removed)
                            .then(|| {
                                dec(LeafTarget {
                                    kind: MarkdownLeafKind::FrontmatterRow,
                                    side: AnnotationSide::New,
                                    range: entry.new_line_range,
                                    old_range: None,
                                })
                            })
                            .flatten();

                        let (before_action, before_below, before_extra) = match before_dec {
                            Some(LeafDecoration {
                                action,
                                below,
                                extra_class,
                            }) => (action, below, extra_class),
                            None => (None, None, None),
                        };
                        let (after_action, after_below, after_extra) = match after_dec {
                            Some(LeafDecoration {
                                action,
                                below,
                                extra_class,
                            }) => (action, below, extra_class),
                            None => (None, None, None),
                        };

                        let before_wrap_base = match entry.status {
                            FrontmatterDiffStatus::Removed | FrontmatterDiffStatus::Modified => {
                                "fm-cell fm-cell--del md-leaf-wrap"
                            }
                            FrontmatterDiffStatus::Added => "fm-cell",
                            FrontmatterDiffStatus::Unchanged => "fm-cell md-leaf-wrap",
                        };
                        let after_wrap_base = match entry.status {
                            FrontmatterDiffStatus::Added | FrontmatterDiffStatus::Modified => {
                                "fm-cell fm-cell--add md-leaf-wrap"
                            }
                            FrontmatterDiffStatus::Removed => "fm-cell",
                            FrontmatterDiffStatus::Unchanged => "fm-cell md-leaf-wrap",
                        };
                        let before_cls = merge_reactive_class(before_wrap_base, before_extra);
                        let after_cls = merge_reactive_class(after_wrap_base, after_extra);

                        let has_below = before_below.is_some() || after_below.is_some();
                        let below_row = has_below.then_some(move || {
                            let old_view = before_below.as_ref().and_then(|f| f());
                            let new_view = after_below.as_ref().and_then(|f| f());
                            if old_view.is_none() && new_view.is_none() {
                                return None;
                            }
                            Some(view! {
                                <tr class="md-inline-comment-row">
                                    <td colspan=3>
                                        {old_view}
                                        {new_view}
                                    </td>
                                </tr>
                            })
                        });

                        view! {
                            <>
                                <tr data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                                    <td class="fm-key">{entry.key}</td>
                                    <td class=before_cls>
                                        {rendered_before}
                                        {before_action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                                    </td>
                                    <td class=after_cls>
                                        {rendered_after}
                                        {after_action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                                    </td>
                                </tr>
                                {below_row}
                            </>
                        }
                        .into_any()
                    }).collect_view()}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

/// Renders a single-revision snapshot table for YAML frontmatter entries.
///
/// Pass `key_line_ranges`, `side`, and `decorator` to attach per-key annotations and sibling
/// `<tr class="md-inline-comment-row"><td colspan="2">` slots.
#[component]
pub fn FrontmatterSnapshotTable(
    entries: Vec<(String, FrontmatterValue)>,
    #[prop(optional)] label: Option<String>,
    #[prop(default = None)] line_end: Option<u32>,
    #[prop(default = None)] key_line_ranges: Option<Vec<(String, SourceLineRange)>>,
    #[prop(default = AnnotationSide::New)] side: AnnotationSide,
    #[prop(default = None)] decorator: Option<LeafDecorator>,
) -> impl IntoView {
    if entries.is_empty() {
        return ().into_any();
    }
    let start_attr = line_end.map(|_| "1");
    let end_attr = line_end.map(|n| n.to_string());
    let fallback_range = line_end.map(|end| SourceLineRange::new(1, end));

    view! {
        <div class="fm-wrap" data-md-line=start_attr data-md-line-end=end_attr>
            {label.map(|lbl| view! { <div class="fm-label">{lbl}</div> })}
            <table class="fm-table">
                <thead>
                    <tr>
                        <th class="fm-col-key">"Key"</th>
                        <th>"Value"</th>
                    </tr>
                </thead>
                <tbody>
                    {entries.into_iter().map(|(key, val)| {
                        let row_range = key_line_ranges
                            .as_ref()
                            .and_then(|ranges| {
                                ranges.iter().find(|(k, _)| k == &key).map(|(_, r)| *r)
                            })
                            .or(fallback_range);
                        let row_attrs = SourceLineAttrs::from_range(row_range);
                        let rendered = render_frontmatter_value(Some(&val), 0);

                        let decoration = decorator.as_ref().and_then(|dec| {
                            dec(LeafTarget {
                                kind: MarkdownLeafKind::FrontmatterRow,
                                side,
                                range: row_range,
                                old_range: None,
                            })
                        });

                        let Some(LeafDecoration {
                            action,
                            below,
                            extra_class,
                        }) = decoration
                        else {
                            return view! {
                                <tr data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                                    <td class="fm-key">{key}</td>
                                    <td class="fm-cell">{rendered}</td>
                                </tr>
                            }
                            .into_any();
                        };

                        let row_cls = merge_reactive_class("md-leaf-wrap", extra_class);
                        view! {
                            <>
                                <tr class=row_cls data-md-line=row_attrs.start data-md-line-end=row_attrs.end>
                                    <td class="fm-key">
                                        {action.map(|a| view! { <span class="md-leaf-action">{a}</span> })}
                                        {key}
                                    </td>
                                    <td class="fm-cell">{rendered}</td>
                                </tr>
                                {below.map(|render_below| {
                                    move || {
                                        render_below().map(|content| {
                                            view! {
                                                <tr class="md-inline-comment-row">
                                                    <td colspan=2>{content}</td>
                                                </tr>
                                            }
                                        })
                                    }
                                })}
                            </>
                        }
                        .into_any()
                    }).collect_view()}
                </tbody>
            </table>
        </div>
    }
    .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies frontmatter extraction, canonical key-order-independent diffing, and rejection of horizontal rules.
    #[test]
    fn extracts_and_diffs_yaml_frontmatter_and_rejects_body_rules() {
        let base_md = "---\ntitle: Old Title\ntags:\n  - a\n  - b\nmeta:\n  x: 1\n  y: 2\nlegacy: true\n---\n# Hello\n";
        let target_md = "---\ntitle: New Title\ntags:\n  - a\n  - b\nmeta:\n  y: 2\n  x: 1\nauthor: alice\n---\n# Hello\n";

        let old_ext = extract_frontmatter(base_md);
        let new_ext = extract_frontmatter(target_md);
        assert_eq!(old_ext.content, "# Hello\n");
        assert_eq!(new_ext.content, "# Hello\n");
        assert_eq!(old_ext.raw_lines.first().map(String::as_str), Some("---"));
        assert_eq!(old_ext.raw_lines.last().map(String::as_str), Some("---"));

        let diff = compute_frontmatter_diff(Some(&old_ext), Some(&new_ext));
        let status_of = |key: &str| diff.iter().find(|e| e.key == key).map(|e| e.status);
        assert_eq!(status_of("title"), Some(FrontmatterDiffStatus::Modified));
        assert_eq!(status_of("tags"), Some(FrontmatterDiffStatus::Unchanged));
        assert_eq!(status_of("meta"), Some(FrontmatterDiffStatus::Unchanged));
        assert_eq!(status_of("author"), Some(FrontmatterDiffStatus::Added));
        assert_eq!(status_of("legacy"), Some(FrontmatterDiffStatus::Removed));

        let plain = "# Heading\n\n---\nNot frontmatter\n";
        assert!(extract_frontmatter(plain).data.is_none());

        let hr_wrapped = "---\n\n# Heading\n\nBody text\n\n---\nTrailing\n";
        let hr_ext = extract_frontmatter(hr_wrapped);
        assert!(hr_ext.data.is_none());
        assert_eq!(hr_ext.content, hr_wrapped);
        assert!(hr_ext.raw_lines.is_empty());

        let comment_wrapped = "---\n# just a comment\n---\n# After\n";
        let comment_ext = extract_frontmatter(comment_wrapped);
        assert!(comment_ext.data.is_none());
        assert_eq!(comment_ext.content, comment_wrapped);
        assert!(comment_ext.raw_lines.is_empty());
    }

    /// Verifies CRLF line endings, empty frontmatter fences, and one-sided diffs.
    #[test]
    fn handles_crlf_empty_fences_and_one_sided_diffs() {
        let empty = extract_frontmatter("---\r\n---\r\n# Body\r\n");
        assert!(empty.data.is_none());
        assert_eq!(empty.content, "# Body\r\n");
        assert_eq!(empty.raw_lines, alloc::vec!["---", "---"]);

        let crlf = extract_frontmatter("---\r\ntitle: CRLF\r\n---\r\nBody\r\n");
        assert_eq!(
            crlf.data,
            Some(alloc::vec![(
                String::from("title"),
                FrontmatterValue::String(String::from("CRLF")),
            )])
        );
        assert_eq!(
            crlf.line_range_for_key("title"),
            Some(SourceLineRange::new(2, 2))
        );
        assert_eq!(crlf.content, "Body\r\n");

        let added = compute_frontmatter_diff(None, Some(&crlf));
        assert_eq!(added.len(), 1);
        assert_eq!(added[0].status, FrontmatterDiffStatus::Added);
        assert_eq!(added[0].old_line_range, None);
        assert_eq!(added[0].new_line_range, Some(SourceLineRange::new(2, 2)));

        let removed = compute_frontmatter_diff(Some(&crlf), None);
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].status, FrontmatterDiffStatus::Removed);
        assert_eq!(removed[0].old_line_range, Some(SourceLineRange::new(2, 2)));
        assert_eq!(removed[0].new_line_range, None);

        assert!(compute_frontmatter_diff(None, None).is_empty());
    }

    /// Verifies per-key line ranges across single-line, multi-line, nested, unindented sequence,
    /// quoted, and flow-style YAML frontmatter.
    #[test]
    fn maps_frontmatter_key_line_ranges_for_single_multiline_nested_quoted_and_flow_yaml() {
        let doc = concat!(
            "---\n",
            "title: Guide\n",
            "tags:\n",
            "- rust\n",
            "- wasm\n",
            "\n",
            "# section comment\n",
            "description: |\n",
            "  Line one\n",
            "  # indented hash inside scalar\n",
            "  Line two\n",
            "meta:\n",
            "  nested: true\n",
            "  count: 3\n",
            "\"my: quoted\": value\n",
            "'it''s key': 42\n",
            "---\n",
            "# Body\n",
        );
        let ext = extract_frontmatter(doc);
        assert_eq!(
            ext.line_range_for_key("title"),
            Some(SourceLineRange::new(2, 2))
        );
        // Unindented `- ` sequence items belong to `tags`, while trailing blank + `# comment` trim.
        assert_eq!(
            ext.line_range_for_key("tags"),
            Some(SourceLineRange::new(3, 5))
        );
        // Multi-line block scalar preserves indented `#` line inside its range.
        assert_eq!(
            ext.line_range_for_key("description"),
            Some(SourceLineRange::new(8, 11))
        );
        assert_eq!(
            ext.line_range_for_key("meta"),
            Some(SourceLineRange::new(12, 14))
        );
        assert_eq!(
            ext.line_range_for_key("my: quoted"),
            Some(SourceLineRange::new(15, 15))
        );
        assert_eq!(
            ext.line_range_for_key("it's key"),
            Some(SourceLineRange::new(16, 16))
        );

        // Flow-style top-level mapping falls back to the full frontmatter block `1..=raw_lines.len()`.
        let flow = extract_frontmatter("---\n{ title: Inline, draft: true }\n---\nBody\n");
        assert_eq!(
            flow.line_range_for_key("title"),
            Some(SourceLineRange::new(1, 3))
        );
        assert_eq!(
            flow.line_range_for_key("draft"),
            Some(SourceLineRange::new(1, 3))
        );

        // Diff entries preserve distinct old_line_range and new_line_range across shifted lines.
        let old_fm = extract_frontmatter("---\nlegacy: 1\ntitle: Old\n---\n");
        let new_fm = extract_frontmatter("---\ntitle: New\nadded: 2\n---\n");
        let diff = compute_frontmatter_diff(Some(&old_fm), Some(&new_fm));
        let title = diff.iter().find(|e| e.key == "title").unwrap();
        assert_eq!(title.old_line_range, Some(SourceLineRange::new(3, 3)));
        assert_eq!(title.new_line_range, Some(SourceLineRange::new(2, 2)));
        let added = diff.iter().find(|e| e.key == "added").unwrap();
        assert_eq!(added.old_line_range, None);
        assert_eq!(added.new_line_range, Some(SourceLineRange::new(3, 3)));
        let legacy = diff.iter().find(|e| e.key == "legacy").unwrap();
        assert_eq!(legacy.old_line_range, Some(SourceLineRange::new(2, 2)));
        assert_eq!(legacy.new_line_range, None);
    }

    /// Verifies canonical keys distinguish scalar types such as `"null"` vs YAML `null`.
    #[test]
    fn canonical_key_distinguishes_string_null_from_yaml_null() {
        assert_ne!(
            FrontmatterValue::Null.canonical_key(),
            FrontmatterValue::String(String::from("null")).canonical_key()
        );
    }
}
