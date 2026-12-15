//! MultiNet CyberShield AI — NM-08.R1 Reliability & Safety Benchmark Runner
//!
//! Runs zero-mobile-data loopback verification suites plus real Wi-Fi upload benchmarks:
//! 1. 50 GiB Download & 50 GiB Upload through `LocalProxyServer` (incremental SHA-256 verified,
//!    O(1) per-flow buffer memory, RSS & Windows handle-leak monitoring).
//! 2. Kill-One-Path Mid-Transfer recovery using a resumable HTTP Range client across two
//!    throttled loopback paths (`127.0.0.1` + `127.0.0.2`).
//! 3. Local Streaming Soak (`--soak-secs 300` default for 5-min session verification, repeatable at
//!    `--soak-secs 7200` for a full 2-hour soak).
//! 4. Real Wi-Fi single-connection & multi-connection upload benchmark (`https://speed.cloudflare.com/__up`),
//!    plus 1 short `<= 100 MiB` mobile run only if a phone/USB adapter is physically connected.

use bonding_engine::local_proxy::{
    is_metered_limited_path, AffinityMode, LocalProxyConfig, LocalProxyServer, ReliabilitySettings,
};
use bonding_engine::wan_registry::{WanPathRecord, WanPathRegistry, WanPolicy};
use bonding_engine::PathHealth;
use interface_discovery::discover_interfaces_classified;
use network_core::{InterfaceKind, OperationalStatus};
use ring::digest::{Context as Sha256Context, Digest, SHA256};
use serde::Serialize;
use std::collections::HashMap;
use std::fs::{create_dir_all, File};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Mutex};

const REAL_UPLOAD_URL: &str = "https://speed.cloudflare.com/__up";
const DEFAULT_TRANSFER_BYTES: u64 = 50 * 1024 * 1024 * 1024; // 50 GiB = 53,687,091,200 B
const DEFAULT_KILL_PATH_BYTES: u64 = 128 * 1024 * 1024; // 128 MiB
const DEFAULT_SOAK_SECS: u64 = 300; // 5 min now; pass --soak-secs 7200 for 2 hours
const IO_CHUNK_BYTES: usize = 65_536;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SuiteMode {
    All,
    Local50g,
    KillPath,
    Soak,
    Upload,
    R1bRegression,
}

struct CliConfig {
    suite: SuiteMode,
    transfer_bytes: u64,
    repeats: usize,
    workers: usize,
    kill_path_bytes: u64,
    soak_secs: u64,
    upload_rounds: usize,
    regression_secs: u64,
    adapter_a_name: Option<String>,
    adapter_b_name: Option<String>,
    adapter_a_ifindex: Option<u32>,
    adapter_b_ifindex: Option<u32>,
    output_dir: PathBuf,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            suite: SuiteMode::All,
            transfer_bytes: DEFAULT_TRANSFER_BYTES,
            repeats: 1,
            workers: 8,
            kill_path_bytes: DEFAULT_KILL_PATH_BYTES,
            soak_secs: DEFAULT_SOAK_SECS,
            upload_rounds: 3,
            regression_secs: 60,
            adapter_a_name: None,
            adapter_b_name: None,
            adapter_a_ifindex: None,
            adapter_b_ifindex: None,
            output_dir: PathBuf::from("bench_results/r1"),
        }
    }
}

