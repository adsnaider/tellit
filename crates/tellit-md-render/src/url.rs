//! URL validation, local asset path normalization, and image cache-busting.
//!
//! Markdown links and images pass through [`resolve_url`] before rendering so unsafe URI schemes
//! (`javascript:`, `vbscript:`, `data:`), protocol-relative URLs (`//`), and directory traversals
//! (`..` climbing above the base directory) never reach the DOM.

use alloc::string::String;
use alloc::vec::Vec;

/// Target element category controlling whether resolved local URLs receive a cache-busting query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlKind {
    /// Hyperlink rendered as `<a href=...>`.
    Link,
    /// Embedded image rendered as `<img src=...>`.
    Image,
}

/// Validates hyperlink and image URLs against unsafe URI schemes and protocol-relative bypasses.
///
/// Allows `http://`, `https://`, `mailto:`, `#fragment` references, single-leading-`/` paths, and
/// scheme-less relative paths. Rejects empty strings, control characters, protocol-relative URLs
/// (`//` or `/\`), and disallowed schemes such as `javascript:`, `vbscript:`, or `data:`.
///
/// # Examples
///
/// ```
/// use tellit_md_render::is_safe_url;
///
/// assert!(is_safe_url("https://example.com/guide"));
/// assert!(is_safe_url("./images/diagram.png"));
/// assert!(!is_safe_url("javascript:alert(1)"));
/// assert!(!is_safe_url("//evil.example/script.js"));
/// ```
#[must_use]
pub fn is_safe_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return false;
    }
    if trimmed.starts_with("//") || trimmed.starts_with("/\\") {
        return false;
    }
    if is_allowed_external_scheme(trimmed) || trimmed.starts_with('#') {
        return true;
    }
    if trimmed.contains('\\') {
        return false;
    }
    if trimmed.starts_with('/') || trimmed.starts_with("./") || trimmed.starts_with("../") {
        return true;
    }
    // Relative paths (`docs/guide.md`) have no scheme `:` before any `/`, `?`, or `#`.
    let before_sep = trimmed.split(['/', '?', '#']).next().unwrap_or(trimmed);
    !before_sep.contains(':')
}

/// Validates and optionally rewrites a Markdown link or image URL.
///
/// External URLs (`http://`, `https://`, `mailto:`) and `#fragment` anchors pass through
/// unchanged. Unsafe schemes (`javascript:`, `vbscript:`, `data:`), control characters, and
/// protocol-relative URLs (`//`) return `None`.
///
/// When `asset_base_url` is `Some(base)`, relative paths and single-leading-`/` paths are
/// percent-decoded, normalized segment by segment, rejected if `..` climbs above the base
/// directory, re-encoded once, and prefixed with `base`. For [`UrlKind::Image`], a non-empty
/// `asset_cache_bust` token is appended as `v=<token>` while preserving any existing query string
/// and `#fragment`.
///
/// # Examples
///
/// ```
/// use tellit_md_render::{UrlKind, resolve_url};
///
/// assert_eq!(
///     resolve_url("images/pic.png?w=200#hero", UrlKind::Image, Some("/api/assets/"), Some("3")),
///     Some(String::from("/api/assets/images/pic.png?w=200&v=3#hero"))
/// );
/// assert_eq!(
///     resolve_url("/assets/shot.png", UrlKind::Image, Some("/api/assets/"), None),
///     Some(String::from("/api/assets/assets/shot.png"))
/// );
/// assert_eq!(
///     resolve_url("../secret.png", UrlKind::Image, Some("/api/assets/"), None),
///     None
/// );
/// ```
#[must_use]
pub fn resolve_url(
    raw: &str,
    kind: UrlKind,
    asset_base_url: Option<&str>,
    asset_cache_bust: Option<&str>,
) -> Option<String> {
    let trimmed = raw.trim();
    if !is_safe_url(trimmed) {
        return None;
    }

    if is_allowed_external_scheme(trimmed) || trimmed.starts_with('#') {
        return Some(String::from(trimmed));
    }

    let Some(base) = asset_base_url else {
        return Some(String::from(trimmed));
    };

    let (before_frag, fragment) = match trimmed.find('#') {
        Some(idx) => (&trimmed[..idx], Some(&trimmed[idx..])),
        None => (trimmed, None),
    };
    let (raw_path, query) = match before_frag.find('?') {
        Some(idx) => (&before_frag[..idx], Some(&before_frag[idx + 1..])),
        None => (before_frag, None),
    };

    let normalized_path = normalize_local_asset_path(raw_path)?;

    let base_trimmed = base.trim_end_matches('/');
    let mut out = String::with_capacity(base_trimmed.len() + 1 + normalized_path.len() + 16);
    out.push_str(base_trimmed);
    out.push('/');
    out.push_str(&normalized_path);

    let cache_bust = match kind {
        UrlKind::Image => asset_cache_bust.filter(|v| !v.is_empty()),
        UrlKind::Link => None,
    };

    match (query, cache_bust) {
        (Some(q), Some(v)) if !q.is_empty() => {
            out.push('?');
            out.push_str(q);
            out.push_str("&v=");
            encode_uri_component(&mut out, v);
        }
        (Some(q), None) => {
            out.push('?');
            out.push_str(q);
        }
        (_, Some(v)) => {
            out.push_str("?v=");
            encode_uri_component(&mut out, v);
        }
        (None, None) => {}
    }

    if let Some(frag) = fragment {
        out.push_str(frag);
    }

    Some(out)
}

