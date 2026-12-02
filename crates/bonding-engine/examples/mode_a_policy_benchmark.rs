//! MultiNet CyberShield AI — NM-08.A1 Live Mode A Policy Benchmark Runner
//!
//! Standalone Cargo example (not a unit test) that benchmarks Mode A scheduling
//! policies (`Adaptive`, `BalancedEqualShare`, `RoundRobin`) alongside dynamic
//! single-adapter baselines (`single_a`, `single_b`) on live Windows physical adapters.
//!
//! Usage:
//!   cargo run --release -p bonding-engine --example mode_a_policy_benchmark -- \
//!     --profile large --rounds 1 --duration-secs 8 --idle-secs 3

use bonding_engine::local_proxy::{LocalProxyConfig, LocalProxyServer, ProxySchedulingPolicy};
use bonding_engine::wan_registry::{WanPathRecord, WanPathRegistry, WanPolicy};
use bonding_engine::PathHealth;
use interface_discovery::discover_interfaces;
use network_core::{InterfaceKind, OperationalStatus};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::fs::{create_dir_all, File};
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const TARGET_BASE_URL: &str = "https://speed.cloudflare.com/__down";
const TRACE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
const SMALL_CHUNK_BYTES: usize = 524_288; // 512 KiB
const LARGE_CHUNK_BYTES: usize = 4_194_304; // 4 MiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Profile {
    Small,
    Large,
}

impl Profile {
    fn as_str(self) -> &'static str {
        match self {
            Profile::Small => "small",
            Profile::Large => "large",
        }
    }

    fn chunk_bytes(self) -> usize {
        match self {
            Profile::Small => SMALL_CHUNK_BYTES,
            Profile::Large => LARGE_CHUNK_BYTES,
        }
    }
}

#[derive(Debug, Clone)]
struct CliConfig {
    profile: Profile,
    duration_secs: u64,
    rounds: usize,
    idle_secs: u64,
    workers: usize,
    output_dir: PathBuf,
}

