use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bonding_engine::{
    LocalProxyConfig, LocalProxyServer, PathHealth, ProxySchedulingPolicy, UsageProfile,
    WanPathRecord, WanPathRegistry, WanPolicy,
};
use network_core::InterfaceKind;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
struct PathProfile {
    base_rtt_ms: u64,
    jitter_ms: u64,
    bandwidth_mbps: f64,
    stall_every_n_chunks: Option<u64>,
    stall_delay_ms: u64,
    drop_every_n_requests: Option<u64>,
}

#[derive(Debug, Clone)]
struct LabWorldState {
    path_a: PathProfile,
    path_b: PathProfile,
    drop_path_b: Arc<AtomicBool>,
    blackhole_path_b: Arc<AtomicBool>,
    req_counter_a: Arc<AtomicU64>,
    req_counter_b: Arc<AtomicU64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModeAbrResult {
    mode_label: String,
    segments_target: usize,
    segments_completed: usize,
    failed_segments: usize,
    startup_ms: f64,
    stall_count: usize,
    total_stall_ms: f64,
    total_playback_ms: f64,
    rebuffer_ratio_pct: f64,
    avg_bitrate_mbps: f64,
    path_a_pct: f64,
    path_b_pct: f64,
    warm_pool_hits: u64,
    connect_races: u64,
    race_fallback_wins: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FailoverLabResult {
    broken_inflight_segments: usize,
    recovery_fetch_ms: f64,
    playback_stall_ms: f64,
    recovered_to_surviving_path: bool,
    segments_completed: usize,
    failover_events_recorded: u64,
    connect_races: u64,
    race_fallback_wins: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct X3LabReport {
    generated_at_unix_ms: u64,
    segment_duration_secs: f64,
    bitrates_mbps: Vec<f64>,
    abr_comparison: Vec<ModeAbrResult>,
    failover_lab: FailoverLabResult,
}

fn make_virtual_path(id: &str, name: &str, local_ip: &str, rtt_ms: f64, health: PathHealth) -> WanPathRecord {
    WanPathRecord {
        path_id: id.to_string(),
        interface_id: format!("{{{id}}}"),
        interface_name: name.to_string(),
        mac_address: Some("00:11:22:33:44:55".into()),
        kind: InterfaceKind::Other,
        local_ip: local_ip.parse().unwrap(),
        gateway_ip: Some(local_ip.parse().unwrap()),
        mtu: 1500,
        state: health,
        available: health != PathHealth::Unhealthy,
        rtt_ms,
        loss_pct: 0.0,
        jitter_ms: 0.0,
        estimated_bandwidth_bps: 25_000_000.0,
        last_health_check_ms: 0,
        consecutive_failures: 0,
        last_error: None,
        tx_bytes: 0,
        acked_bytes: 0,
        adapter_guid: format!("{{{id}}}"),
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
    }
}

async fn start_virtual_streaming_origin(world: Arc<LabWorldState>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind origin");
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let payload = Arc::new(vec![0xA5u8; 32 * 1024]);
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let w = Arc::clone(&world);
            let pl = Arc::clone(&payload);
            tokio::spawn(async move {
                let is_path_b = peer.ip().to_string() == "127.0.0.2";
                if is_path_b && w.drop_path_b.load(Ordering::Relaxed) {
                    return;
                }
                if is_path_b && w.blackhole_path_b.load(Ordering::Relaxed) {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    return;
                }

                let mut buf = [0u8; 2048];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first = req.lines().next().unwrap_or("");
                let target = first.split_whitespace().nth(1).unwrap_or("/");
                let bytes_requested: usize = target
                    .split("bytes=")
                    .nth(1)
                    .and_then(|s| s.split('&').next())
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(524_288);

                let (profile, seq) = if is_path_b {
                    (w.path_b.clone(), w.req_counter_b.fetch_add(1, Ordering::Relaxed) + 1)
                } else {
                    (w.path_a.clone(), w.req_counter_a.fetch_add(1, Ordering::Relaxed) + 1)
                };

                // Simulate lossy drop if configured on this path.
                if let Some(every) = profile.drop_every_n_requests {
                    if every > 0 && seq % every == 0 {
                        let _ = sock.shutdown().await;
                        return;
                    }
                }

                // Simulate jittery RTT (alternating low/high wave + stall spikes).
                let jitter_offset = if seq % 3 == 0 {
                    profile.jitter_ms
                } else if seq % 3 == 1 {
                    profile.jitter_ms / 2
                } else {
                    0
                };
                let mut rtt_delay = profile.base_rtt_ms + jitter_offset;
                if let Some(stall_every) = profile.stall_every_n_chunks {
                    if stall_every > 0 && seq % stall_every == 0 {
                        rtt_delay += profile.stall_delay_ms;
                    }
                }
                if rtt_delay > 0 {
                    tokio::time::sleep(Duration::from_millis(rtt_delay)).await;
                }

                if is_path_b && w.drop_path_b.load(Ordering::Relaxed) {
                    return;
                }

                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {bytes_requested}\r\nConnection: close\r\n\r\n"
                );
                if sock.write_all(header.as_bytes()).await.is_err() {
                    return;
                }

                let start_send = Instant::now();
                let mut sent = 0usize;
                let bps = (profile.bandwidth_mbps * 1_000_000.0).max(100_000.0);
                let mut chunk_idx = 0u64;
                while sent < bytes_requested {
                    if is_path_b && w.drop_path_b.load(Ordering::Relaxed) {
                        return;
                    }
                    let chunk = (bytes_requested - sent).min(pl.len());
                    if sock.write_all(&pl[..chunk]).await.is_err() {
                        return;
                    }
                    sent += chunk;
                    chunk_idx += 1;
                    if is_path_b && chunk_idx.is_multiple_of(8) {
                        if let Some(every) = profile.stall_every_n_chunks {
                            if every > 0 && (seq % every == 0) {
                                tokio::time::sleep(Duration::from_millis(profile.stall_delay_ms / 2)).await;
                            }
                        }
                    }
                    let expected_elapsed = Duration::from_secs_f64((sent as f64 * 8.0) / bps);
                    let elapsed = start_send.elapsed();
                    if expected_elapsed > elapsed {
                        tokio::time::sleep(expected_elapsed - elapsed).await;
                    }
                }
                let _ = sock.flush().await;
            });
        }
    });

    addr
}