fn parse_cli() -> Result<CliConfig, String> {
    let mut cfg = CliConfig::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0usize;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_val = |idx: usize| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--suite" => {
                let v = next_val(i)?;
                cfg.suite = match v.as_str() {
                    "all" => SuiteMode::All,
                    "local50g" => SuiteMode::Local50g,
                    "kill" => SuiteMode::KillPath,
                    "soak" => SuiteMode::Soak,
                    "upload" => SuiteMode::Upload,
                    "r1b-regression" => SuiteMode::R1bRegression,
                    other => return Err(format!("unknown --suite value: {other}")),
                };
                i += 2;
            }
            "--repeats" => {
                cfg.repeats = next_val(i)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --repeats: {e}"))?
                    .max(1);
                i += 2;
            }
            "--regression-secs" => {
                cfg.regression_secs = next_val(i)?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --regression-secs: {e}"))?
                    .max(5);
                i += 2;
            }
            "--transfer-bytes" => {
                cfg.transfer_bytes = next_val(i)?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --transfer-bytes: {e}"))?;
                i += 2;
            }
            "--workers" => {
                cfg.workers = next_val(i)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --workers: {e}"))?
                    .max(1);
                i += 2;
            }
            "--kill-path-bytes" => {
                cfg.kill_path_bytes = next_val(i)?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --kill-path-bytes: {e}"))?;
                i += 2;
            }
            "--soak-secs" => {
                cfg.soak_secs = next_val(i)?
                    .parse::<u64>()
                    .map_err(|e| format!("invalid --soak-secs: {e}"))?;
                i += 2;
            }
            "--upload-rounds" => {
                cfg.upload_rounds = next_val(i)?
                    .parse::<usize>()
                    .map_err(|e| format!("invalid --upload-rounds: {e}"))?
                    .max(1);
                i += 2;
            }
            "--output-dir" => {
                cfg.output_dir = PathBuf::from(next_val(i)?);
                i += 2;
            }
            "--adapter-a-name" => {
                cfg.adapter_a_name = Some(next_val(i)?);
                i += 2;
            }
            "--adapter-b-name" => {
                cfg.adapter_b_name = Some(next_val(i)?);
                i += 2;
            }
            "--adapter-a-ifindex" => {
                cfg.adapter_a_ifindex = Some(
                    next_val(i)?
                        .parse::<u32>()
                        .map_err(|e| format!("invalid --adapter-a-ifindex: {e}"))?,
                );
                i += 2;
            }
            "--adapter-b-ifindex" => {
                cfg.adapter_b_ifindex = Some(
                    next_val(i)?
                        .parse::<u32>()
                        .map_err(|e| format!("invalid --adapter-b-ifindex: {e}"))?,
                );
                i += 2;
            }
            "--help" | "-h" => {
                println!(
                    "Usage: r1_reliability_benchmark [--suite all|local50g|kill|soak|upload] [--transfer-bytes N] [--workers 8] [--kill-path-bytes N] [--soak-secs 300] [--upload-rounds 3] [--output-dir bench_results/r1]"
                );
                std::process::exit(0);
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(cfg)
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProcStats {
    rss_bytes: u64,
    private_bytes: u64,
    handle_count: u32,
}

#[cfg(windows)]
fn sample_proc_stats() -> ProcStats {
    #[repr(C)]
    #[allow(non_snake_case)]
    struct ProcessMemoryCountersEx {
        cb: u32,
        PageFaultCount: u32,
        PeakWorkingSetSize: usize,
        WorkingSetSize: usize,
        QuotaPeakPagedPoolUsage: usize,
        QuotaPagedPoolUsage: usize,
        QuotaPeakNonPagedPoolUsage: usize,
        QuotaNonPagedPoolUsage: usize,
        PagefileUsage: usize,
        PeakPagefileUsage: usize,
        PrivateUsage: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessHandleCount(hProcess: isize, pdwHandleCount: *mut u32) -> i32;
        fn K32GetProcessMemoryInfo(
            Process: isize,
            ppsmemCounters: *mut ProcessMemoryCountersEx,
            cb: u32,
        ) -> i32;
    }

    let proc = unsafe { GetCurrentProcess() };
    let mut mem = ProcessMemoryCountersEx {
        cb: std::mem::size_of::<ProcessMemoryCountersEx>() as u32,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
        PrivateUsage: 0,
    };
    let mut handles: u32 = 0;
    unsafe {
        let _ = K32GetProcessMemoryInfo(proc, &mut mem, mem.cb);
        let _ = GetProcessHandleCount(proc, &mut handles);
    }
    ProcStats {
        rss_bytes: mem.WorkingSetSize as u64,
        private_bytes: mem.PrivateUsage as u64,
        handle_count: handles,
    }
}

#[cfg(not(windows))]
fn sample_proc_stats() -> ProcStats {
    ProcStats::default()
}

struct RssTracker {
    stop: Arc<AtomicBool>,
    min_rss: Arc<AtomicU64>,
    max_rss: Arc<AtomicU64>,
    min_handles: Arc<AtomicUsize>,
    max_handles: Arc<AtomicUsize>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl RssTracker {
    fn start() -> Self {
        let initial = sample_proc_stats();
        let stop = Arc::new(AtomicBool::new(false));
        let min_rss = Arc::new(AtomicU64::new(initial.rss_bytes));
        let max_rss = Arc::new(AtomicU64::new(initial.rss_bytes));
        let min_handles = Arc::new(AtomicUsize::new(initial.handle_count as usize));
        let max_handles = Arc::new(AtomicUsize::new(initial.handle_count as usize));

        let stop_c = Arc::clone(&stop);
        let min_r = Arc::clone(&min_rss);
        let max_r = Arc::clone(&max_rss);
        let min_h = Arc::clone(&min_handles);
        let max_h = Arc::clone(&max_handles);

        let join = tokio::spawn(async move {
            while !stop_c.load(Ordering::Relaxed) {
                let s = sample_proc_stats();
                min_r.fetch_min(s.rss_bytes, Ordering::Relaxed);
                max_r.fetch_max(s.rss_bytes, Ordering::Relaxed);
                min_h.fetch_min(s.handle_count as usize, Ordering::Relaxed);
                max_h.fetch_max(s.handle_count as usize, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        });
        Self {
            stop,
            min_rss,
            max_rss,
            min_handles,
            max_handles,
            join: Some(join),
        }
    }

    async fn finish(mut self) -> (f64, f64, u32, u32, ProcStats) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(j) = self.join.take() {
            let _ = j.await;
        }
        let end = sample_proc_stats();
        let min_rss = self.min_rss.load(Ordering::Relaxed).min(end.rss_bytes) as f64 / 1_048_576.0;
        let max_rss = self.max_rss.load(Ordering::Relaxed).max(end.rss_bytes) as f64 / 1_048_576.0;
        let min_h = self.min_handles.load(Ordering::Relaxed).min(end.handle_count as usize) as u32;
        let max_h = self.max_handles.load(Ordering::Relaxed).max(end.handle_count as usize) as u32;
        (min_rss, max_rss, min_h, max_h, end)
    }
}

fn make_loopback_path(id: &str, name: &str, ip: [u8; 4], is_phone: bool) -> WanPathRecord {
    WanPathRecord {
        path_id: id.to_string(),
        interface_id: format!("loopback-{id}"),
        interface_name: name.to_string(),
        mac_address: None,
        kind: InterfaceKind::Ethernet,
        local_ip: IpAddr::V4(Ipv4Addr::new(ip[0], ip[1], ip[2], ip[3])),
        gateway_ip: None,
        mtu: 1500,
        state: PathHealth::Healthy,
        available: true,
        rtt_ms: 1.0,
        loss_pct: 0.0,
        jitter_ms: 0.1,
        estimated_bandwidth_bps: 100_000_000.0,
        last_health_check_ms: 0,
        consecutive_failures: 0,
        last_error: None,
        tx_bytes: 0,
        acked_bytes: 0,
        adapter_guid: format!("guid-{id}"),
        interface_index: 0,
        relay_observed_ip: None,
        authenticated: true,
        relay_reachable: true,
        is_eligible: true,
        policy: WanPolicy::Primary,
        is_metered: is_phone,
        data_limit_bytes: None,
        data_used_bytes: 0,
        data_limit_reached: false,
    }
}

fn digest_hex(digest: &Digest) -> String {
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}

/// Position-independent deterministic byte generator (identical regardless of TCP read/write split
/// boundaries), enabling streaming incremental SHA-256 verification of 50+ GiB transfers in O(1) RAM.
fn fill_deterministic_block(buf: &mut [u8], stream_id: u64, mut offset: u64) {
    let salt = stream_id.wrapping_mul(0xBF58_476D_1CE4_E5B9);
    let mut i = 0usize;
    while i < buf.len() && (offset & 7) != 0 {
        let word = (offset & !7u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
        buf[i] = ((word >> ((offset & 7) * 8)) & 0xFF) as u8;
        i += 1;
        offset += 1;
    }
    while i + 8 <= buf.len() {
        let word = offset.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
        buf[i..i + 8].copy_from_slice(&word.to_le_bytes());
        i += 8;
        offset += 8;
    }
    while i < buf.len() {
        let word = (offset & !7u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ salt;
        buf[i] = ((word >> ((offset & 7) * 8)) & 0xFF) as u8;
        i += 1;
        offset += 1;
    }
}

/// Reads an HTTP/1.1 request head cleanly from `reader`, returning `(request_line, headers_map)`.
async fn read_http_head(
    reader: &mut BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> std::io::Result<Option<(String, HashMap<String, String>)>> {
    let mut first_line = String::new();
    let n = reader.read_line(&mut first_line).await?;
    if n == 0 {
        return Ok(None);
    }
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        let ln = reader.read_line(&mut line).await?;
        if ln == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    Ok(Some((first_line.trim().to_string(), headers)))
}

#[allow(dead_code)]
struct LoopbackServerControl {
    addr: SocketAddr,
    stop_tx: broadcast::Sender<()>,
    kill_ip_tx: broadcast::Sender<IpAddr>,
    total_rx_uploaded: Arc<AtomicU64>,
    uploaded_hashes: Arc<Mutex<HashMap<String, String>>>,
    throttle_bps_per_stream: Arc<AtomicU64>,
}

async fn start_local_test_server(
    initial_throttle_bps: u64,
) -> Result<LoopbackServerControl, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind local test server failed: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (stop_tx, _) = broadcast::channel::<()>(4);
    let (kill_ip_tx, _) = broadcast::channel::<IpAddr>(8);
    let total_rx_uploaded = Arc::new(AtomicU64::new(0));
    let uploaded_hashes = Arc::new(Mutex::new(HashMap::new()));
    let throttle_bps_per_stream = Arc::new(AtomicU64::new(initial_throttle_bps));

    let mut stop_rx = stop_tx.subscribe();
    let kill_tx_clone = kill_ip_tx.clone();
    let up_bytes_clone = Arc::clone(&total_rx_uploaded);
    let up_hashes_clone = Arc::clone(&uploaded_hashes);
    let throttle_clone = Arc::clone(&throttle_bps_per_stream);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.recv() => break,
                accept_res = listener.accept() => {
                    let Ok((stream, peer_addr)) = accept_res else { continue };
                    let _ = stream.set_nodelay(true);
                    let mut kill_rx = kill_tx_clone.subscribe();
                    let up_bytes = Arc::clone(&up_bytes_clone);
                    let up_hashes = Arc::clone(&up_hashes_clone);
                    let throttle_ref = Arc::clone(&throttle_clone);
                    tokio::spawn(async move {
                        let (rd, mut wr) = stream.into_split();
                        let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
                        loop {
                            let head = tokio::select! {
                                r = read_http_head(&mut reader) => match r {
                                    Ok(Some(h)) => h,
                                    _ => break,
                                },
                                k = kill_rx.recv() => {
                                    if k.ok() == Some(peer_addr.ip()) {
                                        break;
                                    }
                                    continue;
                                }
                            };
                            let (req_line, headers) = head;
                            let mut parts = req_line.split_whitespace();
                            let method = parts.next().unwrap_or("");
                            let target = parts.next().unwrap_or("/");
                            let close_conn = headers
                                .get("connection")
                                .is_some_and(|v| v.eq_ignore_ascii_case("close"));

                            if method == "GET" {
                                // Path: /blob/<stream_id>/<total_len> with optional Range: bytes=start-end
                                let segs: Vec<&str> = target.trim_start_matches('/').split('/').collect();
                                if segs.len() < 3 || segs[0] != "blob" {
                                    let _ = wr.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n").await;
                                    break;
                                }
                                let stream_id: u64 = segs[1].parse().unwrap_or(1);
                                let total_len: u64 = segs[2].parse().unwrap_or(0);
                                let (start, end_inclusive) = if let Some(range_val) = headers.get("range") {
                                    if let Some(spec) = range_val.strip_prefix("bytes=") {
                                        let mut rp = spec.split('-');
                                        let s = rp.next().and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
                                        let e = rp.next()
                                            .filter(|v| !v.is_empty())
                                            .and_then(|v| v.parse::<u64>().ok())
                                            .unwrap_or_else(|| total_len.saturating_sub(1));
                                        (s.min(total_len), e.min(total_len.saturating_sub(1)))
                                    } else {
                                        (0, total_len.saturating_sub(1))
                                    }
                                } else {
                                    (0, total_len.saturating_sub(1))
                                };
                                let send_len = if total_len == 0 || end_inclusive < start {
                                    0
                                } else {
                                    end_inclusive - start + 1
                                };
                                let status = if headers.contains_key("range") {
                                    "206 Partial Content"
                                } else {
                                    "200 OK"
                                };
                                let conn_hdr = if close_conn { "close" } else { "keep-alive" };
                                let hdr = format!(
                                    "HTTP/1.1 {status}\r\nContent-Length: {send_len}\r\nConnection: {conn_hdr}\r\n\r\n"
                                );
                                if wr.write_all(hdr.as_bytes()).await.is_err() {
                                    break;
                                }
                                let mut buf = vec![0u8; IO_CHUNK_BYTES];
                                let mut pos = start;
                                let mut remaining = send_len;
                                let t_start = Instant::now();
                                let mut sent_since = 0u64;
                                let mut killed = false;
                                let peer_ip = peer_addr.ip();
                                while remaining > 0 {
                                    let chunk = (remaining as usize).min(IO_CHUNK_BYTES);
                                    fill_deterministic_block(&mut buf[..chunk], stream_id, pos);
                                    tokio::select! {
                                        w = wr.write_all(&buf[..chunk]) => {
                                            if w.is_err() {
                                                killed = true;
                                                break;
                                            }
                                        }
                                        _ = async {
                                            while let Ok(ip) = kill_rx.recv().await {
                                                if ip == peer_ip {
                                                    break;
                                                }
                                            }
                                        } => {
                                            killed = true;
                                            break;
                                        }
                                    }
                                    pos += chunk as u64;
                                    remaining -= chunk as u64;
                                    sent_since += chunk as u64;

                                    let rate_bps = throttle_ref.load(Ordering::Relaxed);
                                    if rate_bps > 0 {
                                        let target_secs = (sent_since as f64 * 8.0) / (rate_bps as f64);
                                        let elapsed = t_start.elapsed().as_secs_f64();
                                        if target_secs > elapsed {
                                            tokio::time::sleep(Duration::from_secs_f64(target_secs - elapsed)).await;
                                        }
                                    }
                                }
                                if killed || close_conn {
                                    break;
                                }
                            } else if method == "PUT" || method == "POST" {
                                let content_len: u64 = headers
                                    .get("content-length")
                                    .and_then(|v| v.parse().ok())
                                    .unwrap_or(0);
                                let mut hasher = Sha256Context::new(&SHA256);
                                let mut buf = vec![0u8; IO_CHUNK_BYTES];
                                let mut remaining = content_len;
                                let mut rx_ok = true;
                                while remaining > 0 {
                                    let to_read = (remaining as usize).min(IO_CHUNK_BYTES);
                                    match reader.read(&mut buf[..to_read]).await {
                                        Ok(0) | Err(_) => {
                                            rx_ok = false;
                                            break;
                                        }
                                        Ok(n) => {
                                            hasher.update(&buf[..n]);
                                            up_bytes.fetch_add(n as u64, Ordering::Relaxed);
                                            remaining -= n as u64;
                                        }
                                    }
                                }
                                if !rx_ok {
                                    break;
                                }
                                let hash = digest_hex(&hasher.finish());
                                up_hashes.lock().await.insert(target.to_string(), hash.clone());
                                let conn_hdr = if close_conn { "close" } else { "keep-alive" };
                                let resp = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nX-Received-Bytes: {content_len}\r\nX-Sha256: {hash}\r\nConnection: {conn_hdr}\r\n\r\n"
                                );
                                if wr.write_all(resp.as_bytes()).await.is_err() || close_conn {
                                    break;
                                }
                            } else {
                                let _ = wr.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
                                break;
                            }
                        }
                    });
                }
            }
        }
    });

    Ok(LoopbackServerControl {
        addr,
        stop_tx,
        kill_ip_tx,
        total_rx_uploaded,
        uploaded_hashes,
        throttle_bps_per_stream,
    })
}

