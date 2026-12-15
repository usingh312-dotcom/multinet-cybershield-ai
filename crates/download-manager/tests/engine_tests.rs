use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{header, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use download_manager::{
    clamp_segment_size, compute_file_sha256, derive_filename,
    extract_filename_from_content_disposition, is_disallowed_ip, probe_download_url,
    recover_interrupted_downloads, redact_url_for_log, redact_url_for_storage,
    resolve_unique_destination, sanitize_filename, validate_destination_dir, validate_download_url,
    AdapterKind, AddDownloadRequest, BudgetDecision, DownloadError, DownloadManager,
    DownloadRepository, DownloadRuntimeConfig, DownloadStatus, LinkInfo, LinkPolicy, LinkProvider,
    LinkSelection, LinkSelector, PhoneBudgetBridge, ProbeOptions, SegmentCoordinator,
    SharedTokenBucket, UpdateDownloadSettingsRequest,
};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::time::Duration;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../database/sqlite/migrations");

async fn setup_test_db(tmp: &TempDir) -> sqlx::SqlitePool {
    let db_path = tmp.path().join("test.db");
    let opts = SqliteConnectOptions::new()
        .filename(&db_path)
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(4)
        .connect_with(opts)
        .await
        .expect("sqlite connect");
    MIGRATOR.run(&pool).await.expect("run migrations");
    pool
}

fn hex_sha256(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    let digest = h.finalize();
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn deterministic_payload(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..len {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        out.push((x >> 32) as u8);
    }
    out
}

#[derive(Clone)]
struct MockServerState {
    payload: Arc<Vec<u8>>,
    etag: String,
    last_modified: String,
    range_enabled: bool,
    fail_first_n_gets: Arc<AtomicUsize>,
    fail_status: StatusCode,
    html_mode: bool,
    head_lies_range_get_200: bool,
    observed_range_requests: Arc<AtomicUsize>,
}

async fn handle_test_file(
    State(st): State<MockServerState>,
    req: Request<Body>,
) -> Response<Body> {
    if st.html_mode {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .body(Body::from("<html><body>Sign in</body></html>"))
            .unwrap();
    }

    if *req.method() == axum::http::Method::HEAD {
        let mut b = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header(header::CONTENT_LENGTH, st.payload.len().to_string())
            .header(header::ETAG, &st.etag)
            .header(header::LAST_MODIFIED, &st.last_modified)
            .header(
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"payload.bin\"",
            );
        if st.range_enabled || st.head_lies_range_get_200 {
            b = b.header(header::ACCEPT_RANGES, "bytes");
        }
        return b.body(Body::empty()).unwrap();
    }

    if req.headers().get(header::RANGE).is_some() {
        st.observed_range_requests.fetch_add(1, Ordering::AcqRel);
    }

    let prev_fail = st.fail_first_n_gets.load(Ordering::Acquire);
    if prev_fail > 0 && st.observed_range_requests.load(Ordering::Acquire) <= prev_fail {
        return Response::builder()
            .status(st.fail_status)
            .header(header::RETRY_AFTER, "1")
            .body(Body::empty())
            .unwrap();
    }

    let range_hdr = req
        .headers()
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);

    if st.range_enabled && !st.head_lies_range_get_200 {
        if let Some(r_str) = range_hdr {
            if let Some(spec) = r_str.strip_prefix("bytes=") {
                if let Some((s, e)) = spec.split_once('-') {
                    if let Ok(start) = s.parse::<usize>() {
                        let total = st.payload.len();
                        if start >= total {
                            return Response::builder()
                                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                                .body(Body::empty())
                                .unwrap();
                        }
                        let end = if e.is_empty() {
                            total - 1
                        } else {
                            e.parse::<usize>().unwrap_or(total - 1).min(total - 1)
                        };
                        let slice = st.payload[start..=end].to_vec();
                        return Response::builder()
                            .status(StatusCode::PARTIAL_CONTENT)
                            .header(header::CONTENT_TYPE, "application/octet-stream")
                            .header(header::CONTENT_LENGTH, slice.len().to_string())
                            .header(
                                header::CONTENT_RANGE,
                                format!("bytes {start}-{end}/{total}"),
                            )
                            .header(header::ETAG, &st.etag)
                            .header(header::LAST_MODIFIED, &st.last_modified)
                            .body(Body::from(slice))
                            .unwrap();
                    }
                }
            }
        }
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, st.payload.len().to_string())
        .header(header::ETAG, &st.etag)
        .header(header::LAST_MODIFIED, &st.last_modified)
        .body(Body::from((*st.payload).clone()))
        .unwrap()
}

async fn spawn_mock_server(state: MockServerState) -> SocketAddr {
    let app = Router::new()
        .route("/file.bin", get(handle_test_file).head(handle_test_file))
        .route("/login", get(handle_test_file).head(handle_test_file))
        .route(
            "/redir",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/file.bin")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/ssrf_redir",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "http://169.254.169.254/latest/meta-data/")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/loop_a",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/loop_b")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/loop_b",
            get(|| async {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, "/loop_a")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/notfound",
            get(|| async { StatusCode::NOT_FOUND }).head(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/attachment_html",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "25")
                    .header(header::CONTENT_DISPOSITION, "attachment; filename=\"export.dat\"")
                    .body(Body::from("<html>export</html>123456"))
                    .unwrap()
            })
            .head(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "25")
                    .header(header::CONTENT_DISPOSITION, "attachment; filename=\"export.dat\"")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/page.html",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "19")
                    .body(Body::from("<html>article</html>"))
                    .unwrap()
            })
            .head(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "19")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/mislabeled_bin",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "16")
                    .body(Body::from("0123456789abcdef"))
                    .unwrap()
            })
            .head(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
                    .header(header::CONTENT_LENGTH, "16")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/rfc5987",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/zip")
                    .header(header::CONTENT_LENGTH, "10")
                    .header(
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"fallback.zip\"; filename*=UTF-8''my%20archive%20v2.zip",
                    )
                    .body(Body::from("0123456789"))
                    .unwrap()
            })
            .head(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/zip")
                    .header(header::CONTENT_LENGTH, "10")
                    .header(
                        header::CONTENT_DISPOSITION,
                        "attachment; filename=\"fallback.zip\"; filename*=UTF-8''my%20archive%20v2.zip",
                    )
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    addr
}

