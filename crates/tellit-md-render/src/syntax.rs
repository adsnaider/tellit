//! `syntect`-backed syntax highlighting with a 19-color Base16 Ocean palette and lightweight fallback.
//!
//! Splits fenced code blocks into per-line [`CodeToken`] slices tagged with [`TokenStyle`]. Known
//! grammars run through `syntect` using lazy [`OnceLock`] caches, while unbundled languages (such
//! as `nix`, `toml`, and `mermaid`) fall back to a lightweight tokenizer mapped onto the same
//! palette.

use alloc::string::String;
use alloc::vec::Vec;
use std::sync::OnceLock;

use leptos::prelude::*;
use syntect::highlighting::{
    Color, HighlightIterator, HighlightState, Highlighter, Theme, ThemeSet,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxReference, SyntaxSet};

/// Maximum single-line byte length fed into syntax highlighting regexes.
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 1_024;

/// Base16 Ocean Dark non-default foreground RGB values matching CSS classes `.md-syn-1`..`.md-syn-19`.
const SYNTAX_PALETTE_RGB: [(u8, u8, u8); 19] = [
    (0x2b, 0x30, 0x3b), // 1:  base00
    (0x34, 0x3d, 0x46), // 2:  base01
    (0x4f, 0x5b, 0x66), // 3:  base02
    (0x65, 0x73, 0x7e), // 4:  base03 (comments)
    (0xa7, 0xad, 0xba), // 5:  base04
    (0xdf, 0xe1, 0xe8), // 6:  base06
    (0xef, 0xf1, 0xf5), // 7:  base07
    (0xbf, 0x61, 0x6a), // 8:  base08 (variables / tags)
    (0xd0, 0x87, 0x70), // 9:  base09 (numbers / constants)
    (0xeb, 0xcb, 0x8b), // 10: base0A (classes / types)
    (0xa3, 0xbe, 0x8c), // 11: base0B (strings)
    (0x96, 0xb5, 0xb4), // 12: base0C (escapes / support)
    (0x8f, 0xa1, 0xb3), // 13: base0D (functions)
    (0xb4, 0x8e, 0xad), // 14: base0E (keywords)
    (0xab, 0x79, 0x67), // 15: base0F (embedded / deprecated)
    (0x56, 0x56, 0x56), // 16: subtle delimiter/meta accent
    (0x96, 0x7e, 0xfb), // 17: purple accent
    (0xa6, 0xe2, 0x2e), // 18: green diff/inserted accent
    (0xf9, 0x26, 0x72), // 19: red diff/deleted accent
];

/// Validated 1-based index into the 19-color Base16 Ocean syntax palette (`1..=19`).
///
/// # Examples
///
/// ```
/// use tellit_md_render::PaletteColor;
///
/// assert_eq!(PaletteColor::new(0), None);
/// assert_eq!(PaletteColor::new(20), None);
/// assert_eq!(PaletteColor::KEYWORD.index(), 14);
/// assert_eq!(PaletteColor::KEYWORD.css_class(), "md-syn-14");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaletteColor(u8);

impl PaletteColor {
    /// Muted foreground for comments (`--syn-4`).
    pub const COMMENT: Self = Self(4);
    /// Warm accent for numeric literals and constants (`--syn-9`).
    pub const NUMBER: Self = Self(9);
    /// Yellow accent for classes and type names (`--syn-10`).
    pub const TYPE: Self = Self(10);
    /// Green accent for string literals (`--syn-11`).
    pub const STRING: Self = Self(11);
    /// Purple accent for keywords (`--syn-14`).
    pub const KEYWORD: Self = Self(14);

    /// Creates a [`PaletteColor`] from a 1-based index in `1..=19`.
    #[must_use]
    pub const fn new(index: u8) -> Option<Self> {
        if index >= 1 && index <= 19 {
            Some(Self(index))
        } else {
            None
        }
    }

    /// Returns the 1-based palette index (`1..=19`).
    #[must_use]
    pub const fn index(self) -> u8 {
        self.0
    }

    /// Returns the CSS class name (`"md-syn-1"`..`"md-syn-19"`).
    #[must_use]
    pub const fn css_class(self) -> &'static str {
        match self.0 {
            1 => "md-syn-1",
            2 => "md-syn-2",
            3 => "md-syn-3",
            4 => "md-syn-4",
            5 => "md-syn-5",
            6 => "md-syn-6",
            7 => "md-syn-7",
            8 => "md-syn-8",
            9 => "md-syn-9",
            10 => "md-syn-10",
            11 => "md-syn-11",
            12 => "md-syn-12",
            13 => "md-syn-13",
            14 => "md-syn-14",
            15 => "md-syn-15",
            16 => "md-syn-16",
            17 => "md-syn-17",
            18 => "md-syn-18",
            19 => "md-syn-19",
            _ => "",
        }
    }
}