async fn open_proxy_http_tunnel(proxy_addr: SocketAddr, target_addr: SocketAddr) -> Result<TcpStream, String> {
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| format!("proxy connect failed: {e}"))?;
    let _ = stream.set_nodelay(true);
    let req = format!(
        "CONNECT {target_addr} HTTP/1.1\r\nHost: {target_addr}\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("CONNECT write failed: {e}"))?;
    let mut head_buf = [0u8; 512];
    let mut filled = 0usize;
    loop {
        if filled >= head_buf.len() {
            return Err("CONNECT response exceeded header buffer".to_string());
        }
        let n = stream
            .read(&mut head_buf[filled..])
            .await
            .map_err(|e| format!("CONNECT read failed: {e}"))?;
        if n == 0 {
            return Err("proxy closed before 200 Connection Established".to_string());
        }
        filled += n;
        if head_buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&head_buf[..filled]);
            if !text.starts_with("HTTP/1.1 200") && !text.starts_with("HTTP/1.0 200") {
                return Err(format!("CONNECT rejected: {text}"));
            }
            return Ok(stream);
        }
    }
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LargeTransferResult {
    direction: String,
    total_bytes: u64,
    workers: usize,
    elapsed_secs: f64,
    throughput_mbps: f64,
    hash_verified: bool,
    min_rss_mb: f64,
    max_rss_mb: f64,
    start_handles: u32,
    end_handles: u32,
    active_flows_after: usize,
}