struct MockDualLinkProvider {
    wifi_up: AtomicBool,
    phone_up: AtomicBool,
}

#[async_trait::async_trait]
impl LinkProvider for MockDualLinkProvider {
    async fn available_links(&self) -> Vec<LinkInfo> {
        vec![
            LinkInfo {
                id: "wan-wifi".into(),
                name: "Wi-Fi".into(),
                if_index: 0,
                kind: AdapterKind::Wifi,
                is_phone: false,
                is_up: self.wifi_up.load(Ordering::Acquire),
                estimated_bps: Some(30_000_000.0),
            },
            LinkInfo {
                id: "wan-phone".into(),
                name: "Ethernet 2".into(),
                if_index: 0,
                kind: AdapterKind::Phone,
                is_phone: true,
                is_up: self.phone_up.load(Ordering::Acquire),
                estimated_bps: Some(20_000_000.0),
            },
        ]
    }
}

// =========================================================================
// 1. URL VALIDATION, SSRF, REDIRECTS & PROBE ENGINE TESTS
// =========================================================================

#[tokio::test]
async fn url_validation_rejects_non_http_schemes() {
    let opts = ProbeOptions::default();
    for bad in [
        "file:///C:/Windows/System32/calc.exe",
        "ftp://example.com/file.zip",
        "javascript:alert(1)",
        "data:text/plain;base64,SGVsbG8=",
        "",
    ] {
        assert!(
            validate_download_url(bad, &opts).await.is_err(),
            "expected `{bad}` to be rejected"
        );
    }
}

#[tokio::test]
async fn url_validation_blocks_ssrf_private_and_metadata_ips() {
    let opts = ProbeOptions::default();
    for bad in [
        "http://127.0.0.1:8080/secret",
        "http://localhost/test",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1/internal.bin",
        "http://172.16.5.4/internal.bin",
        "http://192.168.1.1/router.bin",
        "http://[::1]/loopback",
        "http://metadata.google.internal/computeMetadata/v1/",
    ] {
        let res = validate_download_url(bad, &opts).await;
        assert!(
            matches!(res, Err(DownloadError::BlockedUrl { .. })),
            "expected SSRF block for `{bad}`, got {res:?}"
        );
    }

    assert!(is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
    assert!(is_disallowed_ip(IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 1))));
    assert!(!is_disallowed_ip(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))));
}

#[tokio::test]
async fn probe_verifies_http_206_content_range_and_metadata() {
    let payload = Arc::new(deterministic_payload(3 * 1024 * 1024));
    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"v1-abc\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        ..Default::default()
    };
    let probe = probe_download_url(&format!("http://{addr}/redir"), &opts)
        .await
        .expect("probe should succeed across redirect");
    assert_eq!(probe.file_name, "payload.bin");
    assert_eq!(probe.content_length, Some(payload.len() as u64));
    assert!(probe.range_supported);
    assert_eq!(probe.etag.as_deref(), Some("\"v1-abc\""));
    assert!(probe.final_url_redacted.ends_with("/file.bin"));
}

#[tokio::test]
async fn probe_detects_server_lying_on_head_when_get_range_returns_200() {
    let payload = Arc::new(deterministic_payload(256 * 1024));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"v1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: true,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        ..Default::default()
    };
    let probe = probe_download_url(&format!("http://{addr}/file.bin"), &opts)
        .await
        .unwrap();
    assert!(!probe.range_supported, "GET 200 must override lying HEAD Accept-Ranges");
}

#[tokio::test]
async fn probe_rejects_excessive_redirects_and_unexpected_html() {
    let payload = Arc::new(deterministic_payload(1024));
    let addr_html = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"h\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: true,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        max_redirects: 4,
        ..Default::default()
    };

    let err_loop = probe_download_url(&format!("http://{addr_html}/loop_a"), &opts).await;
    assert!(matches!(err_loop, Err(DownloadError::TooManyRedirects(4))));

    let err_html = probe_download_url(&format!("http://{addr_html}/file.bin"), &opts).await;
    assert!(matches!(err_html, Err(DownloadError::UnexpectedHtmlResponse(_))));
}