/// Syntax foreground style applied to a [`CodeToken`] span.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenStyle {
    /// Default unstyled foreground text.
    Plain,
    /// Palette-indexed foreground color (`.md-syn-1`..`.md-syn-19`).
    Palette(PaletteColor),
}

/// Single highlighted token slice belonging to one source line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeToken {
    /// Exact substring from the source line.
    pub text: String,
    /// Foreground style class for rendering.
    pub style: TokenStyle,
}

/// Result of tokenizing one line of fenced code with the lightweight fallback scanner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenizedCodeLine {
    /// Highlighted tokens across the line in source order.
    pub tokens: Vec<CodeToken>,
    /// Whether a `/* ... */` block comment remains open after this line.
    pub in_block_comment: bool,
}

struct HighlightEngine {
    syntax_set: SyntaxSet,
    theme: Theme,
}

fn highlight_engine() -> &'static HighlightEngine {
    static ENGINE: OnceLock<HighlightEngine> = OnceLock::new();
    ENGINE.get_or_init(|| {
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let mut theme_set = ThemeSet::load_defaults();
        let theme = theme_set
            .themes
            .remove("base16-ocean.dark")
            .or_else(|| theme_set.themes.into_values().next())
            .expect("syntect default ThemeSet contains at least one theme");
        HighlightEngine { syntax_set, theme }
    })
}

fn shared_highlighter() -> &'static Highlighter<'static> {
    static HIGHLIGHTER: OnceLock<Highlighter<'static>> = OnceLock::new();
    HIGHLIGHTER.get_or_init(|| Highlighter::new(&highlight_engine().theme))
}

/// Maps a `syntect` foreground [`Color`] to [`TokenStyle::Plain`] or a 19-color palette entry.
fn color_to_palette_style(color: Color, default_fg: Option<Color>) -> TokenStyle {
    if default_fg.is_some_and(|def| def.r == color.r && def.g == color.g && def.b == color.b) {
        return TokenStyle::Plain;
    }
    for (idx, &(r, g, b)) in SYNTAX_PALETTE_RGB.iter().enumerate() {
        if color.r == r && color.g == g && color.b == b {
            let index = u8::try_from(idx + 1).unwrap_or(1);
            return PaletteColor::new(index).map_or(TokenStyle::Plain, TokenStyle::Palette);
        }
    }
    let mut best_idx = 0usize;
    let mut best_dist = u32::MAX;
    for (idx, &(r, g, b)) in SYNTAX_PALETTE_RGB.iter().enumerate() {
        let dr = i32::from(color.r) - i32::from(r);
        let dg = i32::from(color.g) - i32::from(g);
        let db = i32::from(color.b) - i32::from(b);
        let dist = u32::try_from(dr * dr + dg * dg + db * db).unwrap_or(u32::MAX);
        if dist < best_dist {
            best_dist = dist;
            best_idx = idx;
        }
    }
    let index = u8::try_from(best_idx + 1).unwrap_or(1);
    PaletteColor::new(index).map_or(TokenStyle::Plain, TokenStyle::Palette)
}

fn normalize_lang_tag(lang: Option<&str>) -> Option<String> {
    let raw = lang?.split_whitespace().next()?;
    let before_comma = raw.split(',').next().unwrap_or(raw);
    let stripped = before_comma.strip_prefix('.').unwrap_or(before_comma);
    if stripped.is_empty() {
        return None;
    }
    Some(stripped.to_ascii_lowercase())
}

fn is_plain_lang(normalized: &str) -> bool {
    matches!(
        normalized,
        "text" | "txt" | "plain" | "plain-text" | "plaintext" | "nohighlight" | "none"
    )
}

fn resolve_syntect_token(normalized: &str) -> &str {
    match normalized {
        "ts" | "tsx" | "typescript" | "mts" | "cts" | "jsx" | "mjs" | "cjs" | "jsonc" | "json5" => {
            "js"
        }
        "python3" => "py",
        "golang" => "go",
        "csharp" => "cs",
        "shell" | "console" | "shellsession" | "sh-session" | "ksh" | "dash" | "ash" => "sh",
        "scss" | "less" => "css",
        "objc" | "objective-c" => "m",
        "objcpp" | "objective-c++" => "mm",
        // Prevent `find_syntax_by_token("h")` from resolving to Objective-C.
        "h" => "c",
        other => other,
    }
}

fn find_syntax(normalized: &str) -> Option<&'static SyntaxReference> {
    let token = resolve_syntect_token(normalized);
    highlight_engine().syntax_set.find_syntax_by_token(token)
}