async fn fetch_segment_via_proxy(proxy_addr: SocketAddr, origin_addr: SocketAddr, seg_bytes: usize) -> Result<f64, String> {
    let t0 = Instant::now();
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| format!("proxy connect failed: {e}"))?;
    let connect_req = format!("CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n");
    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| format!("proxy write failed: {e}"))?;

    let mut hdr = [0u8; 512];
    let mut n_hdr = 0usize;
    while n_hdr < hdr.len() {
        let n = stream.read(&mut hdr[n_hdr..]).await.map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("proxy closed before 200".into());
        }
        n_hdr += n;
        if hdr[..n_hdr].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let resp_line = String::from_utf8_lossy(&hdr[..n_hdr]);
    if !resp_line.contains("200") {
        return Err(format!("unexpected CONNECT response: {}", resp_line.lines().next().unwrap_or("")));
    }

    let get_req = format!("GET /segment?bytes={seg_bytes} HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(get_req.as_bytes()).await.map_err(|e| e.to_string())?;

    let mut raw = Vec::with_capacity(seg_bytes + 256);
    let mut buf = [0u8; 16384];
    loop {
        let n = stream.read(&mut buf).await.map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&buf[..n]);
    }
    let body_start = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
        .ok_or_else(|| "missing HTTP response headers".to_string())?;
    let body_len = raw.len().saturating_sub(body_start);
    if body_len < seg_bytes {
        return Err(format!("truncated segment ({body_len}/{seg_bytes} bytes)"));
    }
    Ok(t0.elapsed().as_secs_f64() * 1000.0)
}

