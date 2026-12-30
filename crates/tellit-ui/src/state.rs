//! Client-side connection, repository status, and `localStorage` persistence helpers.

extern crate alloc;

use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::collections::HashSet;

use tellit_types::{
    AppearanceSettings, CommentSide, DiffFile, FileStatus, HeartbeatEvent, JjCommentThread,
    JjStatusResponse, LineRangeSpec, ThemePreference,
};
use wasm_bindgen::JsCast;

/// Default combined changed-line threshold above which a file card starts auto-collapsed.
pub const LARGE_DIFF_COLLAPSE_THRESHOLD: u32 = 500;

/// Reason a file diff card starts collapsed by default on load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoCollapseReason {
    /// Classified as generated or lockfile output.
    Generated,
    /// File was deleted in the target revision.
    Deleted,
    /// Combined additions and deletions exceed [`LARGE_DIFF_COLLAPSE_THRESHOLD`].
    LargeDiff,
}

impl AutoCollapseReason {
    /// Short badge text rendered on the file card header.
    #[must_use]
    pub const fn badge_label(self) -> &'static str {
        match self {
            Self::Generated => "Generated",
            Self::Deleted => "Deleted",
            Self::LargeDiff => "Large diff",
        }
    }

    /// Human-readable prefix used inside collapsed card summary notes.
    #[must_use]
    pub const fn collapsed_prefix(self) -> &'static str {
        match self {
            Self::Generated => "Generated file collapsed",
            Self::Deleted => "Deleted file collapsed",
            Self::LargeDiff => "Large diff collapsed",
        }
    }
}

/// Classifies whether `file` should start collapsed by default and why.
#[must_use]
pub fn auto_collapse_reason(file: &DiffFile) -> Option<AutoCollapseReason> {
    if file.path == "Commit Message" {
        return None;
    }
    if file.is_generated {
        return Some(AutoCollapseReason::Generated);
    }
    if file.status == FileStatus::Deleted {
        return Some(AutoCollapseReason::Deleted);
    }
    if file.additions.saturating_add(file.deletions) > LARGE_DIFF_COLLAPSE_THRESHOLD {
        return Some(AutoCollapseReason::LargeDiff);
    }
    None
}

/// `localStorage` key controlling whether the left sidebar starts open.
pub const SIDEBAR_OPEN_STORAGE_KEY: &str = "difit.sidebarOpen";
/// `localStorage` key storing the desktop sidebar width in pixels.
pub const SIDEBAR_WIDTH_STORAGE_KEY: &str = "difit.sidebarWidth";
/// `localStorage` key controlling whether the revision graph panel is expanded.
pub const REVISIONS_TREE_STORAGE_KEY: &str = "tellit.revisionsTreeOpen";
/// `localStorage` key persisting unified vs. split diff presentation mode.
pub const DIFF_MODE_STORAGE_KEY: &str = "tellit.diffViewMode";
/// `localStorage` key persisting global diff vs. full-file content scope.
pub const CONTENT_MODE_STORAGE_KEY: &str = "tellit.contentViewMode";
/// `localStorage` key persisting user-configured diff character width (`"full"` or `"60"`..=`"300"`).
pub const DIFF_WIDTH_CHARS_STORAGE_KEY: &str = "tellit.diffWidthChars";
/// `localStorage` key controlling whether resolved comment threads appear inline in diffs.
pub const SHOW_RESOLVED_INLINE_STORAGE_KEY: &str = "tellit.showResolvedInline";
/// `localStorage` key caching client appearance and editor settings.
pub const APPEARANCE_STORAGE_KEY: &str = "tellit.appearanceSettings";
/// Minimum sidebar width in pixels.
pub const SIDEBAR_MIN_WIDTH: u32 = 200;
/// Maximum sidebar width in pixels.
pub const SIDEBAR_MAX_WIDTH: u32 = 600;
/// Default sidebar width in pixels.
pub const SIDEBAR_DEFAULT_WIDTH: u32 = 300;
/// Minimum configurable diff code-column width in characters.
pub const MIN_DIFF_WIDTH_CHARS: u16 = 60;
/// Maximum configurable diff code-column width in characters.
pub const MAX_DIFF_WIDTH_CHARS: u16 = 300;
/// Quick-pick diff character-width presets shown in Settings.
pub const DIFF_WIDTH_PRESETS: &[u16] = &[80, 100, 120, 160];

/// Browser-to-server `/api/heartbeat` SSE connection state.
///
/// # Examples
///
/// ```
/// use tellit_types::HeartbeatEvent;
/// use tellit_ui::ConnectionState;
///
/// let state = ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Ping);
/// assert_eq!(state, ConnectionState::Live);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    /// Initial state while opening `/api/heartbeat`.
    Connecting,
    /// Connected to `/api/heartbeat` and receiving server events.
    Live,
    /// Heartbeat stream closed or encountered a transport error.
    Offline,
}

impl ConnectionState {
    /// Transitions connection state upon receiving a [`HeartbeatEvent`].
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_types::HeartbeatEvent;
    /// use tellit_ui::ConnectionState;
    ///
    /// assert_eq!(
    ///     ConnectionState::Connecting.on_heartbeat(HeartbeatEvent::Connected),
    ///     ConnectionState::Live
    /// );
    /// ```
    #[must_use]
    pub const fn on_heartbeat(self, _event: HeartbeatEvent) -> Self {
        Self::Live
    }

    /// Short human-readable status label for the top bar indicator.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_ui::ConnectionState;
    ///
    /// assert_eq!(ConnectionState::Connecting.label(), "Connecting");
    /// assert_eq!(ConnectionState::Live.label(), "Live");
    /// assert_eq!(ConnectionState::Offline.label(), "Offline");
    /// ```
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "Connecting",
            Self::Live => "Live",
            Self::Offline => "Offline",
        }
    }

    /// CSS class modifier applied to the connection pill in the header.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_ui::ConnectionState;
    ///
    /// assert_eq!(ConnectionState::Live.badge_class(), "badge badge--live");
    /// ```
    #[must_use]
    pub const fn badge_class(self) -> &'static str {
        match self {
            Self::Connecting => "badge badge--connecting",
            Self::Live => "badge badge--live",
            Self::Offline => "badge badge--offline",
        }
    }
}

