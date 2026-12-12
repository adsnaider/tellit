//! Integration tests for `tellit-md` HTTP endpoints, asset sandboxing, heartbeat lifecycle, and CLI validation.

use core::str::FromStr;
use core::time::Duration;
use std::fs;
use std::process::Command;

use reqwest::StatusCode;
use reqwest::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use tellit_md::{MAX_FILE_BYTES, ServerConfig, ServerError, start_server};
use tellit_md_types::{ApiErrorResponse, DocumentResponse, DocumentWatchEvent, HeartbeatEvent};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Extracts recognized [`HeartbeatEvent`] payloads from raw SSE frames.
fn extract_sse_heartbeat_events(raw: &str) -> Vec<HeartbeatEvent> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|payload| HeartbeatEvent::from_str(payload.trim()).ok())
        .collect()
}

/// Extracts recognized [`DocumentWatchEvent`] payloads from raw SSE frames.
fn extract_sse_watch_events(raw: &str) -> Vec<DocumentWatchEvent> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|payload| DocumentWatchEvent::from_str(payload.trim()).ok())
        .collect()
}

/// Reads SSE chunks until the next recognized [`DocumentWatchEvent`] arrives or `timeout` elapses.
async fn next_watch_event(
    resp: &mut reqwest::Response,
    timeout: Duration,
) -> Option<DocumentWatchEvent> {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let chunk = tokio::time::timeout(remaining, resp.chunk()).await.ok()?;
        let bytes = chunk.ok()??;
        let events = extract_sse_watch_events(&String::from_utf8_lossy(&bytes));
        if let Some(ev) = events.into_iter().next() {
            return Some(ev);
        }
    }
    None
}

