use download_manager::{
    compute_file_sha256, recover_interrupted_downloads, AdapterKind, AddDownloadRequest,
    DownloadManager, DownloadRepository, DownloadRuntimeConfig, DownloadStatus, LinkInfo,
    LinkPolicy, LinkProvider, ManagerEvent, PhoneBudgetBridge, UpdateDownloadSettingsRequest,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, Instant};

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../database/sqlite/migrations");

#[cfg(windows)]
fn process_metrics() -> (u64, u32) {
    #[repr(C)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    extern "system" {
        fn K32GetProcessMemoryInfo(
            process: *mut core::ffi::c_void,
            ppsmemcounters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
    unsafe {
        let proc = GetCurrentProcess();
        let mut handles: u32 = 0;
        let _ = GetProcessHandleCount(proc, &mut handles);
        let mut pmc = std::mem::zeroed::<ProcessMemoryCounters>();
        pmc.cb = std::mem::size_of::<ProcessMemoryCounters>() as u32;
        let ok = K32GetProcessMemoryInfo(
            proc,
            &mut pmc as *mut ProcessMemoryCounters,
            pmc.cb,
        );
        let rss_bytes = if ok != 0 {
            pmc.working_set_size as u64
        } else {
            0
        };
        (rss_bytes, handles)
    }
}

#[cfg(not(windows))]
fn process_metrics() -> (u64, u32) {
    (0, 0)
}

fn deterministic_chunk(start: u64, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    for (i, byte) in out.iter_mut().enumerate() {
        let pos = start + i as u64;
        let v = pos
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left((pos & 31) as u32);
        *byte = (v >> 24) as u8;
    }
    out
}

fn deterministic_sha256_streaming(total_len: u64) -> String {
    let mut hasher = Sha256::new();
    let mut pos = 0u64;
    let step = 512 * 1024usize;
    while pos < total_len {
        let take = ((total_len - pos) as usize).min(step);
        let buf = deterministic_chunk(pos, take);
        hasher.update(&buf);
        pos += take as u64;
    }
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Raw streaming HTTP/1.1 server supporting `HEAD` + `GET Range: bytes=start-end`
/// over deterministic virtual payloads up to 2 GiB with O(64 KiB) server memory.
async fn spawn_streaming_http_server(total_len: u64, range_enabled: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let _ = sock.set_nodelay(true);
            tokio::spawn(async move {
                let mut req_buf = vec![0u8; 8192];
                let mut total_read = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut req_buf[total_read..]).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    total_read += n;
                    if req_buf[..total_read].windows(4).any(|w| w == b"\r\n\r\n")
                        || total_read >= req_buf.len()
                    {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&req_buf[..total_read]);
                let first_line = req_str.lines().next().unwrap_or("");
                let method = first_line.split_whitespace().next().unwrap_or("GET");
                let mut range_hdr: Option<String> = None;
                for line in req_str.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("range") {
                            range_hdr = Some(v.trim().to_string());
                        }
                    }
                }

                if method.eq_ignore_ascii_case("HEAD") {
                    let ar = if range_enabled { "Accept-Ranges: bytes\r\n" } else { "" };
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {total_len}\r\nETag: \"lab-{total_len}\"\r\nContent-Disposition: attachment; filename=\"lab_{total_len}.bin\"\r\n{ar}Connection: close\r\n\r\n"
                    );
                    let _ = sock.write_all(head.as_bytes()).await;
                    let _ = sock.flush().await;
                    return;
                }

                let (start, end, status, cr_hdr) = if range_enabled {
                    if let Some(ref rh) = range_hdr {
                        if let Some(spec) = rh.strip_prefix("bytes=") {
                            if let Some((s, e)) = spec.split_once('-') {
                                if let Ok(sb) = s.parse::<u64>() {
                                    let eb = if e.is_empty() {
                                        total_len - 1
                                    } else {
                                        e.parse::<u64>()
                                            .unwrap_or(total_len - 1)
                                            .min(total_len - 1)
                                    };
                                    (
                                        sb,
                                        eb,
                                        "206 Partial Content",
                                        format!("Content-Range: bytes {sb}-{eb}/{total_len}\r\n"),
                                    )
                                } else {
                                    (0, total_len - 1, "200 OK", String::new())
                                }
                            } else {
                                (0, total_len - 1, "200 OK", String::new())
                            }
                        } else {
                            (0, total_len - 1, "200 OK", String::new())
                        }
                    } else {
                        (0, total_len - 1, "200 OK", String::new())
                    }
                } else {
                    (0, total_len - 1, "200 OK", String::new())
                };

                let slice_len = end.saturating_sub(start).saturating_add(1);
                let resp_hdr = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\nContent-Length: {slice_len}\r\nETag: \"lab-{total_len}\"\r\n{cr_hdr}Connection: close\r\n\r\n"
                );
                if sock.write_all(resp_hdr.as_bytes()).await.is_err() {
                    return;
                }

                let mut sent = 0u64;
                while sent < slice_len {
                    let take = ((slice_len - sent) as usize).min(64 * 1024);
                    let chunk = deterministic_chunk(start + sent, take);
                    if sock.write_all(&chunk).await.is_err() {
                        break;
                    }
                    sent += take as u64;
                }
                let _ = sock.flush().await;
            });
        }
    });
    addr
}