struct SyntectLineState {
    parse_state: ParseState,
    highlight_state: HighlightState,
    line_buf: String,
}

impl Clone for SyntectLineState {
    fn clone(&self) -> Self {
        Self {
            parse_state: self.parse_state.clone(),
            highlight_state: self.highlight_state.clone(),
            line_buf: String::new(),
        }
    }
}

impl SyntectLineState {
    fn new(syntax: &SyntaxReference) -> Self {
        let highlight_state = HighlightState::new(shared_highlighter(), ScopeStack::new());
        Self {
            parse_state: ParseState::new(syntax),
            highlight_state,
            line_buf: String::new(),
        }
    }

    fn states_equal(&self, other: &Self) -> bool {
        self.parse_state == other.parse_state && self.highlight_state == other.highlight_state
    }

    fn sync_from(&mut self, other: &Self) {
        self.parse_state = other.parse_state.clone();
        self.highlight_state = other.highlight_state.clone();
    }

    fn highlight_line(&mut self, line: &str) -> Vec<CodeToken> {
        if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return alloc::vec![CodeToken {
                text: String::from(line),
                style: TokenStyle::Plain,
            }];
        }
        let engine = highlight_engine();
        let highlighter = shared_highlighter();
        let default_fg = engine.theme.settings.foreground;

        self.line_buf.clear();
        self.line_buf.push_str(line);
        self.line_buf.push('\n');

        let Ok(ops) = self
            .parse_state
            .parse_line(&self.line_buf, &engine.syntax_set)
        else {
            return if line.is_empty() {
                Vec::new()
            } else {
                alloc::vec![CodeToken {
                    text: String::from(line),
                    style: TokenStyle::Plain,
                }]
            };
        };

        let mut tokens = Vec::new();
        for (style, raw_slice) in HighlightIterator::new(
            &mut self.highlight_state,
            &ops[..],
            &self.line_buf,
            highlighter,
        ) {
            let slice = raw_slice.strip_suffix('\n').unwrap_or(raw_slice);
            if slice.is_empty() {
                continue;
            }
            push_token(
                &mut tokens,
                slice,
                color_to_palette_style(style.foreground, default_fg),
            );
        }
        tokens
    }

    fn advance_without_tokens(&mut self, line: &str) {
        if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            return;
        }
        let engine = highlight_engine();
        let highlighter = shared_highlighter();
        self.line_buf.clear();
        self.line_buf.push_str(line);
        self.line_buf.push('\n');
        let Ok(ops) = self
            .parse_state
            .parse_line(&self.line_buf, &engine.syntax_set)
        else {
            return;
        };
        for _ in HighlightIterator::new(
            &mut self.highlight_state,
            &ops[..],
            &self.line_buf,
            highlighter,
        ) {}
    }
}

#[derive(Clone)]
enum HighlighterBackend {
    Syntect(SyntectLineState),
    Fallback {
        lang: Option<String>,
        in_block_comment: bool,
    },
    Plain,
}

/// Stateful per-line syntax highlighter for fenced code blocks.
///
/// Uses `syntect` for bundled grammars (with aliases), keeps untagged and plain-text fences
/// unhighlighted, and uses the lightweight palette-mapped tokenizer for unbundled languages.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{CodeHighlighter, TokenStyle};
///
/// let mut hl = CodeHighlighter::new(Some("rust"));
/// let first = hl.highlight_line("/* start");
/// let second = hl.highlight_line("end */ let x = 1;");
/// assert!(first.iter().any(|t| matches!(t.style, TokenStyle::Palette(_))));
/// assert!(second.iter().any(|t| t.text == "let" && matches!(t.style, TokenStyle::Palette(_))));
/// ```
#[derive(Clone)]
pub struct CodeHighlighter {
    backend: HighlighterBackend,
}

impl CodeHighlighter {
    /// Creates a highlighter for optional fence language tag `lang`.
    #[must_use]
    pub fn new(lang: Option<&str>) -> Self {
        let Some(normalized) = normalize_lang_tag(lang) else {
            return Self {
                backend: HighlighterBackend::Plain,
            };
        };
        if is_plain_lang(&normalized) {
            return Self {
                backend: HighlighterBackend::Plain,
            };
        }
        let plain_scope = highlight_engine().syntax_set.find_syntax_plain_text().scope;
        let backend = match find_syntax(&normalized) {
            Some(syntax) if syntax.scope == plain_scope => HighlighterBackend::Plain,
            Some(syntax) => HighlighterBackend::Syntect(SyntectLineState::new(syntax)),
            None => HighlighterBackend::Fallback {
                lang: Some(normalized),
                in_block_comment: false,
            },
        };
        Self { backend }
    }

