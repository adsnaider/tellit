//! Integration tests for the `tellit` `axum` HTTP server and `tellit launch --background`.

extern crate alloc;

use core::net::{IpAddr, Ipv4Addr, SocketAddr};
use core::str::FromStr;
use core::time::Duration;
use std::fs;
use std::io::Read;
use std::path::PathBuf;
use std::process::Command;

use flate2::read::GzDecoder;
use reqwest::StatusCode;
use tellit_cli::server::{BackgroundServerInfo, ServerConfig, start_server};
use tellit_types::{
    ApproveCommitRequest, ApproveCommitResponse, CommentSide, ConflictOutcome, ConflictSideKind,
    CreateCommentRequest, CreateCommentResponse, DiffFile, FileConflictState, FileStatus,
    HeartbeatEvent, HighlightedLinesResponse, JjChangesResponse, JjCommentsResponse,
    JjCommitsResponse, JjDiffResponse, JjStatusResponse, LineRangeSpec, ReplyCommentRequest,
    ReplyCommentResponse, ResolveCommentRequest, ResolveCommentResponse, WatchEvent, WatchSource,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[tokio::test]
async fn serves_index_and_static_wasm_assets_with_expected_headers() {
    let dir = tempdir().unwrap();
    let web_dir = dir.path().join("web");
    fs::create_dir_all(&web_dir).unwrap();
    fs::write(
        web_dir.join("index.html"),
        "<!doctype html><html><body>tellit leptos test</body></html>",
    )
    .unwrap();
    fs::write(web_dir.join("app.wasm"), b"\0asm\x01\x00\x00\x00").unwrap();
    fs::write(web_dir.join("app.js"), "export default {};").unwrap();
    fs::write(web_dir.join("styles.css"), "body { margin: 0; }").unwrap();
    fs::write(web_dir.join("favicon.svg"), "<svg></svg>").unwrap();

    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_web_dir(Some(web_dir))
            .with_keep_alive(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();

    let root_resp = client.get(format!("{}/", server.url)).send().await.unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert_eq!(
        root_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        root_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache, no-store, must-revalidate")
    );
    let html = root_resp.text().await.unwrap();
    assert!(html.contains("tellit leptos test"));

    let wasm_resp = client
        .get(format!("{}/app.wasm", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(wasm_resp.status(), StatusCode::OK);
    assert_eq!(
        wasm_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/wasm")
    );

    let js_resp = client
        .get(format!("{}/app.js", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(js_resp.status(), StatusCode::OK);
    assert_eq!(
        js_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/javascript; charset=utf-8")
    );

    let missing_resp = client
        .get(format!("{}/does-not-exist.js", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn serves_embedded_root_html_without_external_web_dir() {
    let dir = tempdir().unwrap();
    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_web_dir(None)
            .with_keep_alive(true),
    )
    .await
    .unwrap();

    let resp = reqwest::get(format!("{}/", server.url)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let html = resp.text().await.unwrap();
    assert!(html.contains("<title>tellit"));

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn jj_status_reports_jj_and_non_jj_directories() {
    let non_jj_dir = tempdir().unwrap();
    let non_jj_server = start_server(
        ServerConfig::new(non_jj_dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let non_jj_status: JjStatusResponse = client
        .get(format!("{}/api/jj/status", non_jj_server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(non_jj_status, JjStatusResponse::not_jj());

    non_jj_server.shutdown();
    non_jj_server.wait().await.unwrap();

    let jj_dir = tempdir().unwrap();
    let init_status = Command::new("jj")
        .args(["git", "init"])
        .current_dir(jj_dir.path())
        .output()
        .expect("jj must be available in test environment");
    assert!(init_status.status.success());

    let canonical_jj_root = jj_dir
        .path()
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let jj_server = start_server(
        ServerConfig::new(jj_dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
    )
    .await
    .unwrap();

    let jj_status: JjStatusResponse = client
        .get(format!("{}/api/jj/status", jj_server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(jj_status.is_jj);
    assert_eq!(
        PathBuf::from(jj_status.repo_root.unwrap())
            .canonicalize()
            .unwrap()
            .to_string_lossy(),
        canonical_jj_root
    );

    jj_server.shutdown();
    jj_server.wait().await.unwrap();
}

fn extract_sse_data_lines(raw: &str) -> Vec<HeartbeatEvent> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|payload| HeartbeatEvent::from_str(payload.trim()).ok())
        .collect()
}

#[tokio::test]
async fn heartbeat_streams_events_and_shuts_down_after_disconnect_without_keep_alive() {
    let dir = tempdir().unwrap();
    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(false)
            .with_heartbeat_timings(Duration::from_millis(30), Duration::from_millis(30)),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let mut resp = client
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let content_type = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    assert!(content_type.starts_with("text/event-stream"));

    let mut received = Vec::new();
    while received.len() < 2 {
        let chunk = tokio::time::timeout(Duration::from_secs(2), resp.chunk())
            .await
            .expect("heartbeat stream timed out")
            .unwrap()
            .expect("heartbeat stream ended prematurely");
        let text = String::from_utf8_lossy(&chunk);
        received.extend(extract_sse_data_lines(&text));
    }

    assert_eq!(received[0], HeartbeatEvent::Connected);
    assert_eq!(received[1], HeartbeatEvent::Ping);

    // Dropping the SSE response simulates closing the browser tab; with keep_alive = false,
    // the server must exit on its own once the disconnect grace window elapses.
    drop(resp);
    drop(client);

    tokio::time::timeout(Duration::from_secs(2), server.wait())
        .await
        .expect("server should auto-shutdown after last heartbeat client disconnects")
        .unwrap();
}

#[tokio::test]
async fn heartbeat_disconnect_keeps_server_running_when_keep_alive_is_enabled() {
    let dir = tempdir().unwrap();
    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_heartbeat_timings(Duration::from_millis(30), Duration::from_millis(20)),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();
    let mut resp = client
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let first_chunk = resp.chunk().await.unwrap().unwrap();
    assert_eq!(
        extract_sse_data_lines(&String::from_utf8_lossy(&first_chunk)),
        vec![HeartbeatEvent::Connected]
    );
    drop(resp);

    tokio::time::sleep(Duration::from_millis(80)).await;

    let status_resp = client
        .get(format!("{}/api/jj/status", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(status_resp.status(), StatusCode::OK);

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn port_fallback_advances_when_preferred_port_is_occupied() {
    let occupied = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let busy_port = occupied.local_addr().unwrap().port();

    let dir = tempdir().unwrap();
    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(busy_port))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    assert!(
        server.port > busy_port,
        "expected fallback port > {busy_port}, got {}",
        server.port
    );
    assert_eq!(server.url, format!("http://127.0.0.1:{}", server.port));

    let resp = reqwest::get(format!("{}/api/jj/status", server.url))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    server.shutdown();
    server.wait().await.unwrap();
    drop(occupied);
}

#[cfg(unix)]
struct DaemonKillGuard {
    pid: u32,
}

#[cfg(unix)]
impl Drop for DaemonKillGuard {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-TERM", &self.pid.to_string()])
            .status();
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cli_launch_background_emits_json_and_serves_requests() {
    let jj_dir = tempdir().unwrap();
    let init = Command::new("jj")
        .args(["git", "init"])
        .current_dir(jj_dir.path())
        .output()
        .unwrap();
    assert!(init.status.success());

    let occupied = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
        .await
        .unwrap();
    let busy_port = occupied.local_addr().unwrap().port();

    let tellit_bin = env!("CARGO_BIN_EXE_tellit");
    let busy_port_arg = busy_port.to_string();
    let repo_dir = jj_dir.path().to_path_buf();

    let output = tokio::task::spawn_blocking(move || {
        Command::new(tellit_bin)
            .args(["launch", "--background", "--port", &busy_port_arg])
            .current_dir(repo_dir)
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    assert!(
        output.status.success(),
        "tellit launch --background failed: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );

    let stdout_str = String::from_utf8(output.stdout).unwrap();
    let info: BackgroundServerInfo = serde_json::from_str(stdout_str.trim()).unwrap();
    let _guard = DaemonKillGuard { pid: info.pid };

    assert!(info.port > busy_port);
    assert_eq!(info.url, format!("http://127.0.0.1:{}", info.port));
    assert!(info.pid > 0);

    let status: JjStatusResponse = reqwest::get(format!("{}/api/jj/status", info.url))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.is_jj);

    let index_resp = reqwest::get(format!("{}/", info.url)).await.unwrap();
    assert_eq!(index_resp.status(), StatusCode::OK);

    drop(occupied);
}

#[tokio::test]
async fn web_dir_isolates_assets_and_blocks_http_path_traversal() {
    let dir = tempdir().unwrap();
    fs::write(dir.path().join("secret.txt"), "top-secret-outside-web-dir").unwrap();

    let web_dir = dir.path().join("web");
    fs::create_dir_all(web_dir.join("nested")).unwrap();
    fs::write(web_dir.join("custom.txt"), "only-in-web-dir").unwrap();

    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_web_dir(Some(web_dir))
            .with_keep_alive(true),
    )
    .await
    .unwrap();

    let client = reqwest::Client::new();

    // Present in web_dir -> 200 OK.
    let ok_resp = client
        .get(format!("{}/custom.txt", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);

    // Absent from web_dir (including index.html, directory paths, and embedded-only files)
    // must 404 rather than mixing assets from EmbeddedUiAssets.
    for path in ["/", "/index.html", "/nested", "/favicon-white.svg"] {
        let resp = client
            .get(format!("{}{path}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for {path} under isolated web_dir"
        );
    }

    // Percent-encoded parent traversal attempts must return 404 without leaking secret.txt.
    for attempt in [
        "/%2e%2e/secret.txt",
        "/assets/%2e%2e/%2e%2e/secret.txt",
        "/nested/%2e%2e/%2e%2e/secret.txt",
    ] {
        let resp = client
            .get(format!("{}{attempt}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "traversal {attempt}");
        let body = resp.text().await.unwrap();
        assert!(!body.contains("top-secret"));
    }

    // Also send an unnormalized raw HTTP/1.1 traversal target directly on the socket.
    let mut raw_stream = TcpStream::connect(server.addr).await.unwrap();
    raw_stream
        .write_all(b"GET /../secret.txt HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut raw_resp = String::new();
    raw_stream.read_to_string(&mut raw_resp).await.unwrap();
    assert!(
        raw_resp.starts_with("HTTP/1.1 404") || raw_resp.starts_with("HTTP/1.1 400"),
        "unexpected raw response: {raw_resp}"
    );
    assert!(!raw_resp.contains("top-secret"));

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn heartbeat_multi_tab_and_reconnect_cancels_stale_grace_timer() {
    let dir = tempdir().unwrap();
    let grace = Duration::from_millis(140);
    let server = start_server(
        ServerConfig::new(dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(false)
            .with_heartbeat_timings(Duration::from_secs(5), grace),
    )
    .await
    .unwrap();

    // Use separate no-pool clients so dropping a response immediately closes its TCP socket.
    let make_client = || {
        reqwest::Client::builder()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap()
    };

    let client1 = make_client();
    let mut tab1 = client1
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let chunk1 = tab1.chunk().await.unwrap().unwrap();
    assert_eq!(
        extract_sse_data_lines(&String::from_utf8_lossy(&chunk1)),
        vec![HeartbeatEvent::Connected]
    );

    let client2 = make_client();
    let mut tab2 = client2
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let chunk2 = tab2.chunk().await.unwrap().unwrap();
    assert_eq!(
        extract_sse_data_lines(&String::from_utf8_lossy(&chunk2)),
        vec![HeartbeatEvent::Connected]
    );

    // (a) Closing tab 1 while tab 2 stays open must NOT shut down the server past `grace`.
    drop(tab1);
    drop(client1);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let alive = reqwest::get(format!("{}/api/jj/status", server.url))
        .await
        .unwrap();
    assert_eq!(alive.status(), StatusCode::OK);

    // (b) Closing tab 2 starts grace timer #1 (fires at ~140ms). Reconnecting tab 3 at 50ms
    // and closing tab 3 at 100ms starts grace timer #2 (fires at ~240ms). At 165ms, timer #1
    // has already woken up, yet the server must still be running until timer #2's full window.
    drop(tab2);
    drop(client2);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let client3 = make_client();
    let mut tab3 = client3
        .get(format!("{}/api/heartbeat", server.url))
        .send()
        .await
        .unwrap();
    let chunk3 = tab3.chunk().await.unwrap().unwrap();
    assert_eq!(
        extract_sse_data_lines(&String::from_utf8_lossy(&chunk3)),
        vec![HeartbeatEvent::Connected]
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(tab3);
    drop(client3);

    // 65ms after tab 3 closed (~165ms after tab 2 closed): timer #1 has fired, timer #2 has not.
    tokio::time::sleep(Duration::from_millis(65)).await;
    let still_alive = reqwest::get(format!("{}/api/jj/status", server.url))
        .await
        .unwrap();
    assert_eq!(still_alive.status(), StatusCode::OK);

    // Once timer #2's grace window elapses, the server shuts down cleanly.
    tokio::time::timeout(Duration::from_secs(2), server.wait())
        .await
        .expect("server should shut down once latest disconnect grace elapses")
        .unwrap();
}

#[tokio::test]
async fn cli_launch_background_reports_startup_failure_on_invalid_host() {
    let dir = tempdir().unwrap();
    let tellit_bin = env!("CARGO_BIN_EXE_tellit");
    let repo_dir = dir.path().to_path_buf();

    let output = tokio::task::spawn_blocking(move || {
        Command::new(tellit_bin)
            .args([
                "launch",
                "--background",
                "--host",
                "unresolvable-host.invalid",
            ])
            .current_dir(repo_dir)
            .output()
            .unwrap()
    })
    .await
    .unwrap();

    assert!(
        !output.status.success(),
        "expected non-zero exit when --host cannot resolve"
    );
    assert!(
        String::from_utf8_lossy(&output.stdout).trim().is_empty(),
        "failed background startup must not emit partial JSON on stdout"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unresolvable-host.invalid"),
        "expected host failure details on stderr, got: {stderr}"
    );
}

fn run_jj_test(repo_dir: &std::path::Path, args: &[&str]) -> String {
    let out = Command::new("jj")
        .env("JJ_CONFIG", "/dev/null")
        .args(["--no-pager"])
        .args(args)
        .current_dir(repo_dir)
        .output()
        .expect("jj must run in integration test");
    assert!(
        out.status.success(),
        "jj {:?} failed: stderr={}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn setup_jj_test_repo() -> tempfile::TempDir {
    let dir = tempdir().unwrap();
    run_jj_test(dir.path(), &["git", "init"]);
    run_jj_test(
        dir.path(),
        &["config", "set", "--repo", "user.name", "Test User"],
    );
    run_jj_test(
        dir.path(),
        &["config", "set", "--repo", "user.email", "test@example.com"],
    );
    dir
}

fn extract_watch_events(raw: &str) -> Vec<WatchEvent> {
    raw.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|payload| serde_json::from_str::<WatchEvent>(payload.trim()).ok())
        .collect()
}

#[tokio::test]
async fn jj_changes_evolog_rebase_isolation_and_clean_rebase_approval_endpoints() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    // Base commit A on trunk.
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/upstream.txt"), "v1\n").unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn greet() -> i32 { 1 }\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);
    let base_a_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Feature change B (revision #1 -> #2).
    run_jj_test(root, &["new", "-m", "feat: greet"]);
    fs::write(root.join("src/lib.rs"), "pub fn greet() -> i32 { 2 }\n").unwrap();
    let b_change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let b_v1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    fs::write(root.join("src/lib.rs"), "pub fn greet() -> i32 { 42 }\n").unwrap();
    run_jj_test(root, &["status"]);
    let b_v2_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(b_v1_commit, b_v2_commit);

    // Advance upstream with an unrelated file change, then rebase B onto it cleanly.
    run_jj_test(root, &["new", &base_a_commit, "-m", "upstream: bump"]);
    fs::write(root.join("src/upstream.txt"), "v2\n").unwrap();
    run_jj_test(root, &["status"]);
    let upstream_a2_commit =
        run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(
        root,
        &["rebase", "-r", &b_change_id, "-d", &upstream_a2_commit],
    );
    let b_v3_commit = run_jj_test(
        root,
        &["log", "-r", &b_change_id, "--no-graph", "-T", "commit_id"],
    );
    assert_ne!(b_v2_commit, b_v3_commit);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 1. Query single change via ?query=
    let single_resp: JjChangesResponse = client
        .get(format!("{}/api/jj/changes?query={b_change_id}", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(single_resp.changes.len(), 1);
    assert_eq!(single_resp.changes[0].change_id, b_change_id);

    // 2. Approve revision #2 (`b_v2_commit`) and verify clean-rebase approval carries onto #3 (`b_v3_commit`).
    let approve_resp: ApproveCommitResponse = client
        .post(format!("{}/api/jj/approve", server.url))
        .json(&ApproveCommitRequest {
            commit_id: b_v2_commit.clone(),
            disapprove: false,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(approve_resp.approved);

    let commits_resp: JjCommitsResponse = client
        .get(format!(
            "{}/api/jj/changes/{b_change_id}/commits",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let head_commit = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == b_v3_commit)
        .expect("rebased commit must be in evolog");
    assert!(!head_commit.approved);
    assert!(head_commit.clean_rebase_approved);
    assert_eq!(
        head_commit.clean_rebase_source_commit_id.as_deref(),
        Some(b_v2_commit.as_str())
    );

    // `GET /api/jj/changes` reflects clean_rebase_approved on the change graph row too.
    let graph_resp: JjChangesResponse = client
        .get(format!("{}/api/jj/changes", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let graph_change = graph_resp
        .changes
        .iter()
        .find(|c| c.change_id == b_change_id)
        .expect("feature change must appear in jj log graph");
    assert!(graph_change.clean_rebase_approved);

    // 3. Rebase-isolated interdiff between `b_v2_commit` and `b_v3_commit` hides `src/upstream.txt`.
    let isolated_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={b_v3_commit}&base={b_v2_commit}&ignoreRebase=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(isolated_diff.is_rebase_diff);
    assert!(isolated_diff.rebase_ignored);
    assert!(!isolated_diff.rebase_conflict);
    assert_eq!(isolated_diff.files[0].path, "Commit Message");
    assert!(
        !isolated_diff
            .files
            .iter()
            .any(|f| f.path == "src/upstream.txt")
    );
    assert!(isolated_diff.is_empty);

    // With `ignoreRebase=false`, the upstream rebase changes appear.
    let full_interdiff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={b_v3_commit}&base={b_v2_commit}&ignoreRebase=false",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(full_interdiff.is_rebase_diff);
    assert!(!full_interdiff.rebase_ignored);
    assert!(
        full_interdiff
            .files
            .iter()
            .any(|f| f.path == "src/upstream.txt")
    );

    // Parent diff includes virtual Commit Message and highlighted `src/lib.rs`.
    let parent_diff: JjDiffResponse = client
        .get(format!("{}/api/jj/diff?target={b_v3_commit}", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(parent_diff.files[0].path, "Commit Message");
    let lib_file = parent_diff
        .files
        .iter()
        .find(|f| f.path == "src/lib.rs")
        .expect("src/lib.rs must appear in parent diff");
    assert!(!lib_file.chunks[0].lines[0].syntax_spans.is_empty());

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn jj_comments_crud_and_watch_sse_stream_work_end_to_end() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    run_jj_test(root, &["describe", "-m", "init"]);
    let base_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "feat: edit main"]);
    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();
    let target_commit_1 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    fs::write(
        root.join("src/main.rs"),
        "fn main() {\n    println!(\"hello\");\n}\n",
    )
    .unwrap();
    let target_commit_2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(base_commit, target_commit_1);
    assert_ne!(target_commit_1, target_commit_2);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Connect `/api/watch` and confirm initial Connected event.
    let mut watch_resp = client
        .get(format!("{}/api/watch", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(watch_resp.status(), StatusCode::OK);
    let first_chunk = tokio::time::timeout(Duration::from_secs(2), watch_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        extract_watch_events(&String::from_utf8_lossy(&first_chunk)),
        vec![WatchEvent::Connected]
    );

    // Create thread on `target_commit_1` (will map to Old when comparing target_commit_1 -> target_commit_2).
    let created_old: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: target_commit_1.clone(),
            anchor_commit_id: None,
            file_path: String::from("src/main.rs"),
            line_range: Some(LineRangeSpec { start: 2, end: 2 }),
            content: String::from("nit on v1"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Watch SSE stream must receive CommentsChanged.
    let watch_chunk = tokio::time::timeout(Duration::from_secs(2), watch_resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        extract_watch_events(&String::from_utf8_lossy(&watch_chunk))
            .contains(&WatchEvent::CommentsChanged)
    );

    // Reply and resolve.
    let reply_resp: ReplyCommentResponse = client
        .post(format!(
            "{}/api/jj/comments/{}/reply",
            server.url, created_old.thread_id
        ))
        .json(&ReplyCommentRequest {
            content: String::from("Fixed in v2"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply_resp.thread_id, created_old.thread_id);

    let resolve_resp: ResolveCommentResponse = client
        .post(format!(
            "{}/api/jj/comments/{}/resolve",
            server.url, created_old.thread_id
        ))
        .json(&ResolveCommentRequest { unresolve: false })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(resolve_resp.resolved);

    let comments_resp: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={target_commit_2}&base={target_commit_1}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(comments_resp.threads.len(), 1);
    assert_eq!(comments_resp.threads[0].side, CommentSide::Old);
    assert!(comments_resp.threads[0].resolved);
    assert_eq!(
        comments_resp.threads[0].comments,
        vec!["nit on v1", "Fixed in v2"]
    );

    // Touch a working tree file and confirm WatchEvent::Reload(WorkingTree) arrives on `/api/watch`.
    fs::write(root.join("src/main.rs"), "fn main() { /* edited */ }\n").unwrap();
    let mut saw_working_reload = false;
    let mut seen_events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, watch_resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                let events = extract_watch_events(&String::from_utf8_lossy(&chunk));
                if events.contains(&WatchEvent::Reload {
                    source: WatchSource::WorkingTree,
                }) {
                    saw_working_reload = true;
                    break;
                }
                seen_events.extend(events);
            }
            Ok(Ok(None)) => break,
            Ok(Err(err)) => panic!("watch stream read error: {err}"),
            Err(_) => break,
        }
    }
    assert!(
        saw_working_reload,
        "did not observe WorkingTree reload; seen events: {seen_events:?}"
    );

    drop(watch_resp);
    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn blob_line_count_and_open_in_editor_enforce_safety_and_serve_content() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn one() {}\npub fn two() {}\n",
    )
    .unwrap();
    run_jj_test(root, &["describe", "-m", "v1"]);
    let rev1 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "v2"]);
    fs::write(
        root.join("src/lib.rs"),
        "pub fn one() {}\npub fn two() {}\npub fn three() {}\n",
    )
    .unwrap();
    fs::write(
        root.join("logo.svg"),
        "<svg xmlns=\"http://www.w3.org/2000/svg\"/>\n",
    )
    .unwrap();
    let rev2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Blob serves exact revision contents and strict headers for SVG.
    let blob_v1 = client
        .get(format!("{}/api/blob/src/lib.rs?ref={rev1}", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(blob_v1.status(), StatusCode::OK);
    assert_eq!(
        blob_v1.text().await.unwrap(),
        "pub fn one() {}\npub fn two() {}\n"
    );

    let svg_resp = client
        .get(format!("{}/api/blob/logo.svg?ref={rev2}", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(svg_resp.status(), StatusCode::OK);
    assert_eq!(svg_resp.headers()["content-type"], "image/svg+xml");
    assert_eq!(svg_resp.headers()["x-content-type-options"], "nosniff");
    assert!(svg_resp.headers().contains_key("content-security-policy"));

    // Path traversal (backslash-normalized, symlink escape, flag-like ref) and VCS metadata files are rejected.
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hosts", root.join("outside.txt")).unwrap();
    #[cfg(unix)]
    {
        let symlink_blob = client
            .get(format!("{}/api/blob/outside.txt?ref=working", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(symlink_blob.status(), StatusCode::BAD_REQUEST);
    }

    let bad_blob = client
        .get(format!(
            "{}/api/blob/..%5Cetc%5Cpasswd?ref=working",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_blob.status(), StatusCode::BAD_REQUEST);

    let flag_ref_blob = client
        .get(format!("{}/api/blob/src/lib.rs?ref=--help", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(flag_ref_blob.status(), StatusCode::BAD_REQUEST);

    let bad_git = client
        .get(format!("{}/api/blob/.git/config?ref=working", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_git.status(), StatusCode::BAD_REQUEST);

    // Line-count returns exact old and new counts and handles added files gracefully.
    let counts: tellit_types::LineCountResponse = client
        .get(format!(
            "{}/api/line-count/src/lib.rs?oldRef={rev1}&newRef={rev2}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(counts.old_line_count, Some(2));
    assert_eq!(counts.new_line_count, Some(3));

    let added_counts: tellit_types::LineCountResponse = client
        .get(format!(
            "{}/api/line-count/logo.svg?oldRef={rev1}&newRef={rev2}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(added_counts.old_line_count, Some(0));
    assert_eq!(added_counts.new_line_count, Some(1));

    // Editor endpoint blocks traversal and shell interpreters.
    let traversal_editor = client
        .post(format!("{}/api/open-in-editor", server.url))
        .json(&tellit_types::OpenInEditorRequest {
            file_path: String::from("../secret.rs"),
            line: Some(1),
            editor: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(traversal_editor.status(), StatusCode::BAD_REQUEST);

    let shell_editor = client
        .post(format!("{}/api/open-in-editor", server.url))
        .json(&tellit_types::OpenInEditorRequest {
            file_path: String::from("src/lib.rs"),
            line: Some(2),
            editor: Some(tellit_types::EditorSpecRequest {
                id: Some(String::from("custom")),
                command: Some(String::from("bash")),
                args_template: Some(String::from("-c echo")),
            }),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(shell_editor.status(), StatusCode::BAD_REQUEST);

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn user_settings_get_and_put_persist_and_validate_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("tellit").join("config.json");
    let config = ServerConfig::new(dir.path().to_path_buf())
        .with_port(Some(0))
        .with_keep_alive(true)
        .with_quiet(true)
        .with_user_config_path(Some(cfg_path.clone()));
    let server = start_server(config).await.unwrap();
    let client = reqwest::Client::new();

    // Missing config file yields version 1 with empty client object.
    let initial: serde_json::Value = client
        .get(format!("{}/api/user-settings", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial, serde_json::json!({ "version": 1, "client": {} }));

    // PUT persists and shallow-merges client keys onto disk.
    let put_resp: serde_json::Value = client
        .put(format!("{}/api/user-settings", server.url))
        .json(&serde_json::json!({
            "client": {
                "appearance": { "theme": "light", "fontSize": 15 },
                "preserved": "yes"
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(put_resp["client"]["preserved"], "yes");
    assert_eq!(put_resp["client"]["appearance"]["theme"], "light");

    let merge_resp: serde_json::Value = client
        .put(format!("{}/api/user-settings", server.url))
        .json(&serde_json::json!({
            "client": {
                "appearance": { "theme": "dark", "fontSize": 16 }
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(merge_resp["client"]["preserved"], "yes");
    assert_eq!(merge_resp["client"]["appearance"]["fontSize"], 16);

    let on_disk: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
    assert_eq!(on_disk, merge_resp);

    // Non-object client patch returns 400 Bad Request.
    let bad = client
        .put(format!("{}/api/user-settings", server.url))
        .json(&serde_json::json!({ "client": "invalid" }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    server.shutdown();
    server.wait().await.unwrap();
}

fn gunzip_bytes(compressed: &[u8]) -> Vec<u8> {
    let mut decoder = GzDecoder::new(compressed);
    let mut out = Vec::new();
    decoder
        .read_to_end(&mut out)
        .expect("response body must be valid gzip");
    out
}

fn header_str(resp: &reqwest::Response, name: reqwest::header::HeaderName) -> Option<&str> {
    resp.headers().get(name).and_then(|v| v.to_str().ok())
}

#[tokio::test]
async fn gzip_compression_applies_to_json_and_static_assets_and_respects_accept_encoding() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "pub fn alpha() -> i32 { 1 }\npub fn beta() -> i32 { 2 }\n".repeat(40),
    )
    .unwrap();
    run_jj_test(root, &["describe", "-m", "feat: add compressible source"]);
    let commit_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let web_dir = root.join("web");
    fs::create_dir_all(&web_dir).unwrap();
    let wasm_payload = [b"\0asm\x01\x00\x00\x00".as_slice(), &vec![b'A'; 32 * 1024]].concat();
    let js_payload = "export function renderDiff() { return 'tellit'; }\n".repeat(20);
    let css_payload = ".diff-card { contain: content; color: #eee; }\n".repeat(20);
    let png_payload = [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0x42u8; 4096]].concat();

    fs::write(
        web_dir.join("tellit-ui-8aaef9e7a356ea33_bg.wasm"),
        &wasm_payload,
    )
    .unwrap();
    fs::write(web_dir.join("tellit-ui-8aaef9e7a356ea33.js"), &js_payload).unwrap();
    fs::write(web_dir.join("styles-0123456789abcdef.css"), &css_payload).unwrap();
    fs::write(web_dir.join("preview.png"), &png_payload).unwrap();

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_web_dir(Some(web_dir))
            .with_keep_alive(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Large WASM (> 16 KiB spawn_blocking threshold), JS, CSS, and diff JSON compress with gzip.
    let wasm_resp = client
        .get(format!("{}/tellit-ui-8aaef9e7a356ea33_bg.wasm", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "br, gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(wasm_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&wasm_resp, reqwest::header::CONTENT_ENCODING),
        Some("gzip")
    );
    assert_eq!(
        header_str(&wasm_resp, reqwest::header::VARY),
        Some("accept-encoding")
    );
    let wasm_wire = wasm_resp.bytes().await.unwrap();
    assert!(wasm_wire.len() < wasm_payload.len());
    assert_eq!(gunzip_bytes(&wasm_wire), wasm_payload);

    let js_resp = client
        .get(format!("{}/tellit-ui-8aaef9e7a356ea33.js", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&js_resp, reqwest::header::CONTENT_ENCODING),
        Some("gzip")
    );
    let js_wire = js_resp.bytes().await.unwrap();
    assert_eq!(
        String::from_utf8(gunzip_bytes(&js_wire)).unwrap(),
        js_payload
    );

    let css_resp = client
        .get(format!("{}/styles-0123456789abcdef.css", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&css_resp, reqwest::header::CONTENT_ENCODING),
        Some("gzip")
    );
    let css_wire = css_resp.bytes().await.unwrap();
    assert_eq!(
        String::from_utf8(gunzip_bytes(&css_wire)).unwrap(),
        css_payload
    );

    let diff_resp = client
        .get(format!("{}/api/jj/diff?target={commit_oid}", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip, deflate")
        .send()
        .await
        .unwrap();
    assert_eq!(diff_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&diff_resp, reqwest::header::CONTENT_ENCODING),
        Some("gzip")
    );
    assert_eq!(
        header_str(&diff_resp, reqwest::header::VARY),
        Some("accept-encoding")
    );
    let diff_wire = diff_resp.bytes().await.unwrap();
    let diff_json = gunzip_bytes(&diff_wire);
    assert!(diff_wire.len() < diff_json.len());
    let parsed_diff: JjDiffResponse = serde_json::from_slice(&diff_json).unwrap();
    assert_eq!(parsed_diff.commit, commit_oid);

    // Without Accept-Encoding or with gzip;q=0, responses stay uncompressed while advertising Vary.
    let plain_js = client
        .get(format!("{}/tellit-ui-8aaef9e7a356ea33.js", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&plain_js, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(
        header_str(&plain_js, reqwest::header::VARY),
        Some("accept-encoding")
    );
    assert_eq!(plain_js.text().await.unwrap(), js_payload);

    let rejected_gzip = client
        .get(format!("{}/tellit-ui-8aaef9e7a356ea33.js", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip;q=0, *;q=1")
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&rejected_gzip, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(rejected_gzip.text().await.unwrap(), js_payload);

    // HEAD responses on compressible routes preserve `Vary: accept-encoding` without compressing.
    let head_js = client
        .head(format!("{}/tellit-ui-8aaef9e7a356ea33.js", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(head_js.status(), StatusCode::OK);
    assert_eq!(
        header_str(&head_js, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(
        header_str(&head_js, reqwest::header::VARY),
        Some("accept-encoding")
    );

    // Already-compressed image formats must never be gzipped.
    let png_resp = client
        .get(format!("{}/preview.png", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&png_resp, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(
        png_resp.bytes().await.unwrap().as_ref(),
        png_payload.as_slice()
    );

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn sse_endpoints_stream_uncompressed_when_client_accepts_gzip() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn init() {}\n").unwrap();
    run_jj_test(root, &["describe", "-m", "init"]);
    let commit_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_heartbeat_timings(Duration::from_millis(25), Duration::from_millis(25)),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // `/api/heartbeat` must not compress or buffer even when `Accept-Encoding: gzip` is requested.
    let mut hb_resp = client
        .get(format!("{}/api/heartbeat", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip, deflate, br")
        .send()
        .await
        .unwrap();
    assert_eq!(hb_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&hb_resp, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(
        header_str(&hb_resp, reqwest::header::CACHE_CONTROL),
        Some("no-cache, no-transform")
    );
    let mut hb_events = Vec::new();
    while hb_events.len() < 2 {
        let chunk = tokio::time::timeout(Duration::from_secs(2), hb_resp.chunk())
            .await
            .expect("heartbeat SSE stream timed out under Accept-Encoding: gzip")
            .unwrap()
            .expect("heartbeat SSE stream closed prematurely");
        hb_events.extend(extract_sse_data_lines(&String::from_utf8_lossy(&chunk)));
    }
    assert_eq!(hb_events[0], HeartbeatEvent::Connected);
    assert_eq!(hb_events[1], HeartbeatEvent::Ping);

    // `/api/watch` must also stream uncompressed and deliver live events immediately.
    let mut watch_resp = client
        .get(format!("{}/api/watch", server.url))
        .header(reqwest::header::ACCEPT_ENCODING, "gzip, deflate, br")
        .send()
        .await
        .unwrap();
    assert_eq!(watch_resp.status(), StatusCode::OK);
    assert_eq!(
        header_str(&watch_resp, reqwest::header::CONTENT_ENCODING),
        None
    );
    assert_eq!(
        header_str(&watch_resp, reqwest::header::CACHE_CONTROL),
        Some("no-cache, no-transform")
    );
    let first_watch = tokio::time::timeout(Duration::from_secs(2), watch_resp.chunk())
        .await
        .expect("watch SSE stream timed out under Accept-Encoding: gzip")
        .unwrap()
        .unwrap();
    assert_eq!(
        extract_watch_events(&String::from_utf8_lossy(&first_watch)),
        vec![WatchEvent::Connected]
    );

    let comment_status = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: commit_oid,
            anchor_commit_id: None,
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("stream check"),
        })
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(comment_status, StatusCode::OK);

    let second_watch = tokio::time::timeout(Duration::from_secs(2), watch_resp.chunk())
        .await
        .expect("watch CommentsChanged timed out under Accept-Encoding: gzip")
        .unwrap()
        .unwrap();
    assert!(
        extract_watch_events(&String::from_utf8_lossy(&second_watch))
            .contains(&WatchEvent::CommentsChanged)
    );

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn cache_control_headers_distinguish_hashed_assets_commit_oids_and_mutable_refs() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn v1() {}\n").unwrap();
    run_jj_test(root, &["describe", "-m", "v1"]);
    let rev1 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "v2"]);
    fs::write(root.join("src/lib.rs"), "pub fn v2() {}\n").unwrap();
    run_jj_test(root, &["bookmark", "create", "feat-branch", "-r", "@"]);
    let rev2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    let change2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    assert_eq!(rev1.len(), 40);
    assert_eq!(rev2.len(), 40);

    let web_dir = root.join("web");
    fs::create_dir_all(&web_dir).unwrap();
    fs::write(web_dir.join("index.html"), "<!doctype html><html></html>").unwrap();
    fs::write(
        web_dir.join("tellit-ui-8aaef9e7a356ea33_bg.wasm"),
        b"\0asm\x01\x00\x00\x00",
    )
    .unwrap();
    fs::write(web_dir.join("tellit-ui-8aaef9e7a356ea33.js"), "export {};").unwrap();
    fs::write(web_dir.join("styles-0123456789abcdef.css"), "body{}").unwrap();
    fs::write(web_dir.join("favicon.svg"), "<svg/>").unwrap();
    fs::write(web_dir.join("app.js"), "export {};").unwrap();

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_web_dir(Some(web_dir))
            .with_keep_alive(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Static assets: HTML is no-store, content-hashed assets are immutable, unhashed assets are no-cache.
    let index_resp = client
        .get(format!("{}/index.html", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(
        header_str(&index_resp, reqwest::header::CACHE_CONTROL),
        Some("no-cache, no-store, must-revalidate")
    );
    for hashed in [
        "/tellit-ui-8aaef9e7a356ea33_bg.wasm",
        "/tellit-ui-8aaef9e7a356ea33.js",
        "/styles-0123456789abcdef.css",
    ] {
        let resp = client
            .get(format!("{}{hashed}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(&resp, reqwest::header::CACHE_CONTROL),
            Some("public, max-age=31536000, immutable"),
            "expected immutable cache header for {hashed}"
        );
    }
    for unhashed in ["/favicon.svg", "/app.js"] {
        let resp = client
            .get(format!("{}{unhashed}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            header_str(&resp, reqwest::header::CACHE_CONTROL),
            Some("no-cache"),
            "expected no-cache header for {unhashed}"
        );
    }

    // Immutable commit-OID-addressed diff, blob, and line-count responses get private immutable caching.
    for immutable_api in [
        format!("/api/jj/diff?target={rev2}"),
        format!("/api/jj/diff?target={rev2}&base={rev1}"),
        format!("/api/blob/src/lib.rs?ref={rev2}"),
        format!("/api/line-count/src/lib.rs?oldRef={rev1}&newRef={rev2}"),
    ] {
        let resp = client
            .get(format!("{}{immutable_api}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed {immutable_api}");
        assert_eq!(
            header_str(&resp, reqwest::header::CACHE_CONTROL),
            Some("private, max-age=31536000, immutable"),
            "expected private immutable cache header for {immutable_api}"
        );
    }

    // Mutable refs (`@`, bookmarks, short prefixes, `working`), fallback line counts on
    // non-existent 40-hex commit OIDs, and mutable endpoints stay no-cache, no-store.
    let short_rev2 = &rev2[..12];
    let missing_oid = "ffffffffffffffffffffffffffffffffffffffff";
    for mutable_api in [
        String::from("/api/jj/diff?target=@"),
        String::from("/api/jj/diff?target=feat-branch"),
        format!("/api/jj/diff?target={short_rev2}"),
        format!("/api/jj/diff?target={rev2}&base=@-"),
        String::from("/api/blob/src/lib.rs?ref=@"),
        String::from("/api/blob/src/lib.rs?ref=working"),
        String::from("/api/blob/src/lib.rs?ref=feat-branch"),
        format!("/api/line-count/src/lib.rs?oldRef=@-&newRef={rev2}"),
        format!("/api/line-count/src/lib.rs?oldRef={missing_oid}&newRef={rev2}"),
        String::from("/api/jj/status"),
        String::from("/api/jj/changes"),
        format!("/api/jj/changes/{change2}/commits"),
        format!("/api/jj/comments?target={rev2}"),
        String::from("/api/user-settings"),
    ] {
        let resp = client
            .get(format!("{}{mutable_api}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "failed {mutable_api}");
        assert_eq!(
            header_str(&resp, reqwest::header::CACHE_CONTROL),
            Some("no-cache, no-store"),
            "expected no-cache, no-store header for {mutable_api}"
        );
    }

    server.shutdown();
    server.wait().await.unwrap();
}

async fn wait_for_watch_event(
    resp: &mut reqwest::Response,
    expected: WatchEvent,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, resp.chunk()).await {
            Ok(Ok(Some(chunk))) => {
                if extract_watch_events(&String::from_utf8_lossy(&chunk)).contains(&expected) {
                    return true;
                }
            }
            Ok(Ok(None)) | Err(_) => return false,
            Ok(Err(err)) => panic!("watch stream read error: {err}"),
        }
    }
    false
}

#[tokio::test]
async fn watch_targets_only_diffed_files_handles_atomic_saves_store_and_jj_op_refresh() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("unrelated/deep")).unwrap();
    fs::create_dir_all(root.join("target/debug")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join("src/unrelated.rs"), "pub fn untouched() {}\n").unwrap();
    fs::write(root.join("unrelated/deep/file.txt"), "base\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);

    // Working copy (`@`) modifies only `src/main.rs`.
    run_jj_test(root, &["new", "-m", "feat: edit main only"]);
    fs::write(
        root.join("src/main.rs"),
        "fn main() { println!(\"v1\"); }\n",
    )
    .unwrap();
    run_jj_test(root, &["status"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true),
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
    assert!(
        wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::Connected,
            Duration::from_secs(2)
        )
        .await,
        "expected initial Connected event on /api/watch"
    );

    // Fetch working-copy diff so the targeted watch set is synchronized.
    let diff_status = client
        .get(format!("{}/api/jj/diff?target=@", server.url))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(diff_status, StatusCode::OK);
    // Allow the watch task a moment to apply the updated watch set.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Edits to `target/`, untouched nested directories, and untracked siblings inside the
    //    watched `src/` directory must NOT emit `WorkingTree` reload events.
    fs::write(root.join("target/debug/build.out"), "artifact\n").unwrap();
    fs::write(root.join("unrelated/deep/file.txt"), "changed\n").unwrap();
    fs::write(
        root.join("src/unrelated.rs"),
        "pub fn untouched() { /* edit */ }\n",
    )
    .unwrap();
    let unexpected = tokio::time::timeout(Duration::from_millis(600), watch_resp.chunk()).await;
    assert!(
        unexpected.is_err(),
        "edits to unrelated dirs or sibling files must not trigger watch events"
    );

    // 2. Atomic editor save (write temp file + rename) on diffed `src/main.rs` emits WorkingTree.
    let tmp_path = root.join("src/.main.rs.tmp");
    fs::write(&tmp_path, "fn main() { println!(\"atomic\"); }\n").unwrap();
    fs::rename(&tmp_path, root.join("src/main.rs")).unwrap();
    assert!(
        wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::Reload {
                source: WatchSource::WorkingTree,
            },
            Duration::from_secs(3),
        )
        .await,
        "atomic rename save on diffed file must emit WorkingTree reload"
    );

    // 3. External `.tellit/` creation and subsequent nested edits emit CommentsChanged.
    let ext_thread = root.join(".tellit/ext/commit/thread.json");
    fs::create_dir_all(ext_thread.parent().unwrap()).unwrap();
    fs::write(&ext_thread, "{}\n").unwrap();
    assert!(
        wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::CommentsChanged,
            Duration::from_secs(3),
        )
        .await,
        "creating .tellit/ store on disk must emit CommentsChanged"
    );

    fs::write(&ext_thread, "{\"updated\":true}\n").unwrap();
    assert!(
        wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::CommentsChanged,
            Duration::from_secs(3),
        )
        .await,
        "modifying nested file inside .tellit/ must emit CommentsChanged"
    );

    // 4. Adding a new file in a new directory and snapshotting via `jj` emits JjOp AND refreshes
    //    the watched diffed-file set without any `/api/jj/diff` call.
    fs::create_dir_all(root.join("extra")).unwrap();
    fs::write(root.join("extra/added.rs"), "pub fn added() {}\n").unwrap();
    run_jj_test(root, &["status"]);
    assert!(
        wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::Reload {
                source: WatchSource::JjOp,
            },
            Duration::from_secs(3),
        )
        .await,
        "jj op_heads update must emit JjOp reload"
    );

    // Wait briefly for the post-JjOp background `jj diff --name-only` refresh, then edit the newly
    // diffed file and confirm WorkingTree fires.
    let mut saw_refreshed_working = false;
    for attempt in 0..5 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        fs::write(
            root.join("extra/added.rs"),
            format!("pub fn added() -> usize {{ {attempt} }}\n"),
        )
        .unwrap();
        if wait_for_watch_event(
            &mut watch_resp,
            WatchEvent::Reload {
                source: WatchSource::WorkingTree,
            },
            Duration::from_millis(700),
        )
        .await
        {
            saw_refreshed_working = true;
            break;
        }
    }
    assert!(
        saw_refreshed_working,
        "post-JjOp refresh must watch newly added working-copy diffed files"
    );

    drop(watch_resp);
    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn two_phase_diff_summary_per_file_endpoint_and_blob_head_content_length() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/mod_a.rs"),
        "pub fn alpha() -> i32 {\n    1\n}\n",
    )
    .unwrap();
    fs::write(
        root.join("src/old_name.rs"),
        "pub fn moved() -> &'static str {\n    \"old\"\n}\n",
    )
    .unwrap();
    fs::write(root.join("src/removed.rs"), "pub fn bye() {}\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base commit"]);
    let base_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "feature commit with multi-file diff"]);
    fs::write(
        root.join("src/mod_a.rs"),
        "pub fn alpha() -> i32 {\n    1\n}\npub fn beta() -> i32 {\n    2\n}\npub fn gamma() -> i32 {\n    3\n}\n",
    )
    .unwrap();
    fs::remove_file(root.join("src/old_name.rs")).unwrap();
    fs::write(
        root.join("src/new_name.rs"),
        "pub fn moved() -> &'static str {\n    \"new\"\n}\n",
    )
    .unwrap();
    fs::remove_file(root.join("src/removed.rs")).unwrap();
    let target_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_eq!(base_oid.len(), 40);
    assert_eq!(target_oid.len(), 40);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 1. Summary mode triggers when total diff lines exceed `summaryThreshold`.
    let summary_http = client
        .get(format!(
            "{}/api/jj/diff?target={target_oid}&summaryThreshold=3",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(summary_http.status(), StatusCode::OK);
    assert_eq!(
        summary_http.headers()["cache-control"],
        "private, max-age=31536000, immutable"
    );
    let summary: tellit_types::JjDiffResponse = summary_http.json().await.unwrap();
    assert_eq!(summary.files[0].path, "Commit Message");
    assert!(summary.files[0].chunks_loaded);
    assert!(!summary.files[0].chunks.is_empty());

    let mod_summary = summary
        .files
        .iter()
        .find(|f| f.path == "src/mod_a.rs")
        .unwrap();
    assert!(!mod_summary.chunks_loaded);
    assert!(mod_summary.chunks.is_empty());
    assert!(mod_summary.additions >= 6);

    let renamed_summary = summary
        .files
        .iter()
        .find(|f| f.path == "src/new_name.rs")
        .unwrap();
    assert!(!renamed_summary.chunks_loaded);
    assert_eq!(renamed_summary.status, tellit_types::FileStatus::Renamed);
    assert_eq!(renamed_summary.old_path.as_deref(), Some("src/old_name.rs"));

    let deleted_summary = summary
        .files
        .iter()
        .find(|f| f.path == "src/removed.rs")
        .unwrap();
    assert!(!deleted_summary.chunks_loaded);
    assert_eq!(deleted_summary.status, tellit_types::FileStatus::Deleted);
    assert_eq!(deleted_summary.deletions, 1);

    // 2. Per-file endpoint hydrates from raw cache (normal, renamed, deleted, Commit Message)
    //    with immutable OID caching, mutable ref no-store, 404 on missing, and 400 on traversal.
    let mod_http = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/mod_a.rs",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(mod_http.status(), StatusCode::OK);
    assert_eq!(
        mod_http.headers()["cache-control"],
        "private, max-age=31536000, immutable"
    );
    let mod_file: tellit_types::DiffFile = mod_http.json().await.unwrap();
    assert!(mod_file.chunks_loaded);
    assert!(!mod_file.chunks.is_empty());
    assert_eq!(mod_file.additions, mod_summary.additions);

    let renamed_file: tellit_types::DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/new_name.rs",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(renamed_file.chunks_loaded);
    assert_eq!(renamed_file.status, tellit_types::FileStatus::Renamed);
    assert_eq!(renamed_file.old_path.as_deref(), Some("src/old_name.rs"));

    let deleted_file: tellit_types::DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/removed.rs",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(deleted_file.chunks_loaded);
    assert_eq!(deleted_file.status, tellit_types::FileStatus::Deleted);
    assert!(!deleted_file.chunks.is_empty());

    let msg_file: tellit_types::DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=Commit%20Message",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(msg_file.path, "Commit Message");
    assert!(msg_file.chunks_loaded);
    assert!(!msg_file.chunks.is_empty());

    // Mutable ref `@` must never receive immutable Cache-Control.
    let mutable_file_http = client
        .get(format!(
            "{}/api/jj/diff/file?target=@&path=src/mod_a.rs",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(mutable_file_http.status(), StatusCode::OK);
    assert_eq!(
        mutable_file_http.headers()["cache-control"],
        "no-cache, no-store"
    );

    let missing_resp = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/does_not_exist.rs",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

    let traversal_resp = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=../outside.rs",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(traversal_resp.status(), StatusCode::BAD_REQUEST);

    // 3. `eager=true` promotes cached raw diff to full parsed diff with `chunks_loaded: true`.
    let eager_diff: tellit_types::JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={target_oid}&eager=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(eager_diff.files.iter().all(|f| f.chunks_loaded));
    assert!(
        eager_diff
            .files
            .iter()
            .find(|f| f.path == "src/mod_a.rs")
            .is_some_and(|f| !f.chunks.is_empty())
    );

    // 4. `HEAD /api/blob/{*path}` returns exact Content-Length without a response body.
    let expected_bytes = fs::read(root.join("src/mod_a.rs")).unwrap();
    let head_blob = client
        .head(format!(
            "{}/api/blob/src/mod_a.rs?ref={target_oid}",
            server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(head_blob.status(), StatusCode::OK);
    assert_eq!(
        head_blob.headers()["content-length"],
        expected_bytes.len().to_string()
    );
    assert!(head_blob.bytes().await.unwrap().is_empty());

    server.shutdown();
    server.wait().await.unwrap();

    // 5. Cold per-file fallback (fresh server with empty caches) works directly via `jj diff --git -- <path>`.
    let cold_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();

    let cold_mod: tellit_types::DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/mod_a.rs",
            cold_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cold_mod.chunks_loaded);
    assert!(!cold_mod.chunks.is_empty());

    let cold_msg: tellit_types::DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=Commit%20Message",
            cold_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cold_msg.path, "Commit Message");
    assert!(cold_msg.chunks_loaded);

    let cold_missing = client
        .get(format!(
            "{}/api/jj/diff/file?target={target_oid}&path=src/never_existed.rs",
            cold_server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cold_missing.status(), StatusCode::NOT_FOUND);

    cold_server.shutdown();
    cold_server.wait().await.unwrap();
}

#[tokio::test]
async fn spa_change_and_file_routes_serve_index_html_without_masking_404s() {
    let temp = tempfile::tempdir().unwrap();
    let web_dir = temp.path().join("web");
    fs::create_dir_all(&web_dir).unwrap();
    let html_body =
        "<!doctype html><html><head><title>tellit-spa-test</title></head><body></body></html>";
    fs::write(web_dir.join("index.html"), html_body).unwrap();

    let server = start_server(
        ServerConfig::new(temp.path().to_path_buf())
            .with_port(Some(0))
            .with_web_dir(Some(web_dir))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    for route_path in [
        "/c",
        "/c/",
        "/c/ysxkykzrroro",
        "/c/ysxkykzrroro/file/COMMIT_MSG",
        "/c/ysxkykzrroro/file/src/server.rs",
        "/c/ysxkykzrroro/file/docs/my%20file%20%231.md?target=abc123&base=def456",
    ] {
        let resp = client
            .get(format!("{}{route_path}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "SPA route {route_path} must return 200 OK"
        );
        assert_eq!(
            header_str(&resp, reqwest::header::CONTENT_TYPE),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(
            header_str(&resp, reqwest::header::CACHE_CONTROL),
            Some("no-cache, no-store, must-revalidate")
        );
        assert_eq!(resp.text().await.unwrap(), html_body);
    }

    // Unknown API paths and missing non-`/c/` static assets must continue returning 404.
    for missing_path in ["/api/nonexistent", "/missing-asset.js", "/other/src/lib.rs"] {
        let resp = client
            .get(format!("{}{missing_path}", server.url))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "Missing route {missing_path} must return 404"
        );
    }

    server.shutdown();
    server.wait().await.unwrap();
}

#[tokio::test]
async fn jj_parent_diff_comments_include_base_commit_old_threads_alongside_head_new_threads() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(
        root.join("docs/guide.md"),
        "# Guide\n\nOld paragraph to remove.\n\nKeep this.\n",
    )
    .unwrap();
    run_jj_test(root, &["describe", "-m", "docs: add guide"]);
    let parent_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "docs: update guide"]);
    fs::write(
        root.join("docs/guide.md"),
        "# Guide\n\nNew replacement paragraph.\n\nKeep this.\n",
    )
    .unwrap();
    let head_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(parent_commit, head_commit);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Anchor a left-side deletion comment on the child commit (anchored to parent_commit) and an
    // addition comment on the child commit, plus a separate comment authored directly on parent.
    let base_created: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit.clone(),
            anchor_commit_id: Some(parent_commit.clone()),
            file_path: String::from("docs/guide.md"),
            line_range: Some(LineRangeSpec { start: 3, end: 3 }),
            content: String::from("Why remove the old paragraph?"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let head_created: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit.clone(),
            anchor_commit_id: None,
            file_path: String::from("docs/guide.md"),
            line_range: Some(LineRangeSpec { start: 3, end: 3 }),
            content: String::from("Nice replacement."),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let parent_own_created: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: parent_commit.clone(),
            anchor_commit_id: None,
            file_path: String::from("docs/guide.md"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("Parent-only note."),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Child's parent-diff query returns only child-owned threads: the anchored deletion thread as
    // `Old` (with `originated_commit_id = Some(head_commit)`) and the addition thread as `New`,
    // never leaking `parent_own_created` from the parent change.
    let comments_resp: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={head_commit}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(comments_resp.threads.len(), 2);

    let old_thread = comments_resp
        .threads
        .iter()
        .find(|t| t.id == base_created.thread_id)
        .expect("anchored deletion thread must be returned for child parent diff");
    assert_eq!(old_thread.side, CommentSide::Old);
    assert_eq!(old_thread.commit_id, parent_commit);
    assert_eq!(
        old_thread.originated_commit_id.as_deref(),
        Some(head_commit.as_str())
    );
    assert_eq!(old_thread.comments, vec!["Why remove the old paragraph?"]);

    let new_thread = comments_resp
        .threads
        .iter()
        .find(|t| t.id == head_created.thread_id)
        .expect("head-commit thread must be returned for parent diff");
    assert_eq!(new_thread.side, CommentSide::New);
    assert_eq!(new_thread.commit_id, head_commit);
    assert_eq!(new_thread.originated_commit_id, None);
    assert_eq!(new_thread.comments, vec!["Nice replacement."]);

    // Parent change sees only its own thread and never receives child's deletion comment.
    let parent_resp: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={parent_commit}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(parent_resp.threads.len(), 1);
    assert_eq!(parent_resp.threads[0].id, parent_own_created.thread_id);
    assert_eq!(parent_resp.threads[0].side, CommentSide::New);

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies anchored left-side comments stay isolated to their originating change across change
/// counts, evolog commits, explicit cross-change interdiffs, same-change evolog interdiffs, and
/// parent rebases including renamed `old_path` files.
#[tokio::test]
async fn jj_anchored_comments_preserve_isolation_counts_evolog_and_old_side_across_interdiffs_and_rebase()
 {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("docs")).unwrap();
    fs::write(root.join("docs/guide.md"), "# Guide\n\nKeep line.\n").unwrap();
    fs::write(
        root.join("docs/old_name.md"),
        "Line 1\nDeleted line from rename\nLine 3\n",
    )
    .unwrap();
    run_jj_test(root, &["describe", "-m", "docs: parent"]);
    let parent_change = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let parent_commit_1 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "docs: child rename"]);
    fs::remove_file(root.join("docs/old_name.md")).unwrap();
    fs::write(root.join("docs/new_name.md"), "Line 1\nLine 3\n").unwrap();
    fs::write(root.join("docs/guide.md"), "# Guide\n\nChild edit v1.\n").unwrap();
    let child_change = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let child_commit_1 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 1. Post an anchored left-side comment on child's renamed `old_path` anchored to parent A1.
    let anchored_created: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: child_commit_1.clone(),
            anchor_commit_id: Some(parent_commit_1.clone()),
            file_path: String::from("docs/old_name.md"),
            line_range: Some(LineRangeSpec { start: 2, end: 2 }),
            content: String::from("Why drop this line during rename?"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Parent has 0 comments of its own: GET /api/jj/comments?target=A1 is empty.
    let parent_empty: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={parent_commit_1}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(parent_empty.threads.is_empty());

    // /api/jj/changes credits only the child (child=1, parent=0).
    let changes_resp: JjChangesResponse = client
        .get(format!("{}/api/jj/changes", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let child_entry = changes_resp
        .changes
        .iter()
        .find(|c| c.change_id == child_change)
        .expect("child change must appear in /api/jj/changes");
    let parent_entry = changes_resp
        .changes
        .iter()
        .find(|c| c.change_id == parent_change)
        .expect("parent change must appear in /api/jj/changes");
    assert_eq!(child_entry.comment_count, 1);
    assert_eq!(child_entry.unresolved_comment_count, 1);
    assert_eq!(parent_entry.comment_count, 0);
    assert_eq!(parent_entry.unresolved_comment_count, 0);

    // /api/jj/changes/<child>/commits credits child_commit_1 and never synthesizes parent_commit_1.
    let evolog_resp: JjCommitsResponse = client
        .get(format!(
            "{}/api/jj/changes/{child_change}/commits",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !evolog_resp
            .commits
            .iter()
            .any(|c| c.commit_id == parent_commit_1)
    );
    let child_rev_entry = evolog_resp
        .commits
        .iter()
        .find(|c| c.commit_id == child_commit_1)
        .expect("child_commit_1 must appear in evolog");
    assert_eq!(child_rev_entry.comment_count, 1);
    assert_eq!(child_rev_entry.unresolved_comment_count, 1);

    // 2. Add a comment directly on parent A1 and an unanchored comment on child B1.
    let _parent_own: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: parent_commit_1.clone(),
            anchor_commit_id: None,
            file_path: String::from("docs/guide.md"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("Parent-only comment"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let child_b1_own: CreateCommentResponse = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: child_commit_1.clone(),
            anchor_commit_id: None,
            file_path: String::from("docs/guide.md"),
            line_range: Some(LineRangeSpec { start: 3, end: 3 }),
            content: String::from("Child B1 comment"),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Explicit cross-change interdiff (?target=B1&base=A1) hides parent's comment.
    let explicit_interdiff: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={child_commit_1}&base={parent_commit_1}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(explicit_interdiff.threads.len(), 2);
    assert!(
        explicit_interdiff
            .threads
            .iter()
            .all(|t| t.change_id == child_change)
    );

    // 3. Amend child B1 -> B2 and verify same-change evolog interdiff B1..B2 keeps the A1-anchored
    //    thread on CommentSide::Old (and B1's unanchored thread on Old as well).
    fs::write(root.join("docs/guide.md"), "# Guide\n\nChild edit v2.\n").unwrap();
    let child_commit_2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(child_commit_2, child_commit_1);

    let evolog_interdiff: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={child_commit_2}&base={child_commit_1}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(evolog_interdiff.threads.len(), 2);
    let anchored_in_evolog = evolog_interdiff
        .threads
        .iter()
        .find(|t| t.id == anchored_created.thread_id)
        .expect("A1-anchored thread must appear in B1..B2 interdiff");
    assert_eq!(anchored_in_evolog.side, CommentSide::Old);
    assert_eq!(anchored_in_evolog.commit_id, parent_commit_1);
    assert_eq!(
        anchored_in_evolog.originated_commit_id.as_deref(),
        Some(child_commit_1.as_str())
    );
    assert_eq!(anchored_in_evolog.file_path, "docs/old_name.md");

    let b1_in_evolog = evolog_interdiff
        .threads
        .iter()
        .find(|t| t.id == child_b1_own.thread_id)
        .expect("B1 thread must appear in B1..B2 interdiff");
    assert_eq!(b1_in_evolog.side, CommentSide::Old);
    assert_eq!(b1_in_evolog.commit_id, child_commit_1);

    // 4. Amend parent A1 -> A2 (rebasing child B onto A2 -> B3) and verify the A1-anchored thread
    //    on renamed `docs/old_name.md` stays on CommentSide::Old while B1's thread stays New.
    run_jj_test(
        root,
        &["describe", "-r", &parent_change, "-m", "docs: parent v2"],
    );
    let parent_commit_2 = run_jj_test(
        root,
        &["log", "-r", &parent_change, "--no-graph", "-T", "commit_id"],
    );
    let child_commit_3 = run_jj_test(
        root,
        &["log", "-r", &child_change, "--no-graph", "-T", "commit_id"],
    );
    assert_ne!(parent_commit_2, parent_commit_1);
    assert_ne!(child_commit_3, child_commit_2);

    let rebased_comments: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={child_commit_3}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rebased_comments.threads.len(), 2);
    let anchored_after_rebase = rebased_comments
        .threads
        .iter()
        .find(|t| t.id == anchored_created.thread_id)
        .expect("A1-anchored thread must remain after parent rebase");
    assert_eq!(anchored_after_rebase.side, CommentSide::Old);
    assert_eq!(anchored_after_rebase.commit_id, parent_commit_1);
    assert_eq!(
        anchored_after_rebase.originated_commit_id.as_deref(),
        Some(child_commit_1.as_str())
    );
    assert_eq!(anchored_after_rebase.file_path, "docs/old_name.md");

    let b1_after_rebase = rebased_comments
        .threads
        .iter()
        .find(|t| t.id == child_b1_own.thread_id)
        .expect("B1 thread must remain after parent rebase");
    assert_eq!(b1_after_rebase.side, CommentSide::New);

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies `POST /api/jj/comments` validates `commitId` and `anchorCommitId`, returning HTTP 400
/// for blank, nonexistent, overlong, control-character, leading-dash, ambiguous-prefix, empty, and
/// multi-commit revsets without writing any `.tellit/` threads.
#[tokio::test]
async fn post_jj_comment_rejects_invalid_commit_and_anchor_ids_with_bad_request() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/lib.rs"), "pub fn init() {}\n").unwrap();
    run_jj_test(root, &["describe", "-m", "commit 0"]);
    run_jj_test(
        root,
        &["config", "set", "--repo", "revsets.short-prefixes", "all()"],
    );
    let first_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Create commits until two visible commits share the same first hex character (at most 17 by
    // pigeonhole principle over the 16-character hex alphabet) to get a deterministic ambiguous
    // 1-character commit prefix.
    let mut seen_prefixes: std::collections::HashSet<char> = std::collections::HashSet::new();
    seen_prefixes.insert(first_commit.chars().next().unwrap());
    let mut ambiguous_prefix: Option<String> = None;
    let mut second_commit = String::new();
    for idx in 1..=17 {
        run_jj_test(root, &["new", "-m", &format!("commit {idx}")]);
        let cid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
        if second_commit.is_empty() {
            second_commit = cid.clone();
        }
        let first_char = cid.chars().next().unwrap();
        if !seen_prefixes.insert(first_char) {
            ambiguous_prefix = Some(first_char.to_string());
            break;
        }
    }
    let ambiguous_prefix =
        ambiguous_prefix.expect("17 commits must produce a colliding 1-char hex prefix");
    let head_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    let invalid_revs = vec![
        String::new(),
        String::from("   "),
        String::from("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
        String::from("nonexistent-rev"),
        format!("{head_commit}0000"),
        "a".repeat(300),
        format!("{head_commit}\0"),
        format!("{head_commit}\n"),
        String::from("--help"),
        String::from("((("),
        ambiguous_prefix,
        String::from("all()"),
        format!("{first_commit} | {second_commit}"),
        String::from("none()"),
    ];

    for bad_rev in &invalid_revs {
        // Invalid `anchorCommitId` with valid `commitId` -> 400.
        let anchor_resp = client
            .post(format!("{}/api/jj/comments", server.url))
            .json(&CreateCommentRequest {
                commit_id: head_commit.clone(),
                anchor_commit_id: Some(bad_rev.clone()),
                file_path: String::from("src/lib.rs"),
                line_range: Some(LineRangeSpec { start: 1, end: 1 }),
                content: String::from("should fail"),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            anchor_resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid anchorCommitId={bad_rev:?}"
        );

        // Invalid `commitId` with no `anchorCommitId` -> 400.
        let commit_resp = client
            .post(format!("{}/api/jj/comments", server.url))
            .json(&CreateCommentRequest {
                commit_id: bad_rev.clone(),
                anchor_commit_id: None,
                file_path: String::from("src/lib.rs"),
                line_range: Some(LineRangeSpec { start: 1, end: 1 }),
                content: String::from("should fail"),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            commit_resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid commitId={bad_rev:?}"
        );
    }

    // No thread files should have been created by any rejected request.
    assert!(
        !root.join(".tellit").exists(),
        ".tellit/ must not be created when all comment requests are rejected"
    );

    // Valid request with distinct anchorCommitId succeeds with 200 OK.
    let valid_resp = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit.clone(),
            anchor_commit_id: Some(first_commit.clone()),
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("valid anchored note"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(valid_resp.status(), StatusCode::OK);

    // Same-commit anchorCommitId succeeds, omits `anchor_commit_id` on disk, and maps as New
    // with `originated_commit_id: None`.
    let head_change = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let same_anchor_resp = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit.clone(),
            anchor_commit_id: Some(head_commit.clone()),
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("same commit anchor"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(same_anchor_resp.status(), StatusCode::OK);
    let same_created: CreateCommentResponse = same_anchor_resp.json().await.unwrap();
    let stored_same_json = fs::read_to_string(
        root.join(".tellit")
            .join(&head_change)
            .join(&head_commit)
            .join(format!("{}.json", same_created.thread_id)),
    )
    .unwrap();
    assert!(!stored_same_json.contains("anchor_commit_id"));

    let head_threads: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={head_commit}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let same_thread = head_threads
        .threads
        .iter()
        .find(|t| t.id == same_created.thread_id)
        .expect("same-commit anchored thread must be returned");
    assert_eq!(same_thread.side, CommentSide::New);
    assert_eq!(same_thread.commit_id, head_commit);
    assert_eq!(same_thread.originated_commit_id, None);

    // Amend head (B1 -> B2) so `head_commit` becomes a hidden historical evolog commit, then
    // verify both anchoring B2 to hidden B1 and commenting directly on hidden B1 succeed.
    fs::write(root.join("src/lib.rs"), "pub fn init_v2() {}\n").unwrap();
    let head_commit_v2 = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    assert_ne!(head_commit_v2, head_commit);

    let anchored_hidden_resp = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit_v2.clone(),
            anchor_commit_id: Some(head_commit.clone()),
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("anchored to hidden B1"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(anchored_hidden_resp.status(), StatusCode::OK);
    let anchored_hidden: CreateCommentResponse = anchored_hidden_resp.json().await.unwrap();

    let direct_hidden_resp = client
        .post(format!("{}/api/jj/comments", server.url))
        .json(&CreateCommentRequest {
            commit_id: head_commit.clone(),
            anchor_commit_id: None,
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("direct on hidden B1"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(direct_hidden_resp.status(), StatusCode::OK);
    let direct_hidden: CreateCommentResponse = direct_hidden_resp.json().await.unwrap();

    let evolog_threads: JjCommentsResponse = client
        .get(format!(
            "{}/api/jj/comments?target={head_commit_v2}&base={head_commit}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let anchored_hidden_wire = evolog_threads
        .threads
        .iter()
        .find(|t| t.id == anchored_hidden.thread_id)
        .expect("B2 thread anchored to hidden B1 must appear in B1..B2 interdiff");
    assert_eq!(anchored_hidden_wire.side, CommentSide::Old);
    assert_eq!(anchored_hidden_wire.commit_id, head_commit);
    assert_eq!(
        anchored_hidden_wire.originated_commit_id.as_deref(),
        Some(head_commit_v2.as_str())
    );
    let direct_hidden_wire = evolog_threads
        .threads
        .iter()
        .find(|t| t.id == direct_hidden.thread_id)
        .expect("direct hidden B1 thread must appear in B1..B2 interdiff");
    assert_eq!(direct_hidden_wire.side, CommentSide::Old);
    assert_eq!(direct_hidden_wire.commit_id, head_commit);
    assert_eq!(direct_hidden_wire.originated_commit_id, None);

    server.shutdown();
    server.wait().await.unwrap();

    // Non-jj repository failures must return HTTP 500 rather than HTTP 400.
    let non_jj_dir = tempdir().unwrap();
    let non_jj_server = start_server(
        ServerConfig::new(non_jj_dir.path().to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let non_jj_resp = client
        .post(format!("{}/api/jj/comments", non_jj_server.url))
        .json(&CreateCommentRequest {
            commit_id: String::from("@"),
            anchor_commit_id: None,
            file_path: String::from("src/lib.rs"),
            line_range: Some(LineRangeSpec { start: 1, end: 1 }),
            content: String::from("should fail with 500"),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(non_jj_resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

    non_jj_server.shutdown();
    non_jj_server.wait().await.unwrap();
}

/// Verifies conflicted rebase interdiffs isolate upstream-only files via `jj interdiff`, report
/// `FileConflictState::Resolved`, emit snapshot conflict markers, and preserve conflict state
/// across summary caching, raw-cache hydration, eager upgrade, and cold per-file lookups.
#[tokio::test]
async fn jj_conflicted_rebase_interdiff_isolates_upstream_and_preserves_conflict_state() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/shared.txt"), "header\nbase value\nfooter\n").unwrap();
    fs::write(root.join("src/upstream.txt"), "upstream v1\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);
    let base_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "feat: update shared"]);
    fs::write(
        root.join("src/shared.txt"),
        "header\nfeature value\nfooter\n",
    )
    .unwrap();
    let change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let v1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Upstream modifies both the conflicting file and an unrelated file.
    run_jj_test(root, &["new", &base_commit, "-m", "upstream: diverge"]);
    fs::write(
        root.join("src/shared.txt"),
        "header\nupstream value\nfooter\n",
    )
    .unwrap();
    fs::write(root.join("src/upstream.txt"), "upstream v2\n").unwrap();
    let upstream_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Rebase feature onto upstream (producing V2_conflicted), then resolve and update the
    // commit description in V3_resolved so `jj interdiff --git` emits `JJ-COMMIT-DESCRIPTION`.
    run_jj_test(root, &["rebase", "-r", &change_id, "-d", &upstream_commit]);
    let v2_conflicted = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );
    run_jj_test(root, &["edit", &change_id]);
    fs::write(
        root.join("src/shared.txt"),
        "header\nresolved value\nfooter\n",
    )
    .unwrap();
    run_jj_test(root, &["describe", "-m", "feat: update shared (resolved)"]);
    let v3_resolved = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );

    // Configure hostile repo defaults so the test actively proves the server overrides color,
    // conflict marker style, and git path prefixes.
    run_jj_test(root, &["config", "set", "--repo", "ui.color", "always"]);
    run_jj_test(
        root,
        &["config", "set", "--repo", "ui.conflict-marker-style", "git"],
    );
    run_jj_test(
        root,
        &[
            "config",
            "set",
            "--repo",
            "diff.git.show-path-prefix",
            "false",
        ],
    );

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 0. Evolog exposes `isConflict: true` on `V2_conflicted` and `false` on `V1` and `V3_resolved`.
    let commits_raw: serde_json::Value = client
        .get(format!("{}/api/jj/changes/{change_id}/commits", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let commits_json = commits_raw["commits"]
        .as_array()
        .expect("evolog payload must include commits array");
    let v2_json = commits_json
        .iter()
        .find(|c| c["commitId"].as_str() == Some(v2_conflicted.as_str()))
        .expect("conflicted rebase revision must appear in evolog");
    assert_eq!(v2_json["isConflict"].as_bool(), Some(true));
    let v3_json = commits_json
        .iter()
        .find(|c| c["commitId"].as_str() == Some(v3_resolved.as_str()))
        .expect("resolved head must appear in evolog");
    assert_eq!(v3_json["isConflict"].as_bool(), Some(false));

    let commits_resp: JjCommitsResponse = serde_json::from_value(commits_raw).unwrap();
    let v1_evolog = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == v1_commit)
        .expect("pre-rebase commit must appear in evolog");
    let v2_evolog = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == v2_conflicted)
        .expect("conflicted rebase commit must appear in evolog");
    let v3_evolog = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == v3_resolved)
        .expect("resolved head must appear in evolog");
    assert!(!v1_evolog.is_conflict);
    assert!(v2_evolog.is_conflict);
    assert!(!v3_evolog.is_conflict);

    // 1. Summary mode on `V1 -> V3_resolved` (`ignoreRebase=true`) isolates upstream-only files,
    //    strips `jj interdiff`'s synthetic `JJ-COMMIT-DESCRIPTION` block, and marks
    //    `src/shared.txt` as `Resolved`.
    let summary_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&summaryThreshold=1",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(summary_diff.is_rebase_diff);
    assert!(summary_diff.rebase_ignored);
    assert!(summary_diff.rebase_conflict);
    assert!(
        !summary_diff
            .files
            .iter()
            .any(|f| f.path == "JJ-COMMIT-DESCRIPTION"),
        "synthetic JJ-COMMIT-DESCRIPTION block must be stripped from interdiff"
    );
    assert!(
        !summary_diff
            .files
            .iter()
            .any(|f| f.path == "src/upstream.txt"),
        "unrelated upstream file must be hidden by jj interdiff"
    );
    assert!(
        summary_diff.files[0].path == "Commit Message" && summary_diff.files[0].additions > 0,
        "virtual Commit Message entry must still reflect the description edit"
    );
    let summary_shared = summary_diff
        .files
        .iter()
        .find(|f| f.path == "src/shared.txt")
        .expect("conflicted file must appear in summary interdiff");
    assert!(!summary_shared.chunks_loaded);
    assert_eq!(
        summary_shared.conflict_state,
        Some(FileConflictState::Resolved)
    );

    // 2. Per-file hydration from `raw_diff_cache` preserves `conflict_state` and snapshot markers.
    let hydrated_file: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=src/shared.txt",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hydrated_file.chunks_loaded);
    assert_eq!(
        hydrated_file.conflict_state,
        Some(FileConflictState::Resolved)
    );
    let hydrated_text: Vec<&str> = hydrated_file
        .chunks
        .iter()
        .flat_map(|c| c.lines.iter().map(|l| l.content.as_str()))
        .collect();
    assert!(hydrated_text.iter().any(|l| l.starts_with("<<<<<<<")));
    assert!(hydrated_text.iter().any(|l| l.starts_with("+++++++")));
    assert!(hydrated_text.iter().any(|l| l.starts_with("-------")));
    assert!(hydrated_text.iter().any(|l| l.starts_with(">>>>>>>")));

    // 3. `eager=true` upgrade from `raw_diff_cache` also preserves `conflict_state` and omits
    //    `JJ-COMMIT-DESCRIPTION`.
    let eager_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&eager=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(eager_diff.rebase_ignored);
    assert!(eager_diff.rebase_conflict);
    assert!(
        !eager_diff
            .files
            .iter()
            .any(|f| f.path == "JJ-COMMIT-DESCRIPTION")
    );
    let eager_shared = eager_diff
        .files
        .iter()
        .find(|f| f.path == "src/shared.txt")
        .unwrap();
    assert!(eager_shared.chunks_loaded);
    assert_eq!(
        eager_shared.conflict_state,
        Some(FileConflictState::Resolved)
    );

    // 4. `ignoreRebase=false` includes unrelated upstream files and clears `rebase_ignored`.
    let full_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=false",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(full_diff.is_rebase_diff);
    assert!(!full_diff.rebase_ignored);
    assert!(!full_diff.rebase_conflict);
    assert!(
        full_diff.files.iter().any(|f| f.path == "src/upstream.txt"),
        "ignoreRebase=false must include upstream-only changes"
    );

    server.shutdown();
    server.wait().await.unwrap();

    // 5. Cold `get_diff_file` on a fresh server preserves `conflict_state` via `jj interdiff --types`
    //    and rejects the synthetic `JJ-COMMIT-DESCRIPTION` path with 404.
    let cold_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let cold_file: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=src/shared.txt",
            cold_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cold_file.chunks_loaded);
    assert_eq!(cold_file.conflict_state, Some(FileConflictState::Resolved));

    let cold_desc_resp = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=JJ-COMMIT-DESCRIPTION",
            cold_server.url
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(cold_desc_resp.status(), StatusCode::NOT_FOUND);

    cold_server.shutdown();
    cold_server.wait().await.unwrap();
}

/// Verifies an unresolved conflicted rebase never inherits `clean_rebase_approved` from an
/// approved revision, and parent diffs + blobs expose `Unresolved` conflict state and snapshot markers.
#[tokio::test]
async fn jj_unresolved_conflicted_rebase_blocks_clean_approval_and_marks_unresolved() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/conflict.txt"), "base\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);
    let base_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", "-m", "feat: edit conflict file"]);
    fs::write(root.join("src/conflict.txt"), "feature\n").unwrap();
    let change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let v1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", &base_commit, "-m", "upstream: conflict"]);
    fs::write(root.join("src/conflict.txt"), "upstream\n").unwrap();
    let upstream_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["rebase", "-r", &change_id, "-d", &upstream_commit]);
    let v2_conflicted = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );
    assert_ne!(v1_commit, v2_conflicted);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Approve V1 before inspecting evolog and change graph.
    let approve_resp: ApproveCommitResponse = client
        .post(format!("{}/api/jj/approve", server.url))
        .json(&ApproveCommitRequest {
            commit_id: v1_commit.clone(),
            disapprove: false,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(approve_resp.approved);

    // V2_conflicted must NOT receive `clean_rebase_approved` in evolog or change list.
    let commits_resp: JjCommitsResponse = client
        .get(format!("{}/api/jj/changes/{change_id}/commits", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let v2_entry = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == v2_conflicted)
        .expect("conflicted rebased commit must appear in evolog");
    assert!(v2_entry.is_conflict);
    assert!(!v2_entry.approved);
    assert!(
        !v2_entry.clean_rebase_approved,
        "conflicted rebase must never inherit clean_rebase_approved"
    );

    let changes_resp: JjChangesResponse = client
        .get(format!("{}/api/jj/changes?query={change_id}", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(changes_resp.changes.len(), 1);
    assert!(changes_resp.changes[0].is_conflict);
    assert!(!changes_resp.changes[0].clean_rebase_approved);

    // Interdiff `V1 -> V2_conflicted` with `ignoreRebase=true` surfaces `rebase_conflict=true`
    // even though `jj interdiff` itself is empty (no manual resolution edits yet).
    let untouched_interdiff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v2_conflicted}&base={v1_commit}&ignoreRebase=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(untouched_interdiff.is_rebase_diff);
    assert!(untouched_interdiff.rebase_ignored);
    assert!(untouched_interdiff.rebase_conflict);
    assert!(untouched_interdiff.is_empty);

    // Parent diff on V2_conflicted marks `src/conflict.txt` as `Unresolved` with snapshot markers.
    let parent_diff: JjDiffResponse = client
        .get(format!("{}/api/jj/diff?target={v2_conflicted}", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!parent_diff.is_rebase_diff);
    assert!(!parent_diff.rebase_conflict);
    let conflict_file = parent_diff
        .files
        .iter()
        .find(|f| f.path == "src/conflict.txt")
        .expect("conflicted file must appear in parent diff");
    assert_eq!(
        conflict_file.conflict_state,
        Some(FileConflictState::Unresolved)
    );
    let diff_lines: Vec<&str> = conflict_file
        .chunks
        .iter()
        .flat_map(|c| c.lines.iter().map(|l| l.content.as_str()))
        .collect();
    assert!(diff_lines.iter().any(|l| l.starts_with("<<<<<<<")));
    assert!(diff_lines.iter().any(|l| l.starts_with("+++++++")));
    assert!(diff_lines.iter().any(|l| l.starts_with("-------")));
    assert!(diff_lines.iter().any(|l| l.starts_with(">>>>>>>")));

    // Rebase onto a second conflicting upstream commit to produce `V2b_conflicted` and verify
    // comparing two conflicted revisions reports `FileConflictState::BothConflicted` (`CC`).
    run_jj_test(
        root,
        &["new", &upstream_commit, "-m", "upstream: conflict 2"],
    );
    fs::write(root.join("src/conflict.txt"), "upstream 2\n").unwrap();
    let upstream2_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);
    run_jj_test(root, &["rebase", "-r", &change_id, "-d", &upstream2_commit]);
    let v2b_conflicted = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );
    let both_conflicted_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v2b_conflicted}&base={v2_conflicted}&ignoreRebase=false",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cc_file = both_conflicted_diff
        .files
        .iter()
        .find(|f| f.path == "src/conflict.txt")
        .expect("file conflicted on both sides must appear in full diff");
    assert_eq!(
        cc_file.conflict_state,
        Some(FileConflictState::BothConflicted)
    );

    // Blob endpoint also forces snapshot conflict markers.
    let blob_text = client
        .get(format!(
            "{}/api/blob/src/conflict.txt?ref={v2_conflicted}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(blob_text.contains("<<<<<<<"));
    assert!(blob_text.contains("+++++++"));
    assert!(blob_text.contains("-------"));
    assert!(blob_text.contains(">>>>>>>"));

    server.shutdown();
    server.wait().await.unwrap();

    // Cold `get_diff_file` on parent diff of V2_conflicted also reports `Unresolved`.
    let cold_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let cold_file: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v2_conflicted}&path=src/conflict.txt",
            cold_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        cold_file.conflict_state,
        Some(FileConflictState::Unresolved)
    );

    cold_server.shutdown();
    cold_server.wait().await.unwrap();
}

/// Verifies multi-parent merge commits support rebase isolation via `jj interdiff` and carry
/// `clean_rebase_approved` across clean merge rebases.
#[tokio::test]
async fn jj_multi_parent_merge_commit_rebase_isolation_and_clean_approval() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::write(root.join("base.txt"), "base\n").unwrap();
    run_jj_test(root, &["describe", "-m", "root base"]);
    let root_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", &root_commit, "-m", "branch A"]);
    fs::write(root.join("a.txt"), "a1\n").unwrap();
    let a1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["new", &root_commit, "-m", "branch B"]);
    fs::write(root.join("b.txt"), "b1\n").unwrap();
    let b1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Merge commit M_old with 2 parents `(a1, b1)`.
    run_jj_test(root, &["new", &a1_commit, &b1_commit, "-m", "merge M"]);
    fs::write(root.join("merge.txt"), "v1\n").unwrap();
    let m_change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let m_old = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Advance branch A with an unrelated file, then rebase M onto `(a2, b1)`.
    run_jj_test(root, &["new", &a1_commit, "-m", "branch A2"]);
    fs::write(root.join("upstream_a.txt"), "up\n").unwrap();
    let a2_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(
        root,
        &[
            "rebase",
            "-r",
            &m_change_id,
            "-d",
            &a2_commit,
            "-d",
            &b1_commit,
        ],
    );
    let m_rebased = run_jj_test(
        root,
        &["log", "-r", &m_change_id, "--no-graph", "-T", "commit_id"],
    );

    // Edit `merge.txt` on the rebased merge commit to produce `M_new`.
    run_jj_test(root, &["edit", &m_change_id]);
    fs::write(root.join("merge.txt"), "v2\n").unwrap();
    run_jj_test(root, &["status"]);
    let m_new = run_jj_test(
        root,
        &["log", "-r", &m_change_id, "--no-graph", "-T", "commit_id"],
    );

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // Approving `M_old` carries `clean_rebase_approved` onto `M_rebased`, but not `M_new`.
    let approve_resp: ApproveCommitResponse = client
        .post(format!("{}/api/jj/approve", server.url))
        .json(&ApproveCommitRequest {
            commit_id: m_old.clone(),
            disapprove: false,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(approve_resp.approved);

    let commits_resp: JjCommitsResponse = client
        .get(format!(
            "{}/api/jj/changes/{m_change_id}/commits",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rebased_entry = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == m_rebased)
        .expect("rebased merge commit must appear in evolog");
    assert!(rebased_entry.clean_rebase_approved);
    let new_entry = commits_resp
        .commits
        .iter()
        .find(|c| c.commit_id == m_new)
        .expect("edited merge commit must appear in evolog");
    assert!(!new_entry.clean_rebase_approved);

    // Rebase-isolated interdiff `M_old -> M_new` hides `upstream_a.txt` and shows only `merge.txt`.
    let isolated: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={m_new}&base={m_old}&ignoreRebase=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(isolated.is_rebase_diff);
    assert!(isolated.rebase_ignored);
    assert!(!isolated.rebase_conflict);
    assert!(!isolated.files.iter().any(|f| f.path == "upstream_a.txt"));
    assert!(isolated.files.iter().any(|f| f.path == "merge.txt"));

    // With `ignoreRebase=false`, `upstream_a.txt` is shown alongside `merge.txt`.
    let full: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={m_new}&base={m_old}&ignoreRebase=false",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(full.is_rebase_diff);
    assert!(!full.rebase_ignored);
    assert!(full.files.iter().any(|f| f.path == "upstream_a.txt"));
    assert!(full.files.iter().any(|f| f.path == "merge.txt"));

    server.shutdown();
    server.wait().await.unwrap();
}

/// Verifies snapshot conflict parsing and split-hunk `--context=1000000` recovery across full
/// diffs, summary-to-file hydration, eager upgrades, cold single-file fetches, and parent-diff
/// unresolved conflicts (including description-changed interdiffs that emit
/// `JJ-COMMIT-DESCRIPTION`).
#[tokio::test]
async fn jj_diff_parses_conflict_blocks_and_recovers_split_hunks_across_all_paths() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    let mut base_lines = Vec::new();
    for i in 1..=5 {
        base_lines.push(format!("fn pre_{i}() {{}}"));
    }
    for i in 1..=15 {
        base_lines.push(format!("let base_{i} = {i};"));
    }
    for i in 1..=5 {
        base_lines.push(format!("fn post_{i}() {{}}"));
    }
    fs::write(root.join("src/split.rs"), base_lines.join("\n") + "\n").unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);
    let base_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Feature V1 edits all 15 middle lines.
    run_jj_test(root, &["new", "-m", "feat: v1"]);
    let mut feat_lines = Vec::new();
    for i in 1..=5 {
        feat_lines.push(format!("fn pre_{i}() {{}}"));
    }
    for i in 1..=15 {
        feat_lines.push(format!("let feat_{i} = {i};"));
    }
    for i in 1..=5 {
        feat_lines.push(format!("fn post_{i}() {{}}"));
    }
    fs::write(root.join("src/split.rs"), feat_lines.join("\n") + "\n").unwrap();
    let change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let v1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Upstream also edits all 15 middle lines, producing a 15-line conflict when rebased.
    run_jj_test(
        root,
        &["new", &base_commit, "-m", "upstream: rewrite 15 lines"],
    );
    let mut up_lines = Vec::new();
    for i in 1..=5 {
        up_lines.push(format!("fn pre_{i}() {{}}"));
    }
    for i in 1..=15 {
        up_lines.push(format!("let upstream_{i} = {i};"));
    }
    for i in 1..=5 {
        up_lines.push(format!("fn post_{i}() {{}}"));
    }
    fs::write(root.join("src/split.rs"), up_lines.join("\n") + "\n").unwrap();
    let upstream_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Rebase feature onto upstream -> V2 is unresolved and conflicted.
    run_jj_test(root, &["rebase", "-r", &change_id, "-d", &upstream_commit]);
    let v2_conflicted = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );

    // Resolve V2 -> V3 by keeping upstream verbatim, AND change the commit description so
    // `jj interdiff --git --context=1000000` emits a synthetic `JJ-COMMIT-DESCRIPTION` header.
    run_jj_test(root, &["edit", &change_id]);
    fs::write(root.join("src/split.rs"), up_lines.join("\n") + "\n").unwrap();
    run_jj_test(root, &["describe", "-m", "feat: v2 kept upstream"]);
    let v3_resolved = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );

    let assert_recovered_kept_upstream = |file: &DiffFile| {
        assert!(file.chunks_loaded);
        assert_eq!(file.conflict_state, Some(FileConflictState::Resolved));
        assert_eq!(file.chunks.len(), 1);
        let chunk = &file.chunks[0];
        assert_eq!(chunk.conflicts.len(), 1);
        let block = &chunk.conflicts[0];
        assert_eq!(block.outcome, ConflictOutcome::KeptUpstream);
        assert_eq!(block.conflict_index, 1);
        assert_eq!(block.conflict_total, 1);
        let up_sec = block
            .sections
            .iter()
            .find(|s| s.kind == ConflictSideKind::Upstream)
            .expect("Upstream section must exist");
        assert_eq!(up_sec.lines.len(), 15);
        assert_eq!(up_sec.lines[0].content, "let upstream_1 = 1;");
        assert_eq!(up_sec.lines[14].content, "let upstream_15 = 15;");
        assert!(
            !up_sec.lines[0].syntax_spans.is_empty(),
            "conflict section lines must receive Rust syntax highlighting"
        );
        let resolved = block.resolved.as_ref().expect("resolved lines must exist");
        assert_eq!(resolved.len(), 15);
        assert_eq!(resolved[0].content, "let upstream_1 = 1;");
        assert_eq!(resolved[0].new_line_number, 6);
        assert_eq!(resolved[14].content, "let upstream_15 = 15;");
        assert_eq!(resolved[14].new_line_number, 20);
        assert!(!resolved[0].syntax_spans.is_empty());
        for raw_line in &chunk.lines[block.line_start..block.line_end] {
            assert!(raw_line.syntax_spans.is_empty());
            assert!(raw_line.word_diff.is_empty());
        }
    };

    let client = reqwest::Client::new();

    // 1. Direct full `GET /api/jj/diff` recovers the split 15-line conflict and strips
    //    `JJ-COMMIT-DESCRIPTION`.
    let full_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let full_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true",
            full_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(full_diff.rebase_ignored);
    assert!(full_diff.rebase_conflict);
    assert!(
        !full_diff
            .files
            .iter()
            .any(|f| f.path == "JJ-COMMIT-DESCRIPTION")
    );
    let full_split = full_diff
        .files
        .iter()
        .find(|f| f.path == "src/split.rs")
        .expect("src/split.rs must appear in full diff");
    assert_recovered_kept_upstream(full_split);

    // 2. Unresolved parent-diff conflict on V2 returns an `Unresolved` `ConflictBlock`, and
    //    `GET /api/lines/src/split.rs` returns highlighted lines with empty spans on markers.
    let parent_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v2_conflicted}",
            full_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let unres_file = parent_diff
        .files
        .iter()
        .find(|f| f.path == "src/split.rs")
        .expect("src/split.rs must appear in V2 parent diff");
    assert_eq!(
        unres_file.conflict_state,
        Some(FileConflictState::Unresolved)
    );
    assert_eq!(unres_file.chunks.len(), 1);
    assert_eq!(unres_file.chunks[0].conflicts.len(), 1);
    let unres_block = &unres_file.chunks[0].conflicts[0];
    assert_eq!(unres_block.outcome, ConflictOutcome::Unresolved);
    assert_eq!(unres_block.resolved, None);
    assert!(
        unres_block
            .sections
            .iter()
            .any(|s| s.kind == ConflictSideKind::Upstream && s.lines.len() == 15)
    );

    let lines_resp: HighlightedLinesResponse = client
        .get(format!(
            "{}/api/lines/src/split.rs?ref={v2_conflicted}",
            full_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let marker_line = lines_resp
        .lines
        .iter()
        .find(|l| l.content.starts_with("<<<<<<<"))
        .expect("conflicted file lines must contain opener marker");
    assert!(marker_line.syntax_spans.is_empty());
    let code_line = lines_resp
        .lines
        .iter()
        .find(|l| l.content == "let upstream_1 = 1;")
        .expect("conflicted file lines must contain upstream code");
    assert!(!code_line.syntax_spans.is_empty());

    full_server.shutdown();
    full_server.wait().await.unwrap();

    // Override user repo config to non-default conflict/prefix settings to verify `--context=1000000`
    // recovery also forces snapshot markers and git path prefixes.
    run_jj_test(
        root,
        &[
            "config",
            "set",
            "--repo",
            "ui.conflict-marker-style",
            "diff",
        ],
    );
    run_jj_test(
        root,
        &[
            "config",
            "set",
            "--repo",
            "diff.git.show-path-prefix",
            "false",
        ],
    );

    // 3. Summary mode -> `GET /api/jj/diff/file` hydration AND `eager=true` upgrade both recover
    //    the split 15-line conflict cleanly.
    let summary_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let summary_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&summaryThreshold=1",
            summary_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let summary_split = summary_diff
        .files
        .iter()
        .find(|f| f.path == "src/split.rs")
        .unwrap();
    assert!(!summary_split.chunks_loaded);

    let hydrated_file: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=src/split.rs",
            summary_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_recovered_kept_upstream(&hydrated_file);

    let eager_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&eager=true",
            summary_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !eager_diff
            .files
            .iter()
            .any(|f| f.path == "JJ-COMMIT-DESCRIPTION")
    );
    let eager_split = eager_diff
        .files
        .iter()
        .find(|f| f.path == "src/split.rs")
        .unwrap();
    assert_recovered_kept_upstream(eager_split);

    summary_server.shutdown();
    summary_server.wait().await.unwrap();

    // 4. Cold `GET /api/jj/diff/file` on a fresh server also recovers the split 15-line conflict.
    let cold_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let cold_file: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=src/split.rs",
            cold_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_recovered_kept_upstream(&cold_file);

    cold_server.shutdown();
    cold_server.wait().await.unwrap();
}

/// Verifies deleted conflicted files (both 2-sided delete resolution and modify/delete) and
/// coexisting renamed files parse cleanly across full diffs and summary hydration.
#[tokio::test]
async fn jj_diff_handles_renamed_and_deleted_conflicted_files_during_split_hunk_recovery() {
    let repo = setup_jj_test_repo();
    let root = repo.path();

    fs::create_dir_all(root.join("src")).unwrap();
    let make_body = |prefix: &str| {
        let mut lines = Vec::new();
        for i in 1..=10 {
            lines.push(format!("fn header_{i}() {{}}"));
        }
        for i in 1..=15 {
            lines.push(format!("let {prefix}_{i} = {i};"));
        }
        for i in 1..=10 {
            lines.push(format!("fn footer_{i}() {{}}"));
        }
        lines.join("\n") + "\n"
    };

    fs::write(root.join("src/split.rs"), make_body("base")).unwrap();
    fs::write(root.join("src/doomed.rs"), "let base = 0;\n").unwrap();
    fs::write(root.join("src/old_name.rs"), make_body("stable")).unwrap();
    run_jj_test(root, &["describe", "-m", "base"]);
    let base_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Feature V1 edits both conflicted files.
    run_jj_test(root, &["new", "-m", "feat: v1"]);
    fs::write(root.join("src/split.rs"), make_body("feat")).unwrap();
    fs::write(root.join("src/doomed.rs"), "let feat = 1;\n").unwrap();
    let change_id = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "change_id"]);
    let v1_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Upstream edits both files to trigger conflicts on rebase.
    run_jj_test(root, &["new", &base_commit, "-m", "upstream"]);
    fs::write(root.join("src/split.rs"), make_body("upstream")).unwrap();
    fs::write(root.join("src/doomed.rs"), "let upstream = 2;\n").unwrap();
    let upstream_commit = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    run_jj_test(root, &["rebase", "-r", &change_id, "-d", &upstream_commit]);
    let v2_conflicted = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );
    run_jj_test(root, &["edit", &change_id]);

    // Resolve `src/split.rs` by keeping upstream (triggers split-hunk recovery), resolve
    // `src/doomed.rs` by deleting it (`C-`), and rename unconflicted `src/old_name.rs`.
    fs::write(root.join("src/split.rs"), make_body("upstream")).unwrap();
    fs::remove_file(root.join("src/doomed.rs")).unwrap();
    fs::remove_file(root.join("src/old_name.rs")).unwrap();
    fs::write(root.join("src/new_name.rs"), make_body("stable")).unwrap();
    run_jj_test(root, &["status"]);
    let v3_resolved = run_jj_test(
        root,
        &["log", "-r", &change_id, "--no-graph", "-T", "commit_id"],
    );

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 1. Direct `jj diff --from=v2_conflicted --to=v3_resolved` (`DiffRange` mode) recovers
    //    `src/split.rs`, parses deleted conflicted `src/doomed.rs`, and preserves
    //    `FileStatus::Renamed` + `old_path` on `src/new_name.rs`.
    let full_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v2_conflicted}&ignoreRebase=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let split = full_diff
        .files
        .iter()
        .find(|f| f.path == "src/split.rs")
        .expect("src/split.rs must appear in full diff");
    assert_eq!(split.conflict_state, Some(FileConflictState::Resolved));
    assert_eq!(split.chunks.len(), 1);
    assert_eq!(split.chunks[0].conflicts.len(), 1);
    assert_eq!(
        split.chunks[0].conflicts[0].outcome,
        ConflictOutcome::KeptUpstream
    );
    assert_eq!(
        split.chunks[0].conflicts[0]
            .resolved
            .as_ref()
            .unwrap()
            .len(),
        15
    );

    let deleted = full_diff
        .files
        .iter()
        .find(|f| f.path == "src/doomed.rs")
        .expect("deleted conflicted file must appear in full diff");
    assert_eq!(deleted.status, FileStatus::Deleted);
    assert_eq!(deleted.conflict_state, Some(FileConflictState::Resolved));
    assert_eq!(deleted.chunks.len(), 1);
    assert_eq!(deleted.chunks[0].conflicts.len(), 1);
    assert_eq!(
        deleted.chunks[0].conflicts[0].outcome,
        ConflictOutcome::ManualMerge
    );
    assert!(
        deleted.chunks[0].conflicts[0]
            .resolved
            .as_ref()
            .unwrap()
            .is_empty()
    );

    let renamed = full_diff
        .files
        .iter()
        .find(|f| f.path == "src/new_name.rs")
        .expect("renamed file must appear in full diff");
    assert_eq!(renamed.status, FileStatus::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some("src/old_name.rs"));
    assert_eq!(renamed.conflict_state, None);

    server.shutdown();
    server.wait().await.unwrap();

    // 2. Summary -> single-file hydration handles deleted conflicted files cleanly under interdiff.
    let summary_server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let summary_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&summaryThreshold=1",
            summary_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let summary_deleted = summary_diff
        .files
        .iter()
        .find(|f| f.path == "src/doomed.rs")
        .unwrap();
    assert!(!summary_deleted.chunks_loaded);

    let hydrated_deleted: DiffFile = client
        .get(format!(
            "{}/api/jj/diff/file?target={v3_resolved}&base={v1_commit}&ignoreRebase=true&path=src/doomed.rs",
            summary_server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hydrated_deleted.status, FileStatus::Deleted);
    assert_eq!(
        hydrated_deleted.conflict_state,
        Some(FileConflictState::Resolved)
    );
    assert_eq!(hydrated_deleted.chunks.len(), 1);
    assert_eq!(hydrated_deleted.chunks[0].conflicts.len(), 1);
    assert!(
        hydrated_deleted.chunks[0].conflicts[0]
            .resolved
            .as_ref()
            .unwrap()
            .is_empty()
    );

    summary_server.shutdown();
    summary_server.wait().await.unwrap();
}

/// Verifies `GET /api/jj/diff` returns the full untruncated `commitDescription` in single-commit
/// diffs, summary responses, eager upgrades from `raw_diff_cache`, long hunked interdiffs, and
/// empty commit descriptions.
#[tokio::test]
async fn jj_diff_preserves_full_commit_description_across_modes() {
    let dir = setup_jj_test_repo();
    let root = dir.path();

    // Base commit with a 12-line description and a small file change.
    let base_lines: Vec<String> = (1..=12).map(|n| format!("line {n}")).collect();
    let base_desc = base_lines.join("\n");
    fs::write(root.join("file.txt"), "one\ntwo\nthree\n").unwrap();
    run_jj_test(root, &["describe", "-m", &base_desc]);
    let base_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Target commit edits only line 1 and line 12 so `grouped_ops(3)` omits middle lines.
    run_jj_test(root, &["new"]);
    let mut target_lines = base_lines;
    target_lines[0] = String::from("updated title");
    target_lines[11] = String::from("updated line 12");
    let target_desc = target_lines.join("\n");
    fs::write(root.join("file.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    run_jj_test(root, &["describe", "-m", &target_desc]);
    let target_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    // Empty-description commit on top.
    run_jj_test(root, &["new"]);
    let empty_oid = run_jj_test(root, &["log", "-r", "@", "--no-graph", "-T", "commit_id"]);

    let server = start_server(
        ServerConfig::new(root.to_path_buf())
            .with_port(Some(0))
            .with_keep_alive(true)
            .with_quiet(true),
    )
    .await
    .unwrap();
    let client = reqwest::Client::new();

    // 1. Summary mode returns full `commit_description` while deferring real file chunks.
    let summary_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={target_oid}&summaryThreshold=0",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected_desc = format!("{target_desc}\n");
    assert_eq!(
        summary_diff.commit_description.as_deref(),
        Some(expected_desc.as_str())
    );
    assert_eq!(summary_diff.files[0].path, "Commit Message");
    assert!(summary_diff.files[0].chunks_loaded);
    let real_file = summary_diff
        .files
        .iter()
        .find(|f| f.path == "file.txt")
        .unwrap();
    assert!(!real_file.chunks_loaded);

    // 2. Eager upgrade from `raw_diff_cache` preserves `commit_description`.
    let eager_diff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={target_oid}&eager=true",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        eager_diff.commit_description.as_deref(),
        Some(expected_desc.as_str())
    );
    let eager_file = eager_diff
        .files
        .iter()
        .find(|f| f.path == "file.txt")
        .unwrap();
    assert!(eager_file.chunks_loaded);
    let single_cm_lines: Vec<&str> = eager_diff.files[0]
        .chunks
        .iter()
        .flat_map(|c| c.lines.iter())
        .map(|l| l.content.as_str())
        .collect();
    assert_eq!(
        single_cm_lines,
        target_lines.iter().map(String::as_str).collect::<Vec<_>>()
    );

    // 3. Interdiff omits middle lines from `files[0].chunks`, but `commit_description` stays full.
    let interdiff: JjDiffResponse = client
        .get(format!(
            "{}/api/jj/diff?target={target_oid}&base={base_oid}",
            server.url
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        interdiff.commit_description.as_deref(),
        Some(expected_desc.as_str())
    );
    assert!(interdiff.files[0].chunks.len() > 1);
    let interdiff_has_middle_line = interdiff.files[0]
        .chunks
        .iter()
        .flat_map(|c| c.lines.iter())
        .any(|l| l.content == "line 6");
    assert!(!interdiff_has_middle_line);

    // 4. Empty commit description serializes as `Some("")` rather than `None`.
    let empty_diff: JjDiffResponse = client
        .get(format!("{}/api/jj/diff?target={empty_oid}", server.url))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty_diff.commit_description.as_deref(), Some(""));

    server.shutdown();
    server.wait().await.unwrap();
}
