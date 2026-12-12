//! Static UI bundle lookup and sandboxed local document asset serving.

use alloc::borrow::Cow;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use std::io;
use std::path::{Component, Path, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::http::{HeaderValue, Response, StatusCode, header};
use axum::response::IntoResponse;
use rust_embed::RustEmbed;
use tellit_md_types::ApiErrorResponse;
use thiserror::Error;
use tokio::io::AsyncReadExt;

const FALLBACK_INDEX_HTML: &[u8] = b"<!doctype html>\
<html lang=\"en\"><head><meta charset=\"utf-8\"><title>tellit-md</title></head>\
<body><main><p>tellit-md UI bundle is not built yet. Run <code>trunk build</code> in <code>crates/tellit-md-ui</code>.</p></main></body></html>";

const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'";
const DEFAULT_ASSET_CSP: &str = "default-src 'none'; sandbox";
const NO_STORE_CACHE: &str = "no-cache, no-store";

#[derive(RustEmbed)]
#[folder = "../tellit-md-ui/dist"]
struct EmbeddedUiAssets;

/// HTTP caching policy for a served UI bundle asset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AssetCachePolicy {
    /// Entry-point HTML that must never be stored by caches.
    NoStore,
    /// Unhashed static asset that must revalidate on each request.
    NoCache,
    /// Content-hashed asset safe to cache indefinitely.
    Immutable,
}

/// Loaded UI bundle bytes and MIME metadata ready for an HTTP response.
pub struct AssetPayload {
    /// Raw asset bytes, borrowed from the binary when embedded or owned when read from disk.
    pub bytes: Cow<'static, [u8]>,
    /// Resolved `Content-Type` header value.
    pub content_type: String,
    /// Caching behavior applied to the HTTP response headers.
    pub cache_policy: AssetCachePolicy,
}

/// Error returned when resolving or reading a local document asset under `/api/assets/*`.
#[derive(Debug, Error)]
pub enum DocumentAssetError {
    /// Asset path was empty, absolute, contained control characters or backslashes, or traversed `..`.
    #[error("invalid asset path: {0}")]
    InvalidPath(&'static str),
    /// Resolved canonical target lay outside the Markdown document's canonical parent directory.
    #[error("asset path escapes document directory")]
    OutsideParentDir,
    /// Target file did not exist or was not a regular file.
    #[error("file not found")]
    NotFound,
    /// Target file exceeded the maximum allowed file size.
    #[error("file size ({bytes} bytes) exceeds limit ({limit} bytes)")]
    TooLarge {
        /// Observed size in bytes.
        bytes: u64,
        /// Configured byte limit.
        limit: u64,
    },
    /// Unexpected filesystem I/O error.
    #[error(transparent)]
    Io(#[from] io::Error),
}

impl IntoResponse for DocumentAssetError {
    fn into_response(self) -> Response<Body> {
        let status = match &self {
            Self::InvalidPath(_) => StatusCode::BAD_REQUEST,
            Self::OutsideParentDir => StatusCode::FORBIDDEN,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let mut resp = (
            status,
            Json(ApiErrorResponse {
                error: self.to_string(),
            }),
        )
            .into_response();
        resp.headers_mut().insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(NO_STORE_CACHE),
        );
        resp
    }
}

/// Loaded local document asset ready to convert into a sandboxed HTTP response.
pub struct DocumentAssetPayload {
    /// Raw file bytes read from disk.
    pub bytes: Vec<u8>,
    /// Safe `Content-Type` header value (active web types downgraded to `text/plain; charset=utf-8`).
    pub content_type: String,
    /// `Content-Security-Policy` header value restricting script execution.
    pub csp: &'static str,
}

/// Reads a regular file asynchronously up to `max_bytes`, rejecting directories, special files, and oversized files.
pub async fn read_regular_file_bounded(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, DocumentAssetError> {
    // Check metadata before `open()` so FIFOs cannot block a worker thread and sockets return 404.
    let pre_meta = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(DocumentAssetError::NotFound);
        }
        Err(err) => return Err(DocumentAssetError::Io(err)),
    };
    if !pre_meta.is_file() {
        return Err(DocumentAssetError::NotFound);
    }
    if pre_meta.len() > max_bytes {
        return Err(DocumentAssetError::TooLarge {
            bytes: pre_meta.len(),
            limit: max_bytes,
        });
    }

    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(DocumentAssetError::NotFound);
        }
        Err(err) => return Err(DocumentAssetError::Io(err)),
    };
    let meta = file.metadata().await?;
    if !meta.is_file() {
        return Err(DocumentAssetError::NotFound);
    }
    if meta.len() > max_bytes {
        return Err(DocumentAssetError::TooLarge {
            bytes: meta.len(),
            limit: max_bytes,
        });
    }

    let capacity = usize::try_from(meta.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity(capacity);
    let mut reader = file.take(max_bytes.saturating_add(1));
    reader.read_to_end(&mut buf).await?;
    let actual_len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if actual_len > max_bytes {
        return Err(DocumentAssetError::TooLarge {
            bytes: actual_len,
            limit: max_bytes,
        });
    }
    Ok(buf)
}