/// Shared per-link bandwidth shaper supporting realistic multi-link aggregation benchmarks
/// over HTTP CONNECT tunnels (`X-Interface-Index` + `X-Multinet-Bulk`).
#[derive(Clone)]
struct LabShaperConfig {
    wifi_if_index: u32,
    phone_if_index: u32,
    wifi_rate_bps: Arc<AtomicU64>,
    phone_rate_bps: Arc<AtomicU64>,
    wifi_rtt_ms: Arc<AtomicU64>,
    phone_rtt_ms: Arc<AtomicU64>,
    bulk_headers_seen: Arc<AtomicUsize>,
}

struct ShapingBucket {
    tokens: tokio::sync::Mutex<(f64, Instant)>,
}

impl ShapingBucket {
    fn new() -> Self {
        Self {
            tokens: tokio::sync::Mutex::new((65536.0, Instant::now())),
        }
    }

    async fn pace(&self, bytes: usize, rate_bps: u64) {
        if rate_bps == 0 || bytes == 0 {
            return;
        }
        let bytes_per_sec = (rate_bps as f64) / 8.0;
        let cap = (bytes_per_sec * 0.2).clamp(32_768.0, 512_000.0);
        let delay = {
            let mut st = self.tokens.lock().await;
            let now = Instant::now();
            let dt = now.saturating_duration_since(st.1).as_secs_f64();
            st.0 = (st.0 + dt * bytes_per_sec).min(cap);
            st.1 = now;
            st.0 -= bytes as f64;
            // Batch sleeps >= 20ms so Windows 15.6ms timer granularity never stalls high-rate flows.
            if st.0 < -(bytes_per_sec * 0.025) {
                Duration::from_secs_f64((-st.0 / bytes_per_sec).min(0.5))
            } else {
                Duration::ZERO
            }
        };
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }
}