async fn run_50gb_download_and_upload(
    total_bytes: u64,
    workers: usize,
) -> Result<(LargeTransferResult, LargeTransferResult), String> {
    let server = start_local_test_server(0).await?;

    let mut reg = WanPathRegistry::new();
    reg.insert_path_record(make_loopback_path("local-a", "Loopback A", [127, 0, 0, 1], false));
    reg.insert_path_record(make_loopback_path("local-b", "Loopback B", [127, 0, 0, 2], false));
    let reg_arc = Arc::new(Mutex::new(reg));

    let cfg = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(10),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };
    let proxy = Arc::new(LocalProxyServer::new(cfg, reg_arc));
    // Disable same-domain affinity so all parallel loopback streams utilize both registered paths.
    proxy
        .set_reliability_settings(ReliabilitySettings {
            affinity_window_secs: 0,
            ..Default::default()
        })
        .await;
    proxy.start().await?;
    let proxy_addr = proxy.bound_addr().await;

    // 1A: 50 GiB Download (streamed in 64 KiB chunks, verified with incremental SHA-256)
    let per_worker = total_bytes / workers as u64;
    let rem = total_bytes % workers as u64;

    let dl_start_stats = sample_proc_stats();
    let dl_tracker = RssTracker::start();
    let dl_t0 = Instant::now();
    let mut dl_handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let seg_len = per_worker + if w == 0 { rem } else { 0 };
        let stream_id = (w + 1) as u64;
        let target_addr = server.addr;
        dl_handles.push(tokio::spawn(async move {
            let stream = open_proxy_http_tunnel(proxy_addr, target_addr).await?;
            let (rd, mut wr) = stream.into_split();
            let req = format!(
                "GET /blob/{stream_id}/{seg_len} HTTP/1.1\r\nHost: {target_addr}\r\nConnection: close\r\n\r\n"
            );
            wr.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
            let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
            let _head = read_http_head(&mut reader)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing HTTP response".to_string())?;

            let mut client_hasher = Sha256Context::new(&SHA256);
            let mut expected_hasher = Sha256Context::new(&SHA256);
            let mut rx_buf = vec![0u8; IO_CHUNK_BYTES];
            let mut exp_buf = vec![0u8; IO_CHUNK_BYTES];
            let mut offset = 0u64;
            while offset < seg_len {
                let n = reader.read(&mut rx_buf).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err(format!("early EOF on download worker {w} at {offset}/{seg_len}"));
                }
                fill_deterministic_block(&mut exp_buf[..n], stream_id, offset);
                if rx_buf[..n] != exp_buf[..n] {
                    return Err(format!("byte mismatch on download worker {w} at offset {offset}"));
                }
                client_hasher.update(&rx_buf[..n]);
                expected_hasher.update(&exp_buf[..n]);
                offset += n as u64;
            }
            Ok::<(u64, String, String), String>((
                offset,
                digest_hex(&client_hasher.finish()),
                digest_hex(&expected_hasher.finish()),
            ))
        }));
    }

    let mut dl_total = 0u64;
    let mut dl_hash_ok = true;
    for h in dl_handles {
        let (bytes, got, exp) = h.await.map_err(|e| e.to_string())??;
        dl_total += bytes;
        if got != exp {
            dl_hash_ok = false;
        }
    }
    let dl_elapsed = dl_t0.elapsed().as_secs_f64();
    let (dl_min_rss, dl_max_rss, _, _, dl_end_stats) = dl_tracker.finish().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let dl_active_after = proxy.snapshot_telemetry().await.active_flows_count;

    let dl_res = LargeTransferResult {
        direction: "download".into(),
        total_bytes: dl_total,
        workers,
        elapsed_secs: dl_elapsed,
        throughput_mbps: (dl_total as f64 * 8.0) / dl_elapsed.max(0.001) / 1_000_000.0,
        hash_verified: dl_hash_ok && dl_total == total_bytes,
        min_rss_mb: dl_min_rss,
        max_rss_mb: dl_max_rss,
        start_handles: dl_start_stats.handle_count,
        end_handles: dl_end_stats.handle_count,
        active_flows_after: dl_active_after,
    };

    // 1B: 50 GiB Upload (streamed 64 KiB chunks via PUT, server + client SHA-256 compared)
    let ul_start_stats = sample_proc_stats();
    let ul_tracker = RssTracker::start();
    let ul_t0 = Instant::now();
    let mut ul_handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let seg_len = per_worker + if w == 0 { rem } else { 0 };
        let stream_id = (100 + w) as u64;
        let path = format!("/upload/{stream_id}");
        let target_addr = server.addr;
        ul_handles.push(tokio::spawn(async move {
            let stream = open_proxy_http_tunnel(proxy_addr, target_addr).await?;
            let (rd, mut wr) = stream.into_split();
            let head = format!(
                "PUT {path} HTTP/1.1\r\nHost: {target_addr}\r\nContent-Length: {seg_len}\r\nConnection: close\r\n\r\n"
            );
            wr.write_all(head.as_bytes()).await.map_err(|e| e.to_string())?;

            let mut client_hasher = Sha256Context::new(&SHA256);
            let mut tx_buf = vec![0u8; IO_CHUNK_BYTES];
            let mut offset = 0u64;
            while offset < seg_len {
                let chunk = ((seg_len - offset) as usize).min(IO_CHUNK_BYTES);
                fill_deterministic_block(&mut tx_buf[..chunk], stream_id, offset);
                client_hasher.update(&tx_buf[..chunk]);
                wr.write_all(&tx_buf[..chunk]).await.map_err(|e| e.to_string())?;
                offset += chunk as u64;
            }
            wr.flush().await.map_err(|e| e.to_string())?;
            let client_hash = digest_hex(&client_hasher.finish());

            let mut reader = BufReader::new(rd);
            let (_, resp_headers) = read_http_head(&mut reader)
                .await
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing upload response".to_string())?;
            let server_hash = resp_headers.get("x-sha256").cloned().unwrap_or_default();
            let server_bytes: u64 = resp_headers
                .get("x-received-bytes")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            Ok::<(u64, String, String, u64), String>((offset, client_hash, server_hash, server_bytes))
        }));
    }

    let mut ul_total = 0u64;
    let mut ul_hash_ok = true;
    for h in ul_handles {
        let (sent, c_hash, s_hash, s_bytes) = h.await.map_err(|e| e.to_string())??;
        ul_total += s_bytes;
        if c_hash != s_hash || sent != s_bytes {
            ul_hash_ok = false;
        }
    }
    let ul_elapsed = ul_t0.elapsed().as_secs_f64();
    let (ul_min_rss, ul_max_rss, _, _, ul_end_stats) = ul_tracker.finish().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let ul_active_after = proxy.snapshot_telemetry().await.active_flows_count;

    let ul_res = LargeTransferResult {
        direction: "upload".into(),
        total_bytes: ul_total,
        workers,
        elapsed_secs: ul_elapsed,
        throughput_mbps: (ul_total as f64 * 8.0) / ul_elapsed.max(0.001) / 1_000_000.0,
        hash_verified: ul_hash_ok && ul_total == total_bytes && server.total_rx_uploaded.load(Ordering::Relaxed) >= total_bytes,
        min_rss_mb: ul_min_rss,
        max_rss_mb: ul_max_rss,
        start_handles: ul_start_stats.handle_count,
        end_handles: ul_end_stats.handle_count,
        active_flows_after: ul_active_after,
    };

    proxy.stop();
    let _ = server.stop_tx.send(());
    Ok((dl_res, ul_res))
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct KillPathResult {
    total_bytes: u64,
    workers: usize,
    elapsed_secs: f64,
    broken_connections: usize,
    resumed_retries: usize,
    hash_verified: bool,
    path_a_bytes_after: u64,
    path_b_bytes_after: u64,
}