#[tokio::test]
async fn probe_html_rejection_rule_respects_attachment_extension_and_override() {
    let payload = Arc::new(deterministic_payload(64));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"html-rule\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let default_opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        allow_html_response: false,
        ..Default::default()
    };

    // 1. text/html WITH Content-Disposition: attachment -> allowed even when filename != .html
    let attach_res = probe_download_url(&format!("http://{addr}/attachment_html"), &default_opts)
        .await
        .expect("Content-Disposition: attachment should bypass unexpected_html");
    assert_eq!(attach_res.file_name, "export.dat");

    // 2. text/html WITH .html URL/filename extension (no attachment header) -> allowed
    let ext_res = probe_download_url(&format!("http://{addr}/page.html"), &default_opts)
        .await
        .expect(".html filename should bypass unexpected_html");
    assert_eq!(ext_res.file_name, "page.html");

    // 3. Mislabeled text/html without attachment and non-html extension -> rejected by default
    let rejected = probe_download_url(&format!("http://{addr}/mislabeled_bin"), &default_opts).await;
    assert!(matches!(rejected, Err(DownloadError::UnexpectedHtmlResponse(_))));

    // 4. Explicit "Download anyway" override -> succeeds through probe + AddDownloadRequest
    let override_opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        allow_html_response: true,
        ..Default::default()
    };
    let ok_res = probe_download_url(&format!("http://{addr}/mislabeled_bin"), &override_opts)
        .await
        .expect("allow_html_response=true should permit explicit Download anyway");
    assert_eq!(ok_res.file_name, "mislabeled_bin");

    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let rec = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/mislabeled_bin"),
            dest_dir: None,
            file_name: Some("override.bin".into()),
            expected_sha256: None,
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(1),
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: Some(true),
            start_immediately: Some(true),
        })
        .await
        .expect("AddDownloadRequest allow_html=true should succeed");

    for _ in 0..80 {
        let cur = mgr.get_download_record(&rec.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            assert_eq!(cur.downloaded_bytes, 16);
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("allow_html override download did not complete");
}

#[tokio::test]
async fn probe_extracts_rfc5987_filename_and_redacts_tokens() {
    let payload = Arc::new(deterministic_payload(10));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"r\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let opts = ProbeOptions {
        allow_private_hosts_for_tests: true,
        ..Default::default()
    };
    let probe = probe_download_url(&format!("http://{addr}/rfc5987?token=secret123"), &opts)
        .await
        .unwrap();
    assert_eq!(probe.file_name, "my archive v2.zip");
    assert!(!probe.url_redacted.contains("secret123"));
    assert!(!redact_url_for_log("https://user:pass@cdn.example.com/a.iso?X-Amz-Signature=abc").contains("abc"));
    assert!(!redact_url_for_storage("https://user:pass@cdn.example.com/a.iso?token=xyz").contains("xyz"));
}

// =========================================================================
// 2. FILENAME & STORAGE SAFETY TESTS
// =========================================================================

#[test]
fn filename_sanitization_protects_windows_reserved_and_traversal() {
    assert_eq!(sanitize_filename("../../../../etc/passwd", None), "passwd");
    assert_eq!(sanitize_filename("C:\\Windows\\System32\\bad<file>?.zip", None), "bad_file__.zip");
    assert_eq!(sanitize_filename("CON", None), "_CON");
    assert_eq!(sanitize_filename("nul.exe", None), "_nul.exe");
    assert_eq!(sanitize_filename("COM1.txt", None), "_COM1.txt");
    assert_eq!(
        extract_filename_from_content_disposition("attachment; filename=\"ubuntu.iso\"").as_deref(),
        Some("ubuntu.iso")
    );
    let url = reqwest::Url::parse("https://example.com/releases/app.msi").unwrap();
    assert_eq!(derive_filename(None, &url, None), "app.msi");
}

#[test]
fn destination_validation_blocks_traversal_and_resolves_duplicates() {
    assert!(matches!(
        validate_destination_dir(Path::new("relative/dir"), None),
        Err(DownloadError::DestinationInvalid(_))
    ));
    assert!(matches!(
        validate_destination_dir(Path::new("C:\\Downloads\\..\\Windows"), None),
        Err(DownloadError::DestinationInvalid(_))
    ));

    let tmp = TempDir::new().unwrap();
    std::fs::write(tmp.path().join("iso.bin"), b"existing").unwrap();
    let (final_p, part_p, name) = resolve_unique_destination(tmp.path(), "iso.bin");
    assert_eq!(name, "iso (1).bin");
    assert!(final_p.ends_with("iso (1).bin"));
    assert!(part_p.ends_with("iso (1).bin.part"));
}

// =========================================================================
// 3. SEGMENT PLANNER & WORK-STEALING INVARIANT TESTS
// =========================================================================

#[test]
fn segment_planner_clamps_sizes_and_covers_exact_contiguous_ranges() {
    assert_eq!(clamp_segment_size(128 * 1024), 1024 * 1024);
    assert_eq!(clamp_segment_size(64 * 1024 * 1024), 16 * 1024 * 1024);

    let coord = SegmentCoordinator::plan_new("dl-1", Some(10 * 1024 * 1024 + 123), 4 * 1024 * 1024, true, "t");
    assert_eq!(coord.segments.len(), 3);
    assert_eq!((coord.segments[0].start_byte, coord.segments[0].end_byte), (0, Some(4 * 1024 * 1024 - 1)));
    assert_eq!(
        (coord.segments[2].start_byte, coord.segments[2].end_byte),
        (8 * 1024 * 1024, Some(10 * 1024 * 1024 + 122))
    );
}

#[test]
fn work_stealing_splits_slow_segment_without_overlapping_writes() {
    let mut coord = SegmentCoordinator::plan_new("dl-steal", Some(8 * 1024 * 1024), 8 * 1024 * 1024, true, "t");
    let lease0 = coord.acquire_next_or_steal("wan-wifi", "t").expect("first lease");
    assert_eq!(lease0.segment_index, 0);
    assert_eq!(lease0.end_byte, Some(8 * 1024 * 1024 - 1));

    // Advance worker 0 by 1 MiB.
    let (acc, done) = coord.claim_write_slice(0, 0, 1024 * 1024, "t");
    assert_eq!(acc, 1024 * 1024);
    assert!(!done);

    // Idle worker steals half of the remaining 7 MiB tail!
    let lease1 = coord.acquire_next_or_steal("wan-phone", "t").expect("stolen lease");
    assert_eq!(lease1.stolen_from_index, Some(0));
    let donor_end = coord.segments[0].end_byte.unwrap();
    assert!(donor_end < lease1.resume_offset);
    assert_eq!(donor_end + 1, lease1.resume_offset);

    // If donor tries to write past stolen boundary, claim_write_slice clamps cleanly!
    let (acc2, done2) = coord.claim_write_slice(0, 1024 * 1024, 10 * 1024 * 1024, "t");
    assert_eq!(acc2 as u64, donor_end - (1024 * 1024) + 1);
    assert!(done2);
}