    /// Highlights one source line and advances internal multi-line parser state.
    #[must_use]
    pub fn highlight_line(&mut self, line: &str) -> Vec<CodeToken> {
        match &mut self.backend {
            HighlighterBackend::Syntect(state) => state.highlight_line(line),
            HighlighterBackend::Fallback {
                lang,
                in_block_comment,
            } => {
                if line.is_empty() {
                    return Vec::new();
                }
                if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
                    return alloc::vec![CodeToken {
                        text: String::from(line),
                        style: TokenStyle::Plain,
                    }];
                }
                let tokenized = tokenize_code_line(line, lang.as_deref(), *in_block_comment);
                *in_block_comment = tokenized.in_block_comment;
                tokenized.tokens
            }
            HighlighterBackend::Plain => {
                if line.is_empty() {
                    Vec::new()
                } else {
                    alloc::vec![CodeToken {
                        text: String::from(line),
                        style: TokenStyle::Plain,
                    }]
                }
            }
        }
    }

    /// Advances internal parser state for `line` without returning output tokens.
    pub fn advance_without_tokens(&mut self, line: &str) {
        match &mut self.backend {
            HighlighterBackend::Syntect(state) => state.advance_without_tokens(line),
            HighlighterBackend::Fallback {
                lang,
                in_block_comment,
            } => {
                if line.is_empty() || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
                    return;
                }
                *in_block_comment =
                    tokenize_code_line(line, lang.as_deref(), *in_block_comment).in_block_comment;
            }
            HighlighterBackend::Plain => {}
        }
    }

    /// Returns `true` when `self` and `other` hold identical multi-line parser state.
    #[must_use]
    pub fn states_equal(&self, other: &Self) -> bool {
        match (&self.backend, &other.backend) {
            (HighlighterBackend::Syntect(a), HighlighterBackend::Syntect(b)) => a.states_equal(b),
            (
                HighlighterBackend::Fallback {
                    lang: lang_a,
                    in_block_comment: cmt_a,
                },
                HighlighterBackend::Fallback {
                    lang: lang_b,
                    in_block_comment: cmt_b,
                },
            ) => lang_a == lang_b && cmt_a == cmt_b,
            (HighlighterBackend::Plain, HighlighterBackend::Plain) => true,
            _ => false,
        }
    }

    /// Copies multi-line parser state from `other` into `self` when backends match.
    pub fn sync_from(&mut self, other: &Self) {
        match (&mut self.backend, &other.backend) {
            (HighlighterBackend::Syntect(dst), HighlighterBackend::Syntect(src)) => {
                dst.sync_from(src);
            }
            (
                HighlighterBackend::Fallback {
                    lang: lang_dst,
                    in_block_comment: dst,
                },
                HighlighterBackend::Fallback {
                    lang: lang_src,
                    in_block_comment: src,
                },
            ) if lang_dst == lang_src => {
                *dst = *src;
            }
            _ => {}
        }
    }
}

/// Dual-state incremental highlighter for unified code diffs and Mermaid source diffs.
///
/// Tracks independent `old` and `new` states so a deleted line opening a block comment or
/// multi-line string never corrupts added or subsequent context lines.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{DiffCodeHighlighter, PaletteColor, TokenStyle};
///
/// let mut diff_hl = DiffCodeHighlighter::new(Some("rust"));
/// let _del = diff_hl.highlight_delete("/* deleted open comment");
/// let ctx = diff_hl.highlight_context("let x = 1;");
/// assert!(ctx.iter().any(|t| t.text == "let" && t.style != TokenStyle::Palette(PaletteColor::COMMENT)));
/// ```
#[derive(Clone)]
pub struct DiffCodeHighlighter {
    old: CodeHighlighter,
    new: CodeHighlighter,
}

impl DiffCodeHighlighter {
    /// Creates a dual-state highlighter for optional fence language tag `lang`.
    #[must_use]
    pub fn new(lang: Option<&str>) -> Self {
        let base = CodeHighlighter::new(lang);
        Self {
            old: base.clone(),
            new: base,
        }
    }

    /// Highlights a deleted line using only the `old` revision state.
    #[must_use]
    pub fn highlight_delete(&mut self, line: &str) -> Vec<CodeToken> {
        self.old.highlight_line(line)
    }

    /// Highlights an added line using only the `new` revision state.
    #[must_use]
    pub fn highlight_add(&mut self, line: &str) -> Vec<CodeToken> {
        self.new.highlight_line(line)
    }

    /// Highlights a context line, advancing both revision states (once when synchronized).
    #[must_use]
    pub fn highlight_context(&mut self, line: &str) -> Vec<CodeToken> {
        if self.old.states_equal(&self.new) {
            let tokens = self.new.highlight_line(line);
            self.old.sync_from(&self.new);
            tokens
        } else {
            self.old.advance_without_tokens(line);
            self.new.highlight_line(line)
        }
    }
}