/// View state for the initial `GET /api/jj/status` probe.
///
/// # Examples
///
/// ```
/// use tellit_types::JjStatusResponse;
/// use tellit_ui::RepoStatusState;
///
/// let state = RepoStatusState::Loaded(JjStatusResponse::not_jj());
/// assert_eq!(state.badge_label(), "non-jj directory");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepoStatusState {
    /// Request to `/api/jj/status` is in flight.
    Loading,
    /// Server returned a [`JjStatusResponse`].
    Loaded(JjStatusResponse),
    /// Request to `/api/jj/status` failed with an error message.
    Error(String),
}

impl RepoStatusState {
    /// Summary label shown in the top bar repository badge.
    ///
    /// # Examples
    ///
    /// ```
    /// use tellit_types::JjStatusResponse;
    /// use tellit_ui::RepoStatusState;
    ///
    /// assert_eq!(RepoStatusState::Loading.badge_label(), "Checking workspace...");
    /// assert_eq!(
    ///     RepoStatusState::Loaded(JjStatusResponse::jj("/repo")).badge_label(),
    ///     "jj workspace"
    /// );
    /// ```
    #[must_use]
    pub fn badge_label(&self) -> &'static str {
        match self {
            Self::Loading => "Checking workspace...",
            Self::Loaded(status) if status.is_jj => "jj workspace",
            Self::Loaded(_) => "non-jj directory",
            Self::Error(_) => "Status unavailable",
        }
    }
}

/// Clamps sidebar width into the supported desktop resize bounds.
#[must_use]
pub const fn clamp_sidebar_width(width: u32) -> u32 {
    if width < SIDEBAR_MIN_WIDTH {
        SIDEBAR_MIN_WIDTH
    } else if width > SIDEBAR_MAX_WIDTH {
        SIDEBAR_MAX_WIDTH
    } else {
        width
    }
}

fn push_sanitized_id(out: &mut String, raw: &str) {
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
}

/// Builds a stable DOM element ID for scrolling to a file diff card.
#[must_use]
pub fn file_element_id(path: &str) -> String {
    let mut out = String::from("file-");
    push_sanitized_id(&mut out, path);
    out
}

/// Builds a stable DOM element ID for scrolling to one line inside a file diff.
#[must_use]
pub fn diff_line_element_id(
    path: &str,
    chunk_index: usize,
    line_index: usize,
    side: CommentSide,
) -> String {
    let side_tag = match side {
        CommentSide::Old => "old",
        CommentSide::New => "new",
    };
    let mut out = String::from("diffline-");
    push_sanitized_id(&mut out, path);
    out.push('-');
    out.push_str(&alloc::format!("{chunk_index}-{line_index}-{side_tag}"));
    out
}

/// Builds a stable DOM element ID for scrolling to one line inside a full-file code view.
#[must_use]
pub fn full_line_element_id(path: &str, line_num: u32) -> String {
    let mut out = String::from("fullline-");
    push_sanitized_id(&mut out, path);
    out.push('-');
    out.push_str(&line_num.to_string());
    out
}

/// Builds a stable DOM element ID for scrolling to a conflict block card inside a diff chunk.
#[must_use]
pub fn conflict_block_element_id(path: &str, chunk_index: usize, conflict_index: usize) -> String {
    let mut out = String::from("conflict-");
    push_sanitized_id(&mut out, path);
    out.push('-');
    out.push_str(&alloc::format!("{chunk_index}-{conflict_index}"));
    out
}

fn local_storage() -> Option<web_sys::Storage> {
    web_sys::window()?.local_storage().ok()?
}

/// Reads a boolean preference from browser `localStorage`, returning `default` if absent.
#[must_use]
pub fn load_storage_bool(key: &str, default: bool) -> bool {
    let Some(storage) = local_storage() else {
        return default;
    };
    match storage.get_item(key).ok().flatten().as_deref() {
        Some("true") => true,
        Some("false") => false,
        _ => default,
    }
}

/// Writes a boolean preference into browser `localStorage`, ignoring storage errors.
pub fn save_storage_bool(key: &str, value: bool) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(key, if value { "true" } else { "false" });
    }
}

/// Reads an unsigned integer preference from browser `localStorage`.
#[must_use]
pub fn load_storage_u32(key: &str, default: u32) -> u32 {
    let Some(storage) = local_storage() else {
        return default;
    };
    storage
        .get_item(key)
        .ok()
        .flatten()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(default)
}

/// Writes an unsigned integer preference into browser `localStorage`.
pub fn save_storage_u32(key: &str, value: u32) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(key, &value.to_string());
    }
}

/// Builds the `localStorage` key storing reviewed file paths for a repository and target commit.
#[must_use]
pub fn viewed_files_storage_key(repo_root: &str, target_commit: &str) -> String {
    alloc::format!("tellit.viewedFiles::{repo_root}::{target_commit}")
}

/// Loads the set of reviewed file paths persisted in `localStorage` for `(repo_root, target_commit)`.
#[must_use]
pub fn load_viewed_files(repo_root: &str, target_commit: &str) -> HashSet<String> {
    if target_commit.is_empty() {
        return HashSet::new();
    }
    let Some(storage) = local_storage() else {
        return HashSet::new();
    };
    let key = viewed_files_storage_key(repo_root, target_commit);
    let Some(raw) = storage.get_item(&key).ok().flatten() else {
        return HashSet::new();
    };
    serde_json::from_str::<Vec<String>>(&raw)
        .unwrap_or_default()
        .into_iter()
        .collect()
}

/// Persists the set of reviewed file paths into `localStorage` for `(repo_root, target_commit)`.
pub fn save_viewed_files(repo_root: &str, target_commit: &str, viewed: &HashSet<String>) {
    if target_commit.is_empty() {
        return;
    }
    let Some(storage) = local_storage() else {
        return;
    };
    let mut paths: Vec<&str> = viewed.iter().map(String::as_str).collect();
    paths.sort_unstable();
    if let Ok(json) = serde_json::to_string(&paths) {
        let key = viewed_files_storage_key(repo_root, target_commit);
        let _ = storage.set_item(&key, &json);
    }
}

/// Diff layout mode rendered by `TextDiffCard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DiffViewMode {
    /// Unified single-column interleaved diff table.
    #[default]
    Unified,
    /// Side-by-side split old/new diff table.
    Split,
}

impl DiffViewMode {
    /// Parses a persisted view mode name, falling back to [`DiffViewMode::Unified`].
    #[must_use]
    pub fn from_storage(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("split") {
            Self::Split
        } else {
            Self::Unified
        }
    }

