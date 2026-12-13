//! Direct Local Multi-WAN Proxy Engine (Mode A — No VPS).
//!
//! Provides transparent per-flow multi-WAN load balancing and failover
//! through a local dual-protocol proxy at `127.0.0.1:10808`.
//!
//! # Protocol Support
//! - **SOCKS5 (RFC 1928)**: Full CONNECT support for IPv4, Domain Name, and IPv6.
//! - **HTTP CONNECT (RFC 9110)**: Transparent HTTP/HTTPS forward tunneling.
//! - **Dual-Protocol Sniffer**: Auto-detects client protocol on the initial byte.
//!
//! # Multi-WAN Dispatching
//! - Discovers physical adapters (USB tethering, Wi-Fi) at runtime.
//! - Pins each TCP connection to one selected adapter using Windows `IP_UNICAST_IF` (31).
//! - Never splits a single TCP connection across different source IPs.
//! - Automatic failover: withdrawn from scheduling on 3 consecutive failures.
//! - Zero global route metric mutations (no setting 5 and 15).
//! - Zero default route mutations or firewall modifications.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::{broadcast, Mutex};
use tracing::{debug, info, warn};

use crate::path_manager::PathHealth;
use crate::wan_registry::{WanPathRecord, WanPathRegistry};

pub const DEFAULT_PROXY_ADDR: &str = "127.0.0.1:10808";
const COLD_START_DEFAULT_BPS: f64 = 10_000_000.0;
const MIN_THROUGHPUT_SAMPLE_BYTES: u64 = 4096;
const EQUAL_SHARE_IMBALANCE_THRESHOLD_BPS: f64 = 1_500_000.0;
const DEFAULT_FAIR_QUANTUM_BYTES: u64 = 262_144;
/// Half-life (seconds) for decaying `peak_single_bps` toward current EWMA so transient bursts
/// do not permanently wedge the Adaptive Floor Guard onto a single link.
const PEAK_DECAY_HALF_LIFE_SECS: f64 = 15.0;
/// Minimum completed throughput samples per path before updating `peak_single_bps` or allowing
/// the Adaptive Floor Guard to fire (prevents sec-0 cold-start bursts from latching a high peak).
const FLOOR_GUARD_MIN_SAMPLES: u64 = 3;
/// Maximum sample age (seconds) for the Adaptive Floor Guard to treat path estimates as fresh.
/// If any candidate path's `last_sample_at` is missing or older than this, the guard is inconclusive.
const FLOOR_GUARD_STALE_SECS: u64 = 12;
/// Idle half-life (seconds) for `BalancedEqualShare` fair EWMA when a path has zero active flows,
/// preventing a brief EWMA spike from permanently locking all traffic onto the other path.
const FAIR_EWMA_IDLE_HALF_LIFE_SECS: f64 = 2.0;
/// Deterministic exploration cadence while the Adaptive Floor Guard is forcing single-link dispatch:
/// every Nth forced flow (1 in 10) is sent to the other healthy path to keep its EWMA fresh.
const FLOOR_GUARD_EXPLORE_EVERY_N: u64 = 10;
const DOWNLOAD_FLOOR_RATIO: f64 = 0.95;
const DOWNLOAD_EWMA_ALPHA: f64 = 0.45;
const STREAMING_FLOOR_RATIO: f64 = 1.05;
const STREAMING_FLOOR_GUARD_MIN_SAMPLES: u64 = 2;
const STREAMING_PEAK_DECAY_HALF_LIFE_SECS: f64 = 20.0;
const STREAMING_FLOOR_GUARD_EXPLORE_EVERY_N: u64 = 20;
const STREAMING_EWMA_ALPHA: f64 = 0.35;
const STREAMING_HOST_STICKY_SECS: u64 = 5;
const STREAMING_HOST_STICKY_MAX_LOAD: usize = 4;

/// Usage profile controlling how Mode A `Adaptive` tunes its floor guard, EWMA, jitter, and host affinity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum UsageProfile {
    /// Maximize combined throughput across parallel connections (identical to baseline Adaptive).
    #[default]
    #[serde(alias = "Download")]
    Download,
    /// Minimize video/call stalls via stricter floor guard, jitter penalty, and 5s host stickiness.
    #[serde(alias = "Streaming")]
    Streaming,
}

impl UsageProfile {
    const fn floor_ratio(self) -> f64 {
        match self {
            Self::Download => DOWNLOAD_FLOOR_RATIO,
            Self::Streaming => STREAMING_FLOOR_RATIO,
        }
    }

    const fn floor_guard_min_samples(self) -> u64 {
        match self {
            Self::Download => FLOOR_GUARD_MIN_SAMPLES,
            Self::Streaming => STREAMING_FLOOR_GUARD_MIN_SAMPLES,
        }
    }

    const fn peak_decay_half_life_secs(self) -> f64 {
        match self {
            Self::Download => PEAK_DECAY_HALF_LIFE_SECS,
            Self::Streaming => STREAMING_PEAK_DECAY_HALF_LIFE_SECS,
        }
    }

    const fn explore_every_n(self) -> u64 {
        match self {
            Self::Download => FLOOR_GUARD_EXPLORE_EVERY_N,
            Self::Streaming => STREAMING_FLOOR_GUARD_EXPLORE_EVERY_N,
        }
    }

    const fn ewma_alpha(self) -> f64 {
        match self {
            Self::Download => DOWNLOAD_EWMA_ALPHA,
            Self::Streaming => STREAMING_EWMA_ALPHA,
        }
    }
}

/// Timestamped record emitted whenever Mode A switches `UsageProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageProfileChangeRecord {
    pub timestamp_ms: u64,
    pub from_profile: UsageProfile,
    pub to_profile: UsageProfile,
}

fn extract_target_host(target_dest: &str) -> Option<&str> {
    let trimmed = target_dest.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        return rest.split(']').next().filter(|h| !h.is_empty());
    }
    match trimmed.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            Some(host)
        }
        _ => Some(trimmed),
    }
}

/// Flow scheduling policy for Mode A local proxy connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProxySchedulingPolicy {
    /// Adaptive completion-time / throughput-weighted dispatch using measured path goodput and active load.
    #[default]
    #[serde(alias = "Adaptive")]
    Adaptive,
    /// Legacy unweighted 1:1 round-robin (retained only for baseline A/B benchmark comparison).
    #[serde(alias = "RoundRobin")]
    RoundRobin,
    /// Deficit round-robin / lagging-path equal-share balancing (for shared-NAT or equal-share uplinks).
    #[serde(alias = "BalancedEqualShare")]
    BalancedEqualShare,
}

/// Alias for Mode A flow scheduling policy.
pub type BondingPolicy = ProxySchedulingPolicy;

/// Configuration for the Direct Local Multi-WAN Proxy.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalProxyConfig {
    pub listen_addr: SocketAddr,
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_consecutive_failures: u32,
    pub health_probe_interval: Duration,
    pub auto_discovery: bool,
}

impl Default for LocalProxyConfig {
    fn default() -> Self {
        Self {
            listen_addr: DEFAULT_PROXY_ADDR.parse().unwrap(),
            connect_timeout: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(60),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(2),
            auto_discovery: true,
        }
    }
}

/// Recorded failover event with measured latency.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverRecord {
    pub timestamp_ms: u64,
    pub failed_path_id: String,
    pub failed_adapter_name: String,
    pub fallback_path_id: String,
    pub fallback_adapter_name: String,
    pub detection_latency_ms: f64,
    pub reason: String,
}

/// Comprehensive structured diagnostic entry per flow (no credentials or payload).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowDiagnosticRecord {
    pub flow_id: u64,
    pub timestamp_ms: u64,
    pub protocol: String,
    pub target_dest: String,
    pub resolved_ip: Option<SocketAddr>,
    pub selected_path_id: Option<String>,
    pub selected_interface_name: Option<String>,
    pub selected_if_index: Option<u32>,
    pub local_ip: Option<IpAddr>,
    pub socket_bind_result: String,
    pub setsockopt_result: Option<String>,
    pub getsockopt_readback: Option<u32>,
    pub raw_os_error: Option<i32>,
    pub io_error: Option<String>,
    pub connect_latency_ms: f64,
    pub total_attempt_duration_ms: f64,
    pub failover_attempted: bool,
    pub failover_outcome: Option<String>,
    pub success: bool,
}

/// Execution timing and byte breakdown for a single proxied TCP flow.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FlowExecutionSpan {
    pub flow_id: u64,
    pub path_id: String,
    pub interface_name: String,
    pub interface_index: u32,
    pub local_ip: String,
    pub ip_unicast_if_verified: bool,
    pub protocol: String,
    pub dispatched_at_ms: u64,
    pub connected_at_ms: u64,
    pub completed_at_ms: u64,
    pub connect_ms: f64,
    pub transfer_ms: f64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub success: bool,
    /// Scheduler's effective throughput estimate (bps) for the chosen path at dispatch time.
    #[serde(default)]
    pub estimated_path_bps_at_dispatch: f64,
    /// Active + connecting flows already reserved on the chosen path at dispatch time.
    #[serde(default)]
    pub path_load_at_dispatch: usize,
    /// True when the chosen path had no throughput sample yet (cold-start estimate).
    #[serde(default)]
    pub cold_start_estimate: bool,
    /// `X-Workload-Bytes` hint received with the request, if any.
    #[serde(default)]
    pub workload_hint_bytes: Option<u64>,
}

static NEXT_FLOW_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Result of an explicit, adapter-pinned connectivity test (never falls back to OS default route).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WanConnectivityProbeResult {
    pub path_id: String,
    pub interface_id: String,
    pub interface_name: String,
    pub interface_index: u32,
    pub local_ip: String,
    pub target: String,
    /// One of `"passed"`, `"failed"`, or `"unavailable"`.
    pub status: String,
    pub rtt_ms: Option<f64>,
    pub ip_unicast_if_verified: bool,
    pub reason: Option<String>,
    pub tested_at_ms: u64,
}

/// Live telemetry for the Direct Local Multi-WAN Proxy.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalProxyTelemetry {
    pub is_running: bool,
    pub listen_addr: String,
    pub active_flows_count: usize,
    pub total_flows_count: u64,
    pub socks5_flows_count: u64,
    pub http_connect_flows_count: u64,
    pub total_tx_bytes: u64,
    pub total_rx_bytes: u64,
    pub per_path_active_flows: HashMap<String, usize>,
    pub per_path_total_flows: HashMap<String, u64>,
    pub per_path_tx_bytes: HashMap<String, u64>,
    pub per_path_rx_bytes: HashMap<String, u64>,
    pub failover_events_count: u64,
    pub last_failover_event: Option<FailoverRecord>,
    pub failover_latencies_ms: Vec<f64>,
    pub p50_failover_latency_ms: f64,
    pub p95_failover_latency_ms: f64,
    pub p99_failover_latency_ms: f64,
    pub healthy_paths_count: usize,
    pub sampled_at_ms: u64,
    pub recent_flow_diagnostics: Vec<FlowDiagnosticRecord>,
    #[serde(default)]
    pub recent_flow_spans: Vec<FlowExecutionSpan>,
    #[serde(default)]
    pub per_path_measured_bps: HashMap<String, f64>,
    /// Total flows forced to the best single link by the Adaptive Floor Guard.
    #[serde(default)]
    pub floor_guard_forced_total: u64,
    /// Total exploration flows dispatched to the non-best healthy path while the Floor Guard was active.
    #[serde(default)]
    pub floor_guard_explore_total: u64,
    /// Active Mode A usage profile (`download` or `streaming`).
    #[serde(default)]
    pub usage_profile: UsageProfile,
    /// Timestamped log of Mode A usage profile changes (most recent transitions).
    #[serde(default)]
    pub usage_profile_history: Vec<UsageProfileChangeRecord>,
}

#[derive(Debug, Clone, Default)]
struct PathThroughputState {
    ewma_bps: Option<f64>,
    peak_single_bps: f64,
    peak_updated_at: Option<Instant>,
    sample_count: u64,
    last_sample_at: Option<Instant>,
    cold_start_dispatched: u64,
}

impl PathThroughputState {
    /// Computes `peak_single_bps` exponentially decayed toward `target_bps` using `half_life_secs`,
    /// returning `decayed.max(target_bps)`.
    fn decayed_peak_toward_with_half_life(&self, target_bps: f64, half_life_secs: f64) -> f64 {
        let decayed = match self.peak_updated_at {
            Some(prev_ts) => {
                let decay =
                    0.5_f64.powf(prev_ts.elapsed().as_secs_f64() / half_life_secs.max(1.0));
                self.peak_single_bps * decay + target_bps * (1.0 - decay)
            }
            None => target_bps,
        };
        decayed.max(target_bps)
    }

    /// Updates `peak_single_bps` and `peak_updated_at` using `half_life_secs`.
    fn update_decayed_peak_with_half_life(
        &mut self,
        new_ewma: f64,
        now: Instant,
        half_life_secs: f64,
    ) {
        self.peak_single_bps = self.decayed_peak_toward_with_half_life(new_ewma, half_life_secs);
        self.peak_updated_at = Some(now);
    }
}

/// Per-path fairness state for `BalancedEqualShare` deficit round-robin dispatch.
#[derive(Debug, Clone, Default)]
pub struct PathFairState {
    pub bytes_ewma_bps: f64,
    pub debt_bytes: i64,
    pub last_dispatch: Option<Instant>,
}

#[derive(Debug, Clone)]
struct PathWindowSampler {
    shared_bytes: Arc<std::sync::atomic::AtomicU64>,
    window_started_at: Option<Instant>,
    active_relays: usize,
}