async fn run_abr_mode(
    mode_label: &str,
    paths: Vec<WanPathRecord>,
    profile: UsageProfile,
    origin_addr: SocketAddr,
    segments: usize,
    seg_playback_secs: f64,
    bitrates_mbps: &[f64],
) -> ModeAbrResult {
    let mut reg = WanPathRegistry::new();
    for p in paths {
        reg.insert_path_record(p);
    }
    let registry = Arc::new(Mutex::new(reg));
    let cfg = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(1800),
        idle_timeout: Duration::from_secs(5),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };
    let server = LocalProxyServer::new(cfg, Arc::clone(&registry));
    server.set_scheduling_policy(ProxySchedulingPolicy::Adaptive).await;
    server.set_usage_profile(profile).await;
    server.start().await.expect("start proxy");
    let proxy_addr = server.bound_addr().await;

    // Warmup seed using real initial probe estimates
    server.seed_path_throughput_sample("wan-a", 18_000_000.0).await;
    if registry.lock().await.get_path("wan-b").is_some() {
        server.seed_path_throughput_sample("wan-b", 30_000_000.0).await;
    }

    let mut buffer_secs = 0.0_f64;
    let mut startup_ms = 0.0_f64;
    let mut stall_count = 0usize;
    let mut total_stall_ms = 0.0_f64;
    let mut failed_segments = 0usize;
    let mut completed = 0usize;
    let mut chosen_bitrates = Vec::with_capacity(segments);
    let mut current_tier = 1usize.min(bitrates_mbps.len() - 1);

    // Scale virtual time 4x smaller payload in loopback so lab runs quickly at true simulated Mbps ratio:
    // Segment size = bitrate_mbps * seg_playback_secs / 8 bytes (real bytes at virtual pacer speed!)
    for idx in 0..segments {
        let br_mbps = bitrates_mbps[current_tier];
        let seg_bytes = ((br_mbps * 1_000_000.0 / 8.0) * seg_playback_secs) as usize;
        // Divide size by 4 cleanly for fast deterministic turnaround while origin pacer paces at true Mbps?
        // Keeping 1/4th segment bytes = 1.0s simulated fetch per 4.0s segment => divide threshold by 4 as well.
        let scaled_bytes = (seg_bytes / 4).max(32_768);
        let scaled_seg_secs = seg_playback_secs / 4.0;

        let seg_t0 = Instant::now();
        let mut attempt_ok = false;
        for _retry in 0..2 {
            match fetch_segment_via_proxy(proxy_addr, origin_addr, scaled_bytes).await {
                Ok(_ms) => {
                    attempt_ok = true;
                    break;
                }
                Err(_) => {
                    failed_segments += 1;
                }
            }
        }
        let fetch_secs = seg_t0.elapsed().as_secs_f64();

        if idx == 0 {
            startup_ms = fetch_secs * 1000.0;
        } else if buffer_secs < fetch_secs {
            stall_count += 1;
            total_stall_ms += (fetch_secs - buffer_secs) * 1000.0;
            buffer_secs = 0.0;
        } else {
            buffer_secs -= fetch_secs;
        }

        if attempt_ok {
            completed += 1;
            chosen_bitrates.push(br_mbps);
            buffer_secs += scaled_seg_secs;
            let measured_mbps = (scaled_bytes as f64 * 8.0) / fetch_secs.max(0.01) / 1_000_000.0;
            if measured_mbps > bitrates_mbps.get(current_tier + 1).copied().unwrap_or(f64::INFINITY) * 1.1
                && buffer_secs >= scaled_seg_secs * 1.5
            {
                current_tier = (current_tier + 1).min(bitrates_mbps.len() - 1);
            } else if fetch_secs > scaled_seg_secs * 0.9 && current_tier > 0 {
                current_tier -= 1;
            }
        }
    }

    let telem = server.snapshot_telemetry().await;
    server.stop();

    let rx_a = telem.per_path_rx_bytes.get("wan-a").copied().unwrap_or(0) as f64;
    let rx_b = telem.per_path_rx_bytes.get("wan-b").copied().unwrap_or(0) as f64;
    let total_rx = (rx_a + rx_b).max(1.0);
    let total_playback_ms = (completed as f64) * (seg_playback_secs / 4.0) * 1000.0;
    let avg_bitrate_mbps = if chosen_bitrates.is_empty() {
        0.0
    } else {
        chosen_bitrates.iter().sum::<f64>() / chosen_bitrates.len() as f64
    };

    ModeAbrResult {
        mode_label: mode_label.to_string(),
        segments_target: segments,
        segments_completed: completed,
        failed_segments,
        startup_ms,
        stall_count,
        total_stall_ms,
        total_playback_ms,
        rebuffer_ratio_pct: if total_playback_ms > 0.0 {
            (total_stall_ms / (total_playback_ms + total_stall_ms)) * 100.0
        } else {
            0.0
        },
        avg_bitrate_mbps,
        path_a_pct: (rx_a / total_rx) * 100.0,
        path_b_pct: (rx_b / total_rx) * 100.0,
        warm_pool_hits: telem.streaming_warm_pool_hits_total,
        connect_races: telem.streaming_connect_races_total,
        race_fallback_wins: telem.streaming_connect_race_fallback_wins,
    }
}