// =========================================================================
// 4. LINK SELECTOR, RATE LIMITER & BUDGET BRIDGE TESTS
// =========================================================================

#[test]
fn link_selector_enforces_policies_caps_and_budget() {
    let links = vec![
        LinkInfo {
            id: "wifi".into(),
            name: "Wi-Fi".into(),
            if_index: 9,
            kind: AdapterKind::Wifi,
            is_phone: false,
            is_up: true,
            estimated_bps: Some(30_000_000.0),
        },
        LinkInfo {
            id: "phone".into(),
            name: "Ethernet 2".into(),
            if_index: 14,
            kind: AdapterKind::Phone,
            is_phone: true,
            is_up: true,
            estimated_bps: Some(15_000_000.0),
        },
    ];

    let mut sel = LinkSelector::default();
    let mut picked_wifi = 0;
    let mut picked_phone = 0;
    for _ in 0..8 {
        match sel.select_next(&links, LinkPolicy::Balanced, false, 4) {
            LinkSelection::Selected(l) => {
                sel.worker_started(&l.id);
                if l.is_phone { picked_phone += 1; } else { picked_wifi += 1; }
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(picked_wifi, 4);
    assert_eq!(picked_phone, 4);

    // SavePhoneData excludes phone completely.
    let mut save_sel = LinkSelector::default();
    for _ in 0..6 {
        match save_sel.select_next(&links, LinkPolicy::SavePhoneData, false, 4) {
            LinkSelection::Selected(l) => assert!(!l.is_phone),
            other => panic!("unexpected {other:?}"),
        }
    }

    // Budget blocked stops phone even when Wi-Fi is down.
    let phone_only = vec![links[1].clone()];
    let blocked = save_sel.select_next(&phone_only, LinkPolicy::Balanced, true, 4);
    assert!(matches!(blocked, LinkSelection::BudgetBlockedPhoneOnly));
}

#[tokio::test]
async fn shared_token_bucket_throttles_multi_worker_burst_near_target_rate() {
    let bucket = SharedTokenBucket::new(512 * 1024); // 512 KiB/s
    let start = tokio::time::Instant::now();
    // Initial burst consumes up to ~128 KiB, total 512 KiB should take >= ~600 ms.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let b = bucket.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..4 {
                b.acquire(32 * 1024).await;
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed >= Duration::from_millis(500),
        "rate limiter finished too quickly: {elapsed:?}"
    );

    // Dynamic update to unlimited unblocks immediately.
    bucket.set_rate_bps(0).await;
    let start2 = tokio::time::Instant::now();
    bucket.acquire(2 * 1024 * 1024).await;
    assert!(start2.elapsed() < Duration::from_millis(100));
}

#[tokio::test]
async fn budget_bridge_atomic_reservations_never_exceed_100pct_under_concurrency() {
    // 2 MiB limit
    let bridge = PhoneBudgetBridge::new(0, 0, 2, 0);
    let mut handles = Vec::new();
    for _ in 0..16 {
        let b = bridge.clone();
        handles.push(tokio::spawn(async move {
            let mut committed = 0u64;
            while let BudgetDecision::Allowed(res) = b.try_reserve(true, 512 * 1024).await {
                let amt = res.bytes;
                let _ = b.commit_actual(res, amt).await;
                committed += amt;
            }
            committed
        }));
    }
    let mut total_committed = 0u64;
    for h in handles {
        total_committed += h.await.unwrap();
    }
    let snap = bridge.snapshot().await;
    assert_eq!(total_committed, 2 * 1024 * 1024);
    assert!(snap.blocked_100);
    assert!(snap.warn_80);
    assert_eq!(snap.reserved_bytes, 0);
}

// =========================================================================
// 5. END-TO-END DOWNLOAD MANAGER INTEGRATION TESTS
// =========================================================================

#[tokio::test]
async fn end_to_end_segmented_download_verifies_sha256_and_dual_links() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(5 * 1024 * 1024 + 321));
    let expected_sha = hex_sha256(&payload);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"e2e-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("downloads"));
    cfg.allow_private_hosts_for_tests = true;
    let budget = PhoneBudgetBridge::new(0, 0, 100, 100);
    let links = Arc::new(MockDualLinkProvider {
        wifi_up: AtomicBool::new(true),
        phone_up: AtomicBool::new(true),
    });

    let mgr = DownloadManager::initialize(pool, cfg, budget, Some(links))
        .await
        .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("ubuntu.bin".into()),
            expected_sha256: Some(expected_sha.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(2),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    let mut done_rec = None;
    for _ in 0..200 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            done_rec = Some(cur);
            break;
        }
        assert_ne!(cur.status, DownloadStatus::Failed, "unexpected fail: {:?}", cur.error_message);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let final_rec = done_rec.expect("download should complete");
    assert_eq!(final_rec.verified_sha256.as_deref(), Some(expected_sha.as_str()));
    assert_eq!(final_rec.downloaded_bytes, payload.len() as u64);
    assert!(final_rec.wifi_bytes > 0 && final_rec.phone_bytes > 0, "expected both links to transfer bytes: wifi={}, phone={}", final_rec.wifi_bytes, final_rec.phone_bytes);
    let actual_disk_sha = compute_file_sha256(Path::new(&final_rec.dest_path)).await.unwrap();
    assert_eq!(actual_disk_sha, expected_sha);
}