impl Default for PathWindowSampler {
    fn default() -> Self {
        Self {
            shared_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            window_started_at: None,
            active_relays: 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
struct DispatchSnapshot {
    estimated_path_bps: f64,
    path_load: usize,
    cold_start_estimate: bool,
    workload_hint_bytes: Option<u64>,
}

struct ProxyState {
    active_flows: usize,
    total_flows: u64,
    socks5_flows: u64,
    http_connect_flows: u64,
    total_tx_bytes: u64,
    total_rx_bytes: u64,
    per_path_active: HashMap<String, usize>,
    per_path_inflight_connects: HashMap<String, usize>,
    per_path_pending_hint_bytes: HashMap<String, u64>,
    per_path_total: HashMap<String, u64>,
    per_path_tx: HashMap<String, u64>,
    per_path_rx: HashMap<String, u64>,
    path_throughput: HashMap<String, PathThroughputState>,
    path_fair_state: HashMap<String, PathFairState>,
    path_window_samplers: HashMap<String, PathWindowSampler>,
    path_rtt_ms: HashMap<String, f64>,
    path_rtt_jitter_ms: HashMap<String, f64>,
    host_sticky_path: HashMap<String, (String, Instant)>,
    failover_records: Vec<FailoverRecord>,
    path_consecutive_failures: HashMap<String, u32>,
    path_consecutive_successes: HashMap<String, u32>,
    path_last_error: HashMap<String, String>,
    scheduler_round_robin_index: usize,
    /// Deterministic counter of consecutive dispatches while the Adaptive Floor Guard is active.
    /// Used to send 1 in `FLOOR_GUARD_EXPLORE_EVERY_N` flows to the non-best healthy path.
    floor_guard_forced_count: u64,
    /// Cumulative read-only telemetry: flows forced onto the best single link by the Floor Guard.
    floor_guard_forced_total: u64,
    /// Cumulative read-only telemetry: exploration flows sent to the other healthy path by the Floor Guard.
    floor_guard_explore_total: u64,
    scheduling_policy: ProxySchedulingPolicy,
    usage_profile: UsageProfile,
    usage_profile_history: Vec<UsageProfileChangeRecord>,
    recent_flow_diagnostics: Vec<FlowDiagnosticRecord>,
    completed_flow_spans: Vec<FlowExecutionSpan>,
    flow_dispatch_snapshots: HashMap<u64, DispatchSnapshot>,
}

impl ProxyState {
    fn new() -> Self {
        Self {
            active_flows: 0,
            total_flows: 0,
            socks5_flows: 0,
            http_connect_flows: 0,
            total_tx_bytes: 0,
            total_rx_bytes: 0,
            per_path_active: HashMap::new(),
            per_path_inflight_connects: HashMap::new(),
            per_path_pending_hint_bytes: HashMap::new(),
            per_path_total: HashMap::new(),
            per_path_tx: HashMap::new(),
            per_path_rx: HashMap::new(),
            path_throughput: HashMap::new(),
            path_fair_state: HashMap::new(),
            path_window_samplers: HashMap::new(),
            path_rtt_ms: HashMap::new(),
            path_rtt_jitter_ms: HashMap::new(),
            host_sticky_path: HashMap::new(),
            failover_records: Vec::new(),
            path_consecutive_failures: HashMap::new(),
            path_consecutive_successes: HashMap::new(),
            path_last_error: HashMap::new(),
            scheduler_round_robin_index: 0,
            floor_guard_forced_count: 0,
            floor_guard_forced_total: 0,
            floor_guard_explore_total: 0,
            scheduling_policy: ProxySchedulingPolicy::Adaptive,
            usage_profile: UsageProfile::Download,
            usage_profile_history: Vec::new(),
            recent_flow_diagnostics: Vec::new(),
            completed_flow_spans: Vec::new(),
            flow_dispatch_snapshots: HashMap::new(),
        }
    }

    fn note_dispatch(
        &mut self,
        flow_id: u64,
        path: &WanPathRecord,
        workload_hint_bytes: Option<u64>,
    ) {
        let est_bps = self.effective_path_bps(path);
        let load_before = self.effective_load(&path.path_id);
        let cold_start = self
            .path_throughput
            .get(&path.path_id)
            .and_then(|t| t.ewma_bps)
            .is_none();
        if self.flow_dispatch_snapshots.len() >= 1024 {
            self.flow_dispatch_snapshots.clear();
        }
        self.flow_dispatch_snapshots.insert(
            flow_id,
            DispatchSnapshot {
                estimated_path_bps: est_bps,
                path_load: load_before,
                cold_start_estimate: cold_start,
                workload_hint_bytes,
            },
        );
        *self
            .per_path_inflight_connects
            .entry(path.path_id.clone())
            .or_insert(0) += 1;
        if let Some(hint) = workload_hint_bytes {
            *self
                .per_path_pending_hint_bytes
                .entry(path.path_id.clone())
                .or_insert(0) += hint;
        }
    }

    fn begin_path_relay(&mut self, path_id: &str) -> Arc<std::sync::atomic::AtomicU64> {
        let sampler = self.path_window_samplers.entry(path_id.to_string()).or_default();
        if sampler.active_relays == 0 {
            sampler.shared_bytes.store(0, Ordering::Relaxed);
            sampler.window_started_at = Some(Instant::now());
        }
        sampler.active_relays = sampler.active_relays.saturating_add(1);
        Arc::clone(&sampler.shared_bytes)
    }

    fn flush_path_window(&mut self, path_id: &str, min_elapsed: Duration) {
        let (bytes_to_record, elapsed) = {
            let Some(sampler) = self.path_window_samplers.get_mut(path_id) else {
                return;
            };
            let Some(started) = sampler.window_started_at else {
                return;
            };
            let elapsed = started.elapsed();
            if elapsed < min_elapsed {
                return;
            }
            let bytes = sampler.shared_bytes.swap(0, Ordering::Relaxed);
            if bytes >= MIN_THROUGHPUT_SAMPLE_BYTES {
                sampler.window_started_at = Some(Instant::now());
                (bytes, elapsed)
            } else if bytes > 0 {
                sampler.shared_bytes.fetch_add(bytes, Ordering::Relaxed);
                return;
            } else {
                return;
            }
        };
        self.record_throughput_sample(path_id, bytes_to_record, elapsed);
    }

    fn end_path_relay(&mut self, path_id: &str) {
        let maybe_sample = {
            let Some(sampler) = self.path_window_samplers.get_mut(path_id) else {
                return;
            };
            sampler.active_relays = sampler.active_relays.saturating_sub(1);
            if sampler.active_relays == 0 {
                let bytes = sampler.shared_bytes.swap(0, Ordering::Relaxed);
                let elapsed = sampler
                    .window_started_at
                    .take()
                    .map(|t| t.elapsed())
                    .unwrap_or_else(|| Duration::from_millis(5));
                (bytes >= MIN_THROUGHPUT_SAMPLE_BYTES).then_some((bytes, elapsed))
            } else {
                None
            }
        };
        if let Some((bytes, elapsed)) = maybe_sample {
            self.record_throughput_sample(path_id, bytes, elapsed);
        }
    }

    fn reset_path_throughput(&mut self, path_id: &str) {
        self.path_throughput.remove(path_id);
        self.path_fair_state.remove(path_id);
        self.path_rtt_ms.remove(path_id);
        self.path_rtt_jitter_ms.remove(path_id);
        self.host_sticky_path.retain(|_, (pid, _)| pid != path_id);
        if let Some(sampler) = self.path_window_samplers.get_mut(path_id) {
            sampler.shared_bytes.store(0, Ordering::Relaxed);
            sampler.window_started_at = if sampler.active_relays > 0 {
                Some(Instant::now())
            } else {
                None
            };
        }
    }

    fn record_flow_diagnostic(&mut self, record: FlowDiagnosticRecord) {
        if self.recent_flow_diagnostics.len() >= 50 {
            self.recent_flow_diagnostics.remove(0);
        }
        self.recent_flow_diagnostics.push(record);
    }

    fn record_flow_span(&mut self, mut span: FlowExecutionSpan) {
        if let Some(snap) = self.flow_dispatch_snapshots.remove(&span.flow_id) {
            span.estimated_path_bps_at_dispatch = snap.estimated_path_bps;
            span.path_load_at_dispatch = snap.path_load;
            span.cold_start_estimate = snap.cold_start_estimate;
            span.workload_hint_bytes = snap.workload_hint_bytes;
        }
        if self.completed_flow_spans.len() >= 1024 {
            self.completed_flow_spans.remove(0);
        }
        self.completed_flow_spans.push(span);
    }

    fn record_throughput_sample(&mut self, path_id: &str, bytes: u64, elapsed: Duration) {
        if bytes < MIN_THROUGHPUT_SAMPLE_BYTES {
            return;
        }
        let secs = elapsed.as_secs_f64().max(0.005);
        let inst_bps = ((bytes as f64 * 8.0) / secs).clamp(1_000.0, 20_000_000_000.0);
        let profile = self.usage_profile;
        let alpha = profile.ewma_alpha();
        let min_samples = profile.floor_guard_min_samples();
        let peak_half_life = profile.peak_decay_half_life_secs();
        let entry = self.path_throughput.entry(path_id.to_string()).or_default();
        let new_ewma = match entry.ewma_bps {
            Some(prev) => alpha * inst_bps + (1.0 - alpha) * prev,
            None => inst_bps,
        };
        entry.ewma_bps = Some(new_ewma);
        let now = Instant::now();
        entry.sample_count = entry.sample_count.saturating_add(1);
        if entry.sample_count >= min_samples {
            entry.update_decayed_peak_with_half_life(new_ewma, now, peak_half_life);
        }
        entry.last_sample_at = Some(now);

        let fair = self.path_fair_state.entry(path_id.to_string()).or_default();
        fair.bytes_ewma_bps = new_ewma;
    }

    fn effective_load(&self, path_id: &str) -> usize {
        self.per_path_active.get(path_id).copied().unwrap_or(0)
            + self.per_path_inflight_connects.get(path_id).copied().unwrap_or(0)
    }

    fn record_connect_rtt(&mut self, path_id: &str, rtt_ms: f64) {
        if !rtt_ms.is_finite() || rtt_ms <= 0.0 {
            return;
        }
        let clamped = rtt_ms.clamp(1.0, 5000.0);
        let prev_rtt = self.path_rtt_ms.get(path_id).copied();
        let updated_rtt = match prev_rtt {
            Some(prev) => {
                let delta = (clamped - prev).abs();
                let jitter = self
                    .path_rtt_jitter_ms
                    .entry(path_id.to_string())
                    .or_insert(0.0);
                *jitter = 0.35 * delta + 0.65 * *jitter;
                0.35 * clamped + 0.65 * prev
            }
            None => {
                self.path_rtt_jitter_ms.entry(path_id.to_string()).or_insert(0.0);
                clamped
            }
        };
        self.path_rtt_ms.insert(path_id.to_string(), updated_rtt);
    }

    fn effective_path_rtt_ms(&self, path: &WanPathRecord) -> f64 {
        if let Some(&obs) = self.path_rtt_ms.get(&path.path_id) {
            if obs > 0.0 {
                return obs;
            }
        }
        path.rtt_ms
    }

    fn effective_path_bps(&self, path: &WanPathRecord) -> f64 {
        let rtt = self.effective_path_rtt_ms(path);
        let rtt_bias = if rtt > 0.0 {
            (100.0 / rtt.max(10.0)).clamp(0.5, 2.0)
        } else {
            1.0
        };
        let (state_factor, failure_factor, jitter_factor) = match self.usage_profile {
            UsageProfile::Download => {
                let state_factor = if path.state == PathHealth::Degraded { 0.5 } else { 1.0 };
                (state_factor, 1.0, 1.0)
            }
            UsageProfile::Streaming => {
                let state_factor = if path.state == PathHealth::Degraded { 0.25 } else { 1.0 };
                let fails = self
                    .path_consecutive_failures
                    .get(&path.path_id)
                    .copied()
                    .unwrap_or(0);
                let failure_factor = if fails >= 1 { 0.5 } else { 1.0 };
                let jitter_factor = self
                    .path_rtt_jitter_ms
                    .get(&path.path_id)
                    .copied()
                    .map(|jitter_ms| (1.0 - (jitter_ms / rtt.max(20.0)).min(0.5)).clamp(0.5, 1.0))
                    .unwrap_or(1.0);
                (state_factor, failure_factor, jitter_factor)
            }
        };
        let combined_factor = state_factor * failure_factor * jitter_factor;
        if let Some(tp) = self.path_throughput.get(&path.path_id) {
            if let Some(ewma) = tp.ewma_bps {
                let stale_weight = match tp.last_sample_at {
                    Some(ts) if ts.elapsed() > Duration::from_secs(60) => 0.6,
                    _ => 1.0,
                };
                let blended = ewma * stale_weight + (COLD_START_DEFAULT_BPS * rtt_bias) * (1.0 - stale_weight);
                return (blended * combined_factor).max(50_000.0);
            }
        }
        (COLD_START_DEFAULT_BPS * rtt_bias * combined_factor).max(50_000.0)
    }

    fn record_host_sticky_target(&mut self, target_host: Option<&str>, path_id: &str) {
        if self.usage_profile != UsageProfile::Streaming {
            return;
        }
        let Some(host) = target_host.filter(|h| !h.is_empty()) else {
            return;
        };
        if self.host_sticky_path.len() >= 256 {
            let max_age = Duration::from_secs(STREAMING_HOST_STICKY_SECS);
            self.host_sticky_path.retain(|_, (_, ts)| ts.elapsed() <= max_age);
            if self.host_sticky_path.len() >= 256 {
                self.host_sticky_path.clear();
            }
        }
        self.host_sticky_path
            .insert(host.to_string(), (path_id.to_string(), Instant::now()));
    }

    /// Effective EWMA for `BalancedEqualShare`: decays toward `0.0` while a path has zero
    /// active flows so a past burst cannot permanently freeze traffic onto the other path.
    fn effective_fair_ewma_bps(&self, path_id: &str) -> f64 {
        let raw = self
            .path_fair_state
            .get(path_id)
            .map(|f| if f.bytes_ewma_bps.is_finite() { f.bytes_ewma_bps } else { 0.0 })
            .unwrap_or(0.0);
        if raw <= 0.0 || self.effective_load(path_id) > 0 {
            return raw;
        }
        match self.path_throughput.get(path_id).and_then(|tp| tp.last_sample_at) {
            Some(ts) => raw * 0.5_f64.powf(ts.elapsed().as_secs_f64() / FAIR_EWMA_IDLE_HALF_LIFE_SECS),
            None => raw,
        }
    }

    /// Equal-share dispatch for `BalancedEqualShare`:
    /// - Computes `imbalance = max_ewma - min_ewma` across healthy paths.
    /// - If `imbalance < 1.5 Mbps`, alternates paths via deficit round-robin, charging
    ///   `debt_bytes += workload_hint_bytes` (or a default unit quantum when unknown).
    /// - If `imbalance >= 1.5 Mbps`, dispatches to the lagging path (lowest EWMA).
    fn pick_path_equal_share(
        &mut self,
        pool: &[&WanPathRecord],
        workload_hint_bytes: Option<u64>,
    ) -> (WanPathRecord, Option<WanPathRecord>) {
        let mut min_ewma = f64::INFINITY;
        let mut max_ewma = f64::NEG_INFINITY;
        for &p in pool {
            let ewma = self.effective_fair_ewma_bps(&p.path_id);
            if ewma < min_ewma {
                min_ewma = ewma;
            }
            if ewma > max_ewma {
                max_ewma = ewma;
            }
        }
        let imbalance = (max_ewma - min_ewma).abs();
        let charge = workload_hint_bytes
            .filter(|&b| b > 0)
            .unwrap_or(DEFAULT_FAIR_QUANTUM_BYTES)
            .min(i64::MAX as u64) as i64;

        let balanced_branch = imbalance < EQUAL_SHARE_IMBALANCE_THRESHOLD_BPS;
        let chosen: &WanPathRecord = if balanced_branch {
            // Deficit round-robin: select the path with the lowest debt_bytes
            // (tie-breaking on oldest last_dispatch).
            let mut candidates: Vec<(i64, Option<Instant>, &WanPathRecord)> = pool
                .iter()
                .map(|&p| {
                    let fair = self.path_fair_state.get(&p.path_id);
                    let debt = fair.map(|f| f.debt_bytes).unwrap_or(0);
                    let last = fair.and_then(|f| f.last_dispatch);
                    (debt, last, p)
                })
                .collect();
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
            candidates[0].2
        } else {
            // Imbalance >= 1.5 Mbps: dispatch to the lagging path (lowest EWMA),
            // tie-breaking on lowest debt_bytes then oldest last_dispatch.
            let mut candidates: Vec<(f64, i64, Option<Instant>, &WanPathRecord)> = pool
                .iter()
                .map(|&p| {
                    let fair = self.path_fair_state.get(&p.path_id);
                    let ewma = self.effective_fair_ewma_bps(&p.path_id);
                    let debt = fair.map(|f| f.debt_bytes).unwrap_or(0);
                    let last = fair.and_then(|f| f.last_dispatch);
                    (ewma, debt, last, p)
                })
                .collect();
            candidates.sort_by(|a, b| {
                a.0.total_cmp(&b.0)
                    .then_with(|| a.1.cmp(&b.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            candidates[0].3
        };

        let now = Instant::now();
        {
            let fair_entry = self.path_fair_state.entry(chosen.path_id.clone()).or_default();
            if balanced_branch {
                fair_entry.debt_bytes = fair_entry.debt_bytes.saturating_add(charge);
            }
            fair_entry.last_dispatch = Some(now);
        }
        if balanced_branch {
            let min_debt = pool
                .iter()
                .map(|p| self.path_fair_state.get(&p.path_id).map(|f| f.debt_bytes).unwrap_or(0))
                .min()
                .unwrap_or(0);
            if min_debt != 0 {
                for &p in pool {
                    let entry = self.path_fair_state.entry(p.path_id.clone()).or_default();
                    entry.debt_bytes = entry.debt_bytes.saturating_sub(min_debt);
                }
            }
        }

        let fb = pool
            .iter()
            .copied()
            .find(|p| p.path_id != chosen.path_id)
            .cloned();
        (chosen.clone(), fb)
    }

    /// Selects a primary and optional fallback path for a new TCP connection.
    #[allow(dead_code)]
    fn select_path_from_candidates(
        &mut self,
        healthy_paths: &[WanPathRecord],
        workload_hint_bytes: Option<u64>,
    ) -> (WanPathRecord, Option<WanPathRecord>) {
        self.select_path_for_target(healthy_paths, workload_hint_bytes, None)
    }

    fn select_path_for_target(
        &mut self,
        healthy_paths: &[WanPathRecord],
        workload_hint_bytes: Option<u64>,
        target_host: Option<&str>,
    ) -> (WanPathRecord, Option<WanPathRecord>) {
        if healthy_paths.len() <= 1 || self.scheduling_policy == ProxySchedulingPolicy::RoundRobin {
            let idx = self.scheduler_round_robin_index % healthy_paths.len();
            self.scheduler_round_robin_index = self.scheduler_round_robin_index.wrapping_add(1);
            let sel = healthy_paths[idx].clone();
            let fb = healthy_paths.iter().find(|p| p.path_id != sel.path_id).cloned();
            return (sel, fb);
        }

        // Prefer fully Healthy paths over Degraded paths whenever at least one Healthy path exists.
        let strict_healthy: Vec<&WanPathRecord> = healthy_paths
            .iter()
            .filter(|p| p.state != PathHealth::Degraded)
            .collect();
        let pool: Vec<&WanPathRecord> = if !strict_healthy.is_empty() {
            strict_healthy
        } else {
            healthy_paths.iter().collect()
        };

        if self.scheduling_policy == ProxySchedulingPolicy::BalancedEqualShare {
            return self.pick_path_equal_share(&pool, workload_hint_bytes);
        }

        // Bounded cold-start: explore an unmeasured idle path once before committing load to it,
        // preventing unmeasured slow links from grabbing concurrent burst flows.
        let mut unmeasured_candidate: Option<&WanPathRecord> = None;
        for &p in &pool {
            let load = self.effective_load(&p.path_id);
            let tp = self.path_throughput.get(&p.path_id);
            let samples = tp.map(|t| t.sample_count).unwrap_or(0);
            let cold_dispatched = tp.map(|t| t.cold_start_dispatched).unwrap_or(0);
            if samples == 0 && load == 0 && cold_dispatched == 0 {
                unmeasured_candidate = Some(p);
                break;
            }
        }

        if let Some(cold_path) = unmeasured_candidate {
            self.path_throughput
                .entry(cold_path.path_id.clone())
                .or_default()
                .cold_start_dispatched += 1;
            let fb = pool
                .iter()
                .copied()
                .find(|p| p.path_id != cold_path.path_id)
                .cloned();
            return (cold_path.clone(), fb);
        }

        // Adaptive Floor Guard (threshold, warmup, decay, and explore cadence follow UsageProfile):
        // - Inconclusive: if any path in `pool` has fewer than `min_samples` or `last_sample_at` older than
        //   `FLOOR_GUARD_STALE_SECS`, reset `floor_guard_forced_count` and fall through to normal Adaptive.
        // - Forcing single / Exploring: if all paths are fresh and `predicted_combined_bps < best_single_bps * floor_ratio`,
        //   increment deterministic `floor_guard_forced_count`. Every `explore_every_n`-th forced flow explores
        //   the other healthy path so its EWMA stays fresh; the rest go to `best_path`.
        // - Recovering: once `predicted_combined_bps >= best_single_bps * floor_ratio`, reset counter and resume normal Adaptive.
        if pool.len() >= 2 {
            let profile = self.usage_profile;
            let floor_ratio = profile.floor_ratio();
            let min_samples = profile.floor_guard_min_samples();
            let peak_half_life = profile.peak_decay_half_life_secs();
            let explore_every_n = profile.explore_every_n();
            let stale_limit = Duration::from_secs(FLOOR_GUARD_STALE_SECS);
            let mut all_fresh = true;
            let mut predicted_combined_bps = 0.0_f64;
            let mut best_single_bps = 0.0_f64;
            let mut best_single_path: Option<&WanPathRecord> = None;

            for &p in &pool {
                match self.path_throughput.get(&p.path_id) {
                    Some(tp) => {
                        let (Some(ewma), Some(last_ts)) = (tp.ewma_bps, tp.last_sample_at) else {
                            all_fresh = false;
                            break;
                        };
                        if tp.sample_count < min_samples {
                            all_fresh = false;
                            break;
                        }
                        if last_ts.elapsed() > stale_limit {
                            all_fresh = false;
                            break;
                        }
                        let single_peak =
                            tp.decayed_peak_toward_with_half_life(ewma, peak_half_life);
                        predicted_combined_bps += ewma;
                        if single_peak > best_single_bps {
                            best_single_bps = single_peak;
                            best_single_path = Some(p);
                        }
                    }
                    None => {
                        all_fresh = false;
                        break;
                    }
                }
            }

            if all_fresh
                && best_single_bps > 0.0
                && predicted_combined_bps < best_single_bps * floor_ratio
            {
                if let Some(best_path) = best_single_path {
                    self.floor_guard_forced_count = self.floor_guard_forced_count.wrapping_add(1);
                    let other_path = pool
                        .iter()
                        .copied()
                        .find(|p| p.path_id != best_path.path_id);
                    if self.floor_guard_forced_count.is_multiple_of(explore_every_n) {
                        if let Some(explore) = other_path {
                            self.floor_guard_explore_total =
                                self.floor_guard_explore_total.saturating_add(1);
                            return (explore.clone(), Some(best_path.clone()));
                        }
                    }
                    self.floor_guard_forced_total = self.floor_guard_forced_total.saturating_add(1);
                    return (best_path.clone(), other_path.cloned());
                }
            } else {
                self.floor_guard_forced_count = 0;
            }
        }

        // Streaming same-host sticky affinity (only when Floor Guard does not force a single link).
        if self.usage_profile == UsageProfile::Streaming {
            if let Some(host) = target_host.filter(|h| !h.is_empty()) {
                if let Some((sticky_path_id, sticky_at)) = self.host_sticky_path.get(host).cloned() {
                    if sticky_at.elapsed() <= Duration::from_secs(STREAMING_HOST_STICKY_SECS) {
                        if let Some(&sticky_path) = pool.iter().find(|p| p.path_id == sticky_path_id) {
                            let fails = self
                                .path_consecutive_failures
                                .get(&sticky_path.path_id)
                                .copied()
                                .unwrap_or(0);
                            if sticky_path.state != PathHealth::Degraded
                                && fails == 0
                                && self.effective_load(&sticky_path.path_id)
                                    < STREAMING_HOST_STICKY_MAX_LOAD
                            {
                                let fb = pool
                                    .iter()
                                    .copied()
                                    .find(|p| p.path_id != sticky_path.path_id)
                                    .cloned();
                                self.record_host_sticky_target(Some(host), &sticky_path.path_id);
                                return (sticky_path.clone(), fb);
                            }
                        }
                    }
                }
            }
        }

        if let Some(work_bytes) = workload_hint_bytes.filter(|&b| b > 0) {
            // Known workload size: pick path with lowest estimated completion time.
            let mut scored: Vec<(f64, &WanPathRecord)> = pool
                .iter()
                .map(|&p| {
                    let tp_bps = self.effective_path_bps(p);
                    let load = self.effective_load(&p.path_id);
                    let hinted_pending = self
                        .per_path_pending_hint_bytes
                        .get(&p.path_id)
                        .copied()
                        .unwrap_or(0);
                    let active_penalty = if hinted_pending == 0 {
                        (load as f64) * 512_000.0
                    } else {
                        0.0
                    };
                    let total_bytes = hinted_pending as f64 + active_penalty + work_bytes as f64;
                    let rtt_secs = p.rtt_ms.max(1.0) / 1000.0;
                    let est_secs = (total_bytes * 8.0) / tp_bps.max(50_000.0) + rtt_secs;
                    (est_secs, p)
                })
                .collect();
            scored.sort_by(|a, b| a.0.total_cmp(&b.0));
            let sel = scored[0].1.clone();
            let fb = scored.get(1).map(|(_, p)| (*p).clone());
            self.record_host_sticky_target(target_host, &sel.path_id);
            return (sel, fb);
        }

        // Unknown workload size: pick path with highest marginal throughput headroom:
        // whole-path effective_bps * rtt_tiebreak / (effective_active_flows + 1).
        // Because effective_bps already measures end-to-end TCP/TLS transfer rate, keep RTT
        // influence gentle (0.88..1.04) so higher-RTT cellular links still keep enough
        // concurrent flows open to saturate their BDP without stalling or over-splitting.
        let mut scored: Vec<(f64, &WanPathRecord)> = pool
            .iter()
            .map(|&p| {
                let tp_bps = self.effective_path_bps(p);
                let load = self.effective_load(&p.path_id) as f64;
                let rtt = self.effective_path_rtt_ms(p);
                let rtt_tiebreak = if rtt > 0.0 {
                    (110.0 / (rtt.max(20.0) + 85.0)).clamp(0.88, 1.04)
                } else {
                    1.0
                };
                let score = (tp_bps * rtt_tiebreak) / (load + 1.0);
                (score, p)
            })
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0));
        let sel = scored[0].1.clone();
        let fb = scored.get(1).map(|(_, p)| (*p).clone());
        self.record_host_sticky_target(target_host, &sel.path_id);
        (sel, fb)
    }
}

/// The Direct Local Multi-WAN Proxy server instance.
pub struct LocalProxyServer {
    config: LocalProxyConfig,
    state: Arc<Mutex<ProxyState>>,
    registry: Arc<Mutex<WanPathRegistry>>,
    running: Arc<AtomicBool>,
    shutdown_tx: broadcast::Sender<()>,
    bound_addr: Arc<Mutex<Option<SocketAddr>>>,
}

impl LocalProxyServer {
    pub fn new(config: LocalProxyConfig, registry: Arc<Mutex<WanPathRegistry>>) -> Self {
        let (shutdown_tx, _) = broadcast::channel(1);
        Self {
            config,
            state: Arc::new(Mutex::new(ProxyState::new())),
            registry,
            running: Arc::new(AtomicBool::new(false)),
            shutdown_tx,
            bound_addr: Arc::new(Mutex::new(None)),
        }
    }

    /// Validates whether the proxy listening port is available.
    pub fn check_port_availability(addr: SocketAddr) -> Result<(), String> {
        if addr.port() == 0 {
            return Ok(());
        }
        match std::net::TcpListener::bind(addr) {
            Ok(listener) => {
                drop(listener);
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Err(format!(
                "Port {} is already in use by another application. Terminate conflicting service or configure alternate port.",
                addr.port()
            )),
            Err(e) => Err(format!("Cannot bind port {}: {e}", addr.port())),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.config.listen_addr
    }

    /// Returns the actual bound address of the server (useful when ephemeral port 0 is used).
    pub async fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
            .lock()
            .await
            .unwrap_or(self.config.listen_addr)
    }

    /// Starts the proxy listener and background health prober.
    pub async fn start(&self) -> Result<(), String> {
        if self.running.load(Ordering::SeqCst) {
            return Ok(());
        }

        Self::check_port_availability(self.config.listen_addr)?;

        let listener = TcpListener::bind(self.config.listen_addr)
            .await
            .map_err(|e| format!("Failed to bind local proxy to {}: {e}", self.config.listen_addr))?;

        if let Ok(actual) = listener.local_addr() {
            let mut guard = self.bound_addr.lock().await;
            *guard = Some(actual);
        }

        if self.config.auto_discovery {
            // Immediate synchronous discovery on startup to prevent initial scheduler starvation
            run_health_maintenance(&self.registry, &self.state).await;
        }

        self.running.store(true, Ordering::SeqCst);
        info!("Direct Local Multi-WAN Proxy listening on {}", self.config.listen_addr);

        let running_flag = Arc::clone(&self.running);
        let state_clone = Arc::clone(&self.state);
        let registry_clone = Arc::clone(&self.registry);
        let config_clone = self.config.clone();
        let mut shutdown_rx = self.shutdown_tx.subscribe();

        // Spawn connection accept loop
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accept_res = listener.accept() => {
                        match accept_res {
                            Ok((stream, client_addr)) => {
                                let state_ref = Arc::clone(&state_clone);
                                let reg_ref = Arc::clone(&registry_clone);
                                let cfg_ref = config_clone.clone();

                                tokio::spawn(async move {
                                    handle_incoming_connection(stream, client_addr, state_ref, reg_ref, cfg_ref).await;
                                });
                            }
                            Err(e) => {
                                if !running_flag.load(Ordering::SeqCst) {
                                    break;
                                }
                                warn!("Local proxy accept error: {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                    _ = shutdown_rx.recv() => {
                        info!("Local proxy received shutdown signal");
                        break;
                    }
                }
            }
            running_flag.store(false, Ordering::SeqCst);
        });

        // Spawn periodic health and path recovery loop
        let reg_health = Arc::clone(&self.registry);
        let state_health = Arc::clone(&self.state);
        let running_health = Arc::clone(&self.running);
        let mut shutdown_health = self.shutdown_tx.subscribe();
        let interval = self.config.health_probe_interval;
        let auto_discovery = self.config.auto_discovery;

        tokio::spawn(async move {
            if !auto_discovery {
                return;
            }
            let mut ticker = tokio::time::interval(interval);
            // Skip immediate 0ms tick so caller setup/state isn't overwritten instantly
            ticker.tick().await;
            loop {
                tokio::select! {
                    _ = ticker.tick() => {
                        if !running_health.load(Ordering::SeqCst) {
                            break;
                        }
                        run_health_maintenance(&reg_health, &state_health).await;
                    }
                    _ = shutdown_health.recv() => {
                        break;
                    }
                }
            }
        });

        Ok(())
    }

    /// Stops the proxy listener and terminates active connections.
    pub fn stop(&self) {
        if self.running.swap(false, Ordering::SeqCst) {
            let _ = self.shutdown_tx.send(());
            info!("Direct Local Multi-WAN Proxy stopped");
        }
    }

    /// Returns a snapshot of WAN path records currently tracked by this proxy.
    pub async fn list_paths(&self) -> Vec<WanPathRecord> {
        self.registry.lock().await.list_paths()
    }

    /// Updates a tracked WAN path's probe outcome inside the proxy registry.
    pub async fn record_probe_result(
        &self,
        interface_index: u32,
        passed: bool,
        rtt_ms: Option<f64>,
        err: Option<String>,
    ) {
        let now_ms = crate::wan_registry::current_time_ms();
        let mut reg = self.registry.lock().await;
        if let Some(p) = reg.find_by_interface_index_mut(interface_index) {
            p.last_health_check_ms = now_ms;
            if passed {
                p.available = true;
                p.state = crate::path_manager::PathHealth::Healthy;
                p.consecutive_failures = 0;
                p.last_error = None;
                if let Some(rtt) = rtt_ms {
                    p.rtt_ms = rtt;
                }
            } else {
                p.consecutive_failures = p.consecutive_failures.saturating_add(1);
                p.last_error = err;
                if p.consecutive_failures >= 2 {
                    p.available = false;
                    p.state = crate::path_manager::PathHealth::Unhealthy;
                } else {
                    p.state = crate::path_manager::PathHealth::Degraded;
                }
            }
        }
    }

    /// Configures the Mode A scheduling policy (`Adaptive`, `RoundRobin`, or `BalancedEqualShare`).
    /// Clears per-path deficit round-robin debts and the floor-guard cadence counter while preserving
    /// measured path EWMAs so switching policies does not carry stale debt across modes.
    pub async fn set_scheduling_policy(&self, policy: ProxySchedulingPolicy) {
        let mut s = self.state.lock().await;
        s.scheduling_policy = policy;
        for fair in s.path_fair_state.values_mut() {
            fair.debt_bytes = 0;
            fair.last_dispatch = None;
        }
        s.floor_guard_forced_count = 0;
    }

    /// Configures the Mode A usage profile (`Download` or `Streaming`).
    /// Only new connections follow the updated profile; established TCP flows stay pinned.
    pub async fn set_usage_profile(&self, profile: UsageProfile) -> UsageProfile {
        let mut s = self.state.lock().await;
        let prev = s.usage_profile;
        s.usage_profile = profile;
        s.floor_guard_forced_count = 0;
        s.host_sticky_path.clear();
        if prev != profile {
            let timestamp_ms = crate::wan_registry::current_time_ms();
            if s.usage_profile_history.len() >= 100 {
                s.usage_profile_history.remove(0);
            }
            s.usage_profile_history.push(UsageProfileChangeRecord {
                timestamp_ms,
                from_profile: prev,
                to_profile: profile,
            });
            info!(
                timestamp_ms,
                from = ?prev,
                to = ?profile,
                "Mode A usage profile changed (applies to new connections only)"
            );
        }
        s.usage_profile
    }

    /// Returns the currently configured Mode A usage profile.
    pub async fn usage_profile(&self) -> UsageProfile {
        self.state.lock().await.usage_profile
    }

    /// Benchmark-only: clears all adaptive/equal-share scheduler state (`path_throughput` including
    /// decayed peak data, `path_fair_state`, and floor-guard counters) so each benchmark trial starts
    /// clean. Do not call during normal user traffic.
    pub async fn reset_scheduler_state_for_benchmark(&self) {
        let mut s = self.state.lock().await;
        s.path_throughput.clear();
        s.path_fair_state.clear();
        s.path_rtt_jitter_ms.clear();
        s.host_sticky_path.clear();
        s.floor_guard_forced_count = 0;
        s.floor_guard_forced_total = 0;
        s.floor_guard_explore_total = 0;
    }

    /// Seeds an initial measured payload throughput estimate (in bps) for a path.
    pub async fn seed_path_throughput_sample(&self, path_id: &str, throughput_bps: f64) {
        if throughput_bps <= 0.0 || !throughput_bps.is_finite() {
            return;
        }
        let clamped = throughput_bps.clamp(1_000.0, 20_000_000_000.0);
        let now = Instant::now();
        let mut s = self.state.lock().await;
        let half_life = s.usage_profile.peak_decay_half_life_secs();
        let entry = s.path_throughput.entry(path_id.to_string()).or_default();
        entry.ewma_bps = Some(clamped);
        entry.update_decayed_peak_with_half_life(clamped, now, half_life);
        entry.sample_count = entry.sample_count.max(1);
        entry.last_sample_at = Some(now);
        let fair = s.path_fair_state.entry(path_id.to_string()).or_default();
        fair.bytes_ewma_bps = clamped;
    }

    /// Returns the derived Mode A measured throughput (bps) per path.
    pub async fn measured_path_throughputs_bps(&self) -> HashMap<String, f64> {
        let s = self.state.lock().await;
        s.path_throughput
            .iter()
            .filter_map(|(k, v)| v.ewma_bps.map(|bps| (k.clone(), bps)))
            .collect()
    }

    /// Captures a snapshot of live proxy telemetry.
    pub async fn snapshot_telemetry(&self) -> LocalProxyTelemetry {
        let s = self.state.lock().await;

        let mut latencies = s
            .failover_records
            .iter()
            .map(|r| r.detection_latency_ms)
            .collect::<Vec<f64>>();
        latencies.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));

        let (p50, p95, p99) = if !latencies.is_empty() {
            let p50_idx = ((latencies.len() as f64 * 0.50).round() as usize).min(latencies.len() - 1);
            let p95_idx = ((latencies.len() as f64 * 0.95).round() as usize).min(latencies.len() - 1);
            let p99_idx = ((latencies.len() as f64 * 0.99).round() as usize).min(latencies.len() - 1);
            (latencies[p50_idx], latencies[p95_idx], latencies[p99_idx])
        } else {
            (0.0, 0.0, 0.0)
        };

        let healthy_count = {
            let reg = self.registry.lock().await;
            reg.list_paths().into_iter().filter(|p| p.available).count()
        };

        let per_path_measured_bps: HashMap<String, f64> = s
            .path_throughput
            .iter()
            .filter_map(|(k, v)| v.ewma_bps.map(|bps| (k.clone(), bps)))
            .collect();

        LocalProxyTelemetry {
            is_running: self.running.load(Ordering::SeqCst),
            listen_addr: self.config.listen_addr.to_string(),
            active_flows_count: s.active_flows,
            total_flows_count: s.total_flows,
            socks5_flows_count: s.socks5_flows,
            http_connect_flows_count: s.http_connect_flows,
            total_tx_bytes: s.total_tx_bytes,
            total_rx_bytes: s.total_rx_bytes,
            per_path_active_flows: s.per_path_active.clone(),
            per_path_total_flows: s.per_path_total.clone(),
            per_path_tx_bytes: s.per_path_tx.clone(),
            per_path_rx_bytes: s.per_path_rx.clone(),
            failover_events_count: s.failover_records.len() as u64,
            last_failover_event: s.failover_records.last().cloned(),
            failover_latencies_ms: latencies,
            p50_failover_latency_ms: p50,
            p95_failover_latency_ms: p95,
            p99_failover_latency_ms: p99,
            healthy_paths_count: healthy_count,
            sampled_at_ms: crate::wan_registry::current_time_ms(),
            recent_flow_diagnostics: s.recent_flow_diagnostics.clone(),
            recent_flow_spans: s.completed_flow_spans.clone(),
            per_path_measured_bps,
            floor_guard_forced_total: s.floor_guard_forced_total,
            floor_guard_explore_total: s.floor_guard_explore_total,
            usage_profile: s.usage_profile,
            usage_profile_history: s.usage_profile_history.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Incoming Connection Handler (Dual Protocol SOCKS5 / HTTP CONNECT)
// ---------------------------------------------------------------------------

async fn handle_incoming_connection(
    stream: TcpStream,
    client_addr: SocketAddr,
    state: Arc<Mutex<ProxyState>>,
    registry: Arc<Mutex<WanPathRegistry>>,
    config: LocalProxyConfig,
) {
    let _ = stream.set_nodelay(true);

    // Peek the first byte to detect protocol
    let mut peek_buf = [0u8; 1];
    let peek_res = stream.peek(&mut peek_buf).await;
    if peek_res.is_err() || peek_res.unwrap() == 0 {
        return;
    }

    let flow_id = NEXT_FLOW_ID.fetch_add(1, Ordering::Relaxed);
    match peek_buf[0] {
        0x05 => {
            // SOCKS5 (RFC 1928)
            handle_socks5(flow_id, stream, client_addr, state, registry, config).await;
        }
        b'C' | b'c' | b'G' | b'P' | b'H' => {
            // HTTP CONNECT or standard HTTP proxy method
            handle_http_connect(flow_id, stream, client_addr, state, registry, config).await;
        }
        other => {
            debug!("Unsupported proxy protocol byte: {other:#04x} from {client_addr}");
        }
    }
}

// ---------------------------------------------------------------------------
// SOCKS5 Implementation
// ---------------------------------------------------------------------------

async fn handle_socks5(
    flow_id: u64,
    mut client: TcpStream,
    _client_addr: SocketAddr,
    state: Arc<Mutex<ProxyState>>,
    registry: Arc<Mutex<WanPathRegistry>>,
    config: LocalProxyConfig,
) {
    // 1. Negotiation Phase
    let mut header = [0u8; 2];
    if client.read_exact(&mut header).await.is_err() {
        return;
    }
    if header[0] != 0x05 {
        return;
    }
    let num_methods = header[1] as usize;
    let mut methods = vec![0u8; num_methods];
    if client.read_exact(&mut methods).await.is_err() {
        return;
    }

    // Method 0x00: NO AUTHENTICATION REQUIRED
    if !methods.contains(&0x00) {
        let _ = client.write_all(&[0x05, 0xFF]).await; // No acceptable methods
        return;
    }
    if client.write_all(&[0x05, 0x00]).await.is_err() {
        return;
    }

    // 2. Request Phase
    let mut req_header = [0u8; 4];
    if client.read_exact(&mut req_header).await.is_err() {
        return;
    }
    let ver = req_header[0];
    let cmd = req_header[1];
    let atyp = req_header[3];

    if ver != 0x05 || cmd != 0x01 {
        // 0x07: Command not supported
        let _ = client.write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
        let _ = client.flush().await;
        let _ = client.shutdown().await;
        return;
    }

    // Parse target address
    let target_dest = match parse_socks5_address(&mut client, atyp).await {
        Ok(dest) => dest,
        Err(_) => {
            // 0x08: Address type not supported
            let _ = client.write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
            let _ = client.flush().await;
            let _ = client.shutdown().await;
            return;
        }
    };

    // 3. Dispatch & Connect Outbound via Selected Physical WAN (unknown workload size)
    let dispatched_at_ms = crate::wan_registry::current_time_ms();
    let dispatch_instant = Instant::now();
    let (selected_path, bound_socket, ip_unicast_if_verified) = match dispatch_outbound_connection(
        flow_id,
        "SOCKS5",
        &target_dest,
        &registry,
        &state,
        config.connect_timeout,
        None,
        None,
    )
    .await
    {
        Ok(res) => res,
        Err(e) => {
            warn!("Flow #{flow_id} [SOCKS5] dispatch failed for target {}: {e}", target_dest);
            // 0x04: Host unreachable
            let _ = client.write_all(&[0x05, 0x04, 0x00, 0x01, 0, 0, 0, 0, 0, 0]).await;
            let _ = client.flush().await;
            let _ = client.shutdown().await;
            return;
        }
    };
    let connected_at_ms = crate::wan_registry::current_time_ms();
    let connect_ms = dispatch_instant.elapsed().as_secs_f64() * 1000.0;
    let transfer_instant = Instant::now();

    // 4. Send SOCKS5 Success Reply
    let bound_addr = bound_socket.local_addr().unwrap_or_else(|_| "0.0.0.0:0".parse().unwrap());
    let mut reply = vec![0x05, 0x00, 0x00];
    match bound_addr.ip() {
        IpAddr::V4(v4) => {
            reply.push(0x01);
            reply.extend_from_slice(&v4.octets());
        }
        IpAddr::V6(v6) => {
            reply.push(0x04);
            reply.extend_from_slice(&v6.octets());
        }
    }
    reply.extend_from_slice(&bound_addr.port().to_be_bytes());

    if client.write_all(&reply).await.is_err() {
        let completed_at_ms = crate::wan_registry::current_time_ms();
        let mut s = state.lock().await;
        s.record_flow_span(FlowExecutionSpan {
            flow_id,
            path_id: selected_path.path_id.clone(),
            interface_name: selected_path.interface_name.clone(),
            interface_index: selected_path.interface_index,
            local_ip: selected_path.local_ip.to_string(),
            ip_unicast_if_verified,
            protocol: "SOCKS5".to_string(),
            dispatched_at_ms,
            connected_at_ms,
            completed_at_ms,
            connect_ms,
            transfer_ms: transfer_instant.elapsed().as_secs_f64() * 1000.0,
            rx_bytes: 0,
            tx_bytes: 0,
            success: false,
            ..Default::default()
        });
        return;
    }

    // 5. Update Flow Telemetry & Stream Bidirectionally (flow remains pinned to selected_path)
    {
        let mut s = state.lock().await;
        s.active_flows += 1;
        s.total_flows += 1;
        s.socks5_flows += 1;
        *s.per_path_active.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        *s.per_path_total.entry(selected_path.path_id.clone()).or_insert(0) += 1;
    }

    let (tx_bytes, rx_bytes) = relay_bidirectional_data_with_metrics(
        client,
        bound_socket,
        Some((Arc::clone(&state), selected_path.path_id.clone())),
    )
    .await;
    let completed_at_ms = crate::wan_registry::current_time_ms();
    let transfer_ms = transfer_instant.elapsed().as_secs_f64() * 1000.0;

    // 6. Finalize Flow Telemetry
    {
        let mut s = state.lock().await;
        s.active_flows = s.active_flows.saturating_sub(1);
        s.total_tx_bytes = s.total_tx_bytes.saturating_add(tx_bytes);
        s.total_rx_bytes = s.total_rx_bytes.saturating_add(rx_bytes);

        if let Some(active) = s.per_path_active.get_mut(&selected_path.path_id) {
            *active = active.saturating_sub(1);
        }
        *s.per_path_tx.entry(selected_path.path_id.clone()).or_insert(0) += tx_bytes;
        *s.per_path_rx.entry(selected_path.path_id.clone()).or_insert(0) += rx_bytes;
        s.record_flow_span(FlowExecutionSpan {
            flow_id,
            path_id: selected_path.path_id.clone(),
            interface_name: selected_path.interface_name.clone(),
            interface_index: selected_path.interface_index,
            local_ip: selected_path.local_ip.to_string(),
            ip_unicast_if_verified,
            protocol: "SOCKS5".to_string(),
            dispatched_at_ms,
            connected_at_ms,
            completed_at_ms,
            connect_ms,
            transfer_ms,
            rx_bytes,
            tx_bytes,
            success: rx_bytes > 0 || tx_bytes > 0,
            ..Default::default()
        });
    }
}

async fn parse_socks5_address(client: &mut TcpStream, atyp: u8) -> Result<String, String> {
    match atyp {
        0x01 => {
            // IPv4: 4 bytes + 2 bytes port
            let mut buf = [0u8; 6];
            client.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
            let ip = Ipv4Addr::new(buf[0], buf[1], buf[2], buf[3]);
            let port = u16::from_be_bytes([buf[4], buf[5]]);
            Ok(format!("{ip}:{port}"))
        }
        0x03 => {
            // Domain: 1 byte len + domain + 2 bytes port
            let mut len_buf = [0u8; 1];
            client.read_exact(&mut len_buf).await.map_err(|e| e.to_string())?;
            let domain_len = len_buf[0] as usize;
            let mut domain_buf = vec![0u8; domain_len];
            client.read_exact(&mut domain_buf).await.map_err(|e| e.to_string())?;
            let mut port_buf = [0u8; 2];
            client.read_exact(&mut port_buf).await.map_err(|e| e.to_string())?;
            let port = u16::from_be_bytes(port_buf);
            let domain = String::from_utf8(domain_buf).map_err(|e| e.to_string())?;
            Ok(format!("{domain}:{port}"))
        }
        0x04 => {
            // IPv6: 16 bytes + 2 bytes port
            let mut buf = [0u8; 18];
            client.read_exact(&mut buf).await.map_err(|e| e.to_string())?;
            let octets: [u8; 16] = buf[0..16].try_into().unwrap();
            let ip = std::net::Ipv6Addr::from(octets);
            let port = u16::from_be_bytes([buf[16], buf[17]]);
            Ok(format!("[{ip}]:{port}"))
        }
        _ => Err("Invalid ATYP".into()),
    }
}

// ---------------------------------------------------------------------------
// HTTP CONNECT Implementation
// ---------------------------------------------------------------------------

fn decode_base64_basic(input: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0;
    for &b in input.as_bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b' ' | b'\r' | b'\n' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | val;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

async fn handle_http_connect(
    flow_id: u64,
    mut client: TcpStream,
    _client_addr: SocketAddr,
    state: Arc<Mutex<ProxyState>>,
    registry: Arc<Mutex<WanPathRegistry>>,
    config: LocalProxyConfig,
) {
    // Read request line until \r\n\r\n
    let mut buf = [0u8; 4096];
    let mut total_read = 0;
    let mut found_header_end = false;

    while total_read < buf.len() {
        let n = match client.read(&mut buf[total_read..]).await {
            Ok(0) => return,
            Ok(bytes) => bytes,
            Err(_) => return,
        };
        total_read += n;
        if buf[..total_read].windows(4).any(|w| w == b"\r\n\r\n") {
            found_header_end = true;
            break;
        }
    }

    if !found_header_end {
        let _ = client.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        let _ = client.flush().await;
        let _ = client.shutdown().await;
        return;
    }

    let request_str = String::from_utf8_lossy(&buf[..total_read]);
    let first_line = request_str.lines().next().unwrap_or("");
    let parts: Vec<&str> = first_line.split_whitespace().collect();

    if parts.len() < 2 || !parts[0].eq_ignore_ascii_case("CONNECT") {
        let _ = client.write_all(b"HTTP/1.1 405 Method Not Allowed\r\n\r\n").await;
        let _ = client.flush().await;
        let _ = client.shutdown().await;
        return;
    }

    let target_dest = parts[1].to_string();

    // Inspect headers for explicit interface-pinning directive or optional workload hint
    let mut pinned_if_index = None;
    let mut workload_hint_bytes: Option<u64> = None;
    for line in request_str.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-authorization:") {
            if let Some(auth_part) = line.split_whitespace().nth(2) {
                if let Some(decoded) = decode_base64_basic(auth_part) {
                    if let Ok(decoded_str) = String::from_utf8(decoded) {
                        if let Some(user) = decoded_str.split(':').next() {
                            if let Some(idx_str) = user.strip_prefix("if_idx_").or_else(|| user.strip_prefix("wan_")) {
                                if let Ok(idx) = idx_str.parse::<u32>() {
                                    pinned_if_index = Some(idx);
                                }
                            }
                        }
                    }
                }
            }
        } else if lower.starts_with("x-interface-index:") {
            if let Some(idx_str) = line.split(':').nth(1) {
                if let Ok(idx) = idx_str.trim().parse::<u32>() {
                    pinned_if_index = Some(idx);
                }
            }
        } else if lower.starts_with("x-workload-bytes:") {
            if let Some(bytes_str) = line.split(':').nth(1) {
                if let Ok(b) = bytes_str.trim().parse::<u64>() {
                    if b > 0 {
                        workload_hint_bytes = Some(b);
                    }
                }
            }
        }
    }

    // Dispatch outbound via selected physical WAN
    let dispatched_at_ms = crate::wan_registry::current_time_ms();
    let dispatch_instant = Instant::now();
    let (selected_path, bound_socket, ip_unicast_if_verified) = match dispatch_outbound_connection(
        flow_id,
        "HTTP CONNECT",
        &target_dest,
        &registry,
        &state,
        config.connect_timeout,
        pinned_if_index,
        workload_hint_bytes,
    ).await {
        Ok(res) => res,
        Err(e) => {
            warn!("Flow #{flow_id} [HTTP CONNECT] dispatch failed for target {}: {e}", target_dest);
            let _ = client.write_all(b"HTTP/1.1 504 Gateway Timeout\r\n\r\n").await;
            let _ = client.flush().await;
            let _ = client.shutdown().await;
            return;
        }
    };
    let connected_at_ms = crate::wan_registry::current_time_ms();
    let connect_ms = dispatch_instant.elapsed().as_secs_f64() * 1000.0;
    let transfer_instant = Instant::now();

    // Return 200 Connection Established
    if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await.is_err() {
        let completed_at_ms = crate::wan_registry::current_time_ms();
        let mut s = state.lock().await;
        if let Some(hint) = workload_hint_bytes {
            let pending = s.per_path_pending_hint_bytes.entry(selected_path.path_id.clone()).or_insert(0);
            *pending = pending.saturating_sub(hint);
        }
        s.record_flow_span(FlowExecutionSpan {
            flow_id,
            path_id: selected_path.path_id.clone(),
            interface_name: selected_path.interface_name.clone(),
            interface_index: selected_path.interface_index,
            local_ip: selected_path.local_ip.to_string(),
            ip_unicast_if_verified,
            protocol: "HTTP CONNECT".to_string(),
            dispatched_at_ms,
            connected_at_ms,
            completed_at_ms,
            connect_ms,
            transfer_ms: transfer_instant.elapsed().as_secs_f64() * 1000.0,
            rx_bytes: 0,
            tx_bytes: 0,
            success: false,
            ..Default::default()
        });
        return;
    }

    // Telemetry & Streaming (flow remains pinned to selected_path for its entire lifetime)
    {
        let mut s = state.lock().await;
        s.active_flows += 1;
        s.total_flows += 1;
        s.http_connect_flows += 1;
        *s.per_path_active.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        *s.per_path_total.entry(selected_path.path_id.clone()).or_insert(0) += 1;
    }

    let (tx_bytes, rx_bytes) = relay_bidirectional_data_with_metrics(
        client,
        bound_socket,
        Some((Arc::clone(&state), selected_path.path_id.clone())),
    )
    .await;
    let completed_at_ms = crate::wan_registry::current_time_ms();
    let transfer_ms = transfer_instant.elapsed().as_secs_f64() * 1000.0;

    {
        let mut s = state.lock().await;
        s.active_flows = s.active_flows.saturating_sub(1);
        s.total_tx_bytes = s.total_tx_bytes.saturating_add(tx_bytes);
        s.total_rx_bytes = s.total_rx_bytes.saturating_add(rx_bytes);

        if let Some(active) = s.per_path_active.get_mut(&selected_path.path_id) {
            *active = active.saturating_sub(1);
        }
        if let Some(hint) = workload_hint_bytes {
            let pending = s.per_path_pending_hint_bytes.entry(selected_path.path_id.clone()).or_insert(0);
            *pending = pending.saturating_sub(hint);
        }
        *s.per_path_tx.entry(selected_path.path_id.clone()).or_insert(0) += tx_bytes;
        *s.per_path_rx.entry(selected_path.path_id.clone()).or_insert(0) += rx_bytes;
        s.record_flow_span(FlowExecutionSpan {
            flow_id,
            path_id: selected_path.path_id.clone(),
            interface_name: selected_path.interface_name.clone(),
            interface_index: selected_path.interface_index,
            local_ip: selected_path.local_ip.to_string(),
            ip_unicast_if_verified,
            protocol: "HTTP CONNECT".to_string(),
            dispatched_at_ms,
            connected_at_ms,
            completed_at_ms,
            connect_ms,
            transfer_ms,
            rx_bytes,
            tx_bytes,
            success: rx_bytes > 0 || tx_bytes > 0,
            ..Default::default()
        });
    }
}

// ---------------------------------------------------------------------------
// WAN Selection & Outbound Socket Factory
// ---------------------------------------------------------------------------

struct SocketConnectDetails {
    stream: TcpStream,
    bind_result: String,
    setsockopt_result: Option<String>,
    getsockopt_readback: Option<u32>,
    connect_latency_ms: f64,
}

async fn dispatch_outbound_connection(
    flow_id: u64,
    protocol: &str,
    target_dest: &str,
    registry: &Arc<Mutex<WanPathRegistry>>,
    state: &Arc<Mutex<ProxyState>>,
    timeout: Duration,
    pinned_if_index: Option<u32>,
    workload_hint_bytes: Option<u64>,
) -> Result<(WanPathRecord, TcpStream, bool), String> {
    let total_start = Instant::now();

    let target_host = extract_target_host(target_dest);

    // 1. Select the best healthy physical WAN (either explicitly pinned or adaptive/round-robin)
    let (selected_path, fallback_path) = if let Some(target_idx) = pinned_if_index {
        let reg = registry.lock().await;
        let mut s = state.lock().await;
        let found = reg.list_paths().into_iter().find(|p| p.interface_index == target_idx);
        match found {
            Some(p) => {
                s.note_dispatch(flow_id, &p, workload_hint_bytes);
                (p, None)
            }
            None => {
                let err_msg = format!("Requested interface index {target_idx} not found in active WAN registry");
                eprintln!("[FLOW #{flow_id}][{protocol}] {err_msg}");
                let diag = FlowDiagnosticRecord {
                    flow_id,
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    protocol: protocol.to_string(),
                    target_dest: target_dest.to_string(),
                    resolved_ip: None,
                    selected_path_id: None,
                    selected_interface_name: None,
                    selected_if_index: Some(target_idx),
                    local_ip: None,
                    socket_bind_result: "Failed: interface not registered".to_string(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                    raw_os_error: None,
                    io_error: Some(err_msg.clone()),
                    connect_latency_ms: 0.0,
                    total_attempt_duration_ms: total_start.elapsed().as_secs_f64() * 1000.0,
                    failover_attempted: false,
                    failover_outcome: None,
                    success: false,
                };
                s.record_flow_diagnostic(diag);
                return Err(err_msg);
            }
        }
    } else {
        let reg = registry.lock().await;
        let mut s = state.lock().await;

        let all_paths = reg.list_paths();
        let total_count = all_paths.len();

        let healthy_paths: Vec<WanPathRecord> = all_paths
            .into_iter()
            .filter(|p| {
                // Stop assigning new flows to unhealthy or consecutively failing paths
                let fails = s.path_consecutive_failures.get(&p.path_id).copied().unwrap_or(0);
                p.is_eligible && p.available && p.state != PathHealth::Unhealthy && fails < 3
            })
            .collect();

        if healthy_paths.is_empty() {
            // Fall back only to non-unhealthy available eligible paths if all remaining had transient fails >= 3
            let any_up: Vec<WanPathRecord> = reg
                .list_paths()
                .into_iter()
                .filter(|p| p.is_eligible && p.available && p.state != PathHealth::Unhealthy)
                .collect();
            if any_up.is_empty() {
                let err_msg = format!(
                    "No active physical network interfaces available for routing (total registered: {total_count}, healthy: 0)"
                );
                eprintln!("[FLOW #{flow_id}][{protocol}] dispatch failed: scheduler starvation ({err_msg})");
                warn!("Flow #{flow_id} [{protocol}] dispatch failed: scheduler starvation ({err_msg})");

                let diag = FlowDiagnosticRecord {
                    flow_id,
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    protocol: protocol.to_string(),
                    target_dest: target_dest.to_string(),
                    resolved_ip: None,
                    selected_path_id: None,
                    selected_interface_name: None,
                    selected_if_index: None,
                    local_ip: None,
                    socket_bind_result: "Skipped: scheduler starvation".to_string(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                    raw_os_error: None,
                    io_error: Some(err_msg.clone()),
                    connect_latency_ms: 0.0,
                    total_attempt_duration_ms: total_start.elapsed().as_secs_f64() * 1000.0,
                    failover_attempted: false,
                    failover_outcome: None,
                    success: false,
                };
                s.record_flow_diagnostic(diag);
                return Err(err_msg);
            }
            let (sel, fb) = s.select_path_for_target(&any_up, workload_hint_bytes, target_host);
            s.note_dispatch(flow_id, &sel, workload_hint_bytes);
            (sel, fb)
        } else {
            let (sel, fb) = s.select_path_for_target(&healthy_paths, workload_hint_bytes, target_host);
            s.note_dispatch(flow_id, &sel, workload_hint_bytes);
            (sel, fb)
        }
    };

    let target_addr = match resolve_target_socket_addr(target_dest, selected_path.local_ip.is_ipv4()).await {
        Ok(addr) => addr,
        Err(e) => {
            let mut s = state.lock().await;
            if let Some(inflight) = s.per_path_inflight_connects.get_mut(&selected_path.path_id) {
                *inflight = inflight.saturating_sub(1);
            }
            if let Some(hint) = workload_hint_bytes {
                let pending = s.per_path_pending_hint_bytes.entry(selected_path.path_id.clone()).or_insert(0);
                *pending = pending.saturating_sub(hint);
            }
            let diag = FlowDiagnosticRecord {
                flow_id,
                timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                protocol: protocol.to_string(),
                target_dest: target_dest.to_string(),
                resolved_ip: None,
                selected_path_id: Some(selected_path.path_id.clone()),
                selected_interface_name: Some(selected_path.interface_name.clone()),
                selected_if_index: Some(selected_path.interface_index),
                local_ip: Some(selected_path.local_ip),
                socket_bind_result: "Skipped: DNS resolution failed".to_string(),
                setsockopt_result: None,
                getsockopt_readback: None,
                raw_os_error: None,
                io_error: Some(e.clone()),
                connect_latency_ms: 0.0,
                total_attempt_duration_ms: total_start.elapsed().as_secs_f64() * 1000.0,
                failover_attempted: false,
                failover_outcome: None,
                success: false,
            };
            s.record_flow_diagnostic(diag);
            return Err(e);
        }
    };

    // 2. Attempt connection over selected physical path (bound primary connect when healthy fallback exists)
    let primary_timeout = if fallback_path.is_some() {
        timeout.min(Duration::from_millis(2500))
    } else {
        timeout
    };
    match connect_pinned_tcp_socket(flow_id, protocol, &selected_path, target_addr, primary_timeout).await {
        Ok(details) => {
            let mut s = state.lock().await;
            if let Some(inflight) = s.per_path_inflight_connects.get_mut(&selected_path.path_id) {
                *inflight = inflight.saturating_sub(1);
            }
            s.path_consecutive_failures.insert(selected_path.path_id.clone(), 0);
            s.record_connect_rtt(&selected_path.path_id, details.connect_latency_ms);
            s.record_host_sticky_target(target_host, &selected_path.path_id);
            let total_dur = total_start.elapsed().as_secs_f64() * 1000.0;
            let primary_if_verified = details.getsockopt_readback == Some(selected_path.interface_index)
                || !cfg!(windows)
                || selected_path.interface_index == 0
                || target_addr.ip().is_loopback();
            let diag = FlowDiagnosticRecord {
                flow_id,
                timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                protocol: protocol.to_string(),
                target_dest: target_dest.to_string(),
                resolved_ip: Some(target_addr),
                selected_path_id: Some(selected_path.path_id.clone()),
                selected_interface_name: Some(selected_path.interface_name.clone()),
                selected_if_index: Some(selected_path.interface_index),
                local_ip: Some(selected_path.local_ip),
                socket_bind_result: details.bind_result,
                setsockopt_result: details.setsockopt_result,
                getsockopt_readback: details.getsockopt_readback,
                raw_os_error: None,
                io_error: None,
                connect_latency_ms: details.connect_latency_ms,
                total_attempt_duration_ms: total_dur,
                failover_attempted: false,
                failover_outcome: None,
                success: true,
            };
            s.record_flow_diagnostic(diag);
            Ok((selected_path, details.stream, primary_if_verified))
        }
        Err((primary_err, primary_raw_os, primary_latency)) => {
            warn!("Flow #{flow_id} [{protocol}] primary connect failed on path {} ({}): {primary_err}. Evaluating failover...", selected_path.path_id, selected_path.interface_name);

            // Release primary inflight/hint reservation and record failure on primary path
            let mut s = state.lock().await;
            if let Some(inflight) = s.per_path_inflight_connects.get_mut(&selected_path.path_id) {
                *inflight = inflight.saturating_sub(1);
            }
            if let Some(hint) = workload_hint_bytes {
                let pending = s.per_path_pending_hint_bytes.entry(selected_path.path_id.clone()).or_insert(0);
                *pending = pending.saturating_sub(hint);
            }
            let count = s.path_consecutive_failures.entry(selected_path.path_id.clone()).or_insert(0);
            *count = count.saturating_add(1);

            if let Some(fb) = fallback_path {
                info!("Flow #{flow_id} [{protocol}] failing over from {} to {} (detection latency: {:.2}ms)", selected_path.interface_name, fb.interface_name, primary_latency);
                let record = FailoverRecord {
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    failed_path_id: selected_path.path_id.clone(),
                    failed_adapter_name: selected_path.interface_name.clone(),
                    fallback_path_id: fb.path_id.clone(),
                    fallback_adapter_name: fb.interface_name.clone(),
                    detection_latency_ms: primary_latency,
                    reason: format!("Primary WAN connect failed: {primary_err}"),
                };
                s.failover_records.push(record);
                *s.per_path_inflight_connects.entry(fb.path_id.clone()).or_insert(0) += 1;
                if let Some(hint) = workload_hint_bytes {
                    *s.per_path_pending_hint_bytes.entry(fb.path_id.clone()).or_insert(0) += hint;
                }
                drop(s);

                // Attempt connect via fallback path
                match connect_pinned_tcp_socket(flow_id, protocol, &fb, target_addr, timeout).await {
                    Ok(fb_details) => {
                        let mut s = state.lock().await;
                        if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fb.path_id) {
                            *inflight = inflight.saturating_sub(1);
                        }
                        s.path_consecutive_failures.insert(fb.path_id.clone(), 0);
                        s.record_connect_rtt(&fb.path_id, fb_details.connect_latency_ms);
                        s.record_host_sticky_target(target_host, &fb.path_id);
                        let total_dur = total_start.elapsed().as_secs_f64() * 1000.0;
                        let fb_if_verified = fb_details.getsockopt_readback == Some(fb.interface_index)
                            || !cfg!(windows)
                            || fb.interface_index == 0
                            || target_addr.ip().is_loopback();
                        let diag = FlowDiagnosticRecord {
                            flow_id,
                            timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                            protocol: protocol.to_string(),
                            target_dest: target_dest.to_string(),
                            resolved_ip: Some(target_addr),
                            selected_path_id: Some(fb.path_id.clone()),
                            selected_interface_name: Some(fb.interface_name.clone()),
                            selected_if_index: Some(fb.interface_index),
                            local_ip: Some(fb.local_ip),
                            socket_bind_result: fb_details.bind_result,
                            setsockopt_result: fb_details.setsockopt_result,
                            getsockopt_readback: fb_details.getsockopt_readback,
                            raw_os_error: None,
                            io_error: None,
                            connect_latency_ms: fb_details.connect_latency_ms,
                            total_attempt_duration_ms: total_dur,
                            failover_attempted: true,
                            failover_outcome: Some(format!("Recovered via fallback {}", fb.interface_name)),
                            success: true,
                        };
                        s.record_flow_diagnostic(diag);
                        Ok((fb, fb_details.stream, fb_if_verified))
                    }
                    Err((fb_err, fb_raw_os, fb_latency)) => {
                        let mut s = state.lock().await;
                        if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fb.path_id) {
                            *inflight = inflight.saturating_sub(1);
                        }
                        if let Some(hint) = workload_hint_bytes {
                            let pending = s.per_path_pending_hint_bytes.entry(fb.path_id.clone()).or_insert(0);
                            *pending = pending.saturating_sub(hint);
                        }
                        let fb_count = s.path_consecutive_failures.entry(fb.path_id.clone()).or_insert(0);
                        *fb_count = fb_count.saturating_add(1);
                        let total_dur = total_start.elapsed().as_secs_f64() * 1000.0;
                        let diag = FlowDiagnosticRecord {
                            flow_id,
                            timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                            protocol: protocol.to_string(),
                            target_dest: target_dest.to_string(),
                            resolved_ip: Some(target_addr),
                            selected_path_id: Some(fb.path_id.clone()),
                            selected_interface_name: Some(fb.interface_name.clone()),
                            selected_if_index: Some(fb.interface_index),
                            local_ip: Some(fb.local_ip),
                            socket_bind_result: "Fallback connect failed".to_string(),
                            setsockopt_result: None,
                            getsockopt_readback: None,
                            raw_os_error: fb_raw_os.or(primary_raw_os),
                            io_error: Some(format!("Primary: {primary_err}; Fallback: {fb_err}")),
                            connect_latency_ms: fb_latency,
                            total_attempt_duration_ms: total_dur,
                            failover_attempted: true,
                            failover_outcome: Some(format!("Failed on fallback {}: {fb_err}", fb.interface_name)),
                            success: false,
                        };
                        s.record_flow_diagnostic(diag);
                        Err(format!("Both primary ({primary_err}) and fallback ({fb_err}) failed"))
                    }
                }
            } else {
                let total_dur = total_start.elapsed().as_secs_f64() * 1000.0;
                let diag = FlowDiagnosticRecord {
                    flow_id,
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    protocol: protocol.to_string(),
                    target_dest: target_dest.to_string(),
                    resolved_ip: Some(target_addr),
                    selected_path_id: Some(selected_path.path_id.clone()),
                    selected_interface_name: Some(selected_path.interface_name.clone()),
                    selected_if_index: Some(selected_path.interface_index),
                    local_ip: Some(selected_path.local_ip),
                    socket_bind_result: "Primary connect failed, no fallback".to_string(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                    raw_os_error: primary_raw_os,
                    io_error: Some(primary_err.clone()),
                    connect_latency_ms: primary_latency,
                    total_attempt_duration_ms: total_dur,
                    failover_attempted: false,
                    failover_outcome: None,
                    success: false,
                };
                s.record_flow_diagnostic(diag);
                Err(format!("Primary path {} failed and no healthy fallback WAN available: {primary_err}", selected_path.interface_name))
            }
        }
    }
}

/// Resolves a host:port string to a SocketAddr, matching address family to the selected physical WAN.
async fn resolve_target_socket_addr(dest: &str, prefer_ipv4: bool) -> Result<SocketAddr, String> {
    if let Ok(addr) = dest.parse::<SocketAddr>() {
        return Ok(addr);
    }
    let formatted = if !dest.contains(':') {
        format!("{dest}:443")
    } else {
        dest.to_string()
    };
    let addrs = tokio::net::lookup_host(&formatted)
        .await
        .map_err(|e| format!("DNS resolution failed for {dest}: {e}"))?;
    let list: Vec<SocketAddr> = addrs.collect();
    if prefer_ipv4 {
        if let Some(v4) = list.iter().find(|a| a.is_ipv4()) {
            return Ok(*v4);
        }
    } else {
        if let Some(v6) = list.iter().find(|a| a.is_ipv6()) {
            return Ok(*v6);
        }
    }
    list.into_iter().next().ok_or_else(|| format!("No IP addresses found for {dest}"))
}

/// Creates a TCP socket strictly pinned to the specified physical adapter.
async fn connect_pinned_tcp_socket(
    flow_id: u64,
    protocol: &str,
    path: &WanPathRecord,
    target: SocketAddr,
    timeout: Duration,
) -> Result<SocketConnectDetails, (String, Option<i32>, f64)> {
    let t0 = Instant::now();
    let socket = match if target.is_ipv4() {
        TcpSocket::new_v4()
    } else {
        TcpSocket::new_v6()
    } {
        Ok(s) => s,
        Err(e) => {
            let lat = t0.elapsed().as_secs_f64() * 1000.0;
            let raw_err = e.raw_os_error();
            eprintln!("[FLOW #{flow_id}][{protocol}] Failed to create TCP socket: {e} (raw_os_error={raw_err:?})");
            return Err((format!("Failed to create TCP socket: {e}"), raw_err, lat));
        }
    };

    // 1. Bind to physical adapter's local IP
    let local_bind = SocketAddr::new(path.local_ip, 0);
    let bind_result = match socket.bind(local_bind) {
        Ok(()) => format!("Success: bound to {local_bind}"),
        Err(e) => {
            let lat = t0.elapsed().as_secs_f64() * 1000.0;
            let raw_err = e.raw_os_error();
            eprintln!("[FLOW #{flow_id}][{protocol}] socket.bind({local_bind}) failed: {e} (raw_os_error={raw_err:?})");
            return Err((format!("socket.bind({local_bind}) failed: {e}"), raw_err, lat));
        }
    };

    // 2. Set IP_UNICAST_IF on Windows to force egress via adapter without routing changes
    let mut setsockopt_result = None;
    let mut getsockopt_readback = None;

    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{
            getsockopt, setsockopt, WSAGetLastError, IPPROTO_IP, IP_UNICAST_IF,
        };

        if path.local_ip.is_ipv4() && path.interface_index > 0 {
            let raw_fd = socket.as_raw_socket() as usize;
            let if_idx_net = path.interface_index.to_be();
            let res = unsafe {
                setsockopt(
                    raw_fd,
                    IPPROTO_IP as i32,
                    IP_UNICAST_IF as i32,
                    &if_idx_net as *const _ as *const _,
                    std::mem::size_of_val(&if_idx_net) as i32,
                )
            };
            if res != 0 {
                let err = unsafe { WSAGetLastError() };
                let lat = t0.elapsed().as_secs_f64() * 1000.0;
                let err_msg = format!("setsockopt(IP_UNICAST_IF) hard failure (WSA error {err}) on interface {} ({})", path.interface_index, path.interface_name);
                eprintln!("[FLOW #{flow_id}][{protocol}] {err_msg}");
                warn!("{err_msg}");
                drop(socket);
                return Err((err_msg, Some(err), lat));
            } else {
                setsockopt_result = Some("Success (0)".to_string());
                let mut readback_raw: u32 = 0;
                let mut optlen = 4i32;
                let get_res = unsafe {
                    getsockopt(
                        raw_fd,
                        IPPROTO_IP as i32,
                        IP_UNICAST_IF as i32,
                        &mut readback_raw as *mut _ as *mut _,
                        &mut optlen,
                    )
                };
                let confirmed = if readback_raw == path.interface_index {
                    readback_raw
                } else {
                    u32::from_be(readback_raw)
                };
                getsockopt_readback = Some(confirmed);
                if get_res != 0 || confirmed != path.interface_index {
                    let err = unsafe { WSAGetLastError() };
                    let lat = t0.elapsed().as_secs_f64() * 1000.0;
                    let err_msg = format!("getsockopt(IP_UNICAST_IF) readback verification mismatch: expected {}, got {}, WSA error {err}", path.interface_index, confirmed);
                    eprintln!("[FLOW #{flow_id}][{protocol}] {err_msg}");
                    warn!("{err_msg}");
                    drop(socket);
                    return Err((err_msg, Some(err), lat));
                }
            }
        }
    }

    // 3. Connect to destination with timeout
    let connect_t0 = Instant::now();
    let connect_future = socket.connect(target);
    match tokio::time::timeout(timeout, connect_future).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            let conn_latency = connect_t0.elapsed().as_secs_f64() * 1000.0;
            eprintln!(
                "[FLOW #{flow_id}][{protocol}] Connected successfully to {target} via {} (idx {}, local_ip {}) in {conn_latency:.2}ms",
                path.interface_name, path.interface_index, path.local_ip
            );
            info!(
                "Flow #{flow_id} [{protocol}] connected successfully to {target} via {} (idx {}, local_ip {}) in {conn_latency:.2}ms",
                path.interface_name, path.interface_index, path.local_ip
            );
            Ok(SocketConnectDetails {
                stream,
                bind_result,
                setsockopt_result,
                getsockopt_readback,
                connect_latency_ms: conn_latency,
            })
        }
        Ok(Err(e)) => {
            let conn_latency = connect_t0.elapsed().as_secs_f64() * 1000.0;
            let raw_err = e.raw_os_error();
            eprintln!(
                "[FLOW #{flow_id}][{protocol}] TCP connect error to {target} via {} (idx {}, local_ip {}) after {conn_latency:.2}ms: {e} (raw_os_error={raw_err:?})",
                path.interface_name, path.interface_index, path.local_ip
            );
            warn!(
                "Flow #{flow_id} [{protocol}] TCP connect error to {target} via {} (idx {}, local_ip {}): {e} (raw_os_error={raw_err:?})",
                path.interface_name, path.interface_index, path.local_ip
            );
            Err((format!("TCP connect error to {target}: {e}"), raw_err, conn_latency))
        }
        Err(_) => {
            let conn_latency = connect_t0.elapsed().as_secs_f64() * 1000.0;
            let raw_err = Some(10060); // WSAETIMEDOUT on Windows
            eprintln!(
                "[FLOW #{flow_id}][{protocol}] TCP connect timed out after {conn_latency:.2}ms to {target} via {} (idx {}, local_ip {})",
                path.interface_name, path.interface_index, path.local_ip
            );
            warn!(
                "Flow #{flow_id} [{protocol}] TCP connect timed out after {}ms to {target}",
                timeout.as_millis()
            );
            Err((format!("TCP connect timed out after {}ms to {target}", timeout.as_millis()), raw_err, conn_latency))
        }
    }
}

/// Transparently relays bidirectional stream data between client and remote target,
/// updating recent per-path throughput EWMA periodically and on completion.
async fn relay_bidirectional_data_with_metrics(
    client: TcpStream,
    remote: TcpStream,
    metrics_ctx: Option<(Arc<Mutex<ProxyState>>, String)>,
) -> (u64, u64) {
    use std::sync::atomic::AtomicU64;

    let (mut client_read, mut client_write) = client.into_split();
    let (mut remote_read, mut remote_write) = remote.into_split();
    let shared_window_bytes = if let Some((ref state_ref, ref path_id)) = metrics_ctx {
        state_ref.lock().await.begin_path_relay(path_id)
    } else {
        Arc::new(AtomicU64::new(0))
    };
    let wb_tx = Arc::clone(&shared_window_bytes);
    let wb_rx = Arc::clone(&shared_window_bytes);

    let mut client_to_remote = tokio::spawn(async move {
        let mut total_tx = 0u64;
        let mut buf = vec![0u8; 32768];
        loop {
            match client_read.read(&mut buf).await {
                Ok(0) => {
                    let _ = remote_write.shutdown().await;
                    break;
                }
                Ok(n) => {
                    if remote_write.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let u = n as u64;
                    total_tx = total_tx.saturating_add(u);
                    wb_tx.fetch_add(u, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        total_tx
    });

    let mut remote_to_client = tokio::spawn(async move {
        let mut total_rx = 0u64;
        let mut buf = vec![0u8; 32768];
        loop {
            match remote_read.read(&mut buf).await {
                Ok(0) => {
                    let _ = client_write.shutdown().await;
                    break;
                }
                Ok(n) => {
                    if client_write.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                    let u = n as u64;
                    total_rx = total_rx.saturating_add(u);
                    wb_rx.fetch_add(u, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        total_rx
    });

    let mut ticker = tokio::time::interval(Duration::from_millis(250));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut tx_done = false;
    let mut rx_done = false;
    let mut final_tx = 0u64;
    let mut final_rx = 0u64;

    while !(tx_done && rx_done) {
        tokio::select! {
            res = &mut client_to_remote, if !tx_done => {
                tx_done = true;
                final_tx = res.unwrap_or(0);
            }
            res = &mut remote_to_client, if !rx_done => {
                rx_done = true;
                final_rx = res.unwrap_or(0);
            }
            _ = ticker.tick(), if metrics_ctx.is_some() => {
                if let Some((ref state_ref, ref path_id)) = metrics_ctx {
                    state_ref.lock().await.flush_path_window(path_id, Duration::from_millis(220));
                }
            }
        }
    }

    if let Some((state_ref, path_id)) = metrics_ctx {
        state_ref.lock().await.end_path_relay(&path_id);
    }

    (final_tx, final_rx)
}

/// Active WAN Health Probing & Maintenance:
/// Periodically evaluates physical adapter health via strict physical interface-pinned sockets.
/// - Two consecutive failed probe cycles withdraw the path (available = false, state = Unhealthy).
/// - Two consecutive successful probe cycles are strictly required before re-introducing the path (available = true, state = Healthy).
/// - Never passively marks an adapter healthy just because its link is UP or DHCP assigned a gateway.
async fn run_health_maintenance(
    registry: &Arc<Mutex<WanPathRegistry>>,
    state: &Arc<Mutex<ProxyState>>,
) {
    let ifaces = match interface_discovery::discover_interfaces() {
        Ok(list) => list,
        Err(_) => return,
    };

    let (paths_to_probe, removed_or_changed_ids) = {
        let mut reg = registry.lock().await;
        let prev_ips: HashMap<String, IpAddr> = reg
            .list_paths()
            .into_iter()
            .map(|p| (p.path_id.clone(), p.local_ip))
            .collect();
        reg.prune_stale_interfaces(&ifaces);
        for iface in &ifaces {
            reg.register_interface(iface);
        }
        let current = reg.list_paths();
        let current_ids: HashMap<String, IpAddr> = current
            .iter()
            .map(|p| (p.path_id.clone(), p.local_ip))
            .collect();
        let stale_ids: Vec<String> = prev_ips
            .into_iter()
            .filter_map(|(id, old_ip)| match current_ids.get(&id) {
                None => Some(id),
                Some(&new_ip) if new_ip != old_ip => Some(id),
                _ => None,
            })
            .collect();
        (current, stale_ids)
    };

    if !removed_or_changed_ids.is_empty() {
        let mut s = state.lock().await;
        for id in removed_or_changed_ids {
            s.reset_path_throughput(&id);
        }
    }

    for path in paths_to_probe {
        // Skip non-eligible or paths marked Never
        if !path.is_eligible || path.policy == crate::wan_registry::WanPolicy::Never {
            continue;
        }

        // For loopback or offline test mock paths (interface_index == 0 or loopback)
        if path.interface_index == 0 || path.local_ip.is_loopback() {
            let mut s = state.lock().await;
            s.path_consecutive_failures.insert(path.path_id.clone(), 0);
            s.path_consecutive_successes.insert(path.path_id.clone(), 2);
            let mut reg = registry.lock().await;
            if let Some(p) = reg.find_by_interface_index_mut(path.interface_index) {
                p.available = true;
                p.state = crate::path_manager::PathHealth::Healthy;
            }
            continue;
        }

        // Active probe over strictly pinned socket to public resolvers
        let probe_targets = [
            "1.1.1.1:53".parse::<SocketAddr>().unwrap(),
            "8.8.8.8:53".parse::<SocketAddr>().unwrap(),
        ];

        let mut probe_ok = false;
        let mut probe_rtt_ms = 0.0;
        let mut last_err = String::new();
        let timeout = Duration::from_millis(1500);

        for target in probe_targets {
            match connect_pinned_tcp_socket(0, "HEALTH_PROBE", &path, target, timeout).await {
                Ok(details) => {
                    probe_ok = true;
                    probe_rtt_ms = details.connect_latency_ms;
                    drop(details.stream);
                    break;
                }
                Err((err_msg, _, _)) => {
                    last_err = err_msg;
                }
            }
        }

        if probe_ok {
            let mut s = state.lock().await;
            s.path_consecutive_failures.insert(path.path_id.clone(), 0);
            let succ = {
                let entry = s.path_consecutive_successes.entry(path.path_id.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            drop(s);

            let recovered_from_unhealthy = {
                let mut reg = registry.lock().await;
                if let Some(p) = reg.find_by_interface_index_mut(path.interface_index) {
                    // If the path was not marked Unhealthy, a successful probe confirms it as Healthy & available.
                    // If it was marked Unhealthy (withdrawn), 2 consecutive successful cycles are required to recover.
                    let was_unhealthy = p.state == crate::path_manager::PathHealth::Unhealthy;
                    let recovered = was_unhealthy && succ >= 2;
                    if !was_unhealthy || succ >= 2 {
                        if was_unhealthy {
                            info!("Path {} ({}) confirmed healthy via active probe (2 consecutive cycles) — RECOVERED", p.path_id, p.interface_name);
                        }
                        p.available = true;
                        p.state = crate::path_manager::PathHealth::Healthy;
                    } else {
                        p.state = crate::path_manager::PathHealth::Connecting; // recovering
                    }
                    p.rtt_ms = probe_rtt_ms;
                    p.last_health_check_ms = crate::wan_registry::current_time_ms();
                    p.consecutive_failures = 0;
                    p.last_error = None;
                    recovered
                } else {
                    false
                }
            };
            if recovered_from_unhealthy {
                state.lock().await.reset_path_throughput(&path.path_id);
            }
        } else {
            let mut s = state.lock().await;
            s.path_consecutive_successes.insert(path.path_id.clone(), 0);
            let fails = {
                let entry = s.path_consecutive_failures.entry(path.path_id.clone()).or_insert(0);
                *entry = entry.saturating_add(1);
                *entry
            };
            s.path_last_error.insert(path.path_id.clone(), last_err.clone());
            drop(s);

            let mut reg = registry.lock().await;
            if let Some(p) = reg.find_by_interface_index_mut(path.interface_index) {
                if fails >= 2 {
                    if p.available {
                        warn!("Path {} ({}) failed 2 consecutive active probe cycles ({last_err}) — WITHDRAWN", p.path_id, p.interface_name);
                    }
                    p.available = false;
                    p.state = crate::path_manager::PathHealth::Unhealthy;
                } else {
                    p.state = crate::path_manager::PathHealth::Degraded;
                }
                p.last_health_check_ms = crate::wan_registry::current_time_ms();
                p.consecutive_failures = fails;
                p.last_error = Some(last_err.clone());
            }
        }
    }
}

/// Executes an explicit, strictly interface-pinned TCP connectivity probe against `target`.
///
/// Reuses `connect_pinned_tcp_socket` (`bind(local_ip)` + `setsockopt(IP_UNICAST_IF)` +
/// `getsockopt` verification). Any failure to pin the socket fails closed and cannot
/// silently pass via the OS default route.
pub async fn probe_wan_path_connectivity(
    path: &WanPathRecord,
    target: SocketAddr,
    timeout: Duration,
) -> WanConnectivityProbeResult {
    let tested_at_ms = crate::wan_registry::current_time_ms();
    if !path.is_eligible {
        return WanConnectivityProbeResult {
            path_id: path.path_id.clone(),
            interface_id: path.interface_id.clone(),
            interface_name: path.interface_name.clone(),
            interface_index: path.interface_index,
            local_ip: path.local_ip.to_string(),
            target: target.to_string(),
            status: "unavailable".to_string(),
            rtt_ms: None,
            ip_unicast_if_verified: false,
            reason: Some("Adapter link is down or lacks a routable address.".to_string()),
            tested_at_ms,
        };
    }

    #[cfg(windows)]
    if !target.ip().is_loopback()
        && !path.local_ip.is_loopback()
        && (!path.local_ip.is_ipv4() || path.interface_index == 0)
    {
        return WanConnectivityProbeResult {
            path_id: path.path_id.clone(),
            interface_id: path.interface_id.clone(),
            interface_name: path.interface_name.clone(),
            interface_index: path.interface_index,
            local_ip: path.local_ip.to_string(),
            target: target.to_string(),
            status: "unavailable".to_string(),
            rtt_ms: None,
            ip_unicast_if_verified: false,
            reason: Some(
                "Strict IP_UNICAST_IF pinning requires an IPv4 address and valid interface index."
                    .to_string(),
            ),
            tested_at_ms,
        };
    }

    match connect_pinned_tcp_socket(0, "WAN_PATH_TEST", path, target, timeout).await {
        Ok(details) => {
            #[cfg(windows)]
            let verified = if path.local_ip.is_ipv4()
                && path.interface_index > 0
                && !target.ip().is_loopback()
            {
                details.getsockopt_readback == Some(path.interface_index)
            } else {
                true
            };
            #[cfg(not(windows))]
            let verified = true;

            let rtt = details.connect_latency_ms;
            drop(details.stream);

            if !verified {
                return WanConnectivityProbeResult {
                    path_id: path.path_id.clone(),
                    interface_id: path.interface_id.clone(),
                    interface_name: path.interface_name.clone(),
                    interface_index: path.interface_index,
                    local_ip: path.local_ip.to_string(),
                    target: target.to_string(),
                    status: "failed".to_string(),
                    rtt_ms: None,
                    ip_unicast_if_verified: false,
                    reason: Some(
                        "IP_UNICAST_IF readback verification failed; refusing unpinned result."
                            .to_string(),
                    ),
                    tested_at_ms,
                };
            }

            WanConnectivityProbeResult {
                path_id: path.path_id.clone(),
                interface_id: path.interface_id.clone(),
                interface_name: path.interface_name.clone(),
                interface_index: path.interface_index,
                local_ip: path.local_ip.to_string(),
                target: target.to_string(),
                status: "passed".to_string(),
                rtt_ms: Some(rtt),
                ip_unicast_if_verified: verified,
                reason: None,
                tested_at_ms,
            }
        }
            Err((err_msg, _, _)) => WanConnectivityProbeResult {
            path_id: path.path_id.clone(),
            interface_id: path.interface_id.clone(),
            interface_name: path.interface_name.clone(),
            interface_index: path.interface_index,
            local_ip: path.local_ip.to_string(),
            target: target.to_string(),
            status: "failed".to_string(),
            rtt_ms: None,
            ip_unicast_if_verified: false,
            reason: Some(err_msg),
            tested_at_ms,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use network_core::InterfaceKind;
    use std::net::Ipv4Addr;

    fn test_path(id: &str, name: &str, rtt_ms: f64, health: PathHealth, available: bool) -> WanPathRecord {
        WanPathRecord {
            path_id: id.to_string(),
            interface_id: format!("guid-{id}"),
            interface_name: name.to_string(),
            mac_address: None,
            kind: if id.contains("wifi") {
                InterfaceKind::Wifi
            } else {
                InterfaceKind::Ethernet
            },
            local_ip: IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)),
            gateway_ip: None,
            mtu: 1500,
            state: health,
            available,
            rtt_ms,
            loss_pct: 0.0,
            jitter_ms: 1.0,
            // Deliberately set misleading PHY speed (USB > Wi-Fi) to verify scheduler uses measured throughput, not PHY rate
            estimated_bandwidth_bps: if id.contains("wifi") { 400_000_000.0 } else { 1_000_000_000.0 },
            last_health_check_ms: 1000,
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
            policy: crate::wan_registry::WanPolicy::Primary,
            is_metered: false,
            data_limit_bytes: None,
            data_used_bytes: 0,
            data_limit_reached: false,
        }
    }

    #[test]
    fn adaptive_unknown_size_derives_proportional_split_from_measurements() {
        let mut s = ProxyState::new();
        let wifi = test_path("wan-wifi", "Wi-Fi", 25.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 45.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        // Measure 29.7 Mbps on Wi-Fi and 6.4 Mbps on USB
        s.record_throughput_sample("wan-wifi", 3_712_500, Duration::from_secs(1));
        s.record_throughput_sample("wan-usb", 800_000, Duration::from_secs(1));

        let mut wifi_picks = 0;
        let mut usb_picks = 0;
        for _ in 0..10 {
            let (sel, _) = s.select_path_from_candidates(&paths, None);
            *s.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            if sel.path_id == "wan-wifi" {
                wifi_picks += 1;
            } else {
                usb_picks += 1;
            }
        }
        // ~29.7 vs ~6.4 Mbps -> ~82/18 ratio => Wi-Fi carries ~8 of 10 concurrent flows, USB ~2
        assert!(wifi_picks >= 7 && wifi_picks <= 9, "expected ~8 Wi-Fi picks, got {wifi_picks}");
        assert!(usb_picks >= 1 && usb_picks <= 3, "expected ~2 USB picks, got {usb_picks}");
    }

    #[test]
    fn adaptive_known_size_minimizes_estimated_completion_time() {
        let mut s = ProxyState::new();
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        s.record_throughput_sample("wan-wifi", 3_750_000, Duration::from_secs(1)); // 30 Mbps
        s.record_throughput_sample("wan-usb", 1_250_000, Duration::from_secs(1)); // 10 Mbps

        // Dispatch 4 equal 2MB hinted requests concurrently: 3 should go to Wi-Fi (~1.6s), 1 to USB (~1.6s)
        let mut assignments = Vec::new();
        for _ in 0..4 {
            let (sel, _) = s.select_path_from_candidates(&paths, Some(2_000_000));
            *s.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            *s.per_path_pending_hint_bytes.entry(sel.path_id.clone()).or_insert(0) += 2_000_000;
            assignments.push(sel.path_id);
        }
        let wifi_count = assignments.iter().filter(|id| *id == "wan-wifi").count();
        let usb_count = assignments.iter().filter(|id| *id == "wan-usb").count();
        assert_eq!(wifi_count, 3);
        assert_eq!(usb_count, 1);
    }

    #[test]
    fn cold_start_probes_unmeasured_paths_once_without_starving_measured_fast_path() {
        let mut s = ProxyState::new();
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        // First two flows explore each idle unmeasured path once
        let (p1, _) = s.select_path_from_candidates(&paths, None);
        *s.per_path_active.entry(p1.path_id.clone()).or_insert(0) += 1;
        let (p2, _) = s.select_path_from_candidates(&paths, None);
        *s.per_path_active.entry(p2.path_id.clone()).or_insert(0) += 1;
        assert_ne!(p1.path_id, p2.path_id, "cold-start must probe both idle paths once");

        // Suppose Wi-Fi finishes its probe quickly at 30 Mbps, USB still unmeasured and active
        s.per_path_active.insert("wan-wifi".into(), 0);
        s.record_throughput_sample("wan-wifi", 3_750_000, Duration::from_secs(1));
        let (p3, _) = s.select_path_from_candidates(&paths, None);
        assert_eq!(p3.path_id, "wan-wifi", "measured fast idle path must beat active unmeasured path");
    }

    #[test]
    fn unhealthy_path_receives_no_new_flows() {
        let mut s = ProxyState::new();
        let fast_bad = test_path("wan-wifi", "Wi-Fi", 10.0, PathHealth::Unhealthy, false);
        let slow_good = test_path("wan-usb", "Ethernet 2", 50.0, PathHealth::Healthy, true);
        s.record_throughput_sample("wan-wifi", 6_000_000, Duration::from_secs(1));
        s.record_throughput_sample("wan-usb", 800_000, Duration::from_secs(1));

        let all = vec![fast_bad, slow_good];
        let eligible: Vec<WanPathRecord> = all
            .into_iter()
            .filter(|p| p.is_eligible && p.available && p.state != PathHealth::Unhealthy)
            .collect();
        assert_eq!(eligible.len(), 1);
        let (sel, fb) = s.select_path_from_candidates(&eligible, None);
        assert_eq!(sel.path_id, "wan-usb");
        assert!(fb.is_none());
    }

    #[test]
    fn whole_path_sampling_aggregates_concurrent_flows_and_resets_on_reconnect() {
        let mut s = ProxyState::new();
        let c1 = s.begin_path_relay("wan-wifi");
        let c2 = s.begin_path_relay("wan-wifi");
        assert!(Arc::ptr_eq(&c1, &c2), "concurrent flows on same path must share byte window");

        c1.fetch_add(500_000, Ordering::Relaxed);
        c2.fetch_add(500_000, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(60));
        s.flush_path_window("wan-wifi", Duration::from_millis(20));
        let measured = s
            .path_throughput
            .get("wan-wifi")
            .and_then(|t| t.ewma_bps)
            .expect("whole-path sample should be recorded");
        // 1,000,000 bytes (~8 Mbits) over ~60-120ms -> ~60-135 Mbps, NOT 1/2 per flow
        assert!(measured > 20_000_000.0, "expected aggregate whole-path Mbps > 20M, got {measured}");

        s.end_path_relay("wan-wifi");
        s.end_path_relay("wan-wifi");

        s.reset_path_throughput("wan-wifi");
        assert!(s.path_throughput.get("wan-wifi").is_none(), "stale throughput must clear on reset");
    }

    #[test]
    fn equal_share_splits_1000_picks_within_tolerance_and_decays_idle_spike() {
        let mut s = ProxyState::new();
        s.scheduling_policy = ProxySchedulingPolicy::BalancedEqualShare;
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 35.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), eth.clone()];

        // Equal steady throughput (20 Mbps each) -> balanced DRR branch
        s.record_throughput_sample("wan-wifi", 2_500_000, Duration::from_secs(1));
        s.record_throughput_sample("wan-eth2", 2_500_000, Duration::from_secs(1));

        let mut wifi_picks = 0usize;
        let mut eth_picks = 0usize;
        for _ in 0..1000 {
            let (sel, _) = s.select_path_from_candidates(&paths, Some(DEFAULT_FAIR_QUANTUM_BYTES));
            if sel.path_id == "wan-wifi" {
                wifi_picks += 1;
            } else {
                eth_picks += 1;
            }
        }
        // Explicit tolerance: +/- 2% around 500/500 (480..=520)
        assert!(
            (480..=520).contains(&wifi_picks) && (480..=520).contains(&eth_picks),
            "expected 1000 picks within 480..=520 each, got wifi={wifi_picks}, eth={eth_picks}"
        );
        let max_debt = s.path_fair_state.values().map(|f| f.debt_bytes).max().unwrap_or(0);
        let min_debt = s.path_fair_state.values().map(|f| f.debt_bytes).min().unwrap_or(0);
        assert_eq!(min_debt, 0, "re-basing must keep min_debt == 0");
        assert!(
            max_debt <= DEFAULT_FAIR_QUANTUM_BYTES as i64,
            "debt_bytes must remain bounded, got {max_debt}"
        );

        // Idle EWMA decay recovery: if Wi-Fi spiked to 50 Mbps and went idle for 10 s,
        // its effective fair EWMA decays below Eth2 (20 Mbps), preventing permanent lock-in.
        s.record_throughput_sample("wan-wifi", 6_250_000, Duration::from_secs(1));
        if let Some(tp) = s.path_throughput.get_mut("wan-wifi") {
            tp.last_sample_at = Some(Instant::now() - Duration::from_secs(10));
        }
        let decayed = s.effective_fair_ewma_bps("wan-wifi");
        assert!(
            decayed < 5_000_000.0,
            "expected idle Wi-Fi fair EWMA to decay well below 5 Mbps after 10 s, got {decayed}"
        );
        let (recovered, _) = s.select_path_from_candidates(&paths, None);
        assert_eq!(
            recovered.path_id, "wan-wifi",
            "idle-decayed path must be re-admitted instead of locked out"
        );
    }

    #[test]
    fn adaptive_floor_guard_forces_best_single_and_readmits_on_recovery() {
        let mut s = ProxyState::new();
        s.scheduling_policy = ProxySchedulingPolicy::Adaptive;
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), eth.clone()];

        // Warm up both paths (>= FLOOR_GUARD_MIN_SAMPLES = 3) at 40 Mbps Wi-Fi + 20 Mbps Eth2
        for _ in 0..FLOOR_GUARD_MIN_SAMPLES {
            s.record_throughput_sample("wan-wifi", 5_000_000, Duration::from_secs(1));
            s.record_throughput_sample("wan-eth2", 2_500_000, Duration::from_secs(1));
        }
        let _ = s.select_path_from_candidates(&paths, None);
        assert_eq!(s.floor_guard_forced_total, 0, "guard must not fire above 95% floor");

        // Drop combined EWMA below 95% of 40 Mbps peak (e.g. Wi-Fi 28 Mbps + Eth2 4 Mbps = 32 < 38 Mbps)
        if let Some(tp) = s.path_throughput.get_mut("wan-wifi") {
            tp.ewma_bps = Some(28_000_000.0);
        }
        if let Some(tp) = s.path_throughput.get_mut("wan-eth2") {
            tp.ewma_bps = Some(4_000_000.0);
        }
        let mut wifi_forced = 0usize;
        let mut eth_explored = 0usize;
        for _ in 0..20 {
            let (sel, _) = s.select_path_from_candidates(&paths, None);
            if sel.path_id == "wan-wifi" {
                wifi_forced += 1;
            } else {
                eth_explored += 1;
            }
        }
        assert_eq!(s.floor_guard_forced_total, 18, "expected 18 forced dispatches out of 20");
        assert_eq!(s.floor_guard_explore_total, 2, "expected 2 deterministic 1-in-10 explore dispatches");
        assert_eq!(wifi_forced, 18);
        assert_eq!(eth_explored, 2);

        // Recover Eth2 to 18 Mbps (combined 28 + 18 = 46 >= 38 Mbps) -> guard resets & re-admits Eth2
        if let Some(tp) = s.path_throughput.get_mut("wan-eth2") {
            tp.ewma_bps = Some(18_000_000.0);
        }
        s.per_path_active.insert("wan-wifi".into(), 3);
        s.per_path_active.insert("wan-eth2".into(), 0);
        let before_forced = s.floor_guard_forced_total;
        let (sel, _) = s.select_path_from_candidates(&paths, None);
        assert_eq!(s.floor_guard_forced_total, before_forced, "guard must not fire after recovery");
        assert_eq!(s.floor_guard_forced_count, 0, "forced counter must reset on recovery");
        assert_eq!(sel.path_id, "wan-eth2", "recovered path must be re-admitted");
    }

    #[test]
    fn dead_path_routes_100_percent_to_live_path_across_all_policies() {
        for policy in [
            ProxySchedulingPolicy::Adaptive,
            ProxySchedulingPolicy::BalancedEqualShare,
            ProxySchedulingPolicy::RoundRobin,
        ] {
            let mut s = ProxyState::new();
            s.scheduling_policy = policy;
            let dead = test_path("wan-wifi", "Wi-Fi", 10.0, PathHealth::Unhealthy, false);
            let live = test_path("wan-eth2", "Ethernet 2", 45.0, PathHealth::Healthy, true);
            s.record_throughput_sample("wan-wifi", 5_000_000, Duration::from_secs(1));
            s.record_throughput_sample("wan-eth2", 2_000_000, Duration::from_secs(1));

            let eligible: Vec<WanPathRecord> = vec![dead, live]
                .into_iter()
                .filter(|p| p.is_eligible && p.available && p.state != PathHealth::Unhealthy)
                .collect();
            assert_eq!(eligible.len(), 1);
            for _ in 0..100 {
                let (sel, fb) = s.select_path_from_candidates(&eligible, None);
                assert_eq!(sel.path_id, "wan-eth2", "policy {policy:?} must route 100% to live path");
                assert!(fb.is_none());
            }
        }
    }

    #[tokio::test]
    async fn both_paths_dead_returns_clean_error_without_panic_or_hang() {
        let mut reg = WanPathRegistry::new();
        reg.insert_path_record(test_path("wan-wifi", "Wi-Fi", 15.0, PathHealth::Unhealthy, false));
        reg.insert_path_record(test_path("wan-eth2", "Ethernet 2", 35.0, PathHealth::Unhealthy, false));
        let registry = Arc::new(Mutex::new(reg));

        let cfg = LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(5),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let server = LocalProxyServer::new(cfg, registry);
        server.start().await.expect("start proxy");
        let addr = server.bound_addr().await;

        let mut client = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
            .await
            .expect("connect should not hang")
            .expect("connect to local proxy");
        client
            .write_all(b"CONNECT 1.1.1.1:443 HTTP/1.1\r\nHost: 1.1.1.1:443\r\n\r\n")
            .await
            .expect("write CONNECT");

        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .expect("proxy must not hang when both paths are dead")
            .expect("read proxy error response");
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("HTTP/1.1 502")
                || resp.starts_with("HTTP/1.1 503")
                || resp.starts_with("HTTP/1.1 504"),
            "expected clean 5xx error response when both paths are dead, got: {resp:?}"
        );
        server.stop();
    }

    #[test]
    fn path_fair_state_consistent_under_concurrent_picks() {
        let mut init = ProxyState::new();
        init.scheduling_policy = ProxySchedulingPolicy::BalancedEqualShare;
        init.record_throughput_sample("wan-wifi", 2_500_000, Duration::from_secs(1));
        init.record_throughput_sample("wan-eth2", 2_500_000, Duration::from_secs(1));
        let shared = Arc::new(std::sync::Mutex::new(init));

        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 35.0, PathHealth::Healthy, true);
        let paths = Arc::new(vec![wifi, eth]);

        let mut handles = Vec::new();
        for _ in 0..8 {
            let st = Arc::clone(&shared);
            let ps = Arc::clone(&paths);
            handles.push(std::thread::spawn(move || {
                let mut w = 0usize;
                let mut e = 0usize;
                for _ in 0..250 {
                    let mut guard = st.lock().unwrap();
                    let (sel, _) = guard.select_path_from_candidates(&ps, Some(DEFAULT_FAIR_QUANTUM_BYTES));
                    if sel.path_id == "wan-wifi" {
                        w += 1;
                    } else {
                        e += 1;
                    }
                }
                (w, e)
            }));
        }

        let mut total_w = 0usize;
        let mut total_e = 0usize;
        for h in handles {
            let (w, e) = h.join().expect("worker thread must not panic");
            total_w += w;
            total_e += e;
        }
        assert_eq!(total_w + total_e, 2000);
        assert!(
            (980..=1020).contains(&total_w) && (980..=1020).contains(&total_e),
            "expected balanced concurrent picks within 980..=1020, got w={total_w}, e={total_e}"
        );
        let guard = shared.lock().unwrap();
        for (id, fair) in &guard.path_fair_state {
            assert!(fair.bytes_ewma_bps.is_finite(), "EWMA for {id} must stay finite");
            assert!(
                fair.debt_bytes >= 0 && fair.debt_bytes <= DEFAULT_FAIR_QUANTUM_BYTES as i64,
                "debt_bytes for {id} out of bounds: {}",
                fair.debt_bytes
            );
        }
    }

    #[test]
    fn download_profile_matches_baseline_adaptive_behavior() {
        assert_eq!(UsageProfile::default(), UsageProfile::Download);
        assert_eq!(
            serde_json::from_str::<UsageProfile>("\"download\"").unwrap(),
            UsageProfile::Download
        );
        assert_eq!(
            serde_json::from_str::<UsageProfile>("\"Streaming\"").unwrap(),
            UsageProfile::Streaming
        );

        let mut st = ProxyState::new();
        assert_eq!(st.usage_profile, UsageProfile::Download);
        assert_eq!(st.usage_profile.floor_ratio(), 0.95);
        assert_eq!(st.usage_profile.floor_guard_min_samples(), 3);
        assert_eq!(st.usage_profile.explore_every_n(), 10);
        assert_eq!(st.usage_profile.ewma_alpha(), 0.45);

        let wifi = test_path("wan-wifi", "Wi-Fi", 15.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 30.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), eth.clone()];

        // Establish 3 samples on both paths: wifi peak ~40 Mbps, current wifi ~36 Mbps + eth ~2 Mbps => 38 < 40 * 0.95 => Floor Guard forces wifi with 1-in-10 explore.
        for _ in 0..3 {
            st.record_throughput_sample("wan-wifi", 5_000_000, Duration::from_secs(1)); // 40 Mbps peak
            st.record_throughput_sample("wan-eth2", 250_000, Duration::from_secs(1)); // 2 Mbps
        }
        // Drop wifi slightly so predicted_combined (~35.5) < best_single_peak (40) * 0.95 (38).
        st.record_throughput_sample("wan-wifi", 3_500_000, Duration::from_secs(1));

        let mut wifi_picks = 0usize;
        let mut eth_picks = 0usize;
        for _ in 0..20 {
            let (sel, _) = st.select_path_for_target(&paths, Some(DEFAULT_FAIR_QUANTUM_BYTES), Some("cdn.example.com"));
            if sel.path_id == "wan-wifi" {
                wifi_picks += 1;
            } else {
                eth_picks += 1;
            }
        }
        // Baseline Adaptive floor guard sends 1 in 10 forced picks to explore eth -> 18 wifi, 2 eth over 20 picks.
        assert_eq!((wifi_picks, eth_picks), (18, 2));
        assert_eq!(st.floor_guard_forced_total, 18);
        assert_eq!(st.floor_guard_explore_total, 2);

        // Switching to Download with target_host None vs Some(host) behaves identically (no host stickiness).
        let a = st.select_path_for_target(&paths, None, Some("video.example.com")).0.path_id;
        let b = st.select_path_from_candidates(&paths, None).0.path_id;
        assert_eq!(a, b);
    }

    #[test]
    fn streaming_profile_stricter_floor_jitter_and_dead_path_zero() {
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 20.0, PathHealth::Healthy, true);

        let mut dl = ProxyState::new();
        dl.usage_profile = UsageProfile::Download;
        let mut st = ProxyState::new();
        st.usage_profile = UsageProfile::Streaming;

        // With 2 samples where combined is 38.25 + 1.0 = 39.25 Mbps:
        // Download requires 3 samples and uses 0.95 threshold, so Floor Guard stays off.
        // Streaming requires 2 samples and uses 1.05 threshold (38.25 * 1.05 = 40.16 > 39.25), so Floor Guard activates!
        for state_ref in [&mut dl, &mut st] {
            state_ref.record_throughput_sample("wan-wifi", 5_000_000, Duration::from_secs(1)); // 40 Mbps
            state_ref.record_throughput_sample("wan-wifi", 4_375_000, Duration::from_secs(1)); // 35 Mbps
            state_ref.record_throughput_sample("wan-eth2", 125_000, Duration::from_secs(1)); // 1 Mbps
            state_ref.record_throughput_sample("wan-eth2", 125_000, Duration::from_secs(1));
        }

        let paths = vec![wifi.clone(), eth.clone()];
        let _ = dl.select_path_from_candidates(&paths, None);
        assert_eq!(dl.floor_guard_forced_total, 0, "Download needs >=3 samples for floor guard");

        for _ in 0..20 {
            let _ = st.select_path_for_target(&paths, None, Some("stream.example.com"));
        }
        assert_eq!(st.floor_guard_forced_total, 19);
        assert_eq!(st.floor_guard_explore_total, 1, "Streaming explores 1 in 20");

        // Jitter + single failure penalty lowers effective_path_bps significantly in Streaming vs Download.
        let mut jitter_st = ProxyState::new();
        jitter_st.usage_profile = UsageProfile::Streaming;
        jitter_st.record_throughput_sample("wan-wifi", 2_500_000, Duration::from_secs(1));
        jitter_st.record_throughput_sample("wan-eth2", 2_500_000, Duration::from_secs(1));
        for _ in 0..4 {
            jitter_st.record_connect_rtt("wan-wifi", 25.0);
        }
        for rtt in [20.0, 180.0, 20.0, 180.0] {
            jitter_st.record_connect_rtt("wan-eth2", rtt);
        }
        jitter_st.path_consecutive_failures.insert("wan-eth2".into(), 1);
        let bps_wifi = jitter_st.effective_path_bps(&wifi);
        let bps_eth = jitter_st.effective_path_bps(&eth);
        assert!(
            bps_wifi > bps_eth * 2.0,
            "expected Streaming jitter + failure penalty to suppress wan-eth2 ({bps_eth:.0} vs {bps_wifi:.0})"
        );

        // Dead path receives 0% under Streaming as well.
        let dead_eth = test_path("wan-eth2", "Ethernet 2", 20.0, PathHealth::Unhealthy, false);
        let mut picks = 0usize;
        for _ in 0..50 {
            let healthy_only: Vec<WanPathRecord> = vec![wifi.clone(), dead_eth.clone()]
                .into_iter()
                .filter(|p| p.available && p.state != PathHealth::Unhealthy)
                .collect();
            let (sel, _) = jitter_st.select_path_for_target(&healthy_only, None, Some("hls.example.com"));
            assert_eq!(sel.path_id, "wan-wifi");
            picks += 1;
        }
        assert_eq!(picks, 50);
    }

    #[tokio::test]
    async fn streaming_host_sticky_and_runtime_profile_switch_and_both_dead() {
        // 1. Sticky affinity for consecutive Streaming requests to the same host, honoring load cap.
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let eth = test_path("wan-eth2", "Ethernet 2", 20.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), eth.clone()];

        let mut st = ProxyState::new();
        st.usage_profile = UsageProfile::Streaming;
        // Equal healthy speeds >= floor so Floor Guard is inactive.
        for _ in 0..3 {
            st.record_throughput_sample("wan-wifi", 3_000_000, Duration::from_secs(1));
            st.record_throughput_sample("wan-eth2", 3_000_000, Duration::from_secs(1));
        }

        let (first, _) = st.select_path_for_target(&paths, None, Some("cdn1.video.test"));
        // Even with 1 active flow on the chosen path (< max load 4), consecutive same-host picks stay sticky.
        st.per_path_active.insert(first.path_id.clone(), 1);
        for _ in 0..3 {
            let (next_pick, _) = st.select_path_for_target(&paths, None, Some("cdn1.video.test"));
            assert_eq!(
                next_pick.path_id, first.path_id,
                "expected Streaming same-host request to stay sticky below load cap"
            );
        }
        // Once active load hits STREAMING_HOST_STICKY_MAX_LOAD (4), scheduler spills new pick to the other healthy path.
        st.per_path_active.insert(first.path_id.clone(), STREAMING_HOST_STICKY_MAX_LOAD);
        let (spill_pick, _) = st.select_path_for_target(&paths, None, Some("cdn1.video.test"));
        assert_ne!(
            spill_pick.path_id, first.path_id,
            "expected Streaming stickiness to yield once path reaches max sticky load"
        );

        // 2. Runtime set_usage_profile affects telemetry + logs switch while keeping proxy running & both-dead returning 5xx.
        let cfg = LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(5),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let mut reg = WanPathRegistry::new();
        reg.insert_path_record(test_path("wan-wifi", "Wi-Fi", 15.0, PathHealth::Unhealthy, false));
        reg.insert_path_record(test_path("wan-eth2", "Ethernet 2", 25.0, PathHealth::Unhealthy, false));
        let registry = Arc::new(Mutex::new(reg));
        let server = LocalProxyServer::new(cfg, Arc::clone(&registry));
        assert_eq!(server.usage_profile().await, UsageProfile::Download);
        server.set_usage_profile(UsageProfile::Streaming).await;
        assert_eq!(server.usage_profile().await, UsageProfile::Streaming);

        let telem = server.snapshot_telemetry().await;
        assert_eq!(telem.usage_profile, UsageProfile::Streaming);
        assert_eq!(telem.usage_profile_history.len(), 1);
        assert_eq!(telem.usage_profile_history[0].from_profile, UsageProfile::Download);
        assert_eq!(telem.usage_profile_history[0].to_profile, UsageProfile::Streaming);
        assert!(telem.usage_profile_history[0].timestamp_ms > 0);

        server.start().await.expect("start proxy");
        let addr = server.bound_addr().await;
        let mut client = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
            .await
            .expect("connect should not hang")
            .expect("connect to local proxy");
        client
            .write_all(b"CONNECT 1.1.1.1:443 HTTP/1.1\r\nHost: 1.1.1.1:443\r\n\r\n")
            .await
            .expect("write CONNECT");

        let mut buf = [0u8; 512];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut buf))
            .await
            .expect("proxy must not hang when both paths are dead under Streaming")
            .expect("read proxy error response");
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.starts_with("HTTP/1.1 502")
                || resp.starts_with("HTTP/1.1 503")
                || resp.starts_with("HTTP/1.1 504"),
            "expected clean 5xx error response under Streaming when both paths dead, got: {resp:?}"
        );
        server.stop();
    }
}