async fn run_failover_lab() -> FailoverLabResult {
    let world = Arc::new(LabWorldState {
        path_a: PathProfile {
            base_rtt_ms: 15,
            jitter_ms: 2,
            bandwidth_mbps: 18.0,
            stall_every_n_chunks: None,
            stall_delay_ms: 0,
            drop_every_n_requests: None,
        },
        path_b: PathProfile {
            base_rtt_ms: 12,
            jitter_ms: 2,
            bandwidth_mbps: 18.0,
            stall_every_n_chunks: None,
            stall_delay_ms: 0,
            drop_every_n_requests: None,
        },
        drop_path_b: Arc::new(AtomicBool::new(false)),
        blackhole_path_b: Arc::new(AtomicBool::new(false)),
        req_counter_a: Arc::new(AtomicU64::new(0)),
        req_counter_b: Arc::new(AtomicU64::new(0)),
    });
    let origin = start_virtual_streaming_origin(Arc::clone(&world)).await;

    let mut reg = WanPathRegistry::new();
    // Make Path B slightly lower RTT initially so Streaming picks Path B, then drop Path B cleanly mid-stream.
    reg.insert_path_record(make_virtual_path("wan-b", "Path B (Dropped)", "127.0.0.2", 10.0, PathHealth::Healthy));
    reg.insert_path_record(make_virtual_path("wan-a", "Path A (Survivor)", "127.0.0.1", 22.0, PathHealth::Healthy));
    let registry = Arc::new(Mutex::new(reg));

    let server = LocalProxyServer::new(
        LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_millis(1200),
            idle_timeout: Duration::from_secs(5),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        },
        Arc::clone(&registry),
    );
    server.set_usage_profile(UsageProfile::Streaming).await;
    server.seed_path_throughput_sample("wan-b", 18_000_000.0).await;
    server.seed_path_throughput_sample("wan-a", 18_000_000.0).await;
    server.start().await.expect("start proxy");
    let proxy_addr = server.bound_addr().await;

    let seg_bytes = 500_000;
    let mut completed = 0usize;
    let mut buffer_secs = 0.0_f64;

    // Fetch first 2 segments cleanly to build buffer
    for _ in 0..2 {
        let t = fetch_segment_via_proxy(proxy_addr, origin, seg_bytes).await.unwrap();
        completed += 1;
        buffer_secs = (buffer_secs - t / 1000.0).max(0.0) + 1.0;
    }

    // Blackhole & drop Path B right when next segment runs, simulating physical drop before health check catches up.
    world.blackhole_path_b.store(true, Ordering::Relaxed);
    world.drop_path_b.store(true, Ordering::Relaxed);
    let rec_t0 = Instant::now();
    // If cached/in-flight request broke once on dropped Path B, retry picks Path A via connect race!
    let mut broken_inflight_segments = 0usize;
    let mut recovered = false;
    for _ in 0..2 {
        match fetch_segment_via_proxy(proxy_addr, origin, seg_bytes).await {
            Ok(_) => {
                recovered = true;
                completed += 1;
                break;
            }
            Err(_) => {
                broken_inflight_segments += 1;
            }
        }
    }
    let recovery_fetch_ms = rec_t0.elapsed().as_secs_f64() * 1000.0;
    let playback_stall_ms = (recovery_fetch_ms - buffer_secs * 1000.0).max(0.0);

    // Next 3 segments continue smoothly on survivor Path A
    for _ in 0..3 {
        if fetch_segment_via_proxy(proxy_addr, origin, seg_bytes).await.is_ok() {
            completed += 1;
        }
    }

    let telem = server.snapshot_telemetry().await;
    server.stop();

    FailoverLabResult {
        broken_inflight_segments,
        recovery_fetch_ms,
        playback_stall_ms,
        recovered_to_surviving_path: recovered,
        segments_completed: completed,
        failover_events_recorded: telem.failover_events_count,
        connect_races: telem.streaming_connect_races_total,
        race_fallback_wins: telem.streaming_connect_race_fallback_wins,
    }
}