    /// Stable string persisted into `localStorage`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unified => "unified",
            Self::Split => "split",
        }
    }
}

/// Loads the saved [`DiffViewMode`] from `localStorage`.
#[must_use]
pub fn load_diff_view_mode() -> DiffViewMode {
    local_storage()
        .and_then(|s| s.get_item(DIFF_MODE_STORAGE_KEY).ok().flatten())
        .map_or(DiffViewMode::Unified, |raw| {
            DiffViewMode::from_storage(&raw)
        })
}

/// Saves the selected [`DiffViewMode`] to `localStorage`.
pub fn save_diff_view_mode(mode: DiffViewMode) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(DIFF_MODE_STORAGE_KEY, mode.as_str());
    }
}

/// Global content scope controlling whether file cards show diffs or complete file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ContentViewMode {
    /// Diff hunks (unified/split code diff, diff-annotated Markdown preview, or image comparison).
    #[default]
    Diff,
    /// Full single-revision file contents (clean code view, full Markdown document, or single image).
    Full,
}

impl ContentViewMode {
    /// Parses a persisted content scope name, falling back to [`ContentViewMode::Diff`].
    #[must_use]
    pub fn from_storage(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("full") {
            Self::Full
        } else {
            Self::Diff
        }
    }

    /// Stable lowercase representation persisted into `localStorage` and `data-content-mode`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Diff => "diff",
            Self::Full => "full",
        }
    }
}

/// Loads the saved [`ContentViewMode`] from `localStorage`.
#[must_use]
pub fn load_content_view_mode() -> ContentViewMode {
    local_storage()
        .and_then(|s| s.get_item(CONTENT_MODE_STORAGE_KEY).ok().flatten())
        .map_or(ContentViewMode::Diff, |raw| {
            ContentViewMode::from_storage(&raw)
        })
}

/// Saves the selected [`ContentViewMode`] to `localStorage`.
pub fn save_content_view_mode(mode: ContentViewMode) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(CONTENT_MODE_STORAGE_KEY, mode.as_str());
    }
}

/// Clamps a diff code-column width into `MIN_DIFF_WIDTH_CHARS..=MAX_DIFF_WIDTH_CHARS`.
#[must_use]
pub const fn clamp_diff_width_chars(chars: u16) -> u16 {
    if chars < MIN_DIFF_WIDTH_CHARS {
        MIN_DIFF_WIDTH_CHARS
    } else if chars > MAX_DIFF_WIDTH_CHARS {
        MAX_DIFF_WIDTH_CHARS
    } else {
        chars
    }
}

/// Parses a custom diff-width input string into `Ok(None)` for full width or `Ok(Some(clamped))`.
///
/// # Errors
///
/// Returns `Err(())` when `raw` is non-empty, not `"full"` (case-insensitive), and cannot be
/// parsed as an unsigned integer.
pub fn parse_diff_width_input(raw: &str) -> Result<Option<u16>, ()> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("full") {
        return Ok(None);
    }
    // Parse as u32 first so oversized numbers like "99999" clamp to MAX_DIFF_WIDTH_CHARS.
    let parsed = trimmed.parse::<u32>().map_err(|_| ())?;
    let saturated = u16::try_from(parsed).unwrap_or(u16::MAX);
    Ok(Some(clamp_diff_width_chars(saturated)))
}

/// Parses a persisted `localStorage` diff-width value, falling back to `None` (full width).
#[must_use]
pub fn parse_diff_width_storage(raw: &str) -> Option<u16> {
    parse_diff_width_input(raw).ok().flatten()
}

/// Serializes `width` for `localStorage` (`"full"` or clamped decimal character count).
#[must_use]
pub fn serialize_diff_width_chars(width: Option<u16>) -> String {
    match width {
        Some(n) => clamp_diff_width_chars(n).to_string(),
        None => String::from("full"),
    }
}

/// Formats the `--diff-code-ch` inline CSS declaration for `width`, or `None` in full-width mode.
#[must_use]
pub fn format_diff_width_css_var(width: Option<u16>) -> Option<String> {
    width.map(|n| alloc::format!("--diff-code-ch: {};", clamp_diff_width_chars(n)))
}

/// Loads the saved diff character width from `localStorage` (`None` = full screen width).
#[must_use]
pub fn load_diff_width_chars() -> Option<u16> {
    local_storage()
        .and_then(|s| s.get_item(DIFF_WIDTH_CHARS_STORAGE_KEY).ok().flatten())
        .and_then(|raw| parse_diff_width_storage(&raw))
}

/// Persists `width` to `localStorage`.
pub fn save_diff_width_chars(width: Option<u16>) {
    if let Some(storage) = local_storage() {
        let _ = storage.set_item(
            DIFF_WIDTH_CHARS_STORAGE_KEY,
            &serialize_diff_width_chars(width),
        );
    }
}

/// Builds a stable DOM element ID for scrolling directly to a review comment thread card.
#[must_use]
pub fn thread_element_id(thread_id: &str) -> String {
    let mut out = String::from("comment-thread-");
    push_sanitized_id(&mut out, thread_id);
    out
}

/// Formats the short line label for a thread (`L12`, `L12-L15`, or `file`).
#[must_use]
pub fn format_thread_line_label(range: Option<LineRangeSpec>) -> String {
    match range {
        Some(lr) if lr.start == lr.end => alloc::format!("L{}", lr.start),
        Some(lr) => alloc::format!("L{}-L{}", lr.start, lr.end),
        None => String::from("file"),
    }
}

/// Formats `file:line (old)?` for display in headers and copied agent prompts.
#[must_use]
pub fn format_thread_location(thread: &JjCommentThread) -> String {
    let file = if thread.file_path.is_empty() {
        "<unknown file>"
    } else {
        thread.file_path.as_str()
    };
    let line_label = format_thread_line_label(thread.line_range);
    let side_suffix = if thread.side == CommentSide::Old {
        " (old)"
    } else {
        ""
    };
    alloc::format!("{file}:{line_label}{side_suffix}")
}