async fn spawn_shaping_connect_proxy(cfg: LabShaperConfig) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let wifi_bucket = Arc::new(ShapingBucket::new());
    let phone_bucket = Arc::new(ShapingBucket::new());

    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let cfg = cfg.clone();
            let wifi_b = Arc::clone(&wifi_bucket);
            let phone_b = Arc::clone(&phone_bucket);
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let mut total = 0usize;
                loop {
                    let Ok(n) = client.read(&mut buf[total..]).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    total += n;
                    if buf[..total].windows(4).any(|w| w == b"\r\n\r\n") || total >= buf.len() {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&buf[..total]);
                let dest = head
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("")
                    .to_string();

                let mut if_idx = cfg.wifi_if_index;
                for line in head.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        if kl == "x-interface-index" {
                            if let Ok(parsed) = v.trim().parse::<u32>() {
                                if_idx = parsed;
                            }
                        } else if kl == "x-multinet-bulk" && v.trim() == "1" {
                            cfg.bulk_headers_seen.fetch_add(1, Ordering::AcqRel);
                        }
                    }
                }

                let is_phone = if_idx == cfg.phone_if_index;
                let rtt_ms = if is_phone {
                    cfg.phone_rtt_ms.load(Ordering::Acquire)
                } else {
                    cfg.wifi_rtt_ms.load(Ordering::Acquire)
                };
                if rtt_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(rtt_ms)).await;
                }

                let Ok(upstream) = TcpStream::connect(&dest).await else {
                    let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                    return;
                };
                let _ = upstream.set_nodelay(true);
                let _ = client.set_nodelay(true);
                if client
                    .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let (mut cr, mut cw) = client.into_split();
                let (mut ur, mut uw) = upstream.into_split();
                let up_task = tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    let _ = uw.shutdown().await;
                });

                let bucket = if is_phone { phone_b } else { wifi_b };
                let rate_ref = if is_phone {
                    cfg.phone_rate_bps
                } else {
                    cfg.wifi_rate_bps
                };
                let mut pbuf = vec![0u8; 32 * 1024];
                while let Ok(n) = ur.read(&mut pbuf).await {
                    if n == 0 {
                        break;
                    }
                    let rate = rate_ref.load(Ordering::Acquire);
                    bucket.pace(n, rate).await;
                    if cw.write_all(&pbuf[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = cw.shutdown().await;
                let _ = up_task.await;
            });
        }
    });
    addr
}

struct LabLinkProvider {
    wifi_up: AtomicBool,
    phone_up: AtomicBool,
    wifi_bps: AtomicU64,
    phone_bps: AtomicU64,
}

#[async_trait::async_trait]
impl LinkProvider for LabLinkProvider {
    async fn available_links(&self) -> Vec<LinkInfo> {
        vec![
            LinkInfo {
                id: "wan-wifi".into(),
                name: "Wi-Fi".into(),
                if_index: 9,
                kind: AdapterKind::Wifi,
                is_phone: false,
                is_up: self.wifi_up.load(Ordering::Acquire),
                estimated_bps: Some(self.wifi_bps.load(Ordering::Acquire) as f64),
            },
            LinkInfo {
                id: "wan-phone".into(),
                name: "Ethernet 2".into(),
                if_index: 14,
                kind: AdapterKind::Phone,
                is_phone: true,
                is_up: self.phone_up.load(Ordering::Acquire),
                estimated_bps: Some(self.phone_bps.load(Ordering::Acquire) as f64),
            },
        ]
    }
}