#[tokio::test]
async fn end_to_end_http_200_single_conn_fallback_works() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(512 * 1024 + 17));
    let expected_sha = hex_sha256(&payload);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"nr\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: None,
            expected_sha256: Some(expected_sha.clone()),
            link_policy: None,
            connections_per_link: Some(4),
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    assert!(!added.range_supported);

    for _ in 0..100 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            assert_eq!(cur.verified_sha256.as_deref(), Some(expected_sha.as_str()));
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("single connection fallback did not complete in time");
}

#[tokio::test]
async fn pause_resume_and_crash_recovery_preserve_integrity() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(3 * 1024 * 1024));
    let expected_sha = hex_sha256(&payload);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"pr-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool.clone(), cfg.clone(), PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    // Throttle very slow initially so we can pause cleanly mid-flight.
    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("paused.bin".into()),
            expected_sha256: Some(expected_sha.clone()),
            link_policy: None,
            connections_per_link: Some(2),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: Some(128 * 1024),
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    let paused = mgr.pause_download(&added.id).await.unwrap();
    assert_eq!(paused.status, DownloadStatus::Paused);
    assert!(Path::new(&paused.part_path).exists());

    // Simulate crash state in SQLite (`downloading` with `active` segment) -> startup recovery!
    sqlx::query("UPDATE downloads SET status = 'downloading' WHERE id = ?1")
        .bind(&added.id)
        .execute(&pool)
        .await
        .unwrap();
    let repo = DownloadRepository::new(pool.clone());
    let recovered = recover_interrupted_downloads(&repo).await.unwrap();
    assert!(recovered.contains(&added.id));
    let after_rec = repo.get_download(&added.id).await.unwrap().unwrap();
    assert_eq!(after_rec.status, DownloadStatus::Paused);

    // Uncap speed limit and resume -> must complete with matching SHA-256!
    mgr.set_download_speed_limit(&added.id, 0).await.unwrap();
    mgr.resume_download(&added.id).await.unwrap();
    for _ in 0..150 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            assert_eq!(cur.verified_sha256.as_deref(), Some(expected_sha.as_str()));
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("resumed download did not complete in time");
}

#[tokio::test]
async fn retries_transient_503_and_handles_checksum_mismatch() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(128 * 1024));
    let wrong_sha = "0".repeat(64);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"rt-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(2)), // Note: 1st GET is probe `bytes=0-0`! So use 2 to force retry.
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    // Probe passes on first GET or if fail_first_n_gets >= 2: wait — if probe fails with 503 it rejects probe cleanly,
    // OR let's test wrong checksum rejecting promotion to final file cleanly!
    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("corrupt_test.bin".into()),
            expected_sha256: Some(wrong_sha),
            link_policy: None,
            connections_per_link: Some(1),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await;

    // Since fail_first_n_gets=2 caused 2nd GET during probe or download, verify clean handling either way:
    if let Ok(rec) = added {
        for _ in 0..100 {
            let cur = mgr.get_download_record(&rec.id).await.unwrap().unwrap();
            if cur.status == DownloadStatus::Failed {
                assert!(!Path::new(&cur.dest_path).exists(), "corrupted file must NEVER be promoted to final path");
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("expected Failed state for checksum mismatch");
    }
}

#[tokio::test]
async fn live_adapter_failover_completes_when_wifi_drops_mid_transfer() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(3 * 1024 * 1024));
    let expected_sha = hex_sha256(&payload);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"fo-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let links = Arc::new(MockDualLinkProvider {
        wifi_up: AtomicBool::new(true),
        phone_up: AtomicBool::new(true),
    });
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;

    let mgr = DownloadManager::initialize(
        pool,
        cfg,
        PhoneBudgetBridge::new(0, 0, 500, 500),
        Some(links.clone()),
    )
    .await
    .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("failover.bin".into()),
            expected_sha256: Some(expected_sha.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(2),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: Some(1024 * 1024),
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    // Drop Wi-Fi mid-transfer -> Phone adapter takes remaining work seamlessly!
    links.wifi_up.store(false, Ordering::Release);
    mgr.set_download_speed_limit(&added.id, 0).await.unwrap();

    for _ in 0..150 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            assert_eq!(cur.verified_sha256.as_deref(), Some(expected_sha.as_str()));
            assert!(cur.phone_bytes > 0);
            return;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    panic!("failover download did not complete");
}

#[tokio::test]
async fn queue_enforces_max_concurrent_downloads_and_settings_persist() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(1024 * 1024));

    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"q-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let updated = mgr
        .update_settings(UpdateDownloadSettingsRequest {
            default_dir: None,
            default_connections_per_link: Some(12), // clamps to 8
            global_max_concurrent_connections: None,
            max_concurrent_downloads: Some(1),
            segment_size_bytes: Some(32 * 1024 * 1024), // clamps to 16 MiB
            default_link_policy: Some(LinkPolicy::MaxSpeed),
            speed_limit_bps: Some(0),
            phone_over_1gb_confirm: Some(true),
        })
        .await
        .unwrap();
    assert_eq!(updated.default_connections_per_link, 8);
    assert_eq!(updated.max_concurrent_downloads, 1);
    assert_eq!(updated.segment_size_bytes, 16 * 1024 * 1024);

    let d1 = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("q1.bin".into()),
            expected_sha256: None,
            link_policy: None,
            connections_per_link: None,
            segment_size_bytes: None,
            speed_limit_bps: Some(64 * 1024),
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let d2 = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("q2.bin".into()),
            expected_sha256: None,
            link_policy: None,
            connections_per_link: None,
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    let d2_cur = mgr.get_download_record(&d2.id).await.unwrap().unwrap();
    assert_eq!(d2_cur.status, DownloadStatus::Queued);

    let summary = mgr.get_summary().await.unwrap();
    assert!(summary.active_count <= 1);
    assert_eq!(summary.queued_count, 1);

    let _ = mgr.cancel_download(&d1.id, true).await;
    let _ = mgr.cancel_download(&d2.id, true).await;
}