/// Validates and normalizes a relative path under `/api/assets/{*path}`.
pub fn validate_document_asset_path(raw_path: &str) -> Result<PathBuf, DocumentAssetError> {
    if raw_path.is_empty() {
        return Err(DocumentAssetError::InvalidPath("empty path"));
    }
    if raw_path.chars().any(|c| c == '\0' || c.is_control()) {
        return Err(DocumentAssetError::InvalidPath("control characters"));
    }
    if raw_path.contains('\\') {
        return Err(DocumentAssetError::InvalidPath("backslash separator"));
    }
    if raw_path.starts_with('/') {
        return Err(DocumentAssetError::InvalidPath("absolute path"));
    }

    let mut clean = PathBuf::new();
    for component in Path::new(raw_path).components() {
        match component {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(DocumentAssetError::InvalidPath("parent traversal"));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(DocumentAssetError::InvalidPath("absolute path"));
            }
        }
    }

    if clean.as_os_str().is_empty() {
        return Err(DocumentAssetError::InvalidPath("empty path"));
    }
    Ok(clean)
}

fn document_asset_content_type(path: &Path) -> String {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if ext.eq_ignore_ascii_case("html")
            || ext.eq_ignore_ascii_case("htm")
            || ext.eq_ignore_ascii_case("xhtml")
            || ext.eq_ignore_ascii_case("js")
            || ext.eq_ignore_ascii_case("mjs")
            || ext.eq_ignore_ascii_case("cjs")
        {
            return String::from("text/plain; charset=utf-8");
        }
        if ext.eq_ignore_ascii_case("svg") {
            return String::from("image/svg+xml");
        }
    }

    let guessed = mime_guess::from_path(path)
        .first_or_octet_stream()
        .to_string();
    let lower = guessed.to_ascii_lowercase();
    if lower.contains("html") || lower.contains("javascript") || lower.contains("ecmascript") {
        String::from("text/plain; charset=utf-8")
    } else {
        guessed
    }
}

/// Resolves and reads a local asset strictly inside `canonical_parent`.
pub async fn load_document_asset(
    raw_path: &str,
    canonical_parent: &Path,
    max_bytes: u64,
) -> Result<DocumentAssetPayload, DocumentAssetError> {
    let rel_path = validate_document_asset_path(raw_path)?;
    let candidate = canonical_parent.join(&rel_path);
    let canonical_target = match tokio::fs::canonicalize(&candidate).await {
        Ok(path) => path,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(DocumentAssetError::NotFound);
        }
        Err(err) => return Err(DocumentAssetError::Io(err)),
    };

    if !canonical_target.starts_with(canonical_parent) {
        return Err(DocumentAssetError::OutsideParentDir);
    }

    let bytes = read_regular_file_bounded(&canonical_target, max_bytes).await?;
    let content_type = document_asset_content_type(&canonical_target);
    let csp = if content_type == "image/svg+xml" {
        SVG_CSP
    } else {
        DEFAULT_ASSET_CSP
    };

    Ok(DocumentAssetPayload {
        bytes,
        content_type,
        csp,
    })
}