/// Sends a raw HTTP/1.1 GET request over TCP without client-side URL normalization.
async fn raw_http_get(addr: core::net::SocketAddr, request_target: &str) -> String {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let req =
        format!("GET {request_target} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut resp = Vec::new();
    stream.read_to_end(&mut resp).await.unwrap();
    String::from_utf8_lossy(&resp).into_owned()
}

/// Returns the trimmed string value of an HTTP header when present.
fn header_str(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

/// Verifies `GET /api/document` returns JSON metadata/content with `no-store` and rejects invalid UTF-8.
#[tokio::test]
async fn serves_document_json_with_no_store_and_rejects_non_utf8() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Hello\n\nBody text.\n").unwrap();

    let server = start_server(
        ServerConfig::new(md_path.clone())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let resp = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(header_str(&resp, CACHE_CONTROL), Some("no-cache, no-store"));

    let doc: DocumentResponse = resp.json().await.unwrap();
    assert_eq!(doc.file_name, "README.md");
    assert!(doc.display_path.ends_with("README.md"));
    assert_eq!(doc.content, "# Hello\n\nBody text.\n");
    assert_eq!(doc.revision, 1);

    // Overwriting with invalid UTF-8 returns 422 JSON error rather than crashing.
    fs::write(&md_path, [0xffu8, 0xfe, 0x00, 0x80]).unwrap();
    let bad_resp = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let err: ApiErrorResponse = bad_resp.json().await.unwrap();
    assert!(err.error.contains("UTF-8"));

    // Deleting the document after startup returns 404 JSON error.
    fs::remove_file(&md_path).unwrap();
    let gone_resp = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(gone_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        header_str(&gone_resp, CACHE_CONTROL),
        Some("no-cache, no-store")
    );
    let gone_err: ApiErrorResponse = gone_resp.json().await.unwrap();
    assert_eq!(gone_err.error, "file not found");

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies `/api/assets/*` serves sibling assets with strict CSP, `nosniff`, and HTML/JS downgrade.
#[tokio::test]
async fn serves_local_assets_with_svg_csp_and_active_type_downgrade() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("guide.md");
    fs::write(&md_path, "# Guide\n").unwrap();
    fs::create_dir_all(dir.path().join("images")).unwrap();
    fs::write(dir.path().join("images/pic.png"), b"\x89PNG\r\n\x1a\n").unwrap();
    fs::write(
        dir.path().join("images/diagram.svg"),
        b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>",
    )
    .unwrap();
    fs::write(dir.path().join("evil.html"), b"<script>alert(1)</script>").unwrap();
    fs::write(dir.path().join("evil.xhtml"), b"<html/>").unwrap();
    fs::write(dir.path().join("script.js"), b"alert(1)").unwrap();
    fs::write(dir.path().join("module.mjs"), b"export const x = 1;").unwrap();

    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Raster image gets image/png + sandbox CSP + nosniff + no-store.
    let png = client
        .get(format!("{}/api/assets/images/pic.png", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(png.status(), StatusCode::OK);
    assert_eq!(header_str(&png, CONTENT_TYPE), Some("image/png"));
    assert_eq!(header_str(&png, X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
    assert_eq!(header_str(&png, CACHE_CONTROL), Some("no-cache, no-store"));
    assert_eq!(
        header_str(&png, CONTENT_SECURITY_POLICY),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(png.bytes().await.unwrap().as_ref(), b"\x89PNG\r\n\x1a\n");

    // SVG keeps image/svg+xml and gets inline-style-only CSP (no scripts).
    let svg = client
        .get(format!("{}/api/assets/images/diagram.svg", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(svg.status(), StatusCode::OK);
    assert_eq!(header_str(&svg, CONTENT_TYPE), Some("image/svg+xml"));
    assert_eq!(header_str(&svg, X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
    assert_eq!(
        header_str(&svg, CONTENT_SECURITY_POLICY),
        Some("default-src 'none'; style-src 'unsafe-inline'")
    );

    // HTML, XHTML, and JS files are forced to text/plain with sandbox CSP.
    for active in ["evil.html", "evil.xhtml", "script.js", "module.mjs"] {
        let resp = client
            .get(format!("{}/api/assets/{active}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed for {active}");
        assert_eq!(
            header_str(&resp, CONTENT_TYPE),
            Some("text/plain; charset=utf-8"),
            "active type not downgraded for {active}"
        );
        assert_eq!(header_str(&resp, X_CONTENT_TYPE_OPTIONS), Some("nosniff"));
        assert_eq!(
            header_str(&resp, CONTENT_SECURITY_POLICY),
            Some("default-src 'none'; sandbox")
        );
    }

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies `/api/assets/*` blocks traversal, encoded traversal, absolute paths, symlink escapes,
/// directories, missing files, and files exceeding 16 MiB.
#[tokio::test]
async fn blocks_traversal_symlink_escape_directories_and_oversized_assets() {
    let outer = tempdir().unwrap();
    let secret_path = outer.path().join("secret.txt");
    fs::write(&secret_path, "top-secret-contents").unwrap();

    let doc_dir = outer.path().join("docs");
    fs::create_dir_all(doc_dir.join("sub")).unwrap();
    let md_path = doc_dir.join("README.md");
    fs::write(&md_path, "# Docs\n").unwrap();

    // Create an oversized sparse file (> 16 MiB) inside the document directory.
    let oversized_path = doc_dir.join("huge.bin");
    let huge_file = fs::File::create(&oversized_path).unwrap();
    huge_file.set_len(MAX_FILE_BYTES + 1).unwrap();

    #[cfg(unix)]
    let _unix_socket = {
        std::os::unix::fs::symlink(&secret_path, doc_dir.join("escape_link.txt")).unwrap();
        std::os::unix::net::UnixListener::bind(doc_dir.join("special.sock")).unwrap()
    };

    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    // Raw TCP traversal & malformed path requests must return 400 (or 404 for raw `..` outside route)
    // and must never leak secret contents.
    for target in [
        "/api/assets/%2e%2e/secret.txt",
        "/api/assets/sub/%2e%2e/%2e%2e/secret.txt",
        "/api/assets/..%2fsecret.txt",
        "/api/assets//etc/passwd",
        "/api/assets/",
        "/api/assets/sub%5cfile.txt",
        "/api/assets/img%00.png",
    ] {
        let raw = raw_http_get(server.addr, target).await;
        assert!(
            raw.starts_with("HTTP/1.1 400"),
            "expected 400 for {target}, got: {raw}"
        );
        assert!(!raw.contains("top-secret-contents"));
    }

    let raw_dotdot = raw_http_get(server.addr, "/api/assets/../secret.txt").await;
    assert!(
        raw_dotdot.starts_with("HTTP/1.1 400") || raw_dotdot.starts_with("HTTP/1.1 404"),
        "expected 400 or 404 for raw `..`, got: {raw_dotdot}"
    );
    assert!(!raw_dotdot.contains("top-secret-contents"));

    let client = reqwest::Client::new();

    #[cfg(unix)]
    {
        let symlink_resp = client
            .get(format!("{}/api/assets/escape_link.txt", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(symlink_resp.status(), StatusCode::FORBIDDEN);
        let body = symlink_resp.text().await.unwrap();
        assert!(!body.contains("top-secret-contents"));

        // Non-regular special file (Unix domain socket) must return 404 rather than 500 or hanging.
        let sock_resp = client
            .get(format!("{}/api/assets/special.sock", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(sock_resp.status(), StatusCode::NOT_FOUND);
    }

    // Subdirectory inside parent dir -> 404 Not Found.
    let dir_resp = client
        .get(format!("{}/api/assets/sub", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(dir_resp.status(), StatusCode::NOT_FOUND);

    // Missing file -> 404 Not Found.
    let missing_resp = client
        .get(format!("{}/api/assets/missing.png", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    // Oversized file (> 16 MiB) -> 413 Payload Too Large.
    let huge_resp = client
        .get(format!("{}/api/assets/huge.bin", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(huge_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies UI asset serving from `web_dir` applies immutable/no-store cache headers and fallback HTML works.
#[tokio::test]
async fn serves_ui_assets_from_web_dir_and_fallback_index() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("doc.md");
    fs::write(&md_path, "# Doc\n").unwrap();

    // Without web_dir (and empty embedded dist), `/` returns fallback HTML with no-store.
    let fallback_server = start_server(
        ServerConfig::new(md_path.clone())
            .with_port(Some(0))
            .with_web_dir(None)
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();
    let root = client.get(&fallback_server.url).send().await.unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(
        header_str(&root, CONTENT_TYPE),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        header_str(&root, CACHE_CONTROL),
        Some("no-cache, no-store, must-revalidate")
    );
    fallback_server.shutdown();
    fallback_server.wait().await.unwrap();

    // With custom web_dir, Trunk-hashed assets get immutable caching and HTML gets no-store.
    let web_dir = tempdir().unwrap();
    fs::write(
        web_dir.path().join("index.html"),
        "<!doctype html><title>ok</title>",
    )
    .unwrap();
    fs::write(
        web_dir.path().join("tellit-md-ui-0123456789abcdef.js"),
        "console.log('ok');",
    )
    .unwrap();
    fs::write(web_dir.path().join("favicon.svg"), "<svg/>").unwrap();

    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_web_dir(Some(web_dir.path().to_path_buf()))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let idx = client
        .get(format!("{}/index.html", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(idx.status(), StatusCode::OK);
    assert_eq!(
        header_str(&idx, CACHE_CONTROL),
        Some("no-cache, no-store, must-revalidate")
    );
    assert!(idx.text().await.unwrap().contains("<title>ok</title>"));

    let hashed = client
        .get(format!("{}/tellit-md-ui-0123456789abcdef.js", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(hashed.status(), StatusCode::OK);
    assert_eq!(
        header_str(&hashed, CACHE_CONTROL),
        Some("public, max-age=31536000, immutable")
    );

    let icon = client
        .get(format!("{}/favicon.svg", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(icon.status(), StatusCode::OK);
    assert_eq!(header_str(&icon, CACHE_CONTROL), Some("no-cache"));

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies missing files and directories are rejected by both `start_server` and the CLI binary before binding.
#[tokio::test]
async fn rejects_missing_files_and_directories_before_binding() {
    let dir = tempdir().unwrap();
    let missing = dir.path().join("does-not-exist.md");

    let err_missing = start_server(ServerConfig::new(missing.clone()).with_port(Some(0)))
        .await
        .err()
        .expect("missing file should fail");
    assert!(matches!(err_missing, ServerError::FileNotFound { .. }));

    let err_dir = start_server(ServerConfig::new(dir.path().to_path_buf()).with_port(Some(0)))
        .await
        .err()
        .expect("directory should fail");
    assert!(matches!(err_dir, ServerError::NotAFile { .. }));

    let bin = env!("CARGO_BIN_EXE_tellit-md");
    let out_missing = Command::new(bin)
        .args([missing.to_str().unwrap(), "--no-open"])
        .output()
        .unwrap();
    assert!(!out_missing.status.success());
    assert!(String::from_utf8_lossy(&out_missing.stderr).contains("file not found"));

    let out_dir = Command::new(bin)
        .args([dir.path().to_str().unwrap(), "--no-open"])
        .output()
        .unwrap();
    assert!(!out_dir.status.success());
    assert!(String::from_utf8_lossy(&out_dir.stderr).contains("regular file"));
}

/// Verifies binding increments past an occupied preferred TCP port.
#[tokio::test]
async fn increments_port_when_preferred_port_is_occupied() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Port test\n").unwrap();

    let blocker = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let busy_port = blocker.local_addr().unwrap().port();

    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(busy_port))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    assert!(server.port > busy_port);

    drop(blocker);
    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies `/api/heartbeat` streams events and shuts down after disconnect unless `--keep-alive` is set.
#[tokio::test]
async fn heartbeat_streams_events_and_honors_keep_alive() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Heartbeat\n").unwrap();

    // Without keep_alive: auto-shutdown fires after last client drops.
    let server = start_server(
        ServerConfig::new(md_path.clone())
            .with_port(Some(0))
            .with_keep_alive(false)
            .with_heartbeat_timings(Duration::from_millis(30), Duration::from_millis(40))
            .with_quiet(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let mut resp = client
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&resp, CACHE_CONTROL),
        Some("no-cache, no-transform")
    );
    assert!(
        header_str(&resp, CONTENT_TYPE)
            .unwrap_or_default()
            .starts_with("text/event-stream")
    );

    let mut events = Vec::new();
    while events.len() < 2 {
        let chunk = tokio::time::timeout(Duration::from_secs(2), resp.chunk())
            .await
            .expect("heartbeat stream timed out")
            .unwrap()
            .expect("heartbeat stream closed early");
        events.extend(extract_sse_heartbeat_events(&String::from_utf8_lossy(
            &chunk,
        )));
    }
    assert_eq!(events[0], HeartbeatEvent::Connected);
    assert_eq!(events[1], HeartbeatEvent::Ping);

    drop(resp);
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), server.wait())
        .await
        .expect("server should auto-shutdown after disconnect grace")
        .unwrap();

    // With keep_alive: server stays alive after client disconnects.
    let kept = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_heartbeat_timings(Duration::from_millis(30), Duration::from_millis(25))
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client2 = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let mut resp2 = client2
        .get(format!("{}/api/heartbeat", kept.url))
        .send()
        .await
        .unwrap();
    let first = resp2.chunk().await.unwrap().unwrap();
    assert_eq!(
        extract_sse_heartbeat_events(&String::from_utf8_lossy(&first)),
        vec![HeartbeatEvent::Connected]
    );
    drop(resp2);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let still_up = client2
        .get(format!("{}/api/document", kept.url))
        .send()
        .await
        .unwrap();
    assert_eq!(still_up.status(), StatusCode::OK);

    kept.shutdown();
    kept.wait().await.unwrap();
}

/// Verifies closing one tab while another stays open (or reconnecting within grace) avoids premature shutdown.
#[tokio::test]
async fn heartbeat_multi_tab_and_reconnect_cancels_stale_grace_timer() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Tabs\n").unwrap();

    let grace = Duration::from_millis(120);
    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_keep_alive(false)
            .with_heartbeat_timings(Duration::from_secs(5), grace)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let make_client = || {
        reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap()
    };

    let c1 = make_client();
    let mut tab1 = c1
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let _ = tab1.chunk().await.unwrap().unwrap();

    let c2 = make_client();
    let mut tab2 = c2
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let _ = tab2.chunk().await.unwrap().unwrap();

    // Closing tab 1 while tab 2 remains connected must not shut down the server.
    drop(tab1);
    drop(c1);
    tokio::time::sleep(grace + Duration::from_millis(50)).await;
    let probe = make_client()
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(probe.status(), StatusCode::OK);

    // Closing tab 2 starts the grace timer; reconnecting tab 3 within the grace cancels it.
    drop(tab2);
    drop(c2);
    tokio::time::sleep(Duration::from_millis(40)).await;

    let c3 = make_client();
    let mut tab3 = c3
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let _ = tab3.chunk().await.unwrap().unwrap();

    tokio::time::sleep(grace).await;
    let still_up = make_client()
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(still_up.status(), StatusCode::OK);

    // Dropping the final tab shuts down cleanly once grace elapses.
    drop(tab3);
    drop(c3);
    tokio::time::timeout(Duration::from_secs(2), server.wait())
        .await
        .expect("server should shut down after last tab disconnects")
        .unwrap();
}

/// Verifies `GET /api/watch` detects in-place writes, atomic renames, deletion, recreation,
/// ignores unrelated sibling edits, and increments `DocumentResponse.revision`.
#[tokio::test]
async fn watch_streams_in_place_atomic_rename_delete_recovery_and_ignores_siblings() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Initial\n").unwrap();

    let server = start_server(
        ServerConfig::new(md_path.clone())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let mut watch_resp = client
        .get(format!("{}/api/watch", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(watch_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&watch_resp, CACHE_CONTROL),
        Some("no-cache, no-transform")
    );
    assert!(
        header_str(&watch_resp, CONTENT_TYPE)
            .unwrap_or_default()
            .starts_with("text/event-stream")
    );

    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_secs(2)).await,
        Some(DocumentWatchEvent::Connected)
    );

    let initial_doc: DocumentResponse = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial_doc.revision, 1);

    // Unrelated sibling file edit must NOT emit a watch event or bump revision.
    fs::write(dir.path().join("sibling.md"), "unrelated edit").unwrap();
    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_millis(350)).await,
        None,
        "unrelated sibling edit should not trigger /api/watch"
    );
    let after_sibling: DocumentResponse = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_sibling.revision, 1);

    // 1. In-place write triggers Changed and bumps revision.
    fs::write(&md_path, "# Updated in place\n").unwrap();
    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_secs(2)).await,
        Some(DocumentWatchEvent::Changed)
    );
    let doc_v2: DocumentResponse = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(doc_v2.revision > initial_doc.revision);
    assert_eq!(doc_v2.content, "# Updated in place\n");

    // 2. Atomic temp-file rename triggers Changed (not Deleted) and bumps revision.
    let tmp_path = dir.path().join(".README.md.tmp");
    fs::write(&tmp_path, "# Atomic rename\n").unwrap();
    fs::rename(&tmp_path, &md_path).unwrap();
    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_secs(2)).await,
        Some(DocumentWatchEvent::Changed)
    );
    let doc_v3: DocumentResponse = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(doc_v3.revision > doc_v2.revision);
    assert_eq!(doc_v3.content, "# Atomic rename\n");

    // 3. Deleting the file triggers Deleted.
    fs::remove_file(&md_path).unwrap();
    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_secs(2)).await,
        Some(DocumentWatchEvent::Deleted)
    );
    let deleted_resp = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted_resp.status(), StatusCode::NOT_FOUND);

    // 4. Recreating the file triggers Changed and restores /api/document with higher revision.
    fs::write(&md_path, "# Recreated\n").unwrap();
    assert_eq!(
        next_watch_event(&mut watch_resp, Duration::from_secs(2)).await,
        Some(DocumentWatchEvent::Changed)
    );
    let doc_v4: DocumentResponse = client
        .get(format!("{}/api/document", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(doc_v4.revision > doc_v3.revision);
    assert_eq!(doc_v4.content, "# Recreated\n");

    drop(watch_resp);
    server.shutdown();
    tokio::time::timeout(Duration::from_secs(2), server.wait())
        .await
        .expect("server with active watcher should shut down cleanly")
        .unwrap();
}

/// Verifies `GET /` serves the embedded `tellit-md-ui` Trunk bundle when built, or fallback HTML otherwise.
#[tokio::test]
async fn embedded_ui_bundle_smoke_test() {
    let dir = tempdir().unwrap();
    let md_path = dir.path().join("README.md");
    fs::write(&md_path, "# Embedded smoke test\n").unwrap();

    let server = start_server(
        ServerConfig::new(md_path)
            .with_port(Some(0))
            .with_web_dir(None)
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let root = client.get(&server.url).send().await.unwrap();
    assert_eq!(root.status(), StatusCode::OK);
    assert_eq!(
        header_str(&root, CONTENT_TYPE),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        header_str(&root, CACHE_CONTROL),
        Some("no-cache, no-store, must-revalidate")
    );
    let html = root.text().await.unwrap();

    let dist_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("tellit-md-ui")
        .join("dist");
    if dist_dir.join("index.html").is_file() {
        assert!(
            !html.contains("tellit-md UI bundle is not built yet"),
            "expected built Trunk index.html to be embedded"
        );
        assert!(html.contains("tellit-md"));

        let mut checked_asset = false;
        for entry in fs::read_dir(&dist_dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.ends_with(".js") || name.ends_with(".wasm") || name.ends_with(".css") {
                let asset_resp = client
                    .get(format!("{}/{name}", server.url))
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    asset_resp.status(),
                    StatusCode::OK,
                    "failed to serve embedded {name}"
                );
                assert_eq!(
                    header_str(&asset_resp, CACHE_CONTROL),
                    Some("public, max-age=31536000, immutable"),
                    "expected immutable cache header for hashed {name}"
                );
                checked_asset = true;
            }
        }
        assert!(checked_asset, "expected at least one built asset in dist/");
    } else {
        assert!(html.contains("tellit-md UI bundle is not built yet"));
    }

    server.shutdown();
    server.wait().await.unwrap();
}