/// Highlights multi-line `code` into per-line [`CodeToken`] sequences.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{TokenStyle, highlight_code_block};
///
/// let lines = highlight_code_block("let n = 42;", Some("rust"));
/// assert_eq!(lines.len(), 1);
/// assert!(lines[0].iter().any(|t| t.text == "let" && matches!(t.style, TokenStyle::Palette(_))));
/// assert!(lines[0].iter().any(|t| t.text == "42" && matches!(t.style, TokenStyle::Palette(_))));
/// ```
#[must_use]
pub fn highlight_code_block(code: &str, lang: Option<&str>) -> Vec<Vec<CodeToken>> {
    let mut highlighter = CodeHighlighter::new(lang);
    code.split('\n')
        .map(|line| {
            let stripped = line.strip_suffix('\r').unwrap_or(line);
            highlighter.highlight_line(stripped)
        })
        .collect()
}

/// Tokenizes one code line with the lightweight fallback scanner and reports block-comment state.
///
/// Retained temporarily for `markdown_diff.rs` until it migrates to [`CodeHighlighter`] and
/// [`DiffCodeHighlighter`].
#[must_use]
pub fn tokenize_code_line(
    line: &str,
    lang: Option<&str>,
    mut in_block_comment: bool,
) -> TokenizedCodeLine {
    let bytes = line.as_bytes();
    let mut tokens: Vec<CodeToken> = Vec::new();
    let mut i = 0usize;
    let hash_comments = uses_hash_comments(lang);
    let dash_comments = uses_dash_comments(lang);
    let rust_lang = is_rust_language(lang);

    while i < bytes.len() {
        if in_block_comment {
            let start = i;
            if let Some(end_rel) = line[start..].find("*/") {
                let end = start + end_rel + 2;
                push_token(
                    &mut tokens,
                    &line[start..end],
                    TokenStyle::Palette(PaletteColor::COMMENT),
                );
                in_block_comment = false;
                i = end;
            } else {
                push_token(
                    &mut tokens,
                    &line[start..],
                    TokenStyle::Palette(PaletteColor::COMMENT),
                );
                break;
            }
            continue;
        }

        if line[i..].starts_with("/*") {
            in_block_comment = true;
            let start = i;
            if let Some(end_rel) = line[start + 2..].find("*/") {
                let end = start + 2 + end_rel + 2;
                push_token(
                    &mut tokens,
                    &line[start..end],
                    TokenStyle::Palette(PaletteColor::COMMENT),
                );
                in_block_comment = false;
                i = end;
            } else {
                push_token(
                    &mut tokens,
                    &line[start..],
                    TokenStyle::Palette(PaletteColor::COMMENT),
                );
                break;
            }
            continue;
        }

        if line[i..].starts_with("//")
            || (hash_comments && bytes[i] == b'#')
            || (dash_comments && line[i..].starts_with("--"))
        {
            push_token(
                &mut tokens,
                &line[i..],
                TokenStyle::Palette(PaletteColor::COMMENT),
            );
            break;
        }

        if matches!(bytes[i], b'"' | b'\'' | b'`')
            && !(bytes[i] == b'\'' && rust_lang && is_rust_lifetime(bytes, i))
        {
            let quote = bytes[i];
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            push_token(
                &mut tokens,
                &line[start..i],
                TokenStyle::Palette(PaletteColor::STRING),
            );
            continue;
        }

        if bytes[i].is_ascii_digit()
            && (i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_'))
        {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            push_token(
                &mut tokens,
                &line[start..i],
                TokenStyle::Palette(PaletteColor::NUMBER),
            );
            continue;
        }

        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &line[start..i];
            let style = if is_keyword(ident, lang) {
                TokenStyle::Palette(PaletteColor::KEYWORD)
            } else if ident.bytes().next().is_some_and(|b| b.is_ascii_uppercase())
                && ident.bytes().any(|b| b.is_ascii_lowercase())
            {
                TokenStyle::Palette(PaletteColor::TYPE)
            } else {
                TokenStyle::Plain
            };
            push_token(&mut tokens, ident, style);
            continue;
        }

        let ch_len = line[i..].chars().next().map_or(1, char::len_utf8);
        push_token(&mut tokens, &line[i..i + ch_len], TokenStyle::Plain);
        i += ch_len;
    }

    TokenizedCodeLine {
        tokens,
        in_block_comment,
    }
}

fn push_token(tokens: &mut Vec<CodeToken>, slice: &str, style: TokenStyle) {
    if slice.is_empty() {
        return;
    }
    if let Some(last) = tokens.last_mut()
        && last.style == style
    {
        last.text.push_str(slice);
    } else {
        tokens.push(CodeToken {
            text: String::from(slice),
            style,
        });
    }
}