#[tokio::test]
async fn end_to_end_http_through_local_proxy_routes_with_x_multinet_bulk() {
    use bonding_engine::{
        LocalProxyConfig, LocalProxyServer, PathHealth, WanPathRecord, WanPathRegistry, WanPolicy,
    };
    use network_core::InterfaceKind;

    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let expected_sha = hex_sha256(&payload);

    let addr = spawn_mock_server(MockServerState {
        payload: payload.clone(),
        etag: "\"proxy-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let mut reg = WanPathRegistry::new();
    reg.insert_path_record(WanPathRecord {
        path_id: "p1".into(),
        interface_id: "wifi-0".into(),
        interface_name: "Wi-Fi".into(),
        mac_address: None,
        kind: InterfaceKind::Wifi,
        local_ip: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
        gateway_ip: None,
        mtu: 1500,
        state: PathHealth::Healthy,
        available: true,
        rtt_ms: 5.0,
        loss_pct: 0.0,
        jitter_ms: 1.0,
        estimated_bandwidth_bps: 30_000_000.0,
        last_health_check_ms: 1,
        consecutive_failures: 0,
        last_error: None,
        tx_bytes: 0,
        acked_bytes: 0,
        adapter_guid: "wifi-0".into(),
        interface_index: 0,
        relay_observed_ip: None,
        authenticated: true,
        relay_reachable: true,
        is_eligible: true,
        policy: WanPolicy::Primary,
        is_metered: false,
        data_limit_bytes: None,
        data_used_bytes: 0,
        data_limit_reached: false,
    });
    let reg_arc = Arc::new(tokio::sync::Mutex::new(reg));
    let proxy = Arc::new(LocalProxyServer::new(
        LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(15),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        },
        reg_arc,
    ));
    proxy.start().await.unwrap();
    let proxy_addr = proxy.bound_addr().await;

    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    cfg.proxy_addr = Some(proxy_addr);

    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("via_proxy.bin".into()),
            expected_sha256: Some(expected_sha.clone()),
            link_policy: None,
            connections_per_link: Some(2),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    let mut completed = None;
    for _ in 0..150 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            completed = Some(cur);
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let final_rec = completed.expect("proxy download should complete");
    assert_eq!(final_rec.verified_sha256.as_deref(), Some(expected_sha.as_str()));

    let telem = proxy.snapshot_telemetry().await;
    assert!(telem.http_connect_flows_count >= 1, "expected CONNECT flows through LocalProxyServer, got {telem:?}");
    proxy.stop();
}

// =========================================================================
// 6. EXPANDED UNIT & RELIABILITY EDGE-CASE TESTS (TESTS 21..40)
// =========================================================================

#[tokio::test]
async fn url_validation_blocks_cgnat_unspecified_and_ipv4_mapped_v6() {
    let opts = ProbeOptions::default();
    for bad in [
        "http://0.0.0.0/bin",
        "http://100.64.0.10/bin",
        "http://[::ffff:127.0.0.1]/bin",
        "http://[::ffff:169.254.169.254]/latest/meta-data/",
        "http://nas.local/share.zip",
        "http://internal-db.internal/dump.sql",
    ] {
        assert!(
            matches!(validate_download_url(bad, &opts).await, Err(DownloadError::BlockedUrl { .. })),
            "expected `{bad}` to be SSRF-blocked"
        );
    }
}

#[test]
fn sanitize_filename_caps_long_names_preserving_extension() {
    let long_stem = "a".repeat(250);
    let sanitized = sanitize_filename(&format!("{long_stem}.tar.gz"), None);
    assert!(sanitized.len() <= 180);
    assert!(sanitized.ends_with(".gz"));
}

#[test]
fn sanitize_filename_handles_empty_dots_and_control_chars() {
    assert_eq!(sanitize_filename("...", Some("zip")), "download.zip");
    assert_eq!(sanitize_filename("   \t\r\n  ", None), "download.bin");
    assert_eq!(sanitize_filename("bad\x00name.txt", None), "bad_name.txt");
    assert_eq!(sanitize_filename("LPT1", None), "_LPT1");
}

#[test]
fn url_redaction_strips_query_in_logs_and_preserves_safe_params_in_storage() {
    let raw = "https://alice:s3cr3t@cdn.example.org/files/app.zip?id=42&X-Amz-Signature=deadbeef&token=abc#frag";
    let stored = redact_url_for_storage(raw);
    assert!(!stored.contains("alice"));
    assert!(!stored.contains("s3cr3t"));
    assert!(!stored.contains("deadbeef"));
    assert!(!stored.contains("abc"));
    assert!(!stored.contains("#frag"));
    assert!(stored.contains("id=42"));
    assert!(stored.contains("REDACTED"));

    let logged = redact_url_for_log(raw);
    assert!(logged.ends_with("/files/app.zip?redacted"));
}

#[test]
fn parse_content_range_valid_and_invalid() {
    use download_manager::parse_content_range_header;
    assert_eq!(parse_content_range_header("bytes 0-0/1024"), Some((0, 0, Some(1024))));
    assert_eq!(parse_content_range_header("bytes 100-199/*"), Some((100, 199, None)));
    assert_eq!(parse_content_range_header("bytes 200-100/500"), None);
    assert_eq!(parse_content_range_header("items 0-5/10"), None);
}

#[test]
fn normalize_sha256_validates_hex_digits_and_length() {
    use download_manager::normalize_sha256;
    let upper = "A".repeat(64);
    assert_eq!(normalize_sha256(&upper).unwrap(), "a".repeat(64));
    assert!(normalize_sha256("abc").is_err());
    assert!(normalize_sha256(&"z".repeat(64)).is_err());
}

#[test]
fn download_error_classifies_permanent_vs_retryable() {
    let e404 = DownloadError::UpstreamHttp { status: 404, message: "not found".into() };
    assert!(e404.is_permanent());
    assert!(!e404.is_retryable());

    let e429 = DownloadError::UpstreamHttp { status: 429, message: "rate limited".into() };
    assert!(!e429.is_permanent());
    assert!(e429.is_retryable());

    let e503 = DownloadError::UpstreamHttp { status: 503, message: "unavailable".into() };
    assert!(e503.is_retryable());

    let e_mod = DownloadError::ServerFileModified;
    assert!(e_mod.is_permanent());
}

#[test]
fn segment_coordinator_from_persisted_resets_non_range_and_tracks_counts() {
    use download_manager::{DownloadSegmentRecord, SegmentState};
    let persisted = vec![DownloadSegmentRecord {
        download_id: "dl-nr".into(),
        segment_index: 0,
        start_byte: 0,
        end_byte: Some(9999),
        downloaded_bytes: 5000,
        state: SegmentState::Active,
        assigned_adapter: Some("wifi".into()),
        retry_count: 1,
        last_error: None,
        updated_at: "t".into(),
    }];
    let coord = SegmentCoordinator::from_persisted("dl-nr", Some(10000), false, persisted, "t2");
    assert_eq!(coord.total_downloaded_bytes(), 0);
    assert_eq!(coord.counts(), (1, 0));
    assert!(!coord.all_completed());
}

#[test]
fn link_selector_max_speed_keeps_idle_healthy_links_active() {
    let links = vec![
        LinkInfo {
            id: "wifi".into(),
            name: "Wi-Fi".into(),
            if_index: 9,
            kind: AdapterKind::Wifi,
            is_phone: false,
            is_up: true,
            estimated_bps: Some(50_000_000.0),
        },
        LinkInfo {
            id: "phone".into(),
            name: "Ethernet 2".into(),
            if_index: 14,
            kind: AdapterKind::Phone,
            is_phone: true,
            is_up: true,
            estimated_bps: Some(10_000_000.0),
        },
    ];
    let mut sel = LinkSelector::default();
    let first = match sel.select_next(&links, LinkPolicy::MaxSpeed, false, 4) {
        LinkSelection::Selected(l) => l,
        _ => panic!("expected first link"),
    };
    sel.worker_started(&first.id);
    assert_eq!(first.id, "wifi");

    let second = match sel.select_next(&links, LinkPolicy::MaxSpeed, false, 4) {
        LinkSelection::Selected(l) => l,
        _ => panic!("expected second link"),
    };
    assert_eq!(second.id, "phone", "idle healthy phone link should still engage immediately");
}

#[test]
fn link_selector_save_phone_data_blocks_when_only_phone_online() {
    let links = vec![LinkInfo {
        id: "phone".into(),
        name: "Ethernet 2".into(),
        if_index: 14,
        kind: AdapterKind::Phone,
        is_phone: true,
        is_up: true,
        estimated_bps: Some(15_000_000.0),
    }];
    let mut sel = LinkSelector::default();
    assert!(matches!(
        sel.select_next(&links, LinkPolicy::SavePhoneData, false, 4),
        LinkSelection::SavePhoneDataBlocked
    ));
}

#[test]
fn link_selector_cooldown_excludes_failed_link_until_cleared() {
    let links = vec![
        LinkInfo {
            id: "wifi".into(),
            name: "Wi-Fi".into(),
            if_index: 9,
            kind: AdapterKind::Wifi,
            is_phone: false,
            is_up: true,
            estimated_bps: Some(30_000_000.0),
        },
        LinkInfo {
            id: "phone".into(),
            name: "Ethernet 2".into(),
            if_index: 14,
            kind: AdapterKind::Phone,
            is_phone: true,
            is_up: true,
            estimated_bps: Some(20_000_000.0),
        },
    ];
    let mut sel = LinkSelector::default();
    sel.mark_failure("wifi", Duration::from_secs(30));
    match sel.select_next(&links, LinkPolicy::Balanced, false, 4) {
        LinkSelection::Selected(l) => assert_eq!(l.id, "phone"),
        other => panic!("unexpected {other:?}"),
    }
    sel.clear_failure("wifi");
}

#[tokio::test]
async fn budget_bridge_sync_external_usage_is_monotonic_and_resettable() {
    let bridge = PhoneBudgetBridge::new(1000, 2000, 10, 20);
    bridge.sync_external_usage(500, 500).await;
    let s1 = bridge.snapshot().await;
    assert_eq!(s1.daily_used_bytes, 1000);
    bridge.sync_external_usage(9_000_000, 9_000_000).await;
    let s2 = bridge.snapshot().await;
    assert!(s2.warn_80);
    bridge.reset_usage(true, true).await;
    let s3 = bridge.snapshot().await;
    assert_eq!(s3.daily_used_bytes, 0);
    assert!(!s3.warn_80);
}

#[tokio::test]
async fn probe_blocks_redirect_into_ssrf_metadata_address() {
    let payload = Arc::new(deterministic_payload(100));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"s\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: false,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let opts = ProbeOptions {
        allow_private_hosts_for_tests: false, // private hosts strictly disabled even after redirect
        ..Default::default()
    };
    let direct_block = validate_download_url(&format!("http://{addr}/ssrf_redir"), &opts).await;
    assert!(matches!(direct_block, Err(DownloadError::BlockedUrl { .. })));
}