/// Returns `true` when `url` begins with an `http://` or `https://` scheme (case-insensitive).
///
/// # Examples
///
/// ```
/// use tellit_md_render::is_external_http_url;
///
/// assert!(is_external_http_url("https://example.com"));
/// assert!(is_external_http_url("HTTP://localhost:4967"));
/// assert!(!is_external_http_url("mailto:dev@example.com"));
/// assert!(!is_external_http_url("/api/assets/pic.png"));
/// ```
#[must_use]
pub fn is_external_http_url(url: &str) -> bool {
    starts_with_ignore_ascii_case(url, "http://") || starts_with_ignore_ascii_case(url, "https://")
}

fn is_allowed_external_scheme(url: &str) -> bool {
    is_external_http_url(url) || starts_with_ignore_ascii_case(url, "mailto:")
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn normalize_local_asset_path(raw_path: &str) -> Option<String> {
    // Strip a single leading `/` so GitHub-style root-relative links stay scoped under the base.
    let relative = raw_path.strip_prefix('/').unwrap_or(raw_path);
    let decoded = percent_decode_utf8(relative)?;
    if decoded.chars().any(char::is_control) || decoded.contains('\\') {
        return None;
    }

    let mut segments: Vec<&str> = Vec::new();
    for seg in decoded.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            normal => segments.push(normal),
        }
    }

    if segments.is_empty() {
        return None;
    }

    let mut encoded = String::with_capacity(decoded.len() + 8);
    for (idx, seg) in segments.iter().enumerate() {
        if idx > 0 {
            encoded.push('/');
        }
        encode_uri_component(&mut encoded, seg);
    }
    Some(encoded)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_value(bytes[i + 1]), hex_value(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

fn encode_uri_component(out: &mut String, input: &str) {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(b >> 4)]));
            out.push(char::from(HEX[usize::from(b & 0x0F)]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies `is_safe_url` allows safe schemes and relative paths while rejecting XSS vectors.
    #[test]
    fn validates_safe_urls_and_blocks_xss_and_protocol_relative_schemes() {
        assert!(is_safe_url("https://example.com/a?x=1"));
        assert!(is_safe_url("HTTP://localhost:4966"));
        assert!(is_safe_url("mailto:dev@example.com"));
        assert!(is_safe_url("#section-1"));
        assert!(is_safe_url("./images/pic.png"));
        assert!(is_safe_url("/assets/screenshot.png"));
        assert!(is_safe_url("docs/readme.md"));

        assert!(!is_safe_url(""));
        assert!(!is_safe_url("   "));
        assert!(!is_safe_url("javascript:alert(1)"));
        assert!(!is_safe_url("  JaVaScRiPt:alert(1)"));
        assert!(!is_safe_url("data:text/html,<script>alert(1)</script>"));
        assert!(!is_safe_url("vbscript:msgbox(1)"));
        assert!(!is_safe_url("java\nscript:alert(1)"));
        assert!(!is_safe_url("//evil.example/payload.png"));
        assert!(!is_safe_url("///etc/passwd"));
        assert!(!is_safe_url("/\\evil.example/payload.png"));
        assert!(!is_safe_url("sub\\file.png"));
    }

    /// Verifies relative and single-leading-slash paths normalize cleanly under an asset base URL.
    #[test]
    fn resolves_safe_relative_and_leading_slash_paths_under_base() {
        assert_eq!(
            resolve_url("images/pic.png", UrlKind::Image, Some("/api/assets/"), None),
            Some(String::from("/api/assets/images/pic.png"))
        );
        assert_eq!(
            resolve_url(
                "./sub/../images/pic.png",
                UrlKind::Image,
                Some("/api/assets"),
                None
            ),
            Some(String::from("/api/assets/images/pic.png"))
        );
        assert_eq!(
            resolve_url(
                "/assets/readme-screenshot.png",
                UrlKind::Image,
                Some("/api/assets/"),
                None
            ),
            Some(String::from("/api/assets/assets/readme-screenshot.png"))
        );
        // Existing percent-encoding is decoded and re-encoded once rather than double-encoded.
        assert_eq!(
            resolve_url(
                "my dir/my%20pic%20100%25.png",
                UrlKind::Image,
                Some("/api/assets/"),
                None
            ),
            Some(String::from("/api/assets/my%20dir/my%20pic%20100%25.png"))
        );
        // Without a base URL, safe relative paths pass through untouched.
        assert_eq!(
            resolve_url("../README.md", UrlKind::Link, None, None),
            Some(String::from("../README.md"))
        );
    }

    /// Verifies `..` traversal attempts (raw or percent-encoded) and empty normalized paths fail.
    #[test]
    fn rejects_directory_traversal_and_unsafe_encoded_paths() {
        for bad in [
            "../secret.png",
            "a/../../secret.png",
            "%2e%2e/secret.png",
            "a/%2e%2e/%2e%2e/secret.png",
            "..%2fsecret.png",
            "sub/%00evil.png",
            "sub/%5cevil.png",
            "/",
            ".",
            "./",
            "//evil.example/x.png",
            "javascript:alert(1)",
            "vbscript:msgbox(1)",
            "data:image/svg+xml,<svg/>",
        ] {
            assert_eq!(
                resolve_url(bad, UrlKind::Image, Some("/api/assets/"), Some("1")),
                None,
                "expected rejection for `{bad}`"
            );
        }
    }

    /// Verifies image cache-busting preserves existing query and fragment parameters and skips links.
    #[test]
    fn appends_cache_bust_only_to_local_images_preserving_query_and_fragment() {
        assert_eq!(
            resolve_url(
                "diagram.png",
                UrlKind::Image,
                Some("/api/assets/"),
                Some("7")
            ),
            Some(String::from("/api/assets/diagram.png?v=7"))
        );
        assert_eq!(
            resolve_url(
                "diagram.png?w=400#fig1",
                UrlKind::Image,
                Some("/api/assets/"),
                Some("7")
            ),
            Some(String::from("/api/assets/diagram.png?w=400&v=7#fig1"))
        );
        assert_eq!(
            resolve_url(
                "diagram.png#fig1",
                UrlKind::Image,
                Some("/api/assets/"),
                Some("7")
            ),
            Some(String::from("/api/assets/diagram.png?v=7#fig1"))
        );
        // Links and external images never receive the local cache-busting query.
        assert_eq!(
            resolve_url(
                "docs/other.md?raw=1#top",
                UrlKind::Link,
                Some("/api/assets/"),
                Some("7")
            ),
            Some(String::from("/api/assets/docs/other.md?raw=1#top"))
        );
        assert_eq!(
            resolve_url(
                "https://example.com/pic.png?w=10",
                UrlKind::Image,
                Some("/api/assets/"),
                Some("7")
            ),
            Some(String::from("https://example.com/pic.png?w=10"))
        );
        assert_eq!(
            resolve_url("#install", UrlKind::Link, Some("/api/assets/"), Some("7")),
            Some(String::from("#install"))
        );
    }
}