async fn run_kill_one_path_test(total_bytes: u64, workers: usize) -> Result<KillPathResult, String> {
    // 25 Mbps per stream so the multi-segment transfer stays in flight long enough for mid-transfer kill.
    let server = start_local_test_server(25_000_000).await?;

    let mut reg = WanPathRegistry::new();
    reg.insert_path_record(make_loopback_path("local-a", "Loopback A", [127, 0, 0, 1], false));
    reg.insert_path_record(make_loopback_path("local-b", "Loopback B", [127, 0, 0, 2], false));
    let reg_arc = Arc::new(Mutex::new(reg));

    let cfg = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(10),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };
    let proxy = Arc::new(LocalProxyServer::new(cfg, Arc::clone(&reg_arc)));
    proxy
        .set_reliability_settings(ReliabilitySettings {
            affinity_window_secs: 0,
            ..Default::default()
        })
        .await;
    // Seed equal EWMAs so concurrent segments spread cleanly across both local paths before kill.
    proxy.seed_path_throughput_sample("local-a", 30_000_000.0).await;
    proxy.seed_path_throughput_sample("local-b", 30_000_000.0).await;
    proxy.start().await?;
    let proxy_addr = proxy.bound_addr().await;

    let broken_connections = Arc::new(AtomicUsize::new(0));
    let resumed_retries = Arc::new(AtomicUsize::new(0));

    // Kill local-b after 1200 ms: mark unhealthy in registry AND terminate active sockets from 127.0.0.2!
    let kill_reg = Arc::clone(&reg_arc);
    let kill_tx = server.kill_ip_tx.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(1200)).await;
        {
            let mut r = kill_reg.lock().await;
            let mut p = make_loopback_path("local-b", "Loopback B", [127, 0, 0, 2], false);
            p.available = false;
            p.state = PathHealth::Unhealthy;
            r.insert_path_record(p);
        }
        let _ = kill_tx.send(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)));
    });

    let t0 = Instant::now();
    let per_worker = total_bytes / workers as u64;
    let rem = total_bytes % workers as u64;
    let mut handles = Vec::with_capacity(workers);

    for w in 0..workers {
        let seg_len = per_worker + if w == 0 { rem } else { 0 };
        let stream_id = (500 + w) as u64;
        let target_addr = server.addr;
        let broken_ref = Arc::clone(&broken_connections);
        let retries_ref = Arc::clone(&resumed_retries);
        handles.push(tokio::spawn(async move {
            let mut offset = 0u64;
            let mut got_hasher = Sha256Context::new(&SHA256);
            let mut exp_hasher = Sha256Context::new(&SHA256);
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            let mut exp_buf = vec![0u8; IO_CHUNK_BYTES];

            while offset < seg_len {
                let Ok(stream) = open_proxy_http_tunnel(proxy_addr, target_addr).await else {
                    retries_ref.fetch_add(1, Ordering::Relaxed);
                    tokio::time::sleep(Duration::from_millis(30)).await;
                    continue;
                };
                let (rd, mut wr) = stream.into_split();
                let req = format!(
                    "GET /blob/{stream_id}/{seg_len} HTTP/1.1\r\nHost: {target_addr}\r\nRange: bytes={offset}-{}\r\nConnection: close\r\n\r\n",
                    seg_len - 1
                );
                if wr.write_all(req.as_bytes()).await.is_err() {
                    broken_ref.fetch_add(1, Ordering::Relaxed);
                    retries_ref.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
                let Some((resp_line, resp_hdrs)) = read_http_head(&mut reader).await.ok().flatten() else {
                    broken_ref.fetch_add(1, Ordering::Relaxed);
                    retries_ref.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                if !resp_line.contains("200") && !resp_line.contains("206") {
                    return Err(format!("unexpected HTTP status on resume: {resp_line} ({resp_hdrs:?})"));
                }

                while offset < seg_len {
                    match reader.read(&mut buf).await {
                        Ok(0) => {
                            if offset < seg_len {
                                broken_ref.fetch_add(1, Ordering::Relaxed);
                                retries_ref.fetch_add(1, Ordering::Relaxed);
                            }
                            break;
                        }
                        Ok(n) => {
                            fill_deterministic_block(&mut exp_buf[..n], stream_id, offset);
                            if buf[..n] != exp_buf[..n] {
                                let preview = 16.min(n);
                                return Err(format!(
                                    "corrupt resume byte at {offset} (worker={w}, stream={stream_id}, n={n}, resp={resp_line:?}, got={:02x?}, exp={:02x?})",
                                    &buf[..preview],
                                    &exp_buf[..preview]
                                ));
                            }
                            got_hasher.update(&buf[..n]);
                            exp_hasher.update(&exp_buf[..n]);
                            offset += n as u64;
                        }
                        Err(_) => {
                            broken_ref.fetch_add(1, Ordering::Relaxed);
                            retries_ref.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                }
            }
            Ok::<(u64, String, String), String>((
                offset,
                digest_hex(&got_hasher.finish()),
                digest_hex(&exp_hasher.finish()),
            ))
        }));
    }

    let mut total_got = 0u64;
    let mut hash_ok = true;
    for h in handles {
        let (b, g, e) = h.await.map_err(|e| e.to_string())??;
        total_got += b;
        if g != e {
            hash_ok = false;
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let telem = proxy.snapshot_telemetry().await;
    proxy.stop();
    let _ = server.stop_tx.send(());

    Ok(KillPathResult {
        total_bytes: total_got,
        workers,
        elapsed_secs: elapsed,
        broken_connections: broken_connections.load(Ordering::Relaxed),
        resumed_retries: resumed_retries.load(Ordering::Relaxed),
        hash_verified: hash_ok && total_got == total_bytes,
        path_a_bytes_after: telem.per_path_rx_bytes.get("local-a").copied().unwrap_or(0),
        path_b_bytes_after: telem.per_path_rx_bytes.get("local-b").copied().unwrap_or(0),
    })
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct SoakResult {
    duration_secs: f64,
    segments_fetched: u64,
    multi_bursts_completed: u64,
    stalls: u64,
    errors: u64,
    total_bytes: u64,
    avg_mbps: f64,
    min_rss_mb: f64,
    max_rss_mb: f64,
    start_handles: u32,
    end_handles: u32,
    path_a_bytes: u64,
    path_b_bytes: u64,
}

async fn run_local_streaming_soak(soak_secs: u64) -> Result<SoakResult, String> {
    // 25 Mbps per stream -> 3 MiB segment completes in ~0.96s (well below 4.0s playback stall window).
    let server = start_local_test_server(25_000_000).await?;

    let mut reg = WanPathRegistry::new();
    reg.insert_path_record(make_loopback_path("local-a", "Loopback A", [127, 0, 0, 1], false));
    reg.insert_path_record(make_loopback_path("local-b", "Loopback B", [127, 0, 0, 2], false));
    let proxy = Arc::new(LocalProxyServer::new(
        LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(3),
            idle_timeout: Duration::from_secs(15),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        },
        Arc::new(Mutex::new(reg)),
    ));
    proxy
        .set_reliability_settings(ReliabilitySettings {
            affinity_window_secs: 0,
            ..Default::default()
        })
        .await;
    proxy.start().await?;
    let proxy_addr = proxy.bound_addr().await;

    let start_stats = sample_proc_stats();
    let tracker = RssTracker::start();
    let deadline = Instant::now() + Duration::from_secs(soak_secs);
    let t0 = Instant::now();

    let seg_bytes = 3 * 1024 * 1024u64; // 3 MiB HLS segment (4s @ ~6-8 Mbps)
    let mut segments_fetched = 0u64;
    let mut bursts_completed = 0u64;
    let mut stalls = 0u64;
    let mut errors = 0u64;
    let mut total_bytes = 0u64;
    let mut next_burst = Instant::now() + Duration::from_secs(30);

    while Instant::now() < deadline {
        let seg_t0 = Instant::now();
        let target_addr = server.addr;
        let ok = async {
            let stream = open_proxy_http_tunnel(proxy_addr, target_addr).await?;
            let (rd, mut wr) = stream.into_split();
            let req = format!(
                "GET /blob/901/{seg_bytes} HTTP/1.1\r\nHost: {target_addr}\r\nConnection: close\r\n\r\n"
            );
            wr.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
            let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
            read_http_head(&mut reader).await.map_err(|e| e.to_string())?;
            let mut buf = vec![0u8; IO_CHUNK_BYTES];
            let mut got = 0u64;
            while got < seg_bytes {
                let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("soak EOF".into());
                }
                got += n as u64;
            }
            Ok::<u64, String>(got)
        }
        .await;

        match ok {
            Ok(b) => {
                segments_fetched += 1;
                total_bytes += b;
                if seg_t0.elapsed().as_secs_f64() > 4.0 {
                    stalls += 1;
                }
            }
            Err(_) => {
                errors += 1;
            }
        }

        if Instant::now() >= next_burst && Instant::now() < deadline {
            next_burst = Instant::now() + Duration::from_secs(30);
            let burst_bytes = 1_048_576u64;
            let mut b_handles = Vec::new();
            for bw in 0..4u64 {
                let addr = server.addr;
                b_handles.push(tokio::spawn(async move {
                    let s = open_proxy_http_tunnel(proxy_addr, addr).await?;
                    let (rd, mut wr) = s.into_split();
                    let req = format!(
                        "GET /blob/{}/{burst_bytes} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n",
                        950 + bw
                    );
                    wr.write_all(req.as_bytes()).await.map_err(|e| e.to_string())?;
                    let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
                    read_http_head(&mut reader).await.map_err(|e| e.to_string())?;
                    let mut buf = vec![0u8; IO_CHUNK_BYTES];
                    let mut got = 0u64;
                    while got < burst_bytes {
                        let n = reader.read(&mut buf).await.map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        got += n as u64;
                    }
                    Ok::<u64, String>(got)
                }));
            }
            for h in b_handles {
                match h.await {
                    Ok(Ok(b)) => total_bytes += b,
                    _ => errors += 1,
                }
            }
            bursts_completed += 1;
        }
    }

    let elapsed = t0.elapsed().as_secs_f64();
    let (min_rss_mb, max_rss_mb, _, _, end_stats) = tracker.finish().await;
    tokio::time::sleep(Duration::from_millis(80)).await;
    let telem = proxy.snapshot_telemetry().await;
    proxy.stop();
    let _ = server.stop_tx.send(());

    Ok(SoakResult {
        duration_secs: elapsed,
        segments_fetched,
        multi_bursts_completed: bursts_completed,
        stalls,
        errors,
        total_bytes,
        avg_mbps: (total_bytes as f64 * 8.0) / elapsed.max(0.001) / 1_000_000.0,
        min_rss_mb,
        max_rss_mb,
        start_handles: start_stats.handle_count,
        end_handles: end_stats.handle_count,
        path_a_bytes: telem.per_path_rx_bytes.get("local-a").copied().unwrap_or(0),
        path_b_bytes: telem.per_path_rx_bytes.get("local-b").copied().unwrap_or(0),
    })
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadBenchmarkCell {
    adapter: String,
    mode: String,
    rounds: usize,
    total_bytes: u64,
    median_mbps: f64,
    round_mbps: Vec<f64>,
    errors: usize,
    note: Option<String>,
}

async fn run_real_upload_benchmark(
    rounds: usize,
    adapter_a_name: Option<&str>,
    adapter_b_name: Option<&str>,
    adapter_a_ifindex: Option<u32>,
    adapter_b_ifindex: Option<u32>,
) -> Vec<UploadBenchmarkCell> {
    let classified = match discover_interfaces_classified() {
        Ok(i) => i,
        Err(e) => {
            return vec![UploadBenchmarkCell {
                adapter: "unknown".into(),
                mode: "blocked".into(),
                rounds: 0,
                total_bytes: 0,
                median_mbps: 0.0,
                round_mbps: vec![],
                errors: 0,
                note: Some(format!("BLOCKED: interface discovery failed: {e}")),
            }];
        }
    };

    let no_overrides = HashMap::new();
    let mut reg = WanPathRegistry::new();
    for (iface, meta) in &classified {
        if iface.is_physical
            && iface.operational_status == OperationalStatus::Up
            && !meta.category.is_excluded()
        {
            let _ = reg.register_interface_with_metadata(
                iface,
                meta.category,
                meta.os_metered,
                &no_overrides,
            );
        }
    }
    reg.mark_eligible_paths_available();
    let paths: Vec<WanPathRecord> = reg
        .list_paths()
        .into_iter()
        .filter(|p| p.is_eligible && p.available)
        .collect();

    let matches_selector = |p: &WanPathRecord, name_opt: Option<&str>, idx_opt: Option<u32>| -> bool {
        if let Some(idx) = idx_opt {
            if p.interface_index == idx {
                return true;
            }
        }
        if let Some(needle) = name_opt {
            let nl = needle.trim().to_lowercase();
            if !nl.is_empty() && p.interface_name.to_lowercase().contains(&nl) {
                return true;
            }
        }
        false
    };

    let mut out = Vec::new();
    let Some(wifi) = paths
        .iter()
        .find(|p| matches_selector(p, adapter_a_name, adapter_a_ifindex))
        .or_else(|| {
            paths
                .iter()
                .find(|p| p.kind == InterfaceKind::Wifi && !is_metered_limited_path(p))
        })
        .cloned()
    else {
        out.push(UploadBenchmarkCell {
            adapter: "Primary Wi-Fi".into(),
            mode: "blocked".into(),
            rounds: 0,
            total_bytes: 0,
            median_mbps: 0.0,
            round_mbps: vec![],
            errors: 0,
            note: Some("BLOCKED: no active Wi-Fi adapter found".into()),
        });
        return out;
    };

    let reg_arc = Arc::new(Mutex::new(reg));
    let proxy = Arc::new(LocalProxyServer::new(
        LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(8),
            idle_timeout: Duration::from_secs(30),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        },
        reg_arc,
    ));
    if let Err(e) = proxy.start().await {
        out.push(UploadBenchmarkCell {
            adapter: wifi.interface_name,
            mode: "blocked".into(),
            rounds: 0,
            total_bytes: 0,
            median_mbps: 0.0,
            round_mbps: vec![],
            errors: 1,
            note: Some(format!("proxy start failed: {e}")),
        });
        return out;
    }
    let proxy_addr = proxy.bound_addr().await;
    let proxy_url = format!("http://{proxy_addr}");

    let run_upload_mode = |if_idx: u32, adapter_name: String, concurrency: usize, bytes_per_req: usize, r_count: usize, mode_label: &str| {
        let proxy_url = proxy_url.clone();
        let mode_label = mode_label.to_string();
        async move {
            let mut round_mbps = Vec::new();
            let mut total_bytes = 0u64;
            let mut errors = 0usize;
            for _ in 0..r_count {
                let mut client_builder = reqwest::Client::builder()
                    .pool_max_idle_per_host(0)
                    .connect_timeout(Duration::from_secs(10))
                    .timeout(Duration::from_secs(45));
                if let Ok(p) = reqwest::Proxy::all(&proxy_url) {
                    let mut headers = reqwest::header::HeaderMap::new();
                    if let Ok(v) = reqwest::header::HeaderValue::from_str(&if_idx.to_string()) {
                        headers.insert("x-interface-index", v);
                    }
                    client_builder = client_builder.proxy(p.headers(headers));
                }
                let Ok(client) = client_builder.build() else {
                    errors += 1;
                    continue;
                };
                let payload = Arc::new(vec![0x5Au8; bytes_per_req]);
                let t0 = Instant::now();
                let mut tasks = Vec::new();
                for _ in 0..concurrency {
                    let c = client.clone();
                    let body = payload.as_ref().clone();
                    tasks.push(tokio::spawn(async move {
                        let resp = c.post(REAL_UPLOAD_URL).body(body).send().await?;
                        if !resp.status().is_success() {
                            return Err::<usize, reqwest::Error>(resp.error_for_status().unwrap_err());
                        }
                        Ok(bytes_per_req)
                    }));
                }
                let mut ok_bytes = 0u64;
                for t in tasks {
                    match t.await {
                        Ok(Ok(n)) => ok_bytes += n as u64,
                        _ => errors += 1,
                    }
                }
                let dt = t0.elapsed().as_secs_f64();
                total_bytes += ok_bytes;
                if ok_bytes > 0 {
                    round_mbps.push((ok_bytes as f64 * 8.0) / dt.max(0.01) / 1_000_000.0);
                }
            }
            let mut sorted = round_mbps.clone();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let median = if sorted.is_empty() {
                0.0
            } else {
                sorted[sorted.len() / 2]
            };
            UploadBenchmarkCell {
                adapter: adapter_name,
                mode: mode_label,
                rounds: r_count,
                total_bytes,
                median_mbps: median,
                round_mbps,
                errors,
                note: None,
            }
        }
    };

    // Wi-Fi single-conn (1 x 4 MiB per round) and multi-conn (4 x 2 MiB per round) -> ~36 MiB total
    out.push(run_upload_mode(wifi.interface_index, wifi.interface_name.clone(), 1, 4 * 1024 * 1024, rounds, "single-conn").await);
    out.push(run_upload_mode(wifi.interface_index, wifi.interface_name.clone(), 4, 2 * 1024 * 1024, rounds, "multi-conn").await);

    if let Some(phone) = paths
        .iter()
        .find(|p| p.interface_index != wifi.interface_index && matches_selector(p, adapter_b_name, adapter_b_ifindex))
        .or_else(|| {
            paths
                .iter()
                .find(|p| p.interface_index != wifi.interface_index && is_metered_limited_path(p))
        })
        .cloned()
    {
        // <= 100 MiB guard: single short 4 x 2 MiB = 8 MiB run
        out.push(run_upload_mode(phone.interface_index, phone.interface_name, 4, 2 * 1024 * 1024, 1, "mobile-short").await);
    } else {
        out.push(UploadBenchmarkCell {
            adapter: "Secondary USB / limited connection".into(),
            mode: "mobile-short".into(),
            rounds: 0,
            total_bytes: 0,
            median_mbps: 0.0,
            round_mbps: vec![],
            errors: 0,
            note: Some("BLOCKED: secondary USB/limited adapter is disconnected (0 bytes spent)".into()),
        });
    }

    proxy.stop();
    out
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegressionTrialRow {
    mode: String,
    round: usize,
    elapsed_secs: f64,
    total_bytes: u64,
    mbps: f64,
    path_a_bytes: u64,
    path_b_bytes: u64,
    boost_paused: bool,
    errors: usize,
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct RegressionComparisonSummary {
    trials_per_mode: usize,
    secs_per_trial: u64,
    workers: usize,
    path_a_cap_mbps: f64,
    path_b_cap_mbps: f64,
    pre_r1_median_mbps: f64,
    r1b_smart_median_mbps: f64,
    delta_pct: f64,
    within_5_pct: bool,
    trials: Vec<RegressionTrialRow>,
}

/// Starts a two-path shared-pacer HTTP server where `127.0.0.1` shares `cap_a_bps` aggregate
/// capacity and `127.0.0.2` shares `cap_b_bps` aggregate capacity across any number of workers.
async fn start_shared_pacer_server(
    cap_a_bps: u64,
    cap_b_bps: u64,
) -> Result<(SocketAddr, broadcast::Sender<()>), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| format!("bind shared pacer server failed: {e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let (stop_tx, _) = broadcast::channel::<()>(4);
    let mut stop_rx = stop_tx.subscribe();

    let pacer_a = Arc::new(Mutex::new(Instant::now()));
    let pacer_b = Arc::new(Mutex::new(Instant::now()));

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop_rx.recv() => break,
                res = listener.accept() => {
                    let Ok((stream, peer_addr)) = res else { continue };
                    let _ = stream.set_nodelay(true);
                    let peer_ip = peer_addr.ip();
                    let (pacer, cap_bps) = if peer_ip == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)) {
                        (Arc::clone(&pacer_b), cap_b_bps)
                    } else {
                        (Arc::clone(&pacer_a), cap_a_bps)
                    };
                    tokio::spawn(async move {
                        let (rd, mut wr) = stream.into_split();
                        let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
                        loop {
                            let Ok(Some((req_line, _headers))) = read_http_head(&mut reader).await else {
                                break;
                            };
                            let target = req_line.split_whitespace().nth(1).unwrap_or("/");
                            let segs: Vec<&str> = target.trim_start_matches('/').split('/').collect();
                            let total_len: u64 = segs.get(2).and_then(|s| s.parse().ok()).unwrap_or(2_097_152);
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nConnection: keep-alive\r\n\r\n"
                            );
                            if wr.write_all(hdr.as_bytes()).await.is_err() {
                                break;
                            }
                            let buf = vec![0xA5u8; 32_768];
                            let mut remaining = total_len;
                            while remaining > 0 {
                                let chunk = (remaining as usize).min(buf.len());
                                if cap_bps > 0 {
                                    let slot_dur = Duration::from_secs_f64((chunk as f64 * 8.0) / cap_bps as f64);
                                    let wait_until = {
                                        let mut next = pacer.lock().await;
                                        let now = Instant::now();
                                        let base = if *next < now { now } else { *next };
                                        let scheduled = base + slot_dur;
                                        *next = scheduled;
                                        scheduled
                                    };
                                    let now = Instant::now();
                                    if wait_until > now {
                                        tokio::time::sleep(wait_until - now).await;
                                    }
                                }
                                if wr.write_all(&buf[..chunk]).await.is_err() {
                                    return;
                                }
                                remaining -= chunk as u64;
                            }
                        }
                    });
                }
            }
        }
    });

    Ok((addr, stop_tx))
}