/// Converts a [`DocumentAssetPayload`] into an HTTP response with strict sandboxing headers.
pub fn into_document_asset_response(asset: DocumentAssetPayload) -> Response<Body> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CACHE_CONTROL, NO_STORE_CACHE)
        .header(header::CONTENT_SECURITY_POLICY, asset.csp);

    if let Ok(ct) = HeaderValue::from_str(&asset.content_type) {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }

    builder
        .body(Body::from(asset.bytes))
        .expect("document asset response headers are valid")
}

/// Validates and normalizes a URL path into a safe relative UI asset path without parent traversal.
fn sanitize_ui_relative_path(raw_path: &str) -> Option<PathBuf> {
    let trimmed = raw_path.trim_start_matches('/');
    let candidate = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };

    let mut clean = PathBuf::new();
    for component in Path::new(candidate).components() {
        match component {
            Component::Normal(segment) => clean.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if clean.as_os_str().is_empty() {
        clean.push("index.html");
    }
    Some(clean)
}

fn ui_content_type_for(path: &Path) -> String {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => String::from("text/html; charset=utf-8"),
        Some("wasm") => String::from("application/wasm"),
        Some("js" | "mjs") => String::from("text/javascript; charset=utf-8"),
        Some("css") => String::from("text/css; charset=utf-8"),
        Some("svg") => String::from("image/svg+xml"),
        Some("json") => String::from("application/json"),
        _ => mime_guess::from_path(path)
            .first_or_octet_stream()
            .to_string(),
    }
}