fn is_rust_language(lang: Option<&str>) -> bool {
    lang.is_some_and(|l| l.eq_ignore_ascii_case("rust") || l.eq_ignore_ascii_case("rs"))
}

fn is_rust_lifetime(bytes: &[u8], quote_idx: usize) -> bool {
    let next = bytes.get(quote_idx + 1).copied();
    let after = bytes.get(quote_idx + 2).copied();
    matches!(next, Some(b) if b.is_ascii_alphabetic() || b == b'_') && after != Some(b'\'')
}

fn uses_hash_comments(lang: Option<&str>) -> bool {
    let Some(l) = lang.map(str::to_ascii_lowercase) else {
        return true;
    };
    matches!(
        l.as_str(),
        "py" | "python"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "nix"
            | "toml"
            | "yaml"
            | "yml"
            | "rb"
            | "ruby"
            | "perl"
            | "r"
            | "dockerfile"
            | "makefile"
            | "conf"
            | "ini"
    )
}

fn uses_dash_comments(lang: Option<&str>) -> bool {
    let Some(l) = lang.map(str::to_ascii_lowercase) else {
        return false;
    };
    matches!(l.as_str(), "sql" | "hs" | "haskell" | "lua")
}

fn is_keyword(ident: &str, lang: Option<&str>) -> bool {
    let common = matches!(
        ident,
        "fn" | "let"
            | "mut"
            | "pub"
            | "const"
            | "static"
            | "struct"
            | "enum"
            | "impl"
            | "trait"
            | "type"
            | "use"
            | "mod"
            | "where"
            | "match"
            | "if"
            | "else"
            | "for"
            | "while"
            | "loop"
            | "in"
            | "break"
            | "continue"
            | "return"
            | "async"
            | "await"
            | "move"
            | "self"
            | "Self"
            | "super"
            | "crate"
            | "true"
            | "false"
            | "null"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
            | "function"
            | "export"
            | "import"
            | "from"
            | "as"
            | "default"
            | "interface"
            | "extends"
            | "class"
            | "new"
            | "try"
            | "catch"
            | "throw"
            | "def"
            | "elif"
            | "with"
            | "yield"
            | "pass"
            | "lambda"
            | "func"
            | "package"
            | "defer"
            | "select"
            | "chan"
            | "go"
            | "var"
            | "inherit"
            | "rec"
    );
    if common {
        return true;
    }
    let Some(l) = lang else {
        return false;
    };
    if l.eq_ignore_ascii_case("sql") {
        matches!(
            ident.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "JOIN"
                | "LEFT"
                | "RIGHT"
                | "INNER"
                | "ON"
                | "GROUP"
                | "BY"
                | "ORDER"
                | "INSERT"
                | "INTO"
                | "VALUES"
                | "UPDATE"
                | "SET"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "AND"
                | "OR"
                | "NOT"
                | "AS"
        )
    } else {
        false
    }
}