/// Parsed segment inside a Markdown comment body separating prose from `suggestion` code fences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodySegment {
    /// Plain prose outside a fenced suggestion block.
    Text(String),
    /// Replacement code lines extracted from a ```` ```suggestion ```` block.
    Suggestion(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FenceMarker {
    ch: u8,
    len: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OpenSuggestion {
    marker: FenceMarker,
    open_start: usize,
    content_start: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FenceState {
    Normal,
    Outer(FenceMarker),
    Suggestion(OpenSuggestion),
}

struct LineSpan<'a> {
    start: usize,
    next_start: usize,
    content: &'a str,
}

fn next_line(input: &str, pos: usize) -> Option<LineSpan<'_>> {
    if pos >= input.len() {
        return None;
    }
    let rest = &input[pos..];
    let (line_end, next_start) = match rest.find('\n') {
        Some(idx) => (pos + idx, pos + idx + 1),
        None => (input.len(), input.len()),
    };
    let content = input[pos..line_end]
        .strip_suffix('\r')
        .unwrap_or(&input[pos..line_end]);
    Some(LineSpan {
        start: pos,
        next_start,
        content,
    })
}

fn count_leading_spaces(bytes: &[u8]) -> usize {
    bytes.iter().take_while(|&&b| b == b' ').count()
}

/// Parses a CommonMark opening code fence (0..=3 leading spaces and 3+ backticks or tildes).
fn parse_opening_fence(line: &str) -> Option<(FenceMarker, &str)> {
    let bytes = line.as_bytes();
    let indent = count_leading_spaces(bytes);
    if indent > 3 {
        return None;
    }
    let after_indent = &bytes[indent..];
    let &ch = after_indent.first()?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let len = after_indent.iter().take_while(|&&b| b == ch).count();
    if len < 3 {
        return None;
    }
    let info = &line[indent + len..];
    // Per CommonMark, backtick fence info strings cannot contain backticks.
    if ch == b'`' && info.contains('`') {
        return None;
    }
    Some((FenceMarker { ch, len }, info))
}

/// Returns `true` when `line` closes `open` per CommonMark fenced code block rules.
fn is_closing_fence(line: &str, open: FenceMarker) -> bool {
    let bytes = line.as_bytes();
    let indent = count_leading_spaces(bytes);
    if indent > 3 {
        return false;
    }
    let after_indent = &bytes[indent..];
    let len = after_indent.iter().take_while(|&&b| b == open.ch).count();
    if len < open.len {
        return false;
    }
    after_indent[len..]
        .iter()
        .all(|&b| matches!(b, b' ' | b'\t'))
}

fn strip_single_trailing_line_break(s: &str) -> &str {
    s.strip_suffix("\r\n")
        .or_else(|| s.strip_suffix('\n'))
        .unwrap_or(s)
}

fn trim_trailing_blank_lines(mut s: &str) -> &str {
    loop {
        let without_nl = strip_single_trailing_line_break(s);
        let line_start = without_nl.rfind('\n').map_or(0, |idx| idx + 1);
        let last_line = &without_nl[line_start..];
        if last_line.bytes().all(|b| matches!(b, b' ' | b'\t')) {
            if line_start == 0 {
                return "";
            }
            s = &without_nl[..line_start];
        } else {
            return without_nl;
        }
    }
}

fn trim_leading_blank_lines(mut s: &str) -> &str {
    loop {
        let (line_end, next_start) = match s.find('\n') {
            Some(idx) => (idx, idx + 1),
            None => (s.len(), s.len()),
        };
        let line = s[..line_end].strip_suffix('\r').unwrap_or(&s[..line_end]);
        if !line.bytes().all(|b| matches!(b, b' ' | b'\t')) {
            return s;
        }
        if next_start == s.len() {
            return "";
        }
        s = &s[next_start..];
    }
}

fn push_text_segment(
    segments: &mut Vec<BodySegment>,
    raw: &str,
    trim_start_blanks: bool,
    trim_end_blanks: bool,
) {
    let mut slice = raw;
    if trim_start_blanks {
        slice = trim_leading_blank_lines(slice);
    }
    if trim_end_blanks {
        slice = trim_trailing_blank_lines(slice);
    }
    if !slice.trim().is_empty() {
        segments.push(BodySegment::Text(String::from(slice)));
    }
}

/// Splits a comment body into alternating prose and fenced `suggestion` segments.
///
/// Follows CommonMark line-boundary fence rules so inline mentions, prefix collisions, and
/// suggestion fences nested inside outer code blocks stay literal text.
#[must_use]
pub fn parse_body_segments(body: &str) -> Vec<BodySegment> {
    let mut segments = Vec::new();
    let mut text_start = 0;
    let mut after_suggestion = false;
    let mut state = FenceState::Normal;
    let mut pos = 0;

    while let Some(line) = next_line(body, pos) {
        pos = line.next_start;

        match state {
            FenceState::Suggestion(open) => {
                if is_closing_fence(line.content, open.marker) {
                    push_text_segment(
                        &mut segments,
                        &body[text_start..open.open_start],
                        after_suggestion,
                        true,
                    );
                    let suggested =
                        strip_single_trailing_line_break(&body[open.content_start..line.start]);
                    segments.push(BodySegment::Suggestion(String::from(suggested)));
                    text_start = line.next_start;
                    after_suggestion = true;
                    state = FenceState::Normal;
                }
            }
            FenceState::Outer(marker) => {
                if is_closing_fence(line.content, marker) {
                    state = FenceState::Normal;
                }
            }
            FenceState::Normal => {
                if let Some((marker, info)) = parse_opening_fence(line.content) {
                    if info.trim_matches([' ', '\t']) == "suggestion" {
                        state = FenceState::Suggestion(OpenSuggestion {
                            marker,
                            open_start: line.start,
                            content_start: line.next_start,
                        });
                    } else {
                        state = FenceState::Outer(marker);
                    }
                }
            }
        }
    }

    if segments.is_empty() {
        return alloc::vec![BodySegment::Text(String::from(body))];
    }

    push_text_segment(&mut segments, &body[text_start..], after_suggestion, false);
    segments
}

fn format_fenced_block(label: &str, content: &str) -> String {
    let mut max_run = 0usize;
    let mut current_run = 0usize;
    for b in content.bytes() {
        if b == b'`' {
            current_run += 1;
            max_run = max_run.max(current_run);
        } else {
            current_run = 0;
        }
    }
    let fence = "`".repeat(max_run.saturating_add(1).max(3));
    alloc::format!("{label}:\n{fence}\n{content}\n{fence}")
}

fn format_comment_body_for_prompt(body: &str, code_snippet: Option<&str>) -> String {
    let segments = parse_body_segments(body);
    if !segments
        .iter()
        .any(|seg| matches!(seg, BodySegment::Suggestion(_)))
    {
        return String::from(body);
    }

    let mut parts = Vec::new();
    for segment in segments {
        match segment {
            BodySegment::Text(text) => {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    parts.push(String::from(trimmed));
                }
            }
            BodySegment::Suggestion(suggested) => {
                if let Some(orig) = code_snippet.filter(|s| !s.is_empty()) {
                    parts.push(format_fenced_block("ORIGINAL", orig));
                }
                parts.push(format_fenced_block("SUGGESTED", &suggested));
            }
        }
    }
    parts.join("\n")
}