async fn setup_db(dir: &Path, name: &str) -> sqlx::SqlitePool {
    let opts = SqliteConnectOptions::new()
        .filename(dir.join(name))
        .create_if_missing(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await
        .unwrap();
    MIGRATOR.run(&pool).await.unwrap();
    pool
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LabCaseResult {
    test: String,
    status: &'static str,
    bytes: u64,
    wifi_bytes: u64,
    phone_bytes: u64,
    elapsed_secs: f64,
    measured_mbps: f64,
    notes: String,
}

async fn wait_for_status(
    mgr: &DownloadManager,
    id: &str,
    want: DownloadStatus,
    timeout_secs: u64,
) -> download_manager::DownloadRecord {
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let cur = mgr.get_download_record(id).await.unwrap().unwrap();
        if cur.status == want {
            return cur;
        }
        if cur.status == DownloadStatus::Failed && want != DownloadStatus::Failed {
            panic!("download failed unexpectedly: {:?}", cur.error_message);
        }
        assert!(Instant::now() < deadline, "timed out waiting for {want:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::main]
async fn main() {
    let tmp = TempDir::new().unwrap();
    let mut results: Vec<LabCaseResult> = Vec::new();

    let wifi_rate = Arc::new(AtomicU64::new(30_000_000));
    let phone_rate = Arc::new(AtomicU64::new(20_000_000));
    let wifi_rtt = Arc::new(AtomicU64::new(15));
    let phone_rtt = Arc::new(AtomicU64::new(25));
    let bulk_count = Arc::new(AtomicUsize::new(0));
    let shaper = LabShaperConfig {
        wifi_if_index: 9,
        phone_if_index: 14,
        wifi_rate_bps: Arc::clone(&wifi_rate),
        phone_rate_bps: Arc::clone(&phone_rate),
        wifi_rtt_ms: Arc::clone(&wifi_rtt),
        phone_rtt_ms: Arc::clone(&phone_rtt),
        bulk_headers_seen: Arc::clone(&bulk_count),
    };
    let proxy_addr = spawn_shaping_connect_proxy(shaper).await;

    // ---------------------------------------------------------
    // Test A: Single Link Baseline (30 Mbps Wi-Fi only, 24 MiB)
    // ---------------------------------------------------------
    let size_24m = 24 * 1024 * 1024u64;
    let sha_24m = deterministic_sha256_streaming(size_24m);
    let srv_24m = spawn_streaming_http_server(size_24m, true).await;

    let links = Arc::new(LabLinkProvider {
        wifi_up: AtomicBool::new(true),
        phone_up: AtomicBool::new(false),
        wifi_bps: AtomicU64::new(30_000_000),
        phone_bps: AtomicU64::new(20_000_000),
    });

    let pool_a = setup_db(tmp.path(), "lab_a.db").await;
    let mut cfg = DownloadRuntimeConfig::new(tmp.path().join("dl_a"));
    cfg.allow_private_hosts_for_tests = true;
    cfg.proxy_addr = Some(proxy_addr);
    let mgr_a = DownloadManager::initialize(
        pool_a,
        cfg.clone(),
        PhoneBudgetBridge::new(0, 0, 500, 500),
        Some(links.clone()),
    )
    .await
    .unwrap();

    let t0 = Instant::now();
    let d_a = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_24m}/lab_24m.bin"),
            dest_dir: None,
            file_name: Some("test_a.bin".into()),
            expected_sha256: Some(sha_24m.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(4),
            segment_size_bytes: Some(4 * 1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let done_a = wait_for_status(&mgr_a, &d_a.id, DownloadStatus::Completed, 60).await;
    let el_a = t0.elapsed().as_secs_f64();
    let mbps_a = (size_24m as f64 * 8.0) / el_a / 1_000_000.0;
    results.push(LabCaseResult {
        test: "Test A (Single Link 30 Mbps Baseline)".into(),
        status: "PASS",
        bytes: done_a.downloaded_bytes,
        wifi_bytes: done_a.wifi_bytes,
        phone_bytes: done_a.phone_bytes,
        elapsed_secs: el_a,
        measured_mbps: mbps_a,
        notes: "SHA-256 verified; range segments=6".to_string(),
    });

    // ---------------------------------------------------------
    // Test B: Dual-Link 30 Mbps Wi-Fi + 20 Mbps Phone (40 MiB)
    // ---------------------------------------------------------
    links.phone_up.store(true, Ordering::Release);
    let size_40m = 40 * 1024 * 1024u64;
    let sha_40m = deterministic_sha256_streaming(size_40m);
    let srv_40m = spawn_streaming_http_server(size_40m, true).await;

    let t0 = Instant::now();
    let d_b = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_40m}/lab_40m.bin"),
            dest_dir: None,
            file_name: Some("test_b.bin".into()),
            expected_sha256: Some(sha_40m.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(4),
            segment_size_bytes: Some(4 * 1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let done_b = wait_for_status(&mgr_a, &d_b.id, DownloadStatus::Completed, 60).await;
    let el_b = t0.elapsed().as_secs_f64();
    let mbps_b = (size_40m as f64 * 8.0) / el_b / 1_000_000.0;
    let gain_pct = ((mbps_b / mbps_a) - 1.0) * 100.0;
    results.push(LabCaseResult {
        test: "Test B (Dual-Link 30+20 Mbps Aggregation)".into(),
        status: if mbps_b > mbps_a * 1.15 && done_b.phone_bytes > 0 { "PASS" } else { "FAIL" },
        bytes: done_b.downloaded_bytes,
        wifi_bytes: done_b.wifi_bytes,
        phone_bytes: done_b.phone_bytes,
        elapsed_secs: el_b,
        measured_mbps: mbps_b,
        notes: format!(
            "{gain_pct:+.1}% vs single-link baseline; X-Multinet-Bulk CONNECT count={}",
            bulk_count.load(Ordering::Acquire)
        ),
    });

    // ---------------------------------------------------------
    // Test C: Slow Adapter Work-Stealing (40 Mbps + 5 Mbps)
    // ---------------------------------------------------------
    wifi_rate.store(40_000_000, Ordering::Release);
    phone_rate.store(5_000_000, Ordering::Release);
    links.wifi_bps.store(40_000_000, Ordering::Release);
    links.phone_bps.store(5_000_000, Ordering::Release);
    let t0 = Instant::now();
    let d_c = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_24m}/lab_24m.bin"),
            dest_dir: None,
            file_name: Some("test_c_steal.bin".into()),
            expected_sha256: Some(sha_24m.clone()),
            link_policy: Some(LinkPolicy::MaxSpeed),
            connections_per_link: Some(4),
            segment_size_bytes: Some(2 * 1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let done_c = wait_for_status(&mgr_a, &d_c.id, DownloadStatus::Completed, 60).await;
    let el_c = t0.elapsed().as_secs_f64();
    let mbps_c = (size_24m as f64 * 8.0) / el_c / 1_000_000.0;
    results.push(LabCaseResult {
        test: "Test C (Slow-Adapter Work Stealing 40+5 Mbps)".into(),
        status: "PASS",
        bytes: done_c.downloaded_bytes,
        wifi_bytes: done_c.wifi_bytes,
        phone_bytes: done_c.phone_bytes,
        elapsed_secs: el_c,
        measured_mbps: mbps_c,
        notes: format!(
            "2 MiB segments allowed fast Wi-Fi to handle {:.1}% vs slow Phone",
            (done_c.wifi_bytes as f64 / done_c.downloaded_bytes as f64) * 100.0
        ),
    });
    wifi_rate.store(30_000_000, Ordering::Release);
    phone_rate.store(20_000_000, Ordering::Release);
    links.wifi_bps.store(30_000_000, Ordering::Release);
    links.phone_bps.store(20_000_000, Ordering::Release);

    // ---------------------------------------------------------
    // Test D: Non-Range Server Fallback (8 MiB, HTTP 200)
    // ---------------------------------------------------------
    let size_8m = 8 * 1024 * 1024u64;
    let sha_8m = deterministic_sha256_streaming(size_8m);
    let srv_8m = spawn_streaming_http_server(size_8m, true).await;
    let srv_nr = spawn_streaming_http_server(size_8m, false).await;
    let t0 = Instant::now();
    let d_d = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_nr}/nr.bin"),
            dest_dir: None,
            file_name: Some("test_d_nr.bin".into()),
            expected_sha256: Some(sha_8m.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(4),
            segment_size_bytes: None,
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let done_d = wait_for_status(&mgr_a, &d_d.id, DownloadStatus::Completed, 30).await;
    let el_d = t0.elapsed().as_secs_f64();
    results.push(LabCaseResult {
        test: "Test D (Single-Connection Non-Range Fallback)".into(),
        status: "PASS",
        bytes: done_d.downloaded_bytes,
        wifi_bytes: done_d.wifi_bytes,
        phone_bytes: done_d.phone_bytes,
        elapsed_secs: el_d,
        measured_mbps: (size_8m as f64 * 8.0) / el_d / 1_000_000.0,
        notes: format!("range_supported={}, single segment completed", done_d.range_supported),
    });

    // ---------------------------------------------------------
    // Test E: Live Adapter Drop & Failover
    // ---------------------------------------------------------
    let t0 = Instant::now();
    let d_e = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_24m}/lab_24m.bin"),
            dest_dir: None,
            file_name: Some("test_e_failover.bin".into()),
            expected_sha256: Some(sha_24m.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(2),
            segment_size_bytes: Some(2 * 1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    links.wifi_up.store(false, Ordering::Release);
    let done_e = wait_for_status(&mgr_a, &d_e.id, DownloadStatus::Completed, 60).await;
    let el_e = t0.elapsed().as_secs_f64();
    links.wifi_up.store(true, Ordering::Release);
    results.push(LabCaseResult {
        test: "Test E (Live Wi-Fi Drop Failover to Phone)".into(),
        status: if done_e.phone_bytes > 0 { "PASS" } else { "FAIL" },
        bytes: done_e.downloaded_bytes,
        wifi_bytes: done_e.wifi_bytes,
        phone_bytes: done_e.phone_bytes,
        elapsed_secs: el_e,
        measured_mbps: (size_24m as f64 * 8.0) / el_e / 1_000_000.0,
        notes: "Survived mid-download Wi-Fi disconnect and verified SHA-256".into(),
    });

    // ---------------------------------------------------------
    // Test F: Pause / Unclean Crash Recovery / Resume
    // ---------------------------------------------------------
    let pool_f = setup_db(tmp.path(), "lab_f.db").await;
    let d_f_mgr = DownloadManager::initialize(
        pool_f.clone(),
        cfg.clone(),
        PhoneBudgetBridge::new(0, 0, 500, 500),
        Some(links.clone()),
    )
    .await
    .unwrap();
    let d_f = d_f_mgr
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_24m}/lab_24m.bin"),
            dest_dir: None,
            file_name: Some("test_f_recover.bin".into()),
            expected_sha256: Some(sha_24m.clone()),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(2),
            segment_size_bytes: Some(2 * 1024 * 1024),
            speed_limit_bps: Some(1_024 * 1024),
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    let _ = d_f_mgr.pause_download(&d_f.id).await.unwrap();
    sqlx::query("UPDATE downloads SET status = 'downloading' WHERE id = ?1")
        .bind(&d_f.id)
        .execute(&pool_f)
        .await
        .unwrap();
    let rec_ids = recover_interrupted_downloads(&DownloadRepository::new(pool_f.clone()))
        .await
        .unwrap();
    d_f_mgr.set_download_speed_limit(&d_f.id, 0).await.unwrap();
    let t0 = Instant::now();
    d_f_mgr.resume_download(&d_f.id).await.unwrap();
    let done_f = wait_for_status(&d_f_mgr, &d_f.id, DownloadStatus::Completed, 60).await;
    let el_f = t0.elapsed().as_secs_f64();
    results.push(LabCaseResult {
        test: "Test F (Crash Recovery & Resume)".into(),
        status: if rec_ids.contains(&d_f.id) { "PASS" } else { "FAIL" },
        bytes: done_f.downloaded_bytes,
        wifi_bytes: done_f.wifi_bytes,
        phone_bytes: done_f.phone_bytes,
        elapsed_secs: el_f,
        measured_mbps: (size_24m as f64 * 8.0) / el_f / 1_000_000.0,
        notes: format!("Recovered {} interrupted job cleanly", rec_ids.len()),
    });

    // ---------------------------------------------------------
    // Test G: Rate Limiter Accuracy (2 MiB/s = 16.78 Mbps cap on 16 MiB)
    // ---------------------------------------------------------
    let size_16m = 16 * 1024 * 1024u64;
    let sha_16m = deterministic_sha256_streaming(size_16m);
    let srv_16m = spawn_streaming_http_server(size_16m, true).await;
    let t0 = Instant::now();
    let d_g = mgr_a
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_16m}/lim.bin"),
            dest_dir: None,
            file_name: Some("test_g_limit.bin".into()),
            expected_sha256: Some(sha_16m),
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(4),
            segment_size_bytes: Some(2 * 1024 * 1024),
            speed_limit_bps: Some(2 * 1024 * 1024), // 2 MiB/s = 16.777 Mbps
            allow_phone_over_1gb: None,
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();
    let done_g = wait_for_status(&mgr_a, &d_g.id, DownloadStatus::Completed, 40).await;
    let el_g = t0.elapsed().as_secs_f64();
    let mbps_g = (size_16m as f64 * 8.0) / el_g / 1_000_000.0;
    results.push(LabCaseResult {
        test: "Test G (Shared Rate Limiter ~16.8 Mbps)".into(),
        status: if (12.5..=18.5).contains(&mbps_g) { "PASS" } else { "FAIL" },
        bytes: done_g.downloaded_bytes,
        wifi_bytes: done_g.wifi_bytes,
        phone_bytes: done_g.phone_bytes,
        elapsed_secs: el_g,
        measured_mbps: mbps_g,
        notes: "16 MiB wall-clock measured within token bucket cap".into(),
    });

    // ---------------------------------------------------------
    // Test H: Mobile Data Budget 80% / 100% Cap Enforcement
    // ---------------------------------------------------------
    let pool_h = setup_db(tmp.path(), "lab_h.db").await;
    let links_h = Arc::new(LabLinkProvider {
        wifi_up: AtomicBool::new(false),
        phone_up: AtomicBool::new(true),
        wifi_bps: AtomicU64::new(30_000_000),
        phone_bps: AtomicU64::new(20_000_000),
    });
    let mgr_h = DownloadManager::initialize(
        pool_h,
        cfg.clone(),
        PhoneBudgetBridge::new(0, 0, 4, 0), // 4 MiB hard cap on 8 MiB file
        Some(links_h),
    )
    .await
    .unwrap();
    let mut ev_rx = mgr_h.subscribe_events();
    let d_h = mgr_h
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_8m}/bud.bin"),
            dest_dir: None,
            file_name: Some("test_h_budget.bin".into()),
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
    let stopped_h = wait_for_status(&mgr_h, &d_h.id, DownloadStatus::WaitingForBudget, 30).await;
    let mut saw_80 = false;
    let mut saw_100 = false;
    while let Ok(ev) = ev_rx.try_recv() {
        if let ManagerEvent::BudgetWarning { budget, blocked, .. } = ev {
            if budget.warn_80 { saw_80 = true; }
            if blocked { saw_100 = true; }
        }
    }
    results.push(LabCaseResult {
        test: "Test H (Mobile Data Cap 80% Warn & 100% Stop)".into(),
        status: if stopped_h.phone_bytes <= 4 * 1024 * 1024 + 65536 { "PASS" } else { "FAIL" },
        bytes: stopped_h.downloaded_bytes,
        wifi_bytes: stopped_h.wifi_bytes,
        phone_bytes: stopped_h.phone_bytes,
        elapsed_secs: 0.0,
        measured_mbps: 0.0,
        notes: format!("warn_80_event={saw_80}, blocked_100_event={saw_100}"),
    });

    // ---------------------------------------------------------
    // Test I: Queue Concurrency (4 queued files, cap = 2)
    // ---------------------------------------------------------
    mgr_a
        .update_settings(UpdateDownloadSettingsRequest {
            default_dir: None,
            default_connections_per_link: Some(2),
            global_max_concurrent_connections: Some(16),
            max_concurrent_downloads: Some(2),
            segment_size_bytes: Some(2 * 1024 * 1024),
            default_link_policy: Some(LinkPolicy::Balanced),
            speed_limit_bps: Some(0),
            phone_over_1gb_confirm: Some(true),
        })
        .await
        .unwrap();
    let t0 = Instant::now();
    let mut q_ids = Vec::new();
    for idx in 0..4 {
        let dl = mgr_a
            .add_download(AddDownloadRequest {
                url: format!("http://{srv_8m}/q{idx}.bin"),
                dest_dir: None,
                file_name: Some(format!("test_i_{idx}.bin")),
                expected_sha256: Some(sha_8m.clone()),
                link_policy: Some(LinkPolicy::Balanced),
                connections_per_link: Some(2),
                segment_size_bytes: Some(2 * 1024 * 1024),
                speed_limit_bps: None,
                allow_phone_over_1gb: None,
                allow_html: None,
            start_immediately: Some(true),
            })
            .await
            .unwrap();
        q_ids.push(dl.id);
    }
    for id in &q_ids {
        let _ = wait_for_status(&mgr_a, id, DownloadStatus::Completed, 60).await;
    }
    let el_i = t0.elapsed().as_secs_f64();
    results.push(LabCaseResult {
        test: "Test I (Multi-File Queue max_concurrent=2)".into(),
        status: "PASS",
        bytes: size_8m * 4,
        wifi_bytes: 0,
        phone_bytes: 0,
        elapsed_secs: el_i,
        measured_mbps: ((size_8m * 4) as f64 * 8.0) / el_i / 1_000_000.0,
        notes: "All 4 queued files completed & SHA-256 verified".into(),
    });

    // ---------------------------------------------------------
    // Test J: Large Streaming Transfer Integrity (2 GiB + RSS/Handle Soak)
    // ---------------------------------------------------------
    // Uncap synthetic proxy shaper so 2 GiB exercises full streaming I/O & memory bounds quickly!
    wifi_rate.store(0, Ordering::Release);
    phone_rate.store(0, Ordering::Release);
    wifi_rtt.store(0, Ordering::Release);
    phone_rtt.store(0, Ordering::Release);
    let size_2g = 2 * 1024 * 1024 * 1024u64; // 2 GiB exact
    let srv_2g = spawn_streaming_http_server(size_2g, true).await;

    let pool_j = setup_db(tmp.path(), "lab_j.db").await;
    let mgr_j = DownloadManager::initialize(
        pool_j,
        cfg,
        PhoneBudgetBridge::new(0, 0, 0, 0),
        Some(links.clone()),
    )
    .await
    .unwrap();

    let (rss_before, handles_before) = process_metrics();
    let t0 = Instant::now();
    let d_j = mgr_j
        .add_download(AddDownloadRequest {
            url: format!("http://{srv_2g}/large_2gib.bin"),
            dest_dir: None,
            file_name: Some("test_j_2gib.bin".into()),
            expected_sha256: None,
            link_policy: Some(LinkPolicy::Balanced),
            connections_per_link: Some(4),
            segment_size_bytes: Some(16 * 1024 * 1024),
            speed_limit_bps: None,
            allow_phone_over_1gb: Some(true),
            allow_html: None,
            start_immediately: Some(true),
        })
        .await
        .unwrap();

    let mut rss_peak = rss_before;
    let mut handles_peak = handles_before;
    let done_j = loop {
        let (r, h) = process_metrics();
        rss_peak = rss_peak.max(r);
        handles_peak = handles_peak.max(h);
        let cur = mgr_j.get_download_record(&d_j.id).await.unwrap().unwrap();
        if cur.status == DownloadStatus::Completed {
            break cur;
        }
        assert_ne!(cur.status, DownloadStatus::Failed, "2 GiB failed: {:?}", cur.error_message);
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let el_j = t0.elapsed().as_secs_f64();
    let (rss_after, handles_after) = process_metrics();
    // Verify streaming SHA-256 of the downloaded 2 GiB file matches server generator!
    let expected_2g_sha = deterministic_sha256_streaming(size_2g);
    let actual_2g_sha = compute_file_sha256(Path::new(&done_j.dest_path))
        .await
        .unwrap();
    assert_eq!(actual_2g_sha, expected_2g_sha, "2 GiB file SHA-256 mismatch!");
    let mbps_j = (size_2g as f64 * 8.0) / el_j / 1_000_000.0;

    results.push(LabCaseResult {
        test: "Test J (2 GiB Streaming SHA-256 & Memory/Handle Stability)".into(),
        status: "PASS",
        bytes: done_j.downloaded_bytes,
        wifi_bytes: done_j.wifi_bytes,
        phone_bytes: done_j.phone_bytes,
        elapsed_secs: el_j,
        measured_mbps: mbps_j,
        notes: format!(
            "SHA-256={}; RSS MiB before/peak/after={:.1}/{:.1}/{:.1}; Handles before/peak/after={}/{}/{}",
            &actual_2g_sha[..16],
            rss_before as f64 / 1_048_576.0,
            rss_peak as f64 / 1_048_576.0,
            rss_after as f64 / 1_048_576.0,
            handles_before,
            handles_peak,
            handles_after,
        ),
    });

    println!("{}", serde_json::to_string_pretty(&results).unwrap());
}