/// Renders one highlighted line of code into Leptos `<span>` nodes.
#[must_use]
pub fn render_tokens_view(tokens: Vec<CodeToken>) -> AnyView {
    if tokens.is_empty() {
        return view! { <span>"\u{00a0}"</span> }.into_any();
    }
    tokens
        .into_iter()
        .map(|tok| match tok.style {
            TokenStyle::Plain => view! { <span>{tok.text}</span> }.into_any(),
            TokenStyle::Palette(color) => {
                view! { <span class=color.css_class()>{tok.text}</span> }.into_any()
            }
        })
        .collect_view()
        .into_any()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Joins token text slices from a single line back into a string.
    fn join_line(tokens: &[CodeToken]) -> String {
        tokens.iter().map(|t| t.text.as_str()).collect()
    }

    /// Validates `PaletteColor` bounds (`1..=19`) and CSS class formatting.
    #[test]
    fn palette_color_validates_bounds_and_formats_class() {
        assert_eq!(PaletteColor::new(0), None);
        assert_eq!(PaletteColor::new(20), None);
        for idx in 1..=19u8 {
            let color = PaletteColor::new(idx).unwrap();
            assert_eq!(color.index(), idx);
            assert_eq!(color.css_class(), alloc::format!("md-syn-{idx}"));
        }
    }

    /// Verifies every foreground color in `base16-ocean.dark` maps exactly into `SYNTAX_PALETTE_RGB`.
    #[test]
    fn base16_ocean_dark_foreground_colors_map_exactly_to_palette() {
        let theme = &highlight_engine().theme;
        let default_fg = theme.settings.foreground;
        for item in &theme.scopes {
            if let Some(fg) = item.style.foreground {
                let is_default =
                    default_fg.is_some_and(|def| def.r == fg.r && def.g == fg.g && def.b == fg.b);
                let in_palette = SYNTAX_PALETTE_RGB
                    .iter()
                    .any(|&(r, g, b)| fg.r == r && fg.g == g && fg.b == b);
                assert!(
                    is_default || in_palette,
                    "scope foreground {:?} missing from SYNTAX_PALETTE_RGB",
                    fg
                );
            }
        }
    }

    /// Verifies tag normalization, aliases, plain-text tags, and untagged fences.
    #[test]
    fn resolves_aliases_and_keeps_untagged_and_plain_fences_unstyled() {
        assert_eq!(
            normalize_lang_tag(Some("rust,no_run")).as_deref(),
            Some("rust")
        );
        assert_eq!(
            normalize_lang_tag(Some(".rs edition2021")).as_deref(),
            Some("rs")
        );
        assert_eq!(normalize_lang_tag(Some("   ")), None);
        assert_eq!(normalize_lang_tag(None), None);

        assert_eq!(resolve_syntect_token("ts"), "js");
        assert_eq!(resolve_syntect_token("tsx"), "js");
        assert_eq!(resolve_syntect_token("h"), "c");
        assert_eq!(resolve_syntect_token("python3"), "py");
        assert_eq!(resolve_syntect_token("golang"), "go");
        assert_eq!(resolve_syntect_token("csharp"), "cs");
        assert_eq!(resolve_syntect_token("shell"), "sh");
        assert_eq!(resolve_syntect_token("scss"), "css");

        // Verify `h` resolves to C rather than Objective-C.
        let h_syntax = find_syntax("h").expect("C syntax exists");
        assert_eq!(h_syntax.name, "C");

        for tag in [
            None,
            Some(""),
            Some("text"),
            Some("txt"),
            Some("plain"),
            Some("plain-text"),
            Some("plaintext"),
            Some("nohighlight"),
            Some("none"),
        ] {
            let lines = highlight_code_block("let x = 42; // comment", tag);
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].iter().all(|t| t.style == TokenStyle::Plain),
                "expected Plain tokens for tag={tag:?}, got {:?}",
                lines[0]
            );
        }

        for alias in [
            "ts",
            "tsx",
            "rust,no_run",
            ".rs",
            "python3",
            "golang",
            "csharp",
            "shell",
            "scss",
        ] {
            let code = match alias {
                "python3" => "def foo(): return 1",
                "shell" => "echo \"hi\" # note",
                "scss" => "$color: #fff; /* note */",
                _ => "const x = 42;",
            };
            let lines = highlight_code_block(code, Some(alias));
            assert_eq!(join_line(&lines[0]), code);
            assert!(
                lines[0]
                    .iter()
                    .any(|t| matches!(t.style, TokenStyle::Palette(_))),
                "expected highlighted tokens for alias={alias:?}"
            );
        }
    }

    /// Uses the lightweight palette-mapped fallback for unbundled languages like `nix`, `toml`, and `mermaid`.
    #[test]
    fn highlights_unbundled_languages_via_fallback_palette() {
        let nix = highlight_code_block("let x = \"hi\"; # note\nin x", Some("nix"));
        assert_eq!(join_line(&nix[0]), "let x = \"hi\"; # note");
        assert!(
            nix[0].iter().any(|t| {
                t.text == "let" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD)
            })
        );
        assert!(nix[0].iter().any(|t| {
            t.text == "\"hi\"" && t.style == TokenStyle::Palette(PaletteColor::STRING)
        }));
        assert!(nix[0].iter().any(|t| {
            t.text == "# note" && t.style == TokenStyle::Palette(PaletteColor::COMMENT)
        }));

        let toml = highlight_code_block("port = 8080 # default", Some("toml"));
        assert!(
            toml[0].iter().any(|t| {
                t.text == "8080" && t.style == TokenStyle::Palette(PaletteColor::NUMBER)
            })
        );

        let mermaid = highlight_code_block("flowchart TD\nA[\"Start\"] --> B", Some("mermaid"));
        assert_eq!(join_line(&mermaid[1]), "A[\"Start\"] --> B");
        assert!(mermaid[1].iter().any(|t| {
            t.text == "\"Start\"" && t.style == TokenStyle::Palette(PaletteColor::STRING)
        }));
    }

    /// Tracks multi-line comments and strings accurately without letting deletions poison new code.
    #[test]
    fn tracks_multiline_state_and_isolates_diff_sides() {
        let code = "pub fn demo() -> MyType {\n    /* open\n    close */ let s = \"hi\";\n    let n = 42;\n}";
        let lines = highlight_code_block(code, Some("rust"));
        let rebuilt: Vec<String> = lines.iter().map(|row| join_line(row)).collect();
        assert_eq!(rebuilt.join("\n"), code);
        assert!(
            lines[1]
                .iter()
                .any(|t| t.style == TokenStyle::Palette(PaletteColor::COMMENT))
        );
        assert!(
            lines[2]
                .iter()
                .any(|t| t.text == "let" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD))
        );

        let mut comment_diff = DiffCodeHighlighter::new(Some("rust"));
        let _del = comment_diff.highlight_delete("/* deleted comment");
        let add = comment_diff.highlight_add("let a = 1;");
        let ctx = comment_diff.highlight_context("let b = 2;");
        assert!(
            add.iter()
                .any(|t| t.text == "let" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD)),
            "deleted open comment poisoned added line: {add:?}"
        );
        assert!(
            ctx.iter()
                .any(|t| t.text == "let" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD)),
            "deleted open comment poisoned context line: {ctx:?}"
        );

        let mut string_diff = DiffCodeHighlighter::new(Some("python"));
        let _del = string_diff.highlight_delete("s = \"\"\"unclosed");
        let ctx = string_diff.highlight_context("def ok(): return 1");
        assert!(
            ctx.iter()
                .any(|t| t.text == "def" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD)),
            "deleted open multiline string poisoned context line: {ctx:?}"
        );
    }

    /// Bypasses regex highlighting on lines exceeding `MAX_HIGHLIGHT_LINE_BYTES` losslessly.
    #[test]
    fn skips_highlighting_lines_over_byte_cap() {
        let long_line = alloc::format!("let s = \"{}\";", "a".repeat(MAX_HIGHLIGHT_LINE_BYTES));
        assert!(long_line.len() > MAX_HIGHLIGHT_LINE_BYTES);

        let mut rust_hl = CodeHighlighter::new(Some("rust"));
        let rust_tokens = rust_hl.highlight_line(&long_line);
        assert_eq!(
            rust_tokens,
            alloc::vec![CodeToken {
                text: long_line.clone(),
                style: TokenStyle::Plain,
            }]
        );
        rust_hl.advance_without_tokens(&long_line);

        let mut fallback_hl = CodeHighlighter::new(Some("nix"));
        let fallback_tokens = fallback_hl.highlight_line(&long_line);
        assert_eq!(
            fallback_tokens,
            alloc::vec![CodeToken {
                text: long_line,
                style: TokenStyle::Plain,
            }]
        );
    }

    /// Keeps legacy `tokenize_code_line` single-quoted, lifetime, hash, and SQL behavior working.
    #[test]
    fn fallback_tokenize_code_line_preserves_language_rules() {
        for lang in [Some("python"), Some("js"), Some("sql"), None] {
            let tokenized = tokenize_code_line("x = 'hello'", lang, false);
            assert!(tokenized.tokens.iter().any(|t| {
                t.text == "'hello'" && t.style == TokenStyle::Palette(PaletteColor::STRING)
            }));
        }

        let rust_life = tokenize_code_line("const S: &'static str = \"ok\";", Some("rs"), false);
        assert!(!rust_life.tokens.iter().any(|t| {
            t.text.contains("static") && t.style == TokenStyle::Palette(PaletteColor::STRING)
        }));

        let sql = tokenize_code_line("select id from users -- filter", Some("sql"), false);
        assert!(sql.tokens.iter().any(|t| {
            t.text == "select" && t.style == TokenStyle::Palette(PaletteColor::KEYWORD)
        }));
        assert!(sql.tokens.iter().any(|t| {
            t.text == "-- filter" && t.style == TokenStyle::Palette(PaletteColor::COMMENT)
        }));
    }

    /// Feeds blank lines through `syntect` so newline-terminated contexts close cleanly.
    #[test]
    fn blank_line_advances_syntect_state_and_returns_empty() {
        let mut hl = CodeHighlighter::new(Some("c"));
        let _def = hl.highlight_line("#define FOO \\");
        let blank = hl.highlight_line("");
        let next = hl.highlight_line("int x = 1;");
        assert!(blank.is_empty());
        assert!(
            next.iter()
                .any(|t| t.text == "int" && matches!(t.style, TokenStyle::Palette(_))),
            "expected `int` to exit macro continuation after blank line: {next:?}"
        );

        let mut adv_hl = CodeHighlighter::new(Some("c"));
        adv_hl.advance_without_tokens("#define FOO \\");
        adv_hl.advance_without_tokens("");
        assert!(adv_hl.states_equal(&{
            let mut cmp = CodeHighlighter::new(Some("c"));
            let _ = cmp.highlight_line("#define FOO \\");
            let _ = cmp.highlight_line("");
            cmp
        }));
    }
}