/// Returns `true` when `path` carries a Trunk-style lowercase hexadecimal content hash in its filename.
fn is_content_hashed_asset(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
        return false;
    };
    if ext.eq_ignore_ascii_case("html") {
        return false;
    }

    let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
        return false;
    };
    let stem = if ext.eq_ignore_ascii_case("wasm") {
        stem.strip_suffix("_bg").unwrap_or(stem)
    } else {
        stem
    };

    let Some((prefix, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && hash.len() >= 8
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn ui_cache_policy_for(path: &Path) -> AssetCachePolicy {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html"))
    {
        AssetCachePolicy::NoStore
    } else if is_content_hashed_asset(path) {
        AssetCachePolicy::Immutable
    } else {
        AssetCachePolicy::NoCache
    }
}

/// Resolves a UI bundle asset from `web_dir` on disk when configured, or from embedded WASM assets.
pub async fn load_ui_asset(raw_path: &str, web_dir: Option<&Path>) -> Option<AssetPayload> {
    let rel_path = sanitize_ui_relative_path(raw_path)?;
    let content_type = ui_content_type_for(&rel_path);
    let cache_policy = ui_cache_policy_for(&rel_path);

    if let Some(dir) = web_dir {
        let canonical_dir = tokio::fs::canonicalize(dir).await.ok()?;
        let full_path = tokio::fs::canonicalize(canonical_dir.join(&rel_path))
            .await
            .ok()?;
        if !full_path.starts_with(&canonical_dir) {
            return None;
        }
        let metadata = tokio::fs::metadata(&full_path).await.ok()?;
        if !metadata.is_file() {
            return None;
        }
        let bytes = tokio::fs::read(&full_path).await.ok()?;
        return Some(AssetPayload {
            bytes: Cow::Owned(bytes),
            content_type,
            cache_policy,
        });
    }

    let key = rel_path.to_string_lossy();
    if let Some(embedded) = EmbeddedUiAssets::get(&key) {
        return Some(AssetPayload {
            bytes: embedded.data,
            content_type,
            cache_policy,
        });
    }

    if rel_path == Path::new("index.html") {
        return Some(AssetPayload {
            bytes: Cow::Borrowed(FALLBACK_INDEX_HTML),
            content_type,
            cache_policy: AssetCachePolicy::NoStore,
        });
    }

    None
}

/// Converts a resolved UI [`AssetPayload`] into an HTTP response, or `404 Not Found` when absent.
pub fn into_ui_response(asset: Option<AssetPayload>) -> Response<Body> {
    let Some(asset) = asset else {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
            .body(Body::from("Not Found"))
            .expect("static 404 response headers are valid");
    };

    let body = match asset.bytes {
        Cow::Borrowed(static_bytes) => Body::from(static_bytes),
        Cow::Owned(owned_bytes) => Body::from(owned_bytes),
    };

    let mut builder = Response::builder().status(StatusCode::OK);
    if let Ok(ct) = HeaderValue::from_str(&asset.content_type) {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    match asset.cache_policy {
        AssetCachePolicy::NoStore => {
            builder = builder
                .header(header::CACHE_CONTROL, "no-cache, no-store, must-revalidate")
                .header(header::PRAGMA, "no-cache")
                .header(header::EXPIRES, "0");
        }
        AssetCachePolicy::NoCache => {
            builder = builder.header(header::CACHE_CONTROL, "no-cache");
        }
        AssetCachePolicy::Immutable => {
            builder = builder.header(header::CACHE_CONTROL, "public, max-age=31536000, immutable");
        }
    }
    builder
        .body(body)
        .expect("asset response headers are valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Verifies UI asset path sanitization blocks parent traversal and normalizes empty roots.
    #[test]
    fn sanitize_ui_path_rejects_parent_traversal_and_normalizes_root() {
        assert_eq!(
            sanitize_ui_relative_path("/"),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(
            sanitize_ui_relative_path(""),
            Some(PathBuf::from("index.html"))
        );
        assert_eq!(
            sanitize_ui_relative_path("/favicon.svg"),
            Some(PathBuf::from("favicon.svg"))
        );
        assert!(sanitize_ui_relative_path("/../Cargo.toml").is_none());
        assert!(sanitize_ui_relative_path("assets/../../secret").is_none());
    }

    /// Verifies UI cache policy distinguishes HTML, content-hashed assets, and unhashed assets.
    #[test]
    fn ui_cache_policy_distinguishes_html_hashed_and_unhashed_assets() {
        assert_eq!(
            ui_cache_policy_for(Path::new("index.html")),
            AssetCachePolicy::NoStore
        );
        assert_eq!(
            ui_cache_policy_for(Path::new("tellit-md-ui-8aaef9e7a356ea33_bg.wasm")),
            AssetCachePolicy::Immutable
        );
        assert_eq!(
            ui_cache_policy_for(Path::new("tellit-md-ui-8aaef9e7a356ea33.js")),
            AssetCachePolicy::Immutable
        );
        assert_eq!(
            ui_cache_policy_for(Path::new("styles-0123456789abcdef.css")),
            AssetCachePolicy::Immutable
        );
        assert_eq!(
            ui_cache_policy_for(Path::new("favicon.svg")),
            AssetCachePolicy::NoCache
        );
    }

    /// Verifies local document asset path validation rejects traversal, absolute paths, and control bytes.
    #[test]
    fn document_asset_path_validation_blocks_unsafe_paths() {
        assert_eq!(
            validate_document_asset_path("images/diagram.png").unwrap(),
            PathBuf::from("images/diagram.png")
        );
        assert_eq!(
            validate_document_asset_path("./a/./b.svg").unwrap(),
            PathBuf::from("a/b.svg")
        );

        for bad in [
            "",
            ".",
            "/etc/passwd",
            "../secret.txt",
            "sub/../../secret.txt",
            "a\\b.png",
            "img\0.png",
            "img\n.png",
        ] {
            assert!(
                matches!(
                    validate_document_asset_path(bad),
                    Err(DocumentAssetError::InvalidPath(_))
                ),
                "expected InvalidPath for {bad:?}"
            );
        }
    }

    /// Verifies active web types downgrade to `text/plain; charset=utf-8` while SVG keeps its MIME type.
    #[test]
    fn document_asset_content_type_downgrades_html_and_js() {
        assert_eq!(
            document_asset_content_type(Path::new("evil.html")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            document_asset_content_type(Path::new("page.XHTML")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            document_asset_content_type(Path::new("script.js")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            document_asset_content_type(Path::new("module.mjs")),
            "text/plain; charset=utf-8"
        );
        assert_eq!(
            document_asset_content_type(Path::new("diagram.svg")),
            "image/svg+xml"
        );
        assert_eq!(
            document_asset_content_type(Path::new("shot.png")),
            "image/png"
        );
    }
}