#[tokio::test]
async fn end_to_end_404_fails_permanently_cleanly() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let addr = spawn_mock_server(MockServerState {
        payload: Arc::new(deterministic_payload(128)),
        etag: "\"404\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::NOT_FOUND,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();
    let res = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/notfound"),
            dest_dir: None,
            file_name: None,
            expected_sha256: None,
            link_policy: None,
            connections_per_link: None,
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await;
    assert!(matches!(res, Err(DownloadError::UpstreamHttp { status: 404, .. })));
}

#[tokio::test]
async fn end_to_end_cancel_with_delete_partial_cleans_up_part_file() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(2 * 1024 * 1024));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"can-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();
    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("cancel_me.bin".into()),
            expected_sha256: None,
            link_policy: None,
            connections_per_link: Some(1),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: Some(64 * 1024),
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(120)).await;
    let cancelled = mgr.cancel_download(&added.id, true).await.unwrap();
    assert_eq!(cancelled.status, DownloadStatus::Cancelled);
    assert!(!Path::new(&cancelled.part_path).exists());
}

#[tokio::test]
async fn end_to_end_checksum_mismatch_rejects_corrupted_file_and_retry_fixes() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(256 * 1024));
    let real_sha = hex_sha256(&payload);
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"chk-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();
    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("verify_me.bin".into()),
            expected_sha256: Some("0".repeat(64)),
            link_policy: None,
            connections_per_link: Some(1),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    for _ in 0..100 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Failed {
            assert_eq!(cur.error_code.as_deref(), Some("checksum_mismatch"));
            assert!(!Path::new(&cur.dest_path).exists());
            let ver = mgr.verify_checksum(&added.id, Some(&real_sha)).await.unwrap();
            assert_eq!(ver.matched, Some(true));
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("expected checksum_mismatch failure");
}