fn parse_cli() -> Result<CliConfig, String> {
    let mut cfg = CliConfig {
        profile: Profile::Small,
        duration_secs: 30,
        rounds: 3,
        idle_secs: 10,
        workers: 8,
        output_dir: PathBuf::from("benchmark-output"),
    };

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        let key = args[i].as_str();
        let next_val = |idx: usize| -> Result<&str, String> {
            args.get(idx + 1)
                .map(|s| s.as_str())
                .ok_or_else(|| format!("missing value for {key}"))
        };
        match key {
            "--profile" => {
                let v = next_val(i)?;
                cfg.profile = match v {
                    "small" => Profile::Small,
                    "large" => Profile::Large,
                    other => return Err(format!("invalid --profile '{other}' (use small|large)")),
                };
                i += 2;
            }
            "--duration-secs" => {
                cfg.duration_secs = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --duration-secs: {e}"))?;
                i += 2;
            }
            "--rounds" => {
                cfg.rounds = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --rounds: {e}"))?;
                i += 2;
            }
            "--idle-secs" => {
                cfg.idle_secs = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --idle-secs: {e}"))?;
                i += 2;
            }
            "--workers" => {
                cfg.workers = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --workers: {e}"))?;
                i += 2;
            }
            "--output-dir" => {
                cfg.output_dir = PathBuf::from(next_val(i)?);
                i += 2;
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if cfg.duration_secs < 2 || cfg.rounds == 0 || cfg.workers == 0 {
        return Err("duration-secs must be >= 2, rounds >= 1, workers >= 1".to_string());
    }
    Ok(cfg)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TrialMode {
    SingleA,
    SingleB,
    Adaptive,
    BalancedEqualShare,
    RoundRobin,
}

impl TrialMode {
    const ALL: [TrialMode; 5] = [
        TrialMode::SingleA,
        TrialMode::SingleB,
        TrialMode::Adaptive,
        TrialMode::BalancedEqualShare,
        TrialMode::RoundRobin,
    ];

    fn slug(self) -> &'static str {
        match self {
            TrialMode::SingleA => "single_a",
            TrialMode::SingleB => "single_b",
            TrialMode::Adaptive => "adaptive",
            TrialMode::BalancedEqualShare => "balanced_equal_share",
            TrialMode::RoundRobin => "round_robin",
        }
    }

    fn policy(self) -> ProxySchedulingPolicy {
        match self {
            TrialMode::SingleA | TrialMode::SingleB | TrialMode::Adaptive => {
                ProxySchedulingPolicy::Adaptive
            }
            TrialMode::BalancedEqualShare => ProxySchedulingPolicy::BalancedEqualShare,
            TrialMode::RoundRobin => ProxySchedulingPolicy::RoundRobin,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct AdapterDescriptor {
    role: String,
    path_id: String,
    name: String,
    description: String,
    if_index: u32,
    local_ip: String,
    gateway: Option<String>,
    public_ip_masked: String,
}

#[derive(Debug, Clone)]
struct LiveAdapter {
    path_id: String,
    name: String,
    description: String,
    if_index: u32,
    ipv4: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
    kind: InterfaceKind,
}

fn discover_dual_adapters() -> Result<(LiveAdapter, LiveAdapter), String> {
    let ifaces = discover_interfaces().map_err(|e| format!("discover_interfaces failed: {e}"))?;
    let mut wifi: Option<LiveAdapter> = None;
    let mut eth: Option<LiveAdapter> = None;

    for iface in ifaces {
        if !iface.is_up || iface.operational_status != OperationalStatus::Up {
            continue;
        }
        let first_v4 = iface.addresses.iter().find_map(|ip| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(*v4),
            _ => None,
        });
        let Some(ipv4) = first_v4 else {
            continue;
        };
        let gateway = iface.gateways.iter().find_map(|gw| match gw {
            IpAddr::V4(v4) => Some(*v4),
            _ => None,
        });
        let name_l = iface.name.to_lowercase();
        let desc_l = iface.description.to_lowercase();
        let is_virtual = desc_l.contains("virtual")
            || desc_l.contains("vmware")
            || desc_l.contains("hyper-v")
            || desc_l.contains("wintun")
            || desc_l.contains("tap-")
            || desc_l.contains("loopback")
            || name_l.contains("vethernet");
        if is_virtual {
            continue;
        }

        let is_wifi = iface.kind == InterfaceKind::Wifi
            || name_l.contains("wi-fi")
            || name_l.contains("wifi")
            || desc_l.contains("wireless")
            || desc_l.contains("802.11");
        let is_eth = iface.kind == InterfaceKind::Ethernet
            || name_l.contains("ethernet")
            || desc_l.contains("remote ndis")
            || desc_l.contains("internet sharing")
            || desc_l.contains("usb");

        if is_wifi && wifi.is_none() {
            wifi = Some(LiveAdapter {
                path_id: format!("wifi-if{}", iface.interface_index),
                name: iface.name,
                description: iface.description,
                if_index: iface.interface_index,
                ipv4,
                gateway,
                kind: InterfaceKind::Wifi,
            });
        } else if is_eth && eth.is_none() {
            eth = Some(LiveAdapter {
                path_id: format!("eth-if{}", iface.interface_index),
                name: iface.name,
                description: iface.description,
                if_index: iface.interface_index,
                ipv4,
                gateway,
                kind: InterfaceKind::Ethernet,
            });
        }
    }

    match (wifi, eth) {
        (Some(w), Some(e)) => Ok((w, e)),
        (w, e) => Err(format!(
            "Dual physical adapters required (found wifi={}, eth={})",
            w.is_some(),
            e.is_some()
        )),
    }
}

fn to_wan_record(a: &LiveAdapter) -> WanPathRecord {
    WanPathRecord {
        path_id: a.path_id.clone(),
        interface_id: a.path_id.clone(),
        interface_name: a.name.clone(),
        mac_address: None,
        kind: a.kind,
        local_ip: IpAddr::V4(a.ipv4),
        gateway_ip: a.gateway.map(IpAddr::V4),
        mtu: 1500,
        state: PathHealth::Healthy,
        available: true,
        rtt_ms: 25.0,
        loss_pct: 0.0,
        jitter_ms: 2.0,
        estimated_bandwidth_bps: 20_000_000.0,
        last_health_check_ms: 0,
        consecutive_failures: 0,
        last_error: None,
        tx_bytes: 0,
        acked_bytes: 0,
        adapter_guid: a.path_id.clone(),
        interface_index: a.if_index,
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

fn mask_public_ip(ip: &str) -> String {
    if let Ok(v4) = ip.parse::<Ipv4Addr>() {
        let [a, b, c, _] = v4.octets();
        return format!("{a}.{b}.{c}.x");
    }
    if ip.contains(':') {
        let parts: Vec<&str> = ip.split(':').collect();
        if parts.len() > 2 {
            return format!("{}:{}:xxxx", parts[0], parts[1]);
        }
    }
    "unknown".to_string()
}

#[cfg(windows)]
fn read_os_octets() -> Result<HashMap<u32, (u64, u64)>, String> {
    use std::ffi::c_void;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        FreeMibTable, GetIfTable2, MIB_IF_TABLE2,
    };

    struct TableGuard(*mut MIB_IF_TABLE2);
    impl Drop for TableGuard {
        fn drop(&mut self) {
            unsafe { FreeMibTable(self.0 as *const c_void) };
        }
    }

    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    let status = unsafe { GetIfTable2(&mut table) };
    if status != 0 || table.is_null() {
        return Err(format!("GetIfTable2 failed with status {status}"));
    }
    let guard = TableGuard(table);
    let entries = unsafe { (*guard.0).NumEntries as usize };
    let mut map = HashMap::with_capacity(entries);
    if entries > 0 {
        let rows = unsafe { std::slice::from_raw_parts((*guard.0).Table.as_ptr(), entries) };
        for row in rows {
            map.insert(row.InterfaceIndex, (row.InOctets, row.OutOctets));
        }
    }
    Ok(map)
}

#[cfg(not(windows))]
fn read_os_octets() -> Result<HashMap<u32, (u64, u64)>, String> {
    Ok(HashMap::new())
}

fn build_proxy_client(proxy_addr: SocketAddr) -> Result<reqwest::Client, String> {
    let proxy = reqwest::Proxy::all(format!("http://{proxy_addr}"))
        .map_err(|e| format!("reqwest proxy error: {e}"))?;
    reqwest::Client::builder()
        .proxy(proxy)
        .pool_max_idle_per_host(0)
        .connect_timeout(Duration::from_secs(6))
        .timeout(Duration::from_secs(20))
        .build()
        .map_err(|e| format!("reqwest client build error: {e}"))
}

async fn probe_public_ip(proxy_addr: SocketAddr) -> Result<String, String> {
    let client = build_proxy_client(proxy_addr)?;
    let resp = client
        .get(TRACE_URL)
        .header("Connection", "close")
        .send()
        .await
        .map_err(|e| format!("trace request failed: {e}"))?;
    let body = resp
        .text()
        .await
        .map_err(|e| format!("trace body read failed: {e}"))?;
    for line in body.lines() {
        if let Some(ip) = line.strip_prefix("ip=") {
            return Ok(ip.trim().to_string());
        }
    }
    Err("ip= not found in Cloudflare trace response".to_string())
}

async fn set_registry_availability(
    registry: &Arc<Mutex<WanPathRegistry>>,
    wifi_id: &str,
    eth_id: &str,
    wifi_on: bool,
    eth_on: bool,
) {
    let mut reg = registry.lock().await;
    if let Some(p) = reg.get_path_mut(wifi_id) {
        p.available = wifi_on;
        p.state = if wifi_on {
            PathHealth::Healthy
        } else {
            PathHealth::Unhealthy
        };
    }
    if let Some(p) = reg.get_path_mut(eth_id) {
        p.available = eth_on;
        p.state = if eth_on {
            PathHealth::Healthy
        } else {
            PathHealth::Unhealthy
        };
    }
}

#[derive(Debug, Default)]
struct WorkerCounters {
    app_rx_bytes: AtomicU64,
    req_ok: AtomicU64,
    req_http_429: AtomicU64,
    req_http_other: AtomicU64,
    req_conn_err: AtomicU64,
    req_incomplete: AtomicU64,
    req_cancelled: AtomicU64,
    http_status_counts: Mutex<BTreeMap<u16, u64>>,
}

#[derive(Debug, Clone, Serialize)]
struct SecondSample {
    round: usize,
    sec: u64,
    wifi_mbps: f64,
    eth_mbps: f64,
    total_mbps: f64,
    app_mbps: f64,
    os_wifi_mbps: f64,
    os_eth_mbps: f64,
    os_wifi_tx_mbps: f64,
    os_eth_tx_mbps: f64,
    abs_imbalance_mbps: f64,
    os_abs_imbalance_mbps: f64,
    wifi_flows_total: u64,
    eth_flows_total: u64,
    wifi_inflight: usize,
    eth_inflight: usize,
    floor_guard_forced_total: u64,
    floor_guard_explore_total: u64,
    req_ok: u64,
    req_fail: u64,
    req_cancelled: u64,
}

#[derive(Debug, Clone, Serialize)]
struct TrialResult {
    mode: String,
    round: usize,
    invalid: bool,
    abort_reason: Option<String>,
    duration_actual_secs: f64,
    idle_bg_wifi_rx_mbps: f64,
    idle_bg_eth_rx_mbps: f64,
    idle_bg_wifi_tx_mbps: f64,
    idle_bg_eth_tx_mbps: f64,
    proxy_wifi_mbps: f64,
    proxy_eth_mbps: f64,
    proxy_total_mbps: f64,
    app_payload_mbps: f64,
    os_wifi_rx_mbps: f64,
    os_eth_rx_mbps: f64,
    os_net_total_rx_mbps: f64,
    proxy_vs_os_diff_pct: f64,
    app_vs_os_diff_pct: f64,
    os_diff_warning: bool,
    steady_wifi_median_mbps: f64,
    steady_eth_median_mbps: f64,
    steady_total_median_mbps: f64,
    steady_imbalance_median_mbps: f64,
    steady_imbalance_p90_mbps: f64,
    steady_os_imbalance_median_mbps: f64,
    steady_os_imbalance_p90_mbps: f64,
    settle_sec: Option<u64>,
    wifi_flows_dispatched: u64,
    eth_flows_dispatched: u64,
    wifi_max_inflight: usize,
    eth_max_inflight: usize,
    floor_guard_forced_total: u64,
    floor_guard_explore_total: u64,
    req_ok: u64,
    req_http_429: u64,
    req_http_other: u64,
    req_conn_err: u64,
    req_incomplete: u64,
    req_cancelled: u64,
    http_status_errors: BTreeMap<u16, u64>,
    fail_rate_pct: f64,
    spans_seen: usize,
    spans_ip_unicast_if_verified: usize,
    pinning_verified_pct: f64,
}

#[derive(Debug, Serialize)]
struct BenchmarkSummary {
    commit_hash: String,
    timestamp_unix_ms: u64,
    profile: String,
    chunk_bytes: usize,
    workers: usize,
    duration_secs: u64,
    rounds: usize,
    idle_secs: u64,
    adapters: Vec<AdapterDescriptor>,
    same_upstream: bool,
    dynamic_best_single_mbps: f64,
    dynamic_total_floor_mbps: f64,
    trials: Vec<TrialResult>,
}

fn percentile(vals: &[f64], p: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((sorted.len() as f64 - 1.0) * p)
        .round()
        .clamp(0.0, (sorted.len() - 1) as f64) as usize;
    sorted[idx]
}

fn git_short_head() -> String {
    Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .ok()
        .and_then(|o| {
            if o.status.success() {
                Some(String::from_utf8_lossy(&o.stdout).trim().to_string())
            } else {
                None
            }
        })
        .unwrap_or_else(|| "unknown".to_string())
}

#[allow(clippy::too_many_arguments)]
async fn run_single_trial(
    proxy: &Arc<LocalProxyServer>,
    proxy_addr: SocketAddr,
    registry: &Arc<Mutex<WanPathRegistry>>,
    wifi: &LiveAdapter,
    eth: &LiveAdapter,
    mode: TrialMode,
    round: usize,
    cfg: &CliConfig,
) -> Result<(TrialResult, Vec<SecondSample>), String> {
    // 1. Measure idle background traffic before trial
    let idle_measure_secs = cfg.idle_secs.max(2);
    let os_idle_start = read_os_octets()?;
    let idle_t0 = Instant::now();
    tokio::time::sleep(Duration::from_secs(idle_measure_secs)).await;
    let os_idle_end = read_os_octets()?;
    let idle_elapsed = idle_t0.elapsed().as_secs_f64().max(0.001);

    let (w_idle_in0, w_idle_out0) = os_idle_start.get(&wifi.if_index).copied().unwrap_or((0, 0));
    let (w_idle_in1, w_idle_out1) = os_idle_end.get(&wifi.if_index).copied().unwrap_or((0, 0));
    let (e_idle_in0, e_idle_out0) = os_idle_start.get(&eth.if_index).copied().unwrap_or((0, 0));
    let (e_idle_in1, e_idle_out1) = os_idle_end.get(&eth.if_index).copied().unwrap_or((0, 0));

    let idle_bg_wifi_rx_mbps = (w_idle_in1.saturating_sub(w_idle_in0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_wifi_tx_mbps = (w_idle_out1.saturating_sub(w_idle_out0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_eth_rx_mbps = (e_idle_in1.saturating_sub(e_idle_in0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_eth_tx_mbps = (e_idle_out1.saturating_sub(e_idle_out0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);

    // 2. Configure adapter availability, policy, and clean benchmark scheduler state
    let (wifi_on, eth_on) = match mode {
        TrialMode::SingleA => (true, false),
        TrialMode::SingleB => (false, true),
        _ => (true, true),
    };
    set_registry_availability(registry, &wifi.path_id, &eth.path_id, wifi_on, eth_on).await;
    proxy.set_scheduling_policy(mode.policy()).await;
    proxy.reset_scheduler_state_for_benchmark().await;

    let base_tel = proxy.snapshot_telemetry().await;
    let base_wifi_rx = base_tel.per_path_rx_bytes.get(&wifi.path_id).copied().unwrap_or(0);
    let base_eth_rx = base_tel.per_path_rx_bytes.get(&eth.path_id).copied().unwrap_or(0);
    let base_wifi_flows = base_tel.per_path_total_flows.get(&wifi.path_id).copied().unwrap_or(0);
    let base_eth_flows = base_tel.per_path_total_flows.get(&eth.path_id).copied().unwrap_or(0);
    let mut seen_span_ids: HashMap<u64, bool> = base_tel
        .recent_flow_spans
        .iter()
        .map(|sp| (sp.flow_id, sp.ip_unicast_if_verified))
        .collect();
    let baseline_span_count = seen_span_ids.len();

    let os_start = read_os_octets()?;
    let (mut prev_os_w_in, mut prev_os_w_out) = os_start.get(&wifi.if_index).copied().unwrap_or((0, 0));
    let (mut prev_os_e_in, mut prev_os_e_out) = os_start.get(&eth.if_index).copied().unwrap_or((0, 0));
    let (start_os_w_in, _) = (prev_os_w_in, prev_os_w_out);
    let (start_os_e_in, _) = (prev_os_e_in, prev_os_e_out);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let counters = Arc::new(WorkerCounters::default());
    let url = format!("{TARGET_BASE_URL}?bytes={}", cfg.profile.chunk_bytes());
    let expected_bytes = cfg.profile.chunk_bytes() as u64;

    // 3. Launch 8 concurrent HTTPS workers through LocalProxyServer
    let mut handles = Vec::with_capacity(cfg.workers);
    for _ in 0..cfg.workers {
        let stop = Arc::clone(&stop_flag);
        let c = Arc::clone(&counters);
        let req_url = url.clone();
        let client = build_proxy_client(proxy_addr)?;
        handles.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let send_fut = client
                    .get(&req_url)
                    .header("User-Agent", "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120.0.0.0 Safari/537.36")
                    .header("Accept", "*/*")
                    .header("Referer", "https://speed.cloudflare.com/")
                    .header("Origin", "https://speed.cloudflare.com")
                    .header("Connection", "close")
                    .send();

                let resp = match send_fut.await {
                    Ok(r) => r,
                    Err(_) => {
                        if stop.load(Ordering::Relaxed) {
                            c.req_cancelled.fetch_add(1, Ordering::Relaxed);
                        } else {
                            c.req_conn_err.fetch_add(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                };

                let status = resp.status().as_u16();
                if status != 200 {
                    if status == 429 {
                        c.req_http_429.fetch_add(1, Ordering::Relaxed);
                    } else {
                        c.req_http_other.fetch_add(1, Ordering::Relaxed);
                    }
                    let mut map = c.http_status_counts.lock().await;
                    *map.entry(status).or_insert(0) += 1;
                    continue;
                }

                let mut resp = resp;
                let mut got: u64 = 0;
                let mut stream_err = false;
                let mut cancelled = false;
                loop {
                    if stop.load(Ordering::Relaxed) {
                        cancelled = true;
                        break;
                    }
                    match resp.chunk().await {
                        Ok(Some(chunk)) => {
                            let len = chunk.len() as u64;
                            got += len;
                            c.app_rx_bytes.fetch_add(len, Ordering::Relaxed);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            if stop.load(Ordering::Relaxed) {
                                cancelled = true;
                            } else {
                                stream_err = true;
                            }
                            break;
                        }
                    }
                }

                if cancelled {
                    c.req_cancelled.fetch_add(1, Ordering::Relaxed);
                } else if stream_err || got < expected_bytes {
                    c.req_incomplete.fetch_add(1, Ordering::Relaxed);
                } else {
                    c.req_ok.fetch_add(1, Ordering::Relaxed);
                }
            }
        }));
    }

    // 4. Sample at 1 Hz for duration_secs
    let trial_t0 = Instant::now();
    let mut prev_w_rx = base_wifi_rx;
    let mut prev_e_rx = base_eth_rx;
    let mut prev_app_rx = 0u64;
    let mut prev_tick = trial_t0;
    let mut samples = Vec::with_capacity(cfg.duration_secs as usize);
    let mut wifi_max_inflight = 0usize;
    let mut eth_max_inflight = 0usize;
    let mut aborted = false;
    let mut abort_reason: Option<String> = None;

    for sec in 0..cfg.duration_secs {
        let target = trial_t0 + Duration::from_secs(sec + 1);
        let now = Instant::now();
        if target > now {
            tokio::time::sleep(target - now).await;
        }
        let tick_now = Instant::now();
        let dt = tick_now.duration_since(prev_tick).as_secs_f64().max(0.001);
        prev_tick = tick_now;

        let tel = proxy.snapshot_telemetry().await;
        for sp in &tel.recent_flow_spans {
            seen_span_ids.entry(sp.flow_id).or_insert(sp.ip_unicast_if_verified);
        }
        let cur_w_rx = tel.per_path_rx_bytes.get(&wifi.path_id).copied().unwrap_or(0);
        let cur_e_rx = tel.per_path_rx_bytes.get(&eth.path_id).copied().unwrap_or(0);
        let cur_w_flows = tel.per_path_total_flows.get(&wifi.path_id).copied().unwrap_or(0).saturating_sub(base_wifi_flows);
        let cur_e_flows = tel.per_path_total_flows.get(&eth.path_id).copied().unwrap_or(0).saturating_sub(base_eth_flows);
        let w_inflight = tel.per_path_active_flows.get(&wifi.path_id).copied().unwrap_or(0);
        let e_inflight = tel.per_path_active_flows.get(&eth.path_id).copied().unwrap_or(0);
        wifi_max_inflight = wifi_max_inflight.max(w_inflight);
        eth_max_inflight = eth_max_inflight.max(e_inflight);

        let cur_app_rx = counters.app_rx_bytes.load(Ordering::Relaxed);
        let wifi_mbps = (cur_w_rx.saturating_sub(prev_w_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        let eth_mbps = (cur_e_rx.saturating_sub(prev_e_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        let app_mbps = (cur_app_rx.saturating_sub(prev_app_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        prev_w_rx = cur_w_rx;
        prev_e_rx = cur_e_rx;
        prev_app_rx = cur_app_rx;

        let os_now = read_os_octets().unwrap_or_default();
        let (os_w_in, os_w_out) = os_now.get(&wifi.if_index).copied().unwrap_or((prev_os_w_in, prev_os_w_out));
        let (os_e_in, os_e_out) = os_now.get(&eth.if_index).copied().unwrap_or((prev_os_e_in, prev_os_e_out));
        let os_wifi_mbps = (os_w_in.saturating_sub(prev_os_w_in) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_eth_mbps = (os_e_in.saturating_sub(prev_os_e_in) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_wifi_tx_mbps = (os_w_out.saturating_sub(prev_os_w_out) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_eth_tx_mbps = (os_e_out.saturating_sub(prev_os_e_out) as f64 * 8.0) / (dt * 1_000_000.0);
        prev_os_w_in = os_w_in;
        prev_os_w_out = os_w_out;
        prev_os_e_in = os_e_in;
        prev_os_e_out = os_e_out;

        let req_ok = counters.req_ok.load(Ordering::Relaxed);
        let req_fail = counters.req_http_429.load(Ordering::Relaxed)
            + counters.req_http_other.load(Ordering::Relaxed)
            + counters.req_conn_err.load(Ordering::Relaxed)
            + counters.req_incomplete.load(Ordering::Relaxed);
        let req_cancelled = counters.req_cancelled.load(Ordering::Relaxed);

        samples.push(SecondSample {
            round,
            sec,
            wifi_mbps,
            eth_mbps,
            total_mbps: wifi_mbps + eth_mbps,
            app_mbps,
            os_wifi_mbps,
            os_eth_mbps,
            os_wifi_tx_mbps,
            os_eth_tx_mbps,
            abs_imbalance_mbps: (wifi_mbps - eth_mbps).abs(),
            os_abs_imbalance_mbps: (os_wifi_mbps - os_eth_mbps).abs(),
            wifi_flows_total: cur_w_flows,
            eth_flows_total: cur_e_flows,
            wifi_inflight: w_inflight,
            eth_inflight: e_inflight,
            floor_guard_forced_total: tel.floor_guard_forced_total,
            floor_guard_explore_total: tel.floor_guard_explore_total,
            req_ok,
            req_fail,
            req_cancelled,
        });

        let completed = req_ok + req_fail;
        if completed >= 10 && (req_fail as f64 / completed as f64) > 0.05 {
            aborted = true;
            abort_reason = Some(format!(
                "failure rate {:.1}% exceeded 5% threshold at sec {sec} (ok={req_ok}, fail={req_fail})",
                (req_fail as f64 * 100.0) / completed as f64
            ));
            break;
        }
    }

    // 5. Stop workers and drain briefly so flow-end proxy telemetry finalizes
    stop_flag.store(true, Ordering::Relaxed);
    let duration_actual_secs = trial_t0.elapsed().as_secs_f64().max(0.001);
    let os_end = read_os_octets().unwrap_or_default();
    for h in handles {
        let _ = tokio::time::timeout(Duration::from_millis(1500), h).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    let end_tel = proxy.snapshot_telemetry().await;
    for sp in &end_tel.recent_flow_spans {
        seen_span_ids.entry(sp.flow_id).or_insert(sp.ip_unicast_if_verified);
    }

    let proxy_w_bytes = end_tel.per_path_rx_bytes.get(&wifi.path_id).copied().unwrap_or(0).saturating_sub(base_wifi_rx);
    let proxy_e_bytes = end_tel.per_path_rx_bytes.get(&eth.path_id).copied().unwrap_or(0).saturating_sub(base_eth_rx);
    let proxy_wifi_mbps = (proxy_w_bytes as f64 * 8.0) / (duration_actual_secs * 1_000_000.0);
    let proxy_eth_mbps = (proxy_e_bytes as f64 * 8.0) / (duration_actual_secs * 1_000_000.0);
    let proxy_total_mbps = proxy_wifi_mbps + proxy_eth_mbps;

    let app_bytes = counters.app_rx_bytes.load(Ordering::Relaxed);
    let app_payload_mbps = (app_bytes as f64 * 8.0) / (duration_actual_secs * 1_000_000.0);

    let (end_os_w_in, _) = os_end.get(&wifi.if_index).copied().unwrap_or((start_os_w_in, 0));
    let (end_os_e_in, _) = os_end.get(&eth.if_index).copied().unwrap_or((start_os_e_in, 0));
    let os_wifi_rx_mbps = (end_os_w_in.saturating_sub(start_os_w_in) as f64 * 8.0) / (duration_actual_secs * 1_000_000.0);
    let os_eth_rx_mbps = (end_os_e_in.saturating_sub(start_os_e_in) as f64 * 8.0) / (duration_actual_secs * 1_000_000.0);
    let os_net_total_rx_mbps = ((os_wifi_rx_mbps - idle_bg_wifi_rx_mbps).max(0.0))
        + ((os_eth_rx_mbps - idle_bg_eth_rx_mbps).max(0.0));

    let proxy_vs_os_diff_pct = if os_net_total_rx_mbps > 0.1 {
        ((proxy_total_mbps - os_net_total_rx_mbps) / os_net_total_rx_mbps).abs() * 100.0
    } else {
        0.0
    };
    let app_vs_os_diff_pct = if os_net_total_rx_mbps > 0.1 {
        ((app_payload_mbps - os_net_total_rx_mbps) / os_net_total_rx_mbps).abs() * 100.0
    } else {
        0.0
    };

    // Steady-state statistics (exclude sec 0..=4 when duration > 5s; otherwise use all available)
    let steady: Vec<&SecondSample> = if samples.len() > 5 {
        samples.iter().filter(|s| s.sec >= 5).collect()
    } else {
        samples.iter().collect()
    };
    let st_wifi: Vec<f64> = steady.iter().map(|s| s.wifi_mbps).collect();
    let st_eth: Vec<f64> = steady.iter().map(|s| s.eth_mbps).collect();
    let st_tot: Vec<f64> = steady.iter().map(|s| s.total_mbps).collect();
    let st_imb: Vec<f64> = steady.iter().map(|s| s.abs_imbalance_mbps).collect();
    let st_os_imb: Vec<f64> = steady.iter().map(|s| s.os_abs_imbalance_mbps).collect();

    let steady_total_median_mbps = percentile(&st_tot, 0.50);
    let settle_sec = samples.iter().find_map(|s| {
        if steady_total_median_mbps > 0.1
            && (s.os_wifi_mbps + s.os_eth_mbps - steady_total_median_mbps).abs()
                <= steady_total_median_mbps * 0.10
        {
            Some(s.sec)
        } else {
            None
        }
    });

    let req_ok = counters.req_ok.load(Ordering::Relaxed);
    let req_http_429 = counters.req_http_429.load(Ordering::Relaxed);
    let req_http_other = counters.req_http_other.load(Ordering::Relaxed);
    let req_conn_err = counters.req_conn_err.load(Ordering::Relaxed);
    let req_incomplete = counters.req_incomplete.load(Ordering::Relaxed);
    let req_cancelled = counters.req_cancelled.load(Ordering::Relaxed);
    let total_fail = req_http_429 + req_http_other + req_conn_err + req_incomplete;
    let completed = req_ok + total_fail;
    let fail_rate_pct = if completed > 0 {
        (total_fail as f64 * 100.0) / completed as f64
    } else {
        100.0
    };
    let invalid = aborted || fail_rate_pct > 5.0;

    let spans_seen = seen_span_ids.len().saturating_sub(baseline_span_count);
    let total_verified = seen_span_ids.values().filter(|&&v| v).count();
    let spans_ip_unicast_if_verified = total_verified.saturating_sub(baseline_span_count).min(spans_seen);
    let pinning_verified_pct = if spans_seen > 0 {
        (spans_ip_unicast_if_verified as f64 * 100.0) / spans_seen as f64
    } else {
        100.0
    };

    let result = TrialResult {
        mode: mode.slug().to_string(),
        round,
        invalid,
        abort_reason,
        duration_actual_secs,
        idle_bg_wifi_rx_mbps,
        idle_bg_eth_rx_mbps,
        idle_bg_wifi_tx_mbps,
        idle_bg_eth_tx_mbps,
        proxy_wifi_mbps,
        proxy_eth_mbps,
        proxy_total_mbps,
        app_payload_mbps,
        os_wifi_rx_mbps,
        os_eth_rx_mbps,
        os_net_total_rx_mbps,
        proxy_vs_os_diff_pct,
        app_vs_os_diff_pct,
        os_diff_warning: proxy_vs_os_diff_pct > 5.0,
        steady_wifi_median_mbps: percentile(&st_wifi, 0.50),
        steady_eth_median_mbps: percentile(&st_eth, 0.50),
        steady_total_median_mbps,
        steady_imbalance_median_mbps: percentile(&st_imb, 0.50),
        steady_imbalance_p90_mbps: percentile(&st_imb, 0.90),
        steady_os_imbalance_median_mbps: percentile(&st_os_imb, 0.50),
        steady_os_imbalance_p90_mbps: percentile(&st_os_imb, 0.90),
        settle_sec,
        wifi_flows_dispatched: end_tel.per_path_total_flows.get(&wifi.path_id).copied().unwrap_or(0).saturating_sub(base_wifi_flows),
        eth_flows_dispatched: end_tel.per_path_total_flows.get(&eth.path_id).copied().unwrap_or(0).saturating_sub(base_eth_flows),
        wifi_max_inflight,
        eth_max_inflight,
        floor_guard_forced_total: end_tel.floor_guard_forced_total,
        floor_guard_explore_total: end_tel.floor_guard_explore_total,
        req_ok,
        req_http_429,
        req_http_other,
        req_conn_err,
        req_incomplete,
        req_cancelled,
        http_status_errors: counters.http_status_counts.lock().await.clone(),
        fail_rate_pct,
        spans_seen,
        spans_ip_unicast_if_verified,
        pinning_verified_pct,
    };

    Ok((result, samples))
}

fn write_mode_csv(path: &PathBuf, rows: &[SecondSample]) -> Result<(), String> {
    let mut f = File::create(path).map_err(|e| format!("create {:?}: {e}", path))?;
    writeln!(
        f,
        "round,sec,wifi_mbps,eth_mbps,total_mbps,app_mbps,os_wifi_mbps,os_eth_mbps,os_wifi_tx_mbps,os_eth_tx_mbps,abs_imbalance_mbps,os_abs_imbalance_mbps,wifi_flows_total,eth_flows_total,wifi_inflight,eth_inflight,floor_guard_forced_total,floor_guard_explore_total,req_ok,req_fail,req_cancelled"
    )
    .map_err(|e| format!("write header: {e}"))?;
    for r in rows {
        writeln!(
            f,
            "{},{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},{},{},{},{}",
            r.round,
            r.sec,
            r.wifi_mbps,
            r.eth_mbps,
            r.total_mbps,
            r.app_mbps,
            r.os_wifi_mbps,
            r.os_eth_mbps,
            r.os_wifi_tx_mbps,
            r.os_eth_tx_mbps,
            r.abs_imbalance_mbps,
            r.os_abs_imbalance_mbps,
            r.wifi_flows_total,
            r.eth_flows_total,
            r.wifi_inflight,
            r.eth_inflight,
            r.floor_guard_forced_total,
            r.floor_guard_explore_total,
            r.req_ok,
            r.req_fail,
            r.req_cancelled
        )
        .map_err(|e| format!("write row: {e}"))?;
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let cfg = parse_cli()?;
    create_dir_all(&cfg.output_dir).map_err(|e| format!("create_dir_all: {e}"))?;

    let (wifi, eth) = discover_dual_adapters()?;
    let mut reg = WanPathRegistry::new();
    reg.insert_path_record(to_wan_record(&wifi));
    reg.insert_path_record(to_wan_record(&eth));
    let registry = Arc::new(Mutex::new(reg));

    let proxy_cfg = LocalProxyConfig {
        listen_addr: SocketAddr::from(([127, 0, 0, 1], 0)),
        connect_timeout: Duration::from_secs(6),
        idle_timeout: Duration::from_secs(30),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };
    let proxy = Arc::new(LocalProxyServer::new(proxy_cfg, Arc::clone(&registry)));
    proxy
        .start()
        .await
        .map_err(|e| format!("proxy start failed: {e}"))?;
    let proxy_addr = proxy.bound_addr().await;

    // Pre-check: probe public IP via each adapter independently
    set_registry_availability(&registry, &wifi.path_id, &eth.path_id, true, false).await;
    let raw_ip_wifi = probe_public_ip(proxy_addr).await.unwrap_or_else(|e| format!("ERR({e})"));
    set_registry_availability(&registry, &wifi.path_id, &eth.path_id, false, true).await;
    let raw_ip_eth = probe_public_ip(proxy_addr).await.unwrap_or_else(|e| format!("ERR({e})"));
    set_registry_availability(&registry, &wifi.path_id, &eth.path_id, true, true).await;

    let same_upstream = !raw_ip_wifi.starts_with("ERR(") && raw_ip_wifi == raw_ip_eth;
    let masked_wifi_ip = mask_public_ip(&raw_ip_wifi);
    let masked_eth_ip = mask_public_ip(&raw_ip_eth);
    let commit_hash = git_short_head();

    println!("=== NM-08.A1 Mode A Policy Benchmark ===");
    println!(
        "Commit: {} | Profile: {} ({} B) | Workers: {} | Duration: {}s | Rounds: {} | Idle: {}s",
        commit_hash,
        cfg.profile.as_str(),
        cfg.profile.chunk_bytes(),
        cfg.workers,
        cfg.duration_secs,
        cfg.rounds,
        cfg.idle_secs
    );
    println!(
        "Adapter A (Wi-Fi): {} | ifIndex={} | local_ip={} | public_ip={}",
        wifi.name, wifi.if_index, wifi.ipv4, masked_wifi_ip
    );
    println!(
        "Adapter B (Eth):   {} | ifIndex={} | local_ip={} | public_ip={}",
        eth.name, eth.if_index, eth.ipv4, masked_eth_ip
    );
    println!(
        "Upstream topology: {}",
        if same_upstream {
            "SHARED UPSTREAM (same public IP — same-NAT load balancing, NOT true bandwidth aggregation)"
        } else {
            "INDEPENDENT UPSTREAMS (distinct public IPs)"
        }
    );

    let mut all_trials = Vec::new();
    let mut csv_by_mode: HashMap<TrialMode, Vec<SecondSample>> = HashMap::new();

    for round in 1..=cfg.rounds {
        let offset = (round - 1) % TrialMode::ALL.len();
        for idx in 0..TrialMode::ALL.len() {
            let mode = TrialMode::ALL[(offset + idx) % TrialMode::ALL.len()];
            println!(
                "\n[Round {}/{}] Running mode={} ({}s active, {}s idle pre-check)...",
                round,
                cfg.rounds,
                mode.slug(),
                cfg.duration_secs,
                cfg.idle_secs.max(2)
            );
            let (tr, rows) = run_single_trial(
                &proxy,
                proxy_addr,
                &registry,
                &wifi,
                &eth,
                mode,
                round,
                &cfg,
            )
            .await?;

            println!(
                "  -> proxy={:.2} Mbps (wifi={:.2}, eth={:.2}) | app={:.2} Mbps | os_net={:.2} Mbps (os_w={:.2}, os_e={:.2}, bg={:.2}) | proxy_vs_os_diff={:.1}%{} | flows=(w:{}, e:{}) | fg=(forced:{}, explore:{}) | ok={} fail={} (429:{}) cancel={} | pin={:.1}%{}",
                tr.proxy_total_mbps,
                tr.proxy_wifi_mbps,
                tr.proxy_eth_mbps,
                tr.app_payload_mbps,
                tr.os_net_total_rx_mbps,
                tr.os_wifi_rx_mbps,
                tr.os_eth_rx_mbps,
                tr.idle_bg_wifi_rx_mbps + tr.idle_bg_eth_rx_mbps,
                tr.proxy_vs_os_diff_pct,
                if tr.os_diff_warning { " [DIAG_WARN >5%]" } else { "" },
                tr.wifi_flows_dispatched,
                tr.eth_flows_dispatched,
                tr.floor_guard_forced_total,
                tr.floor_guard_explore_total,
                tr.req_ok,
                tr.req_http_429 + tr.req_http_other + tr.req_conn_err + tr.req_incomplete,
                tr.req_http_429,
                tr.req_cancelled,
                tr.pinning_verified_pct,
                if tr.invalid { " [INVALID]" } else { "" }
            );

            csv_by_mode.entry(mode).or_default().extend(rows);
            all_trials.push(tr);
        }
    }

    proxy.stop();

    for mode in TrialMode::ALL {
        let path = cfg.output_dir.join(format!("nm08_a1_bench_{}.csv", mode.slug()));
        let rows = csv_by_mode.get(&mode).map(|v| v.as_slice()).unwrap_or(&[]);
        write_mode_csv(&path, rows)?;
    }

    // Dynamic baseline from measured single_a and single_b
    let single_a_vals: Vec<f64> = all_trials
        .iter()
        .filter(|t| t.mode == "single_a")
        .map(|t| t.proxy_total_mbps)
        .collect();
    let single_b_vals: Vec<f64> = all_trials
        .iter()
        .filter(|t| t.mode == "single_b")
        .map(|t| t.proxy_total_mbps)
        .collect();
    let best_single = percentile(&single_a_vals, 0.50).max(percentile(&single_b_vals, 0.50));
    let total_floor = best_single * 0.95;

    println!("\n=== Summary (Dynamic Baseline: best_single={best_single:.2} Mbps, 95% floor={total_floor:.2} Mbps) ===");
    println!(
        "{:<22} {:>9} {:>9} {:>9} {:>9} {:>9} {:>10} {:>10}",
        "Mode", "ProxyTot", "AppTot", "OsNetTot", "WifiMbps", "EthMbps", "OsImbP50", "ProxyVsOs%"
    );
    for mode in TrialMode::ALL {
        let ts: Vec<&TrialResult> = all_trials.iter().filter(|t| t.mode == mode.slug()).collect();
        let p_tot = percentile(&ts.iter().map(|t| t.proxy_total_mbps).collect::<Vec<_>>(), 0.50);
        let a_tot = percentile(&ts.iter().map(|t| t.app_payload_mbps).collect::<Vec<_>>(), 0.50);
        let o_tot = percentile(&ts.iter().map(|t| t.os_net_total_rx_mbps).collect::<Vec<_>>(), 0.50);
        let w_m = percentile(&ts.iter().map(|t| t.proxy_wifi_mbps).collect::<Vec<_>>(), 0.50);
        let e_m = percentile(&ts.iter().map(|t| t.proxy_eth_mbps).collect::<Vec<_>>(), 0.50);
        let o_imb = percentile(&ts.iter().map(|t| t.steady_os_imbalance_median_mbps).collect::<Vec<_>>(), 0.50);
        let diff = percentile(&ts.iter().map(|t| t.proxy_vs_os_diff_pct).collect::<Vec<_>>(), 0.50);
        println!(
            "{:<22} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>9.2} {:>10.2} {:>9.1}%",
            mode.slug(),
            p_tot,
            a_tot,
            o_tot,
            w_m,
            e_m,
            o_imb,
            diff
        );
    }

    let summary = BenchmarkSummary {
        commit_hash,
        timestamp_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        profile: cfg.profile.as_str().to_string(),
        chunk_bytes: cfg.profile.chunk_bytes(),
        workers: cfg.workers,
        duration_secs: cfg.duration_secs,
        rounds: cfg.rounds,
        idle_secs: cfg.idle_secs,
        adapters: vec![
            AdapterDescriptor {
                role: "wifi".to_string(),
                path_id: wifi.path_id,
                name: wifi.name,
                description: wifi.description,
                if_index: wifi.if_index,
                local_ip: wifi.ipv4.to_string(),
                gateway: wifi.gateway.map(|g| g.to_string()),
                public_ip_masked: masked_wifi_ip,
            },
            AdapterDescriptor {
                role: "ethernet".to_string(),
                path_id: eth.path_id,
                name: eth.name,
                description: eth.description,
                if_index: eth.if_index,
                local_ip: eth.ipv4.to_string(),
                gateway: eth.gateway.map(|g| g.to_string()),
                public_ip_masked: masked_eth_ip,
            },
        ],
        same_upstream,
        dynamic_best_single_mbps: best_single,
        dynamic_total_floor_mbps: total_floor,
        trials: all_trials,
    };

    let summary_path = cfg.output_dir.join("summary.json");
    let json = serde_json::to_string_pretty(&summary).map_err(|e| format!("json serialize: {e}"))?;
    std::fs::write(&summary_path, json).map_err(|e| format!("write summary.json: {e}"))?;
    println!("\nWrote CSVs and summary to {:?}", cfg.output_dir);

    Ok(())
}