async fn run_r1b_regression_benchmark(
    rounds: usize,
    secs_per_trial: u64,
    workers: usize,
) -> Result<RegressionComparisonSummary, String> {
    let cap_a_bps = 38_000_000u64;
    let cap_b_bps = 12_000_000u64;
    let (server_addr, stop_server) = start_shared_pacer_server(cap_a_bps, cap_b_bps).await?;

    let mut reg = WanPathRegistry::new();
    let mut pa = make_loopback_path("local-a", "Loopback A (38M)", [127, 0, 0, 1], false);
    pa.rtt_ms = 12.0;
    let mut pb = make_loopback_path("local-b", "Loopback B (12M)", [127, 0, 0, 2], true);
    pb.rtt_ms = 32.0;
    reg.insert_path_record(pa);
    reg.insert_path_record(pb);

    let proxy = Arc::new(LocalProxyServer::new(
        LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(30),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        },
        Arc::new(Mutex::new(reg)),
    ));
    proxy.start().await?;
    let proxy_addr = proxy.bound_addr().await;

    let mut trials = Vec::new();
    let mut pre_r1_mbps_list = Vec::new();
    let mut r1b_mbps_list = Vec::new();
    let chunk_size = 1_048_576u64; // 1 MiB requests against same endpoint continuously for 60s

    for round in 1..=rounds {
        let pair: [(&str, AffinityMode); 2] = if round % 2 == 1 {
            [
                ("pre_r1_off", AffinityMode::Off),
                ("r1b_smart_n2", AffinityMode::Smart),
            ]
        } else {
            [
                ("r1b_smart_n2", AffinityMode::Smart),
                ("pre_r1_off", AffinityMode::Off),
            ]
        };

        for (label, aff_mode) in pair {
            proxy.reset_scheduler_state_for_benchmark().await;
            proxy
                .set_reliability_settings(ReliabilitySettings {
                    safe_sites_wifi_only: true,
                    affinity_mode: aff_mode,
                    affinity_smart_max_flows: 2,
                    affinity_window_secs: 300,
                    ..Default::default()
                })
                .await;

            let before = proxy.snapshot_telemetry().await;
            let before_a = before.per_path_rx_bytes.get("local-a").copied().unwrap_or(0);
            let before_b = before.per_path_rx_bytes.get("local-b").copied().unwrap_or(0);

            let deadline = Instant::now() + Duration::from_secs(secs_per_trial);
            let t0 = Instant::now();
            let err_cnt = Arc::new(AtomicUsize::new(0));
            let mut handles = Vec::with_capacity(workers);

            for w in 0..workers {
                let err_ref = Arc::clone(&err_cnt);
                handles.push(tokio::spawn(async move {
                    let mut worker_bytes = 0u64;
                    let mut buf = vec![0u8; 32_768];
                    while Instant::now() < deadline {
                        let Ok(stream) = open_proxy_http_tunnel(proxy_addr, server_addr).await else {
                            err_ref.fetch_add(1, Ordering::Relaxed);
                            tokio::time::sleep(Duration::from_millis(20)).await;
                            continue;
                        };
                        let (rd, mut wr) = stream.into_split();
                        let mut reader = BufReader::with_capacity(IO_CHUNK_BYTES, rd);
                        let req = format!(
                            "GET /blob/{}/{chunk_size} HTTP/1.1\r\nHost: {server_addr}\r\nConnection: close\r\n\r\n",
                            700 + w
                        );
                        if wr.write_all(req.as_bytes()).await.is_err() {
                            err_ref.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        if read_http_head(&mut reader).await.ok().flatten().is_none() {
                            err_ref.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let mut rem = chunk_size;
                        while rem > 0 {
                            let to_read = (rem as usize).min(buf.len());
                            match reader.read(&mut buf[..to_read]).await {
                                Ok(0) | Err(_) => {
                                    err_ref.fetch_add(1, Ordering::Relaxed);
                                    break;
                                }
                                Ok(n) => {
                                    worker_bytes += n as u64;
                                    rem -= n as u64;
                                }
                            }
                        }
                    }
                    worker_bytes
                }));
            }

            let mut total_bytes = 0u64;
            for h in handles {
                total_bytes += h.await.unwrap_or(0);
            }
            let elapsed = t0.elapsed().as_secs_f64();
            tokio::time::sleep(Duration::from_millis(80)).await;
            let after = proxy.snapshot_telemetry().await;
            let path_a_bytes = after
                .per_path_rx_bytes
                .get("local-a")
                .copied()
                .unwrap_or(0)
                .saturating_sub(before_a);
            let path_b_bytes = after
                .per_path_rx_bytes
                .get("local-b")
                .copied()
                .unwrap_or(0)
                .saturating_sub(before_b);
            let mbps = (total_bytes as f64 * 8.0) / elapsed.max(0.01) / 1_000_000.0;

            if aff_mode == AffinityMode::Off {
                pre_r1_mbps_list.push(mbps);
            } else {
                r1b_mbps_list.push(mbps);
            }

            println!(
                "  R{round} [{label}]: {:.2} Mbps over {:.1}s ({} B; pathA={} B pathB={} B, paused={}, errs={})",
                mbps,
                elapsed,
                total_bytes,
                path_a_bytes,
                path_b_bytes,
                after.boost_paused,
                err_cnt.load(Ordering::Relaxed)
            );
            trials.push(RegressionTrialRow {
                mode: label.to_string(),
                round,
                elapsed_secs: elapsed,
                total_bytes,
                mbps,
                path_a_bytes,
                path_b_bytes,
                boost_paused: after.boost_paused,
                errors: err_cnt.load(Ordering::Relaxed),
            });
        }
    }

    proxy.stop();
    let _ = stop_server.send(());

    pre_r1_mbps_list.sort_by(|a, b| a.total_cmp(b));
    r1b_mbps_list.sort_by(|a, b| a.total_cmp(b));
    let pre_med = pre_r1_mbps_list[pre_r1_mbps_list.len() / 2];
    let r1b_med = r1b_mbps_list[r1b_mbps_list.len() / 2];
    let delta_pct = if pre_med > 0.0 {
        ((r1b_med - pre_med) / pre_med) * 100.0
    } else {
        0.0
    };

    Ok(RegressionComparisonSummary {
        trials_per_mode: rounds,
        secs_per_trial,
        workers,
        path_a_cap_mbps: cap_a_bps as f64 / 1_000_000.0,
        path_b_cap_mbps: cap_b_bps as f64 / 1_000_000.0,
        pre_r1_median_mbps: pre_med,
        r1b_smart_median_mbps: r1b_med,
        delta_pct,
        within_5_pct: delta_pct.abs() <= 5.0,
        trials,
    })
}

#[derive(Debug, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct FullSummary {
    local_50g_download: Option<LargeTransferResult>,
    local_50g_upload: Option<LargeTransferResult>,
    #[serde(default)]
    local_50g_repeat_runs: Vec<LargeTransferResult>,
    kill_one_path: Option<KillPathResult>,
    local_streaming_soak: Option<SoakResult>,
    real_upload_benchmarks: Vec<UploadBenchmarkCell>,
    #[serde(default)]
    r1b_regression: Option<RegressionComparisonSummary>,
}