/// Formats one review thread (location, root message, suggestion blocks, and replies) for agent copying.
#[must_use]
pub fn format_thread_prompt(thread: &JjCommentThread, code_snippet: Option<&str>) -> String {
    let mut sections = alloc::vec![format_thread_location(thread)];
    for (idx, body) in thread.comments.iter().enumerate() {
        if idx == 0 {
            sections.push(format_comment_body_for_prompt(body, code_snippet));
        } else {
            sections.push(alloc::format!("Reply {idx}"));
            sections.push(format_comment_body_for_prompt(body, code_snippet));
        }
    }
    sections
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Formats all provided comment threads with diff revision header for pasting into an AI agent.
#[must_use]
pub fn format_all_comments_prompt(
    threads: &[JjCommentThread],
    target_commit: &str,
    base_commit: &str,
) -> String {
    if threads.is_empty() {
        return String::new();
    }
    let body = threads
        .iter()
        .map(|t| format_thread_prompt(t, None))
        .collect::<Vec<_>>()
        .join("\n=====\n");

    if !target_commit.is_empty() && !base_commit.is_empty() {
        let short_base: String = base_commit.chars().take(12).collect();
        let short_target: String = target_commit.chars().take(12).collect();
        alloc::format!("diff {short_base}..{short_target}\n\n{body}")
    } else {
        body
    }
}

/// Concrete light or dark theme active after resolving [`ThemePreference::Auto`].
pub use tellit_md_render::MarkdownTheme as ResolvedTheme;

/// Loads cached [`AppearanceSettings`] from `localStorage`, falling back to defaults.
#[must_use]
pub fn load_appearance_settings() -> AppearanceSettings {
    local_storage()
        .and_then(|s| s.get_item(APPEARANCE_STORAGE_KEY).ok().flatten())
        .and_then(|raw| serde_json::from_str::<AppearanceSettings>(&raw).ok())
        .map(AppearanceSettings::normalized)
        .unwrap_or_default()
}

/// Persists `settings` into `localStorage`.
pub fn save_appearance_settings(settings: &AppearanceSettings) {
    if let (Some(storage), Ok(json)) = (local_storage(), serde_json::to_string(settings)) {
        let _ = storage.set_item(APPEARANCE_STORAGE_KEY, &json);
    }
}

/// Resolves `pref` into either [`ResolvedTheme::Dark`] or [`ResolvedTheme::Light`].
#[must_use]
pub fn resolve_theme_preference(pref: ThemePreference) -> ResolvedTheme {
    match pref {
        ThemePreference::Dark => ResolvedTheme::Dark,
        ThemePreference::Light => ResolvedTheme::Light,
        ThemePreference::Auto => {
            let prefers_dark = web_sys::window()
                .and_then(|w| w.match_media("(prefers-color-scheme: dark)").ok().flatten())
                .is_none_or(|mq| mq.matches());
            if prefers_dark {
                ResolvedTheme::Dark
            } else {
                ResolvedTheme::Light
            }
        }
    }
}

/// Applies theme, color vision mode, and font CSS variables onto `document.documentElement`.
pub fn apply_appearance_to_document(settings: &AppearanceSettings) -> ResolvedTheme {
    let resolved = resolve_theme_preference(settings.theme);
    let Some(document) = web_sys::window().and_then(|w| w.document()) else {
        return resolved;
    };
    let Some(root) = document.document_element() else {
        return resolved;
    };
    let _ = root.set_attribute("data-theme", resolved.as_str());
    let _ = root.set_attribute("data-color-vision", settings.color_vision.as_str());

    if let Some(html_el) = root.dyn_ref::<web_sys::HtmlElement>() {
        let style = html_el.style();
        let clamped_size = settings.font_size.clamp(10, 20);
        let _ = style.set_property("--app-font-size", &alloc::format!("{clamped_size}px"));
        if !settings.font_family.trim().is_empty() {
            let _ = style.set_property("--app-font-family", settings.font_family.trim());
        }
    }
    resolved
}

/// Returns `true` when `filename` ends with a Markdown extension (`.md`, `.markdown`).
#[must_use]
pub fn is_markdown_file(filename: &str) -> bool {
    let ext = filename.rsplit('.').next().unwrap_or("");
    filename.contains('.')
        && (ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

/// Returns `true` when `filename` ends with a recognized raster or vector image extension.
#[must_use]
pub fn is_image_file(filename: &str) -> bool {
    if !filename.contains('.') {
        return false;
    }
    let ext = filename.rsplit('.').next().unwrap_or("");
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "gif"
            | "bmp"
            | "svg"
            | "webp"
            | "ico"
            | "tiff"
            | "tif"
            | "avif"
            | "heic"
            | "heif"
    )
}

/// Parses newline-separated auto-viewed glob patterns, ignoring empty lines and `#` comments.
#[must_use]
pub fn parse_auto_viewed_patterns(raw: &str) -> Vec<String> {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Formats auto-viewed glob patterns into newline-delimited editor text.
#[must_use]
pub fn format_auto_viewed_patterns(patterns: &[String]) -> String {
    patterns.join("\n")
}

/// Returns `true` when `file_path` matches at least one glob pattern in `patterns`.
#[must_use]
pub fn matches_auto_viewed_patterns(file_path: &str, patterns: &[String]) -> bool {
    let basename = file_path.rsplit('/').next().unwrap_or(file_path);
    patterns.iter().any(|pattern| {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return false;
        }
        if !trimmed.contains('/') {
            glob_match(trimmed, basename) || glob_match(trimmed, file_path)
        } else {
            glob_match(trimmed, file_path)
        }
    })
}

fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    glob_match_chars(&p, &t)
}

fn glob_match_chars(pattern: &[char], text: &[char]) -> bool {
    match pattern {
        [] => text.is_empty(),
        ['*', '*', '/', rest @ ..] => {
            if glob_match_chars(rest, text) {
                return true;
            }
            for idx in 0..text.len() {
                if text[idx] == '/' && glob_match_chars(rest, &text[idx + 1..]) {
                    return true;
                }
            }
            false
        }
        ['*', '*', rest @ ..] => (0..=text.len()).any(|i| glob_match_chars(rest, &text[i..])),
        ['*', rest @ ..] => {
            for i in 0..=text.len() {
                if glob_match_chars(rest, &text[i..]) {
                    return true;
                }
                if i < text.len() && text[i] == '/' {
                    break;
                }
            }
            false
        }
        ['?', rest @ ..] => {
            !text.is_empty() && text[0] != '/' && glob_match_chars(rest, &text[1..])
        }
        [ch, rest @ ..] => !text.is_empty() && text[0] == *ch && glob_match_chars(rest, &text[1..]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diff_view_mode_parses_and_roundtrips() {
        assert_eq!(DiffViewMode::from_storage("split"), DiffViewMode::Split);
        assert_eq!(DiffViewMode::from_storage("SPLIT"), DiffViewMode::Split);
        assert_eq!(DiffViewMode::from_storage("unified"), DiffViewMode::Unified);
        assert_eq!(DiffViewMode::from_storage("other"), DiffViewMode::Unified);
        assert_eq!(DiffViewMode::Split.as_str(), "split");
    }

    #[test]
    fn formats_thread_and_all_comments_prompts_with_suggestions() {
        let thread = JjCommentThread {
            id: String::from("t1"),
            change_id: String::from("chg1"),
            commit_id: String::from("111122223333"),
            originated_commit_id: None,
            file_path: String::from("src/main.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 10, end: 12 }),
            comments: alloc::vec![
                String::from("Please inline this:\n```suggestion\nlet x = 42;\n```"),
                String::from("Done!"),
            ],
            resolved: false,
        };
        let single = format_thread_prompt(&thread, Some("let x = 1;"));
        assert!(single.contains("src/main.rs:L10-L12\n"));
        assert!(single.contains("ORIGINAL:\n```\nlet x = 1;\n```"));
        assert!(single.contains("SUGGESTED:\n```\nlet x = 42;\n```"));
        assert!(single.contains("Reply 1\nDone!"));

        let all = format_all_comments_prompt(
            core::slice::from_ref(&thread),
            "aaaa1111bbbb2222",
            "cccc3333dddd4444",
        );
        assert!(all.starts_with("diff cccc3333dddd..aaaa1111bbbb\n\n"));
    }

    #[test]
    fn detects_markdown_and_image_file_extensions() {
        assert!(is_markdown_file("README.md"));
        assert!(is_markdown_file("docs/GUIDE.MARKDOWN"));
        assert!(!is_markdown_file("src/main.rs"));

        assert!(is_image_file("assets/logo.PNG"));
        assert!(is_image_file("icon.svg"));
        assert!(!is_image_file("README.md"));
    }

    #[test]
    fn matches_auto_viewed_glob_patterns() {
        let raw = "*.lock\n  src/generated/** \n# ignore comment\n*.stories.tsx\n";
        let patterns = parse_auto_viewed_patterns(raw);
        assert_eq!(
            patterns,
            vec!["*.lock", "src/generated/**", "*.stories.tsx"]
        );

        assert!(matches_auto_viewed_patterns("Cargo.lock", &patterns));
        assert!(matches_auto_viewed_patterns("nested/foo.lock", &patterns));
        assert!(matches_auto_viewed_patterns(
            "src/generated/types/api.rs",
            &patterns
        ));
        assert!(matches_auto_viewed_patterns(
            "ui/Button.stories.tsx",
            &patterns
        ));
        assert!(!matches_auto_viewed_patterns("src/main.rs", &patterns));
    }

    #[test]
    fn auto_collapse_rules_classify_generated_deleted_and_large_files() {
        let base_file =
            |path: &str, status: FileStatus, add: u32, del: u32, is_gen: bool| DiffFile {
                path: String::from(path),
                old_path: None,
                status,
                additions: add,
                deletions: del,
                is_generated: is_gen,
                chunks: Vec::new(),
                chunks_loaded: false,
                conflict_state: None,
            };

        assert_eq!(
            auto_collapse_reason(&base_file(
                "Commit Message",
                FileStatus::Modified,
                900,
                0,
                false
            )),
            None
        );
        assert_eq!(
            auto_collapse_reason(&base_file("Cargo.lock", FileStatus::Deleted, 0, 900, true)),
            Some(AutoCollapseReason::Generated)
        );
        assert_eq!(
            auto_collapse_reason(&base_file("old.rs", FileStatus::Deleted, 0, 12, false)),
            Some(AutoCollapseReason::Deleted)
        );
        assert_eq!(
            auto_collapse_reason(&base_file("big.rs", FileStatus::Modified, 300, 201, false)),
            Some(AutoCollapseReason::LargeDiff)
        );
        assert_eq!(
            auto_collapse_reason(&base_file(
                "exact.rs",
                FileStatus::Modified,
                250,
                250,
                false
            )),
            None
        );
        assert_eq!(
            auto_collapse_reason(&base_file("small.rs", FileStatus::Added, 40, 0, false)),
            None
        );
    }

    #[test]
    fn diff_width_clamping_parsing_serialization_and_css_formatting() {
        assert_eq!(clamp_diff_width_chars(0), MIN_DIFF_WIDTH_CHARS);
        assert_eq!(clamp_diff_width_chars(59), MIN_DIFF_WIDTH_CHARS);
        assert_eq!(clamp_diff_width_chars(60), 60);
        assert_eq!(clamp_diff_width_chars(120), 120);
        assert_eq!(clamp_diff_width_chars(300), 300);
        assert_eq!(clamp_diff_width_chars(500), MAX_DIFF_WIDTH_CHARS);

        assert_eq!(parse_diff_width_input(""), Ok(None));
        assert_eq!(parse_diff_width_input("   "), Ok(None));
        assert_eq!(parse_diff_width_input("full"), Ok(None));
        assert_eq!(parse_diff_width_input(" FULL "), Ok(None));
        assert_eq!(parse_diff_width_input("80"), Ok(Some(80)));
        assert_eq!(parse_diff_width_input(" 40 "), Ok(Some(60)));
        assert_eq!(parse_diff_width_input("999999"), Ok(Some(300)));
        assert_eq!(parse_diff_width_input("-10"), Err(()));
        assert_eq!(parse_diff_width_input("12.5"), Err(()));
        assert_eq!(parse_diff_width_input("abc"), Err(()));

        assert_eq!(parse_diff_width_storage(""), None);
        assert_eq!(parse_diff_width_storage("full"), None);
        assert_eq!(parse_diff_width_storage("not-a-number"), None);
        assert_eq!(parse_diff_width_storage("45"), Some(60));
        assert_eq!(parse_diff_width_storage("100"), Some(100));
        assert_eq!(parse_diff_width_storage("999"), Some(300));

        assert_eq!(serialize_diff_width_chars(None), "full");
        assert_eq!(serialize_diff_width_chars(Some(40)), "60");
        assert_eq!(serialize_diff_width_chars(Some(120)), "120");
        assert_eq!(serialize_diff_width_chars(Some(400)), "300");

        assert_eq!(format_diff_width_css_var(None), None);
        assert_eq!(
            format_diff_width_css_var(Some(40)).as_deref(),
            Some("--diff-code-ch: 60;")
        );
        assert_eq!(
            format_diff_width_css_var(Some(100)).as_deref(),
            Some("--diff-code-ch: 100;")
        );
        assert_eq!(
            format_diff_width_css_var(Some(900)).as_deref(),
            Some("--diff-code-ch: 300;")
        );
    }

    /// Verifies `ContentViewMode` storage round-trips, defaults, and `full_line_element_id` sanitization.
    #[test]
    fn content_view_mode_storage_and_full_line_element_id() {
        assert_eq!(ContentViewMode::default(), ContentViewMode::Diff);
        assert_eq!(ContentViewMode::Diff.as_str(), "diff");
        assert_eq!(ContentViewMode::Full.as_str(), "full");
        assert_eq!(ContentViewMode::from_storage("full"), ContentViewMode::Full);
        assert_eq!(
            ContentViewMode::from_storage("  FULL  "),
            ContentViewMode::Full
        );
        assert_eq!(ContentViewMode::from_storage("diff"), ContentViewMode::Diff);
        assert_eq!(
            ContentViewMode::from_storage("unknown"),
            ContentViewMode::Diff
        );
        assert_eq!(
            full_line_element_id("src/main.rs", 42),
            "fullline-src_main_rs-42"
        );
        assert_eq!(
            full_line_element_id("Commit Message", 1),
            "fullline-Commit_Message-1"
        );
        assert_eq!(
            conflict_block_element_id("src/main.rs", 2, 1),
            "conflict-src_main_rs-2-1"
        );
    }

    /// Keeps inline backtick mentions of `suggestion` as plain text.
    #[test]
    fn parse_body_segments_ignores_inline_suggestion_mentions() {
        let body = "Use ```` ```suggestion ```` to propose a patch.";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![BodySegment::Text(String::from(body))]
        );

        let same_line_fence = "```suggestion```";
        assert_eq!(
            parse_body_segments(same_line_fence),
            alloc::vec![BodySegment::Text(String::from(same_line_fence))]
        );
    }

    /// Keeps suggestion fences nested inside outer backtick or tilde fences as text.
    #[test]
    fn parse_body_segments_ignores_suggestion_inside_outer_fences() {
        let four_backticks = "````markdown\n```suggestion\nlet x = 1;\n```\n````";
        assert_eq!(
            parse_body_segments(four_backticks),
            alloc::vec![BodySegment::Text(String::from(four_backticks))]
        );

        let tildes = "~~~\n```suggestion\nlet x = 1;\n```\n~~~";
        assert_eq!(
            parse_body_segments(tildes),
            alloc::vec![BodySegment::Text(String::from(tildes))]
        );
    }

    /// Ignores prefix collisions like `suggestions`, extra info tokens, and 4-space indents.
    #[test]
    fn parse_body_segments_requires_exact_suggestion_info_string_and_indent() {
        let prefix = "```suggestions\nlet x = 1;\n```";
        assert_eq!(
            parse_body_segments(prefix),
            alloc::vec![BodySegment::Text(String::from(prefix))]
        );

        let extra_token = "```suggestion rust\nlet x = 1;\n```";
        assert_eq!(
            parse_body_segments(extra_token),
            alloc::vec![BodySegment::Text(String::from(extra_token))]
        );

        let indented = "    ```suggestion\nlet x = 1;\n    ```";
        assert_eq!(
            parse_body_segments(indented),
            alloc::vec![BodySegment::Text(String::from(indented))]
        );
    }

    /// Does not let mid-line triple backticks close an open suggestion fence.
    #[test]
    fn parse_body_segments_ignores_midline_backticks_inside_suggestion() {
        let body = "```suggestion\nlet s = \"```\";\n```";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![BodySegment::Suggestion(String::from("let s = \"```\";"))]
        );
    }

    /// Parses empty suggestion blocks and tilde/longer suggestion fences.
    #[test]
    fn parse_body_segments_handles_empty_tilde_and_longer_fences() {
        assert_eq!(
            parse_body_segments("```suggestion\n```"),
            alloc::vec![BodySegment::Suggestion(String::new())]
        );

        assert_eq!(
            parse_body_segments("~~~suggestion\nlet y = 2;\n~~~"),
            alloc::vec![BodySegment::Suggestion(String::from("let y = 2;"))]
        );

        let longer = "````suggestion\n```\ninner\n```\n````";
        assert_eq!(
            parse_body_segments(longer),
            alloc::vec![BodySegment::Suggestion(String::from("```\ninner\n```"))]
        );
    }

    /// Falls back to literal text when a suggestion fence is unclosed.
    #[test]
    fn parse_body_segments_keeps_unclosed_suggestion_as_text() {
        let body = "Before\n```suggestion\nlet x = 1;\n";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![BodySegment::Text(String::from(body))]
        );

        let after_closed = "```suggestion\nlet a = 1;\n```\nMiddle\n```suggestion\nlet b = 2;";
        assert_eq!(
            parse_body_segments(after_closed),
            alloc::vec![
                BodySegment::Suggestion(String::from("let a = 1;")),
                BodySegment::Text(String::from("Middle\n```suggestion\nlet b = 2;")),
            ]
        );
    }

    /// Splits multiple suggestion blocks separated by prose in one comment.
    #[test]
    fn parse_body_segments_handles_multiple_suggestions() {
        let body = "First:\n```suggestion\nlet a = 1;\n```\nSecond:\n```suggestion   \nlet b = 2;\n```  \nDone";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![
                BodySegment::Text(String::from("First:")),
                BodySegment::Suggestion(String::from("let a = 1;")),
                BodySegment::Text(String::from("Second:")),
                BodySegment::Suggestion(String::from("let b = 2;")),
                BodySegment::Text(String::from("Done")),
            ]
        );
    }

    /// Strips CRLF fence boundaries cleanly without leaving stray carriage returns.
    #[test]
    fn parse_body_segments_handles_crlf_line_endings() {
        let body = "Before\r\n```suggestion\r\nlet x = 2;\r\n```\r\nAfter";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![
                BodySegment::Text(String::from("Before")),
                BodySegment::Suggestion(String::from("let x = 2;")),
                BodySegment::Text(String::from("After")),
            ]
        );
    }

    /// Preserves leading indentation on Markdown lines following a suggestion block.
    #[test]
    fn parse_body_segments_preserves_indentation_after_suggestion() {
        let immediate = "```suggestion\nlet x = 1;\n```\n    indented code";
        assert_eq!(
            parse_body_segments(immediate),
            alloc::vec![
                BodySegment::Suggestion(String::from("let x = 1;")),
                BodySegment::Text(String::from("    indented code")),
            ]
        );

        let after_blank_line = "```suggestion\nlet x = 1;\n```\n\n  - nested item";
        assert_eq!(
            parse_body_segments(after_blank_line),
            alloc::vec![
                BodySegment::Suggestion(String::from("let x = 1;")),
                BodySegment::Text(String::from("  - nested item")),
            ]
        );
    }

    /// Leaves non-suggestion mentions untouched in prompt formatting while expanding real blocks.
    #[test]
    fn format_comment_body_for_prompt_respects_parsed_suggestions() {
        let inline = "Mention ```` ```suggestion ```` in prose.";
        assert_eq!(
            format_comment_body_for_prompt(inline, Some("let x = 1;")),
            inline
        );

        let nested = "~~~~\n```suggestion\nlet x = 2;\n```\n~~~~";
        assert_eq!(
            format_comment_body_for_prompt(nested, Some("let x = 1;")),
            nested
        );

        let real = "Apply this:\n```suggestion\nlet x = 2;\n```";
        let thread = JjCommentThread {
            id: String::from("t2"),
            change_id: String::from("chg2"),
            commit_id: String::from("deadbeef"),
            originated_commit_id: None,
            file_path: String::from("src/lib.rs"),
            side: CommentSide::New,
            line_range: Some(LineRangeSpec { start: 3, end: 3 }),
            comments: alloc::vec![String::from(real), String::from(inline)],
            resolved: false,
        };
        let prompt = format_thread_prompt(&thread, Some("let x = 1;"));
        assert!(prompt.contains("ORIGINAL:\n```\nlet x = 1;\n```"));
        assert!(prompt.contains("SUGGESTED:\n```\nlet x = 2;\n```"));
        assert!(prompt.contains(&alloc::format!("Reply 1\n{inline}")));
    }

    /// Resets outer-fence state when closed so a following suggestion block still parses.
    #[test]
    fn parse_body_segments_parses_suggestion_after_closed_outer_fence() {
        let body = "```rust\nlet a = 1;\n```\n\n```suggestion\nlet a = 2;\n```";
        assert_eq!(
            parse_body_segments(body),
            alloc::vec![
                BodySegment::Text(String::from("```rust\nlet a = 1;\n```")),
                BodySegment::Suggestion(String::from("let a = 2;")),
            ]
        );
    }

    /// Trims blank lines symmetrically at suggestion boundaries while keeping indentation.
    #[test]
    fn parse_body_segments_trims_blank_lines_symmetrically() {
        let lf = "Before\n\n```suggestion\nlet x = 2;\n```\n\nAfter";
        assert_eq!(
            parse_body_segments(lf),
            alloc::vec![
                BodySegment::Text(String::from("Before")),
                BodySegment::Suggestion(String::from("let x = 2;")),
                BodySegment::Text(String::from("After")),
            ]
        );

        let crlf = "Before\r\n\r\n```suggestion\r\nlet x = 2;\r\n```\r\n\r\nAfter";
        assert_eq!(
            parse_body_segments(crlf),
            alloc::vec![
                BodySegment::Text(String::from("Before")),
                BodySegment::Suggestion(String::from("let x = 2;")),
                BodySegment::Text(String::from("After")),
            ]
        );

        let ws_blanks = "Before  \n  \t\n```suggestion\nlet x = 2;\n```\n \t \n    indented";
        assert_eq!(
            parse_body_segments(ws_blanks),
            alloc::vec![
                BodySegment::Text(String::from("Before  ")),
                BodySegment::Suggestion(String::from("let x = 2;")),
                BodySegment::Text(String::from("    indented")),
            ]
        );
    }

    /// Rejects non-ASCII whitespace in info strings and invalid closing fence lines.
    #[test]
    fn parse_body_segments_enforces_ascii_info_trim_and_valid_closing_fences() {
        let nbsp_info = "```suggestion\u{00a0}\nlet x = 1;\n```";
        assert_eq!(
            parse_body_segments(nbsp_info),
            alloc::vec![BodySegment::Text(String::from(nbsp_info))]
        );

        let indented_close = "```suggestion\nlet x = 1;\n    ```\n";
        assert_eq!(
            parse_body_segments(indented_close),
            alloc::vec![BodySegment::Text(String::from(indented_close))]
        );

        let trailing_text_close = "```suggestion\nlet x = 1;\n``` trailing\n";
        assert_eq!(
            parse_body_segments(trailing_text_close),
            alloc::vec![BodySegment::Text(String::from(trailing_text_close))]
        );
    }

    /// Sizes prompt fences wider than any backtick run inside original or suggested code.
    #[test]
    fn format_comment_body_for_prompt_escapes_backtick_runs() {
        let body = "Update example:\n````suggestion\n```rust\nlet x = 2;\n```\n````";
        let orig = "```rust\nlet x = 1;\n```";
        assert_eq!(
            format_comment_body_for_prompt(body, Some(orig)),
            "Update example:\nORIGINAL:\n````\n```rust\nlet x = 1;\n```\n````\nSUGGESTED:\n````\n```rust\nlet x = 2;\n```\n````"
        );
    }
}