#[tokio::main]
async fn main() {
    println!("=== NM-08.X3 Streaming Accelerator Local Virtual Lab (0 mobile data) ===");

    // Virtual twin setup:
    // - Path A (127.0.0.1): Steady 18 Mbps, 18 ms RTT, 2 ms jitter, 0% loss
    // - Path B (127.0.0.2): High peak 40 Mbps, 75 ms RTT, 70 ms jitter, periodic 450 ms stalls & 1-in-5 packet drop
    let world = Arc::new(LabWorldState {
        path_a: PathProfile {
            base_rtt_ms: 18,
            jitter_ms: 2,
            bandwidth_mbps: 18.0,
            stall_every_n_chunks: None,
            stall_delay_ms: 0,
            drop_every_n_requests: None,
        },
        path_b: PathProfile {
            base_rtt_ms: 75,
            jitter_ms: 70,
            bandwidth_mbps: 40.0,
            stall_every_n_chunks: Some(2),
            stall_delay_ms: 450,
            drop_every_n_requests: Some(5),
        },
        drop_path_b: Arc::new(AtomicBool::new(false)),
        blackhole_path_b: Arc::new(AtomicBool::new(false)),
        req_counter_a: Arc::new(AtomicU64::new(0)),
        req_counter_b: Arc::new(AtomicU64::new(0)),
    });
    let origin = start_virtual_streaming_origin(Arc::clone(&world)).await;
    let bitrates = vec![2.0, 5.0, 8.0];
    let segments = 12usize;

    let path_a = make_virtual_path("wan-a", "Virtual Wi-Fi (Stable)", "127.0.0.1", 18.0, PathHealth::Healthy);
    let path_b = make_virtual_path("wan-b", "Virtual Phone (Jittery)", "127.0.0.2", 75.0, PathHealth::Healthy);

    let single = run_abr_mode(
        "Best Single Link (Virtual Wi-Fi)",
        vec![path_a.clone()],
        UsageProfile::Download,
        origin,
        segments,
        4.0,
        &bitrates,
    )
    .await;

    let download = run_abr_mode(
        "Download Profile",
        vec![path_a.clone(), path_b.clone()],
        UsageProfile::Download,
        origin,
        segments,
        4.0,
        &bitrates,
    )
    .await;

    let streaming = run_abr_mode(
        "Streaming Accelerator (NM-08.X3)",
        vec![path_a.clone(), path_b.clone()],
        UsageProfile::Streaming,
        origin,
        segments,
        4.0,
        &bitrates,
    )
    .await;

    let failover = run_failover_lab().await;

    println!("\nMode                           | Startup(ms) | Stalls | Rebuffer(%) | AvgABR(Mbps) | Split A/B       | WarmHits | Races(FB)");
    println!("-------------------------------+-------------+--------+-------------+--------------+-----------------+----------+----------");
    for m in [&single, &download, &streaming] {
        println!(
            "{:<30} | {:>11.1} | {:>6} | {:>11.2} | {:>12.2} | {:>5.1}% / {:>5.1}% | {:>8} | {:>4} ({})",
            m.mode_label,
            m.startup_ms,
            m.stall_count,
            m.rebuffer_ratio_pct,
            m.avg_bitrate_mbps,
            m.path_a_pct,
            m.path_b_pct,
            m.warm_pool_hits,
            m.connect_races,
            m.race_fallback_wins
        );
    }
    println!(
        "\nFailover Lab: broken_inflight={}, recovery_fetch={:.1} ms, playback_stall={:.1} ms, failover_events={}, races={} (fb_wins={})",
        failover.broken_inflight_segments,
        failover.recovery_fetch_ms,
        failover.playback_stall_ms,
        failover.failover_events_recorded,
        failover.connect_races,
        failover.race_fallback_wins
    );

    let out_dir = PathBuf::from("bench_results/x3");
    std::fs::create_dir_all(&out_dir).expect("create bench_results/x3");
    let report = X3LabReport {
        generated_at_unix_ms: bonding_engine::wan_registry::current_time_ms(),
        segment_duration_secs: 4.0,
        bitrates_mbps: bitrates,
        abr_comparison: vec![single, download, streaming],
        failover_lab: failover,
    };
    let out_path = out_dir.join("summary.json");
    std::fs::write(&out_path, serde_json::to_string_pretty(&report).unwrap()).expect("write x3 summary");
    println!("\nSaved X3 lab summary to {}", out_path.display());
}