#[tokio::main]
async fn main() {
    let cfg = match parse_cli() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("CLI error: {e}");
            std::process::exit(2);
        }
    };
    if let Err(e) = create_dir_all(&cfg.output_dir) {
        eprintln!("Failed to create output dir {}: {e}", cfg.output_dir.display());
        std::process::exit(1);
    }

    let summary_path = cfg.output_dir.join("summary.json");
    let mut summary = if cfg.suite != SuiteMode::All && summary_path.exists() {
        std::fs::read_to_string(&summary_path)
            .ok()
            .and_then(|s| serde_json::from_str::<FullSummary>(&s).ok())
            .unwrap_or(FullSummary {
                local_50g_download: None,
                local_50g_upload: None,
                local_50g_repeat_runs: Vec::new(),
                kill_one_path: None,
                local_streaming_soak: None,
                real_upload_benchmarks: Vec::new(),
                r1b_regression: None,
            })
    } else {
        FullSummary {
            local_50g_download: None,
            local_50g_upload: None,
            local_50g_repeat_runs: Vec::new(),
            kill_one_path: None,
            local_streaming_soak: None,
            real_upload_benchmarks: Vec::new(),
            r1b_regression: None,
        }
    };

    if matches!(cfg.suite, SuiteMode::All | SuiteMode::Local50g) {
        if cfg.repeats > 1 {
            summary.local_50g_repeat_runs.clear();
        }
        for rep in 1..=cfg.repeats {
            println!(
                "=== [1/4] 50 GiB Download + Upload (run {}/{}, bytes={}, workers={}) ===",
                rep, cfg.repeats, cfg.transfer_bytes, cfg.workers
            );
            match run_50gb_download_and_upload(cfg.transfer_bytes, cfg.workers).await {
                Ok((dl, ul)) => {
                    println!(
                        "  DL#{rep}: {} bytes in {:.2}s ({:.1} Mbps), sha256_ok={}, rss={:.1}..{:.1} MiB, handles={}..{}, active_after={}",
                        dl.total_bytes, dl.elapsed_secs, dl.throughput_mbps, dl.hash_verified,
                        dl.min_rss_mb, dl.max_rss_mb, dl.start_handles, dl.end_handles, dl.active_flows_after
                    );
                    println!(
                        "  UL#{rep}: {} bytes in {:.2}s ({:.1} Mbps), sha256_ok={}, rss={:.1}..{:.1} MiB, handles={}..{}, active_after={}",
                        ul.total_bytes, ul.elapsed_secs, ul.throughput_mbps, ul.hash_verified,
                        ul.min_rss_mb, ul.max_rss_mb, ul.start_handles, ul.end_handles, ul.active_flows_after
                    );
                    if cfg.repeats > 1 {
                        summary.local_50g_repeat_runs.push(dl);
                        summary.local_50g_repeat_runs.push(ul);
                    } else {
                        summary.local_50g_download = Some(dl);
                        summary.local_50g_upload = Some(ul);
                    }
                }
                Err(e) => {
                    eprintln!("50 GiB test failed: {e}");
                    std::process::exit(1);
                }
            }
        }
    }

    if matches!(cfg.suite, SuiteMode::All | SuiteMode::KillPath) {
        println!(
            "=== [2/4] Kill-One-Path Mid-Transfer (bytes={}, workers={}) ===",
            cfg.kill_path_bytes, cfg.workers
        );
        match run_kill_one_path_test(cfg.kill_path_bytes, cfg.workers).await {
            Ok(kr) => {
                println!(
                    "  Kill-Path: {} bytes in {:.2}s, broken={}, retries={}, hash_ok={}, pathA={}B pathB={}B",
                    kr.total_bytes, kr.elapsed_secs, kr.broken_connections, kr.resumed_retries,
                    kr.hash_verified, kr.path_a_bytes_after, kr.path_b_bytes_after
                );
                summary.kill_one_path = Some(kr);
            }
            Err(e) => {
                eprintln!("Kill-path test failed: {e}");
                std::process::exit(1);
            }
        }
    }

    if matches!(cfg.suite, SuiteMode::All | SuiteMode::Soak) {
        println!("=== [3/4] Local Streaming Soak (duration={}s) ===", cfg.soak_secs);
        match run_local_streaming_soak(cfg.soak_secs).await {
            Ok(sk) => {
                println!(
                    "  Soak: {:.1}s, segments={}, bursts={}, stalls={}, errors={}, avg={:.2} Mbps, rss={:.1}..{:.1} MiB, handles={}..{}",
                    sk.duration_secs, sk.segments_fetched, sk.multi_bursts_completed,
                    sk.stalls, sk.errors, sk.avg_mbps, sk.min_rss_mb, sk.max_rss_mb,
                    sk.start_handles, sk.end_handles
                );
                summary.local_streaming_soak = Some(sk);
            }
            Err(e) => {
                eprintln!("Streaming soak failed: {e}");
                std::process::exit(1);
            }
        }
    }

    if matches!(cfg.suite, SuiteMode::All | SuiteMode::Upload) {
        println!("=== [4/4] Real Upload Benchmark (rounds={}) ===", cfg.upload_rounds);
        let cells = run_real_upload_benchmark(
            cfg.upload_rounds,
            cfg.adapter_a_name.as_deref(),
            cfg.adapter_b_name.as_deref(),
            cfg.adapter_a_ifindex,
            cfg.adapter_b_ifindex,
        )
        .await;
        for c in &cells {
            println!(
                "  Upload [{} / {}]: median={:.2} Mbps, rounds={:?}, bytes={}, errors={}, note={:?}",
                c.adapter, c.mode, c.median_mbps, c.round_mbps, c.total_bytes, c.errors, c.note
            );
        }
        summary.real_upload_benchmarks = cells;
    }

    if cfg.suite == SuiteMode::R1bRegression {
        println!(
            "=== [R1b] Multi-Conn Regression (3 trials x {}s, same endpoint, Pre-R1 Off vs R1b Smart) ===",
            cfg.regression_secs
        );
        match run_r1b_regression_benchmark(3, cfg.regression_secs, cfg.workers).await {
            Ok(reg_summary) => {
                println!(
                    "  R1b Summary: pre_r1_median={:.2} Mbps, r1b_smart_median={:.2} Mbps, delta={:+.2}%, within_5_pct={}",
                    reg_summary.pre_r1_median_mbps,
                    reg_summary.r1b_smart_median_mbps,
                    reg_summary.delta_pct,
                    reg_summary.within_5_pct
                );
                summary.r1b_regression = Some(reg_summary);
            }
            Err(e) => {
                eprintln!("R1b regression failed: {e}");
                std::process::exit(1);
            }
        }
    }

    let json = serde_json::to_string_pretty(&summary).unwrap();
    if let Ok(mut f) = File::create(&summary_path) {
        let _ = f.write_all(json.as_bytes());
        println!("Saved summary -> {}", summary_path.display());
    }
}