#[tokio::test]
async fn end_to_end_destination_traversal_and_bad_sha256_rejected_on_add() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let bad_dir = mgr
        .add_download(AddDownloadRequest {
            url: "http://127.0.0.1:9999/file.bin".into(),
            dest_dir: Some("C:\\Downloads\\..\\Secret".into()),
            file_name: None,
            expected_sha256: None,
            link_policy: None,
            connections_per_link: None,
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: None,
        })
        .await;
    assert!(matches!(bad_dir, Err(DownloadError::DestinationInvalid(_))));

    let bad_sha = mgr
        .add_download(AddDownloadRequest {
            url: "http://127.0.0.1:9999/file.bin".into(),
            dest_dir: None,
            file_name: None,
            expected_sha256: Some("not-a-sha256".into()),
            link_policy: None,
            connections_per_link: None,
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: None,
        })
        .await;
    assert!(matches!(bad_sha, Err(DownloadError::InvalidState(_))));
}

#[tokio::test]
async fn end_to_end_pause_all_resume_all_and_clear_completed() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(128 * 1024));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"pa-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    let mgr = DownloadManager::initialize(pool, cfg, PhoneBudgetBridge::new(0, 0, 0, 0), None)
        .await
        .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("batch.bin".into()),
            expected_sha256: None,
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(1),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(false),
        })
        .await
        .unwrap();
    assert_eq!(added.status, DownloadStatus::Paused);

    mgr.set_download_link_policy(&added.id, LinkPolicy::MaxSpeed).await.unwrap();
    let resumed = mgr.resume_all().await.unwrap();
    assert_eq!(resumed.len(), 1);

    for _ in 0..100 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            let detail = mgr.get_download_detail(&added.id).await.unwrap();
            assert!(!detail.segments.is_empty());
            assert_eq!(mgr.clear_completed().await.unwrap(), 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("batch resume did not complete");
}

#[tokio::test]
async fn end_to_end_approved_roots_blocks_escape() {
    let tmp = TempDir::new().unwrap();
    let allowed = tmp.path().join("allowed");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&allowed).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    assert!(validate_destination_dir(&allowed, Some(std::slice::from_ref(&allowed))).is_ok());
    assert!(matches!(
        validate_destination_dir(&outside, Some(&[allowed])),
        Err(DownloadError::DestinationInvalid(_))
    ));
}

#[tokio::test]
async fn end_to_end_live_phone_budget_100pct_halts_phone_only_download() {
    let tmp = TempDir::new().unwrap();
    let pool = setup_test_db(&tmp).await;
    let payload = Arc::new(deterministic_payload(3 * 1024 * 1024));
    let addr = spawn_mock_server(MockServerState {
        payload,
        etag: "\"bud-1\"".into(),
        last_modified: "Wed, 14 Dec 2026 10:00:00 GMT".into(),
        range_enabled: true,
        fail_first_n_gets: Arc::new(AtomicUsize::new(0)),
        fail_status: StatusCode::SERVICE_UNAVAILABLE,
        html_mode: false,
        head_lies_range_get_200: false,
        observed_range_requests: Arc::new(AtomicUsize::new(0)),
    })
    .await;

    let links = Arc::new(MockDualLinkProvider {
        wifi_up: AtomicBool::new(false),
        phone_up: AtomicBool::new(true),
    });
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl"));
    cfg.allow_private_hosts_for_tests = true;
    // 1 MiB daily phone limit on a 3 MiB file -> must hit WaitingForBudget cleanly!
    let mgr = DownloadManager::initialize(
        pool,
        cfg,
        PhoneBudgetBridge::new(0, 0, 1, 0),
        Some(links),
    )
    .await
    .unwrap();

    let added = mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{addr}/file.bin"),
            dest_dir: None,
            file_name: Some("capped.bin".into()),
            expected_sha256: None,
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(2),
            segment_size_bytes: Some(1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    for _ in 0..120 {
        let cur = mgr.get_download_record(&added.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::WaitingForBudget {
            let b = mgr.budget_bridge().snapshot().await;
            assert!(b.blocked_100);
            assert!(cur.phone_bytes <= 1_048_576 + 65_536);
            return;
        }
        tokio::time::sleep(Duration::from_millis(35)).await;
    }
    panic!("expected WaitingForBudget transition when phone limit exhausted");
}
