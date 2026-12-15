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

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

// NM-08.X3 Streaming Accelerator tunables (default-off for UsageProfile::Download).
/// Head-start (ms) given to the higher-scoring path before starting a staggered connect race
/// on the fallback path when `UsageProfile::Streaming` is active.
const STREAMING_CONNECT_RACE_STAGGER_MS: u64 = 75;
/// Maximum pre-opened idle TCP connections retained per `(path_id, target_dest)` in Streaming mode.
const STREAMING_WARM_POOL_MAX_PER_KEY: usize = 2;
/// Bounded global cap across all keys in the Streaming warm pool.
const STREAMING_WARM_POOL_MAX_TOTAL: usize = 24;
/// Short TTL (seconds) before pre-opened idle TCP connections expire in the warm pool.
const STREAMING_WARM_POOL_TTL_SECS: u64 = 25;
/// Sliding window (seconds) for tracking per-path stalls and recent flow failures in Streaming mode.
const STREAMING_STALL_WINDOW_SECS: u64 = 45;
/// Connect duration (ms) above which a Streaming connect is recorded as a high-latency stall signal.
const STREAMING_STALL_CONNECT_THRESHOLD_MS: f64 = 800.0;

/// Default Mode A session affinity window per registrable domain (5 minutes).
pub const DEFAULT_AFFINITY_WINDOW_SECS: u64 = 300;
/// Maximum concurrent flows per domain pinned in `AffinityMode::Smart` before spilling to Adaptive.
pub const DEFAULT_AFFINITY_SMART_MAX_FLOWS: usize = 2;
/// Sliding evaluation window (seconds) for the Never-Worse Guard.
pub const DEFAULT_NEVER_WORSE_WINDOW_SECS: u64 = 10;
/// Cooldown (seconds) before Never-Worse Guard automatically retries dual-path Boost.
pub const NEVER_WORSE_RETRY_COOLDOWN_SECS: u64 = 20;
/// Maximum frequency for automatic Boost pauses (minimum 120 s = 2 min between pauses).
pub const NEVER_WORSE_MIN_PAUSE_INTERVAL_SECS: u64 = 120;
/// Minimum concurrent active flows in the window before Never-Worse checks for aggregate slowdown.
pub const NEVER_WORSE_MIN_SATURATING_FLOWS: usize = 3;
/// Minimum distinct 1-second active buckets in the 10s window (prevents bursty idle false trips).
pub const NEVER_WORSE_MIN_ACTIVE_SECS: usize = 6;
/// Minimum bytes in the 10s window (1 MiB) before Never-Worse evaluates throughput regression.
pub const NEVER_WORSE_MIN_WINDOW_BYTES: u64 = 1_048_576;
/// Required consecutive spaced below-floor evaluations before pausing Boost (hysteresis).
pub const NEVER_WORSE_HYSTERESIS_STREAK: u32 = 3;
/// Minimum spacing (seconds) between consecutive Never-Worse hysteresis evaluations.
pub const NEVER_WORSE_HYSTERESIS_STEP_SECS: u64 = 2;
/// Maximum allowed recent flow error rate (%) before Never-Worse Guard pauses Boost.
pub const NEVER_WORSE_ERROR_RATE_PCT: f64 = 2.0;
/// Transfer size threshold (1 GiB) requiring explicit confirmation before using the phone link.
pub const DEFAULT_PHONE_DATA_CONFIRM_BYTES: u64 = 1_073_741_824;

const DEFAULT_SAFE_BYPASS_DOMAINS: &[&str] = &[
    // Banking & payment portals
    "chase.com",
    "bankofamerica.com",
    "wellsfargo.com",
    "citibank.com",
    "hdfcbank.com",
    "icicibank.com",
    "sbi.co.in",
    "onlinesbi.sbi",
    "axisbank.com",
    "kotak.com",
    "paypal.com",
    "stripe.com",
    "razorpay.com",
    "upi.org",
    // Login, identity, and OTP endpoints
    "accounts.google.com",
    "login.microsoftonline.com",
    "login.live.com",
    "appleid.apple.com",
    "auth0.com",
    "okta.com",
    "duosecurity.com",
    // Game launchers & store accounts
    "steampowered.com",
    "store.steampowered.com",
    "steamcommunity.com",
    "epicgames.com",
    "battle.net",
    "blizzard.com",
    "riotgames.com",
    "ea.com",
    "origin.com",
    "ubisoft.com",
    "xboxlive.com",
];

/// Built-in default list of safe/sensitive domains that stay off the phone/tethered link when
/// "Safe sites use Wi-Fi only" is active.
pub fn default_safe_bypass_domains() -> Vec<String> {
    DEFAULT_SAFE_BYPASS_DOMAINS
        .iter()
        .map(|s| (*s).to_string())
        .collect()
}

fn default_true() -> bool {
    true
}

fn default_affinity_window_secs() -> u64 {
    DEFAULT_AFFINITY_WINDOW_SECS
}

fn default_affinity_smart_max_flows() -> usize {
    DEFAULT_AFFINITY_SMART_MAX_FLOWS
}

/// Controls how registrable-domain session affinity balances stability against parallel downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AffinityMode {
    /// Do not pin domains; every connection schedules dynamically.
    #[serde(alias = "Off")]
    Off,
    /// Pin only the first `N` (default 2) concurrent flows per domain; overflow and bulk-flagged
    /// flows spread across all healthy links via Adaptive scheduling.
    #[default]
    #[serde(alias = "Smart")]
    Smart,
    /// Pin all non-bulk flows to a domain for the configured affinity window unless the path fails.
    #[serde(alias = "Strict")]
    Strict,
}

/// User-configurable Mode A reliability and data-safety guardrails around the Adaptive scheduler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReliabilitySettings {
    /// Keep sensitive sites (banking, OTP/login, game launchers) on non-phone links (`"Safe sites use Wi-Fi only"`).
    #[serde(default = "default_true")]
    pub safe_sites_wifi_only: bool,
    /// Additional user-configured domain names/suffixes excluded from the phone/tethered link.
    #[serde(default)]
    pub custom_bypass_domains: Vec<String>,
    /// Domain affinity policy (`off`, `smart`, or `strict`). Default: `smart`.
    #[serde(default)]
    pub affinity_mode: AffinityMode,
    /// Maximum concurrent flows per domain pinned under `AffinityMode::Smart` (default `2`).
    #[serde(default = "default_affinity_smart_max_flows")]
    pub affinity_smart_max_flows: usize,
    /// Session affinity window in seconds for sticking connections to a registrable domain (`0` disables).
    #[serde(default = "default_affinity_window_secs")]
    pub affinity_window_secs: u64,
    /// Daily phone data limit in MiB (`0` = unlimited).
    #[serde(default)]
    pub phone_daily_limit_mib: u64,
    /// Monthly phone data limit in MiB (`0` = unlimited).
    #[serde(default)]
    pub phone_monthly_limit_mib: u64,
}

impl Default for ReliabilitySettings {
    fn default() -> Self {
        Self {
            safe_sites_wifi_only: true,
            custom_bypass_domains: Vec::new(),
            affinity_mode: AffinityMode::Smart,
            affinity_smart_max_flows: DEFAULT_AFFINITY_SMART_MAX_FLOWS,
            affinity_window_secs: DEFAULT_AFFINITY_WINDOW_SECS,
            phone_daily_limit_mib: 0,
            phone_monthly_limit_mib: 0,
        }
    }
}

/// Normalizes a hostname or `host:port` to its lowercase registrable domain (eTLD+1 heuristic),
/// preserving IPv4/IPv6 addresses verbatim.
pub fn extract_registrable_domain(host_or_dest: &str) -> String {
    let bare = extract_target_host(host_or_dest).unwrap_or(host_or_dest);
    let clean = bare.trim().trim_end_matches('.').to_ascii_lowercase();
    if clean.is_empty() || clean.parse::<IpAddr>().is_ok() {
        return clean;
    }
    let labels: Vec<&str> = clean.split('.').filter(|l| !l.is_empty()).collect();
    if labels.len() <= 2 {
        return clean;
    }
    let last_two = format!("{}.{}", labels[labels.len() - 2], labels[labels.len() - 1]);
    let is_two_level_cctld = matches!(
        last_two.as_str(),
        "co.uk"
            | "org.uk"
            | "ac.uk"
            | "gov.uk"
            | "co.in"
            | "net.in"
            | "org.in"
            | "gov.in"
            | "ac.in"
            | "com.au"
            | "net.au"
            | "org.au"
            | "co.jp"
            | "ne.jp"
            | "or.jp"
            | "com.br"
            | "com.cn"
            | "co.nz"
            | "co.za"
            | "com.sg"
            | "co.kr"
    );
    if is_two_level_cctld && labels.len() >= 3 {
        labels[labels.len() - 3..].join(".")
    } else {
        last_two
    }
}

/// Identifies whether a WAN path represents a limited/metered connection (`UsbTether`, `MobileBroadband`,
/// `BluetoothPan`, OS-metered `Wi-Fi` hotspot, or legacy USB-tether fallback) rather than unlimited Wi-Fi/LAN.
pub fn is_metered_limited_path(path: &WanPathRecord) -> bool {
    is_phone_tethered_path(path)
}

/// Identifies whether a WAN path represents a metered / limited-data link rather than primary Wi-Fi/LAN.
pub fn is_phone_tethered_path(path: &WanPathRecord) -> bool {
    if path.is_metered {
        return true;
    }
    let name_lower = path.interface_name.to_ascii_lowercase();
    let id_lower = path.interface_id.to_ascii_lowercase();
    for needle in [
        "remote ndis",
        "rndis",
        "tether",
        "usb",
        "cellular",
        "wwan",
        "mobile",
        "android",
        "iphone",
        "pixel",
        "samsung",
        "hotspot",
        "bluetooth",
    ] {
        if name_lower.contains(needle) || id_lower.contains(needle) {
            return true;
        }
    }
    matches!(path.kind, network_core::InterfaceKind::Ppp)
}

fn host_matches_domain_rule(host: &str, rule: &str) -> bool {
    let h = extract_target_host(host)
        .unwrap_or(host)
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let r = rule.trim().trim_start_matches("*.").trim_end_matches('.').to_ascii_lowercase();
    if h.is_empty() || r.is_empty() {
        return false;
    }
    h == r || h.ends_with(&format!(".{r}"))
}

/// Returns true if `host` matches a built-in safe domain (when `safe_sites_wifi_only` is true)
/// or any user-configured custom bypass domain.
pub fn matches_bypass_domain(
    host: &str,
    safe_sites_wifi_only: bool,
    custom_domains: &[String],
) -> bool {
    if custom_domains.iter().any(|rule| host_matches_domain_rule(host, rule)) {
        return true;
    }
    if safe_sites_wifi_only
        && DEFAULT_SAFE_BYPASS_DOMAINS
            .iter()
            .any(|rule| host_matches_domain_rule(host, rule))
    {
        return true;
    }
    false
}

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
    /// True when the Never-Worse Guard paused multi-link Boost and fell back to the best single link.
    #[serde(default)]
    pub boost_paused: bool,
    /// Human-readable reason when Never-Worse Guard pauses Boost (e.g. `"Boost paused: no gain right now"`).
    #[serde(default)]
    pub boost_pause_reason: Option<String>,
    /// Remaining seconds before Never-Worse Guard automatically retries dual-path Boost.
    #[serde(default)]
    pub boost_pause_retry_in_secs: Option<u64>,
    /// Recent sliding-window flow error rate percentage (0.0 - 100.0).
    #[serde(default)]
    pub recent_error_rate_pct: f64,
    /// Total bytes sent/received on phone/tethered links today.
    #[serde(default)]
    pub phone_daily_used_bytes: u64,
    /// Total bytes sent/received on phone/tethered links this month.
    #[serde(default)]
    pub phone_monthly_used_bytes: u64,
    /// Highest configured phone budget utilization percentage (`0.0` if unlimited).
    #[serde(default)]
    pub phone_usage_pct: f64,
    /// True when phone data consumption has reached at least 80% of a configured daily/monthly limit.
    #[serde(default)]
    pub phone_warn_80: bool,
    /// True when phone data consumption has reached 100% of a configured limit and phone link is stopped.
    #[serde(default)]
    pub phone_blocked_100: bool,
    /// Total flows restricted off the phone link due to the safe-sites/bypass rules.
    #[serde(default)]
    pub bypass_routed_flows: u64,
    /// Number of active registrable-domain affinity bindings inside the configured window.
    #[serde(default)]
    pub active_affinity_domains: usize,
    /// NM-08.X3: Total Streaming connect races started across eligible paths.
    #[serde(default)]
    pub streaming_connect_races_total: u64,
    /// NM-08.X3: Number of Streaming connect races where the staggered fallback completed first.
    #[serde(default)]
    pub streaming_connect_race_fallback_wins: u64,
    /// NM-08.X3: Total Streaming flows served directly from the pre-opened TCP warm pool.
    #[serde(default)]
    pub streaming_warm_pool_hits_total: u64,
    /// NM-08.X3: Total Streaming flows that missed the warm pool and opened a fresh TCP socket.
    #[serde(default)]
    pub streaming_warm_pool_misses_total: u64,
    /// NM-08.X3: Current count of non-expired idle sockets held in the Streaming warm pool.
    #[serde(default)]
    pub streaming_warm_pool_size: usize,
}

#[derive(Debug)]
struct WarmPooledSocket {
    stream: TcpStream,
    created_at: Instant,
    bind_result: String,
    setsockopt_result: Option<String>,
    getsockopt_readback: Option<u32>,
}

#[derive(Debug, Clone, Default)]
struct PathThroughputState {
    ewma_bps: Option<f64>,
    peak_single_bps: f64,
    peak_updated_at: Option<Instant>,
    /// EWMA and decayed peak skipping sample #1 (cold TCP socket-buffer burst) so Never-Worse
    /// guard baselines reflect steady transfer capacity rather than sec-0 buffer flushes.
    steady_ewma_bps: Option<f64>,
    steady_peak_bps: f64,
    steady_peak_updated_at: Option<Instant>,
    sample_count: u64,
    last_sample_at: Option<Instant>,
    cold_start_dispatched: u64,
}

impl PathThroughputState {
    fn decay_peak_value(
        prev_peak: f64,
        updated_at: Option<Instant>,
        target_bps: f64,
        half_life_secs: f64,
        now: Instant,
    ) -> f64 {
        let decayed = match updated_at {
            Some(prev_ts) => {
                let dt = now.saturating_duration_since(prev_ts).as_secs_f64();
                let decay = 0.5_f64.powf(dt / half_life_secs.max(1.0));
                prev_peak * decay + target_bps * (1.0 - decay)
            }
            None => target_bps,
        };
        decayed.max(target_bps)
    }

    /// Computes `peak_single_bps` exponentially decayed toward `target_bps` using `half_life_secs`,
    /// returning `decayed.max(target_bps)`.
    fn decayed_peak_toward_with_half_life(&self, target_bps: f64, half_life_secs: f64) -> f64 {
        self.decayed_peak_toward_with_half_life_at(target_bps, half_life_secs, Instant::now())
    }

    fn decayed_peak_toward_with_half_life_at(
        &self,
        target_bps: f64,
        half_life_secs: f64,
        now: Instant,
    ) -> f64 {
        Self::decay_peak_value(
            self.peak_single_bps,
            self.peak_updated_at,
            target_bps,
            half_life_secs,
            now,
        )
    }

    fn decayed_steady_peak_toward_with_half_life_at(
        &self,
        target_bps: f64,
        half_life_secs: f64,
        now: Instant,
    ) -> f64 {
        Self::decay_peak_value(
            self.steady_peak_bps,
            self.steady_peak_updated_at,
            target_bps,
            half_life_secs,
            now,
        )
    }

    /// Updates `peak_single_bps` and `peak_updated_at` using `half_life_secs`.
    fn update_decayed_peak_with_half_life(
        &mut self,
        new_ewma: f64,
        now: Instant,
        half_life_secs: f64,
    ) {
        self.peak_single_bps = self.decayed_peak_toward_with_half_life_at(new_ewma, half_life_secs, now);
        self.peak_updated_at = Some(now);
    }

    fn update_decayed_steady_peak_with_half_life(
        &mut self,
        new_steady_ewma: f64,
        now: Instant,
        half_life_secs: f64,
    ) {
        self.steady_peak_bps =
            self.decayed_steady_peak_toward_with_half_life_at(new_steady_ewma, half_life_secs, now);
        self.steady_peak_updated_at = Some(now);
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
    /// Monotonic first-seen timestamp per path for newly-Up probe grace period.
    path_first_seen: HashMap<String, Instant>,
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
    reliability: ReliabilitySettings,
    /// Registrable-domain session affinity: `domain -> (path_id, pinned_at)`.
    domain_affinity: HashMap<String, (String, Instant)>,
    /// Active + connecting flow counts per registrable domain for `AffinityMode::Smart` spill.
    active_domain_flows: HashMap<String, usize>,
    /// Maps `flow_id -> registrable_domain` so `active_domain_flows` decrements reliably on completion/error.
    flow_registrable_domains: HashMap<u64, String>,
    /// Sliding outcome log (`true` = healthy completion, `false` = connect/relay error).
    recent_flow_outcomes: VecDeque<(Instant, bool)>,
    /// Monotonic epoch used to bucket samples into 1-second active intervals.
    process_epoch: Instant,
    /// Recent throughput samples across all paths `(recorded_at, path_id, bytes, duration, concurrent_flows)`.
    recent_combined_samples: VecDeque<(Instant, String, u64, Duration, usize)>,
    /// Consecutive spaced saturated below-floor evaluations (hysteresis).
    never_worse_breach_streak: u32,
    never_worse_last_step_at: Option<Instant>,
    /// Never-Worse Guard pause state: when set and in the future, dual-path Boost falls back to best single link.
    boost_paused_until: Option<Instant>,
    last_boost_pause_at: Option<Instant>,
    boost_pause_reason: Option<String>,
    boost_pause_events_total: u64,
    boost_pause_log: VecDeque<String>,
    /// Incremented on `reset_scheduler_state_for_benchmark()` so stale pre-reset flows cannot leak into new trials.
    reset_generation: u64,
    phone_daily_used_bytes: u64,
    phone_monthly_used_bytes: u64,
    bypass_routed_flows: u64,
    /// Per-interface user override for `"Count this connection as limited data"`, keyed by `interface_id`.
    metered_overrides: HashMap<String, bool>,
    /// Optional 2-link selection `(primary_interface_id, secondary_interface_id)` when > 2 links exist.
    selected_link_ids: Option<(String, String)>,
    /// NM-08.X3 Streaming Accelerator warm TCP pool keyed by `(path_id, target_dest)`.
    warm_pool: HashMap<(String, String), VecDeque<WarmPooledSocket>>,
    /// NM-08.X3 Per-path recent stall timestamps (connect stalls or broken streams).
    path_recent_stalls: HashMap<String, VecDeque<Instant>>,
    /// NM-08.X3 Per-path recent flow outcomes `(timestamp, ok)` for packet-loss / error scoring.
    path_recent_outcomes: HashMap<String, VecDeque<(Instant, bool)>>,
    streaming_connect_races_total: u64,
    streaming_connect_race_fallback_wins: u64,
    streaming_warm_pool_hits_total: u64,
    streaming_warm_pool_misses_total: u64,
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
            path_first_seen: HashMap::new(),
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
            reliability: ReliabilitySettings::default(),
            domain_affinity: HashMap::new(),
            active_domain_flows: HashMap::new(),
            flow_registrable_domains: HashMap::new(),
            recent_flow_outcomes: VecDeque::new(),
            process_epoch: Instant::now(),
            recent_combined_samples: VecDeque::new(),
            never_worse_breach_streak: 0,
            never_worse_last_step_at: None,
            boost_paused_until: None,
            last_boost_pause_at: None,
            boost_pause_reason: None,
            boost_pause_events_total: 0,
            boost_pause_log: VecDeque::new(),
            reset_generation: 0,
            phone_daily_used_bytes: 0,
            phone_monthly_used_bytes: 0,
            bypass_routed_flows: 0,
            metered_overrides: HashMap::new(),
            selected_link_ids: None,
            warm_pool: HashMap::new(),
            path_recent_stalls: HashMap::new(),
            path_recent_outcomes: HashMap::new(),
            streaming_connect_races_total: 0,
            streaming_connect_race_fallback_wins: 0,
            streaming_warm_pool_hits_total: 0,
            streaming_warm_pool_misses_total: 0,
        }
    }

    fn is_path_limited_data(&self, path: &WanPathRecord) -> bool {
        if let Some(&override_val) = self.metered_overrides.get(&path.interface_id) {
            return override_val;
        }
        is_phone_tethered_path(path)
    }

    fn phone_usage_status(&self) -> (f64, bool, bool) {
        let mut max_pct = 0.0_f64;
        if self.reliability.phone_daily_limit_mib > 0 {
            let limit = (self.reliability.phone_daily_limit_mib as f64) * 1_048_576.0;
            max_pct = max_pct.max((self.phone_daily_used_bytes as f64 / limit) * 100.0);
        }
        if self.reliability.phone_monthly_limit_mib > 0 {
            let limit = (self.reliability.phone_monthly_limit_mib as f64) * 1_048_576.0;
            max_pct = max_pct.max((self.phone_monthly_used_bytes as f64 / limit) * 100.0);
        }
        (max_pct, max_pct >= 80.0, max_pct >= 100.0)
    }

    fn record_phone_bytes(&mut self, bytes: u64) {
        if bytes > 0 {
            self.phone_daily_used_bytes = self.phone_daily_used_bytes.saturating_add(bytes);
            self.phone_monthly_used_bytes = self.phone_monthly_used_bytes.saturating_add(bytes);
        }
    }

    fn recent_error_rate_pct(&self) -> f64 {
        let now = Instant::now();
        let cutoff = Duration::from_secs(60);
        let mut total = 0usize;
        let mut failed = 0usize;
        for (ts, ok) in &self.recent_flow_outcomes {
            if now.duration_since(*ts) <= cutoff {
                total += 1;
                if !ok {
                    failed += 1;
                }
            }
        }
        if total == 0 {
            0.0
        } else {
            (failed as f64 / total as f64) * 100.0
        }
    }

    fn can_pause_boost_at(&self, now: Instant) -> bool {
        match self.last_boost_pause_at {
            Some(prev) => {
                now.saturating_duration_since(prev)
                    >= Duration::from_secs(NEVER_WORSE_MIN_PAUSE_INTERVAL_SECS)
            }
            None => true,
        }
    }

    fn trigger_boost_pause(&mut self, now: Instant, reason: String, detail: String) {
        self.boost_paused_until = Some(now + Duration::from_secs(NEVER_WORSE_RETRY_COOLDOWN_SECS));
        self.last_boost_pause_at = Some(now);
        self.boost_pause_reason = Some(reason.clone());
        self.never_worse_breach_streak = 0;
        self.boost_pause_events_total = self.boost_pause_events_total.saturating_add(1);
        let entry = format!("{reason}: {detail}");
        warn!("Never-Worse Guard pausing Boost — {entry}");
        while self.boost_pause_log.len() >= 32 {
            self.boost_pause_log.pop_front();
        }
        self.boost_pause_log.push_back(entry);
    }

    fn record_flow_outcome_for_gen(&mut self, flow_gen: u64, ok: bool) {
        if flow_gen != self.reset_generation {
            return;
        }
        self.record_flow_outcome(ok);
    }

    fn record_flow_outcome(&mut self, ok: bool) {
        let now = Instant::now();
        while self.recent_flow_outcomes.len() >= 100 {
            self.recent_flow_outcomes.pop_front();
        }
        self.recent_flow_outcomes.push_back((now, ok));

        let cutoff = Duration::from_secs(60);
        let mut total = 0usize;
        let mut failed = 0usize;
        for (ts, s) in &self.recent_flow_outcomes {
            if now.duration_since(*ts) <= cutoff {
                total += 1;
                if !s {
                    failed += 1;
                }
            }
        }
        if total >= 10 {
            let err_pct = (failed as f64 / total as f64) * 100.0;
            if err_pct > NEVER_WORSE_ERROR_RATE_PCT
                && !self.is_boost_paused_now()
                && self.can_pause_boost_at(now)
            {
                self.trigger_boost_pause(
                    now,
                    "Boost paused: high link error rate".to_string(),
                    format!("{failed}/{total} failed ({err_pct:.1}% > {NEVER_WORSE_ERROR_RATE_PCT:.1}%)"),
                );
            }
        }
    }

    fn evaluate_never_worse_at(&mut self, now: Instant) {
        let window = Duration::from_secs(DEFAULT_NEVER_WORSE_WINDOW_SECS);
        while let Some((ts, _, _, _, _)) = self.recent_combined_samples.front() {
            if now.saturating_duration_since(*ts) > window {
                self.recent_combined_samples.pop_front();
            } else {
                break;
            }
        }
        if self.is_boost_paused_now() || !self.can_pause_boost_at(now) {
            return;
        }
        if let Some(last_step) = self.never_worse_last_step_at {
            if now.saturating_duration_since(last_step)
                < Duration::from_secs(NEVER_WORSE_HYSTERESIS_STEP_SECS)
            {
                return;
            }
        }

        let mut distinct_paths: HashMap<&str, (u64, f64)> = HashMap::new();
        let mut distinct_secs: std::collections::HashSet<u64> = std::collections::HashSet::new();
        let mut total_bytes = 0u64;
        let mut peak_concurrency = self.active_flows
            + self.per_path_inflight_connects.values().sum::<usize>();
        for (ts, pid, b, dur, conc) in &self.recent_combined_samples {
            total_bytes = total_bytes.saturating_add(*b);
            peak_concurrency = peak_concurrency.max(*conc);
            distinct_secs.insert(ts.saturating_duration_since(self.process_epoch).as_secs());
            let entry = distinct_paths.entry(pid.as_str()).or_insert((0, 0.0));
            entry.0 = entry.0.saturating_add(*b);
            entry.1 += dur.as_secs_f64().max(0.005);
        }

        // Demand-awareness gate: ignore idle, bursty, or low-bitrate traffic.
        // Only evaluate "no gain" when app saturates >= 2 paths with high concurrency & sustained active seconds.
        if distinct_paths.len() < 2
            || total_bytes < NEVER_WORSE_MIN_WINDOW_BYTES
            || peak_concurrency < NEVER_WORSE_MIN_SATURATING_FLOWS
            || distinct_secs.len() < NEVER_WORSE_MIN_ACTIVE_SECS
        {
            return;
        }
        self.never_worse_last_step_at = Some(now);

        let mut combined_window_bps = 0.0_f64;
        for (b, secs) in distinct_paths.values() {
            combined_window_bps += (*b as f64 * 8.0) / (*secs).max(0.05);
        }
        let min_samples = self.usage_profile.floor_guard_min_samples();
        let peak_half_life = self.usage_profile.peak_decay_half_life_secs();
        let mut best_single_bps = 0.0_f64;
        let mut any_qualified_ewma = false;
        for pid in distinct_paths.keys() {
            if let Some(tp) = self.path_throughput.get(*pid) {
                if tp.sample_count >= min_samples {
                    if let Some(steady_ewma) = tp.steady_ewma_bps {
                        any_qualified_ewma = true;
                        let peak = tp.decayed_steady_peak_toward_with_half_life_at(
                            steady_ewma,
                            peak_half_life,
                            now,
                        );
                        if peak > best_single_bps {
                            best_single_bps = peak;
                        }
                    }
                }
            }
        }
        if !any_qualified_ewma || best_single_bps <= 0.0 {
            return;
        }
        let threshold_bps = best_single_bps * DOWNLOAD_FLOOR_RATIO;
        if combined_window_bps < threshold_bps {
            self.never_worse_breach_streak = self.never_worse_breach_streak.saturating_add(1);
            if self.never_worse_breach_streak >= NEVER_WORSE_HYSTERESIS_STREAK {
                self.trigger_boost_pause(
                    now,
                    "Boost paused: no gain right now".to_string(),
                    format!(
                        "combined={:.2} Mbps < threshold={:.2} Mbps (best_single_peak={:.2} Mbps, max_flows={}, active_secs={}, streak={})",
                        combined_window_bps / 1_000_000.0,
                        threshold_bps / 1_000_000.0,
                        best_single_bps / 1_000_000.0,
                        peak_concurrency,
                        distinct_secs.len(),
                        self.never_worse_breach_streak
                    ),
                );
            }
        } else {
            // Transient dip recovered (e.g. normal Wi-Fi +-30% oscillation) -> reset hysteresis streak.
            self.never_worse_breach_streak = 0;
        }
    }

    fn is_boost_paused_now(&mut self) -> bool {
        let Some(until) = self.boost_paused_until else {
            return false;
        };
        let now = Instant::now();
        if now < until {
            true
        } else {
            // Auto-retry expired: reset window and clear pause so Mode A re-evaluates cleanly.
            self.boost_paused_until = None;
            self.boost_pause_reason = None;
            self.recent_combined_samples.clear();
            false
        }
    }

    fn best_single_path<'a>(&self, pool: &[&'a WanPathRecord]) -> &'a WanPathRecord {
        pool.iter()
            .copied()
            .max_by(|a, b| {
                let a_non_phone = u8::from(!self.is_path_limited_data(a));
                let b_non_phone = u8::from(!self.is_path_limited_data(b));
                let a_bps = self
                    .path_throughput
                    .get(&a.path_id)
                    .and_then(|tp| tp.ewma_bps)
                    .unwrap_or_else(|| self.effective_path_bps(a));
                let b_bps = self
                    .path_throughput
                    .get(&b.path_id)
                    .and_then(|tp| tp.ewma_bps)
                    .unwrap_or_else(|| self.effective_path_bps(b));
                a_bps
                    .total_cmp(&b_bps)
                    .then_with(|| a_non_phone.cmp(&b_non_phone))
            })
            .unwrap_or(pool[0])
    }

    fn record_domain_affinity(&mut self, target_host: Option<&str>, path_id: &str) {
        if self.reliability.affinity_window_secs == 0 {
            return;
        }
        let Some(host) = target_host.filter(|h| !h.is_empty()) else {
            return;
        };
        let reg = extract_registrable_domain(host);
        if reg.is_empty() {
            return;
        }
        let max_age = Duration::from_secs(self.reliability.affinity_window_secs);
        if self.domain_affinity.len() >= 1024 {
            self.domain_affinity
                .retain(|_, (_, ts)| ts.elapsed() <= max_age);
            if self.domain_affinity.len() >= 1024 {
                self.domain_affinity.clear();
            }
        }
        let should_update = match self.domain_affinity.get(&reg) {
            Some((existing_id, ts)) => existing_id != path_id || ts.elapsed() > max_age,
            None => true,
        };
        if should_update {
            self.domain_affinity
                .insert(reg, (path_id.to_string(), Instant::now()));
        }
    }

    fn note_dispatch(
        &mut self,
        flow_id: u64,
        path: &WanPathRecord,
        workload_hint_bytes: Option<u64>,
    ) {
        self.note_dispatch_for_target(flow_id, path, workload_hint_bytes, None);
    }

    fn note_dispatch_for_target(
        &mut self,
        flow_id: u64,
        path: &WanPathRecord,
        workload_hint_bytes: Option<u64>,
        target_host: Option<&str>,
    ) {
        if let Some(host) = target_host.filter(|h| !h.is_empty()) {
            let reg = extract_registrable_domain(host);
            if !reg.is_empty() {
                if self.flow_registrable_domains.len() >= 2048 {
                    self.flow_registrable_domains.clear();
                    self.active_domain_flows.clear();
                }
                *self.active_domain_flows.entry(reg.clone()).or_insert(0) += 1;
                self.flow_registrable_domains.insert(flow_id, reg);
            }
        }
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
        self.path_first_seen.remove(path_id);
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

    fn release_domain_flow(&mut self, flow_id: u64) {
        if let Some(reg) = self.flow_registrable_domains.remove(&flow_id) {
            if let Some(cnt) = self.active_domain_flows.get_mut(&reg) {
                *cnt = cnt.saturating_sub(1);
                if *cnt == 0 {
                    self.active_domain_flows.remove(&reg);
                }
            }
        }
    }

    fn record_flow_span(&mut self, mut span: FlowExecutionSpan) {
        self.release_domain_flow(span.flow_id);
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
        let now = Instant::now();
        let conc = self.active_flows + self.per_path_inflight_connects.values().sum::<usize>();
        self.record_throughput_sample_at(path_id, bytes, elapsed, now, conc);
    }

    fn record_throughput_sample_at(
        &mut self,
        path_id: &str,
        bytes: u64,
        elapsed: Duration,
        now: Instant,
        concurrent_flows: usize,
    ) {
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
        entry.sample_count = entry.sample_count.saturating_add(1);
        if entry.sample_count >= 2 {
            let new_steady = match entry.steady_ewma_bps {
                Some(prev) => alpha * inst_bps + (1.0 - alpha) * prev,
                None => inst_bps,
            };
            entry.steady_ewma_bps = Some(new_steady);
            if entry.sample_count >= min_samples {
                entry.update_decayed_steady_peak_with_half_life(new_steady, now, peak_half_life);
            }
        }
        if entry.sample_count >= min_samples {
            entry.update_decayed_peak_with_half_life(new_ewma, now, peak_half_life);
        }
        entry.last_sample_at = Some(now);

        let fair = self.path_fair_state.entry(path_id.to_string()).or_default();
        fair.bytes_ewma_bps = new_ewma;

        while self.recent_combined_samples.len() >= 256 {
            self.recent_combined_samples.pop_front();
        }
        self.recent_combined_samples
            .push_back((now, path_id.to_string(), bytes, elapsed, concurrent_flows));
        self.evaluate_never_worse_at(now);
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

    fn prune_warm_pool_at(&mut self, now: Instant) {
        let ttl = Duration::from_secs(STREAMING_WARM_POOL_TTL_SECS);
        self.warm_pool.retain(|_, q| {
            q.retain(|entry| now.saturating_duration_since(entry.created_at) <= ttl);
            !q.is_empty()
        });
    }

    fn warm_pool_total_len(&self) -> usize {
        self.warm_pool.values().map(|q| q.len()).sum()
    }

    fn warm_pool_key_len(&self, path_id: &str, target_dest: &str) -> usize {
        self.warm_pool
            .get(&(path_id.to_string(), target_dest.to_string()))
            .map(|q| q.len())
            .unwrap_or(0)
    }

    fn insert_warm_socket_at(
        &mut self,
        path_id: &str,
        target_dest: &str,
        entry: WarmPooledSocket,
        now: Instant,
    ) -> bool {
        self.prune_warm_pool_at(now);
        if self.warm_pool_total_len() >= STREAMING_WARM_POOL_MAX_TOTAL {
            return false;
        }
        let key = (path_id.to_string(), target_dest.to_string());
        let queue = self.warm_pool.entry(key).or_default();
        if queue.len() >= STREAMING_WARM_POOL_MAX_PER_KEY {
            return false;
        }
        queue.push_back(entry);
        true
    }

    fn is_tcp_stream_alive(stream: &TcpStream) -> bool {
        let mut probe = [0u8; 1];
        match stream.try_read(&mut probe) {
            // Peer has queued early shutdown or unexpected data before any client request.
            Ok(0) => false,
            Ok(_) => true,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(_) => false,
        }
    }

    fn pop_warm_socket_at(
        &mut self,
        path_id: &str,
        target_dest: &str,
        now: Instant,
    ) -> Option<WarmPooledSocket> {
        self.prune_warm_pool_at(now);
        let key = (path_id.to_string(), target_dest.to_string());
        let mut popped = None;
        if let Some(queue) = self.warm_pool.get_mut(&key) {
            while let Some(candidate) = queue.pop_front() {
                if Self::is_tcp_stream_alive(&candidate.stream) {
                    popped = Some(candidate);
                    break;
                }
            }
        }
        if self.warm_pool.get(&key).is_some_and(|q| q.is_empty()) {
            self.warm_pool.remove(&key);
        }
        popped
    }

    fn record_path_stall_at(&mut self, path_id: &str, now: Instant) {
        let cutoff = Duration::from_secs(STREAMING_STALL_WINDOW_SECS);
        let q = self.path_recent_stalls.entry(path_id.to_string()).or_default();
        while let Some(front) = q.front() {
            if now.saturating_duration_since(*front) > cutoff {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= 64 {
            q.pop_front();
        }
        q.push_back(now);
    }

    fn evict_streaming_path(&mut self, path_id: &str) {
        self.warm_pool.retain(|(pid, _), _| pid != path_id);
        self.host_sticky_path.retain(|_, (pid, _)| pid != path_id);
        self.domain_affinity.retain(|_, (pid, _)| pid != path_id);
    }

    fn recent_path_stalls_at(&self, path_id: &str, now: Instant) -> usize {
        let cutoff = Duration::from_secs(STREAMING_STALL_WINDOW_SECS);
        self.path_recent_stalls
            .get(path_id)
            .map(|q| {
                q.iter()
                    .filter(|ts| now.saturating_duration_since(**ts) <= cutoff)
                    .count()
            })
            .unwrap_or(0)
    }

    fn record_path_outcome_at(&mut self, path_id: &str, ok: bool, now: Instant) {
        let cutoff = Duration::from_secs(STREAMING_STALL_WINDOW_SECS);
        let q = self.path_recent_outcomes.entry(path_id.to_string()).or_default();
        while let Some((front, _)) = q.front() {
            if now.saturating_duration_since(*front) > cutoff {
                q.pop_front();
            } else {
                break;
            }
        }
        if q.len() >= 64 {
            q.pop_front();
        }
        q.push_back((now, ok));
    }

    fn path_recent_loss_ratio_at(&self, path: &WanPathRecord, now: Instant) -> f64 {
        let cutoff = Duration::from_secs(STREAMING_STALL_WINDOW_SECS);
        let probe_loss = if path.loss_pct.is_finite() {
            (path.loss_pct / 100.0).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let flow_loss = self
            .path_recent_outcomes
            .get(&path.path_id)
            .map(|q| {
                let mut total = 0usize;
                let mut failed = 0usize;
                for (ts, ok) in q {
                    if now.saturating_duration_since(*ts) <= cutoff {
                        total += 1;
                        if !ok {
                            failed += 1;
                        }
                    }
                }
                if total == 0 {
                    0.0
                } else {
                    failed as f64 / total as f64
                }
            })
            .unwrap_or(0.0);
        probe_loss.max(flow_loss)
    }

    /// NM-08.X3 Streaming path score: prioritizes low latency, low jitter, zero recent stalls,
    /// and low loss rather than raw throughput alone. Used ONLY when `UsageProfile::Streaming`.
    fn streaming_path_score_at(&self, path: &WanPathRecord, now: Instant) -> f64 {
        let rtt_ms = self.effective_path_rtt_ms(path).max(5.0);
        let jitter_ms = self
            .path_rtt_jitter_ms
            .get(&path.path_id)
            .copied()
            .filter(|j| j.is_finite() && *j >= 0.0)
            .unwrap_or_else(|| if path.jitter_ms.is_finite() && path.jitter_ms >= 0.0 { path.jitter_ms } else { 0.0 });
        let stalls = self.recent_path_stalls_at(&path.path_id, now);
        let loss_ratio = self.path_recent_loss_ratio_at(path, now);
        let state_factor = if path.state == PathHealth::Degraded { 0.25 } else { 1.0 };
        let fails = self
            .path_consecutive_failures
            .get(&path.path_id)
            .copied()
            .unwrap_or(0);
        let fail_factor = if fails >= 1 { 0.4 } else { 1.0 };
        let latency_stability = 1000.0 / (rtt_ms + jitter_ms * 1.5);
        let reliability_factor =
            (1.0 - (loss_ratio * 3.5).min(0.85)) * 0.60_f64.powi(stalls.min(6) as i32) * state_factor * fail_factor;
        let headroom = (self.effective_path_bps(path) / 10_000_000.0).clamp(0.4, 2.5);
        let load = self.effective_load(&path.path_id) as f64;
        (latency_stability * reliability_factor * headroom) / (load + 1.0)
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
        self.select_path_for_target_with_bulk(healthy_paths, workload_hint_bytes, target_host, false)
    }

    fn effective_affinity_mode(&self) -> AffinityMode {
        if self.reliability.affinity_window_secs == 0 {
            return AffinityMode::Off;
        }
        self.reliability.affinity_mode
    }

    fn select_path_for_target_with_bulk(
        &mut self,
        healthy_paths: &[WanPathRecord],
        workload_hint_bytes: Option<u64>,
        target_host: Option<&str>,
        bulk_exempt: bool,
    ) -> (WanPathRecord, Option<WanPathRecord>) {
        if healthy_paths.len() <= 1 || self.scheduling_policy == ProxySchedulingPolicy::RoundRobin {
            let idx = self.scheduler_round_robin_index % healthy_paths.len();
            self.scheduler_round_robin_index = self.scheduler_round_robin_index.wrapping_add(1);
            let sel = healthy_paths[idx].clone();
            let fb = healthy_paths.iter().find(|p| p.path_id != sel.path_id).cloned();
            if healthy_paths.len() == 1 && !bulk_exempt && self.effective_affinity_mode() != AffinityMode::Off {
                self.record_domain_affinity(target_host, &sel.path_id);
            }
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

        // Never-Worse Guard: if Boost is paused due to aggregate slowdown or >2% error rate,
        // route directly to the best single healthy link until the retry cooldown expires.
        if self.is_boost_paused_now() {
            let best = self.best_single_path(&pool);
            let fb = pool
                .iter()
                .copied()
                .find(|p| p.path_id != best.path_id)
                .cloned();
            return (best.clone(), fb);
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
                    // If a domain was pinned to a path that fell below Floor Guard, clear its affinity
                    // so subsequent flows re-evaluate cleanly.
                    if let Some(host) = target_host.filter(|h| !h.is_empty()) {
                        let reg = extract_registrable_domain(host);
                        if let Some((pinned_id, _)) = self.domain_affinity.get(&reg) {
                            if pinned_id != &best_path.path_id {
                                self.domain_affinity.remove(&reg);
                            }
                        }
                    }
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

        // Registrable-domain Session Affinity (`Off | Smart | Strict`):
        // - `Off`: skip domain pinning.
        // - `Smart` (default): pin only the first N concurrent flows per domain (default 2);
        //   overflow concurrent flows and `bulk_exempt` flows use normal Adaptive multi-path balance.
        // - `Strict`: pin all non-bulk flows to that domain within `affinity_window_secs` unless dead/degraded.
        let eff_affinity = self.effective_affinity_mode();
        let domain_concurrent = target_host
            .filter(|h| !h.is_empty())
            .map(|h| {
                let reg = extract_registrable_domain(h);
                self.active_domain_flows.get(&reg).copied().unwrap_or(0)
            })
            .unwrap_or(0);
        let smart_cap = self.reliability.affinity_smart_max_flows.max(1);
        let affinity_applies_to_flow = !bulk_exempt
            && match eff_affinity {
                AffinityMode::Off => false,
                AffinityMode::Smart => domain_concurrent < smart_cap,
                AffinityMode::Strict => true,
            };

        if affinity_applies_to_flow && self.usage_profile == UsageProfile::Download {
            if let Some(host) = target_host.filter(|h| !h.is_empty()) {
                let reg = extract_registrable_domain(host);
                let max_age = Duration::from_secs(self.reliability.affinity_window_secs);
                if let Some((pinned_path_id, pinned_at)) = self.domain_affinity.get(&reg).cloned() {
                    if pinned_at.elapsed() <= max_age {
                        if let Some(&pinned_path) = pool.iter().find(|p| p.path_id == pinned_path_id) {
                            let fails = self
                                .path_consecutive_failures
                                .get(&pinned_path.path_id)
                                .copied()
                                .unwrap_or(0);
                            if pinned_path.state != PathHealth::Degraded && fails == 0 {
                                let fb = pool
                                    .iter()
                                    .copied()
                                    .find(|p| p.path_id != pinned_path.path_id)
                                    .cloned();
                                return (pinned_path.clone(), fb);
                            }
                        }
                    }
                    // Expired, missing from healthy pool, or degraded -> drop stale pin so Adaptive re-pins.
                    self.domain_affinity.remove(&reg);
                }
            }
        }

        // NM-08.X3 Streaming affinity: honor both short-window host stickiness and R1 domain affinity
        // (respecting load cap, failures, and path health).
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
                            let stalls = self.recent_path_stalls_at(&sticky_path.path_id, Instant::now());
                            if sticky_path.state != PathHealth::Degraded
                                && fails == 0
                                && stalls == 0
                                && self.effective_load(&sticky_path.path_id)
                                    < STREAMING_HOST_STICKY_MAX_LOAD
                            {
                                let fb = pool
                                    .iter()
                                    .copied()
                                    .find(|p| p.path_id != sticky_path.path_id)
                                    .cloned();
                                self.record_host_sticky_target(Some(host), &sticky_path.path_id);
                                if affinity_applies_to_flow {
                                    self.record_domain_affinity(Some(host), &sticky_path.path_id);
                                }
                                return (sticky_path.clone(), fb);
                            }
                        }
                    }
                }
                if affinity_applies_to_flow {
                    let reg = extract_registrable_domain(host);
                    let max_age = Duration::from_secs(self.reliability.affinity_window_secs);
                    if let Some((pinned_path_id, pinned_at)) = self.domain_affinity.get(&reg).cloned() {
                        if pinned_at.elapsed() <= max_age {
                            if let Some(&pinned_path) = pool.iter().find(|p| p.path_id == pinned_path_id) {
                                let fails = self
                                    .path_consecutive_failures
                                    .get(&pinned_path.path_id)
                                    .copied()
                                    .unwrap_or(0);
                                let stalls = self.recent_path_stalls_at(&pinned_path.path_id, Instant::now());
                                if pinned_path.state != PathHealth::Degraded
                                    && fails == 0
                                    && stalls == 0
                                    && self.effective_load(&pinned_path.path_id)
                                        < STREAMING_HOST_STICKY_MAX_LOAD
                                {
                                    let fb = pool
                                        .iter()
                                        .copied()
                                        .find(|p| p.path_id != pinned_path.path_id)
                                        .cloned();
                                    self.record_host_sticky_target(Some(host), &pinned_path.path_id);
                                    return (pinned_path.clone(), fb);
                                }
                            }
                        }
                        self.domain_affinity.remove(&reg);
                    }
                }
            }
        }

        // NM-08.X3 Streaming path scoring: prefers stable low-latency, low-jitter, stall-free, low-loss paths.
        if self.usage_profile == UsageProfile::Streaming {
            let now = Instant::now();
            let mut scored: Vec<(f64, &WanPathRecord)> = pool
                .iter()
                .map(|&p| (self.streaming_path_score_at(p, now), p))
                .collect();
            scored.sort_by(|a, b| b.0.total_cmp(&a.0));
            let sel = scored[0].1.clone();
            let fb = scored.get(1).map(|(_, p)| (*p).clone());
            self.record_host_sticky_target(target_host, &sel.path_id);
            if affinity_applies_to_flow {
                self.record_domain_affinity(target_host, &sel.path_id);
            }
            return (sel, fb);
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
            if affinity_applies_to_flow {
                self.record_domain_affinity(target_host, &sel.path_id);
            }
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
        if affinity_applies_to_flow {
            self.record_domain_affinity(target_host, &sel.path_id);
        }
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
            s.domain_affinity.clear();
        }
        if profile != UsageProfile::Streaming {
            s.warm_pool.clear();
        }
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

    /// Updates Mode A reliability and data-safety guardrails (bypass list, affinity window, phone limits).
    pub async fn set_reliability_settings(&self, settings: ReliabilitySettings) -> ReliabilitySettings {
        let mut s = self.state.lock().await;
        let sanitized = ReliabilitySettings {
            safe_sites_wifi_only: settings.safe_sites_wifi_only,
            custom_bypass_domains: settings
                .custom_bypass_domains
                .into_iter()
                .map(|d| d.trim().trim_start_matches("*.").trim_end_matches('.').to_ascii_lowercase())
                .filter(|d| !d.is_empty())
                .collect(),
            affinity_mode: settings.affinity_mode,
            affinity_smart_max_flows: settings.affinity_smart_max_flows.max(1),
            affinity_window_secs: settings.affinity_window_secs,
            phone_daily_limit_mib: settings.phone_daily_limit_mib,
            phone_monthly_limit_mib: settings.phone_monthly_limit_mib,
        };
        if sanitized.affinity_window_secs == 0 || sanitized.affinity_mode == AffinityMode::Off {
            s.domain_affinity.clear();
        }
        s.reliability = sanitized.clone();
        sanitized
    }

    /// Returns active Mode A reliability settings.
    pub async fn reliability_settings(&self) -> ReliabilitySettings {
        self.state.lock().await.reliability.clone()
    }

    /// Seeds persisted phone data consumption bytes into the proxy engine on startup / day rollover.
    pub async fn seed_phone_data_usage(&self, daily_bytes: u64, monthly_bytes: u64) {
        let mut s = self.state.lock().await;
        s.phone_daily_used_bytes = daily_bytes;
        s.phone_monthly_used_bytes = monthly_bytes;
    }

    /// Resets live phone data counters (e.g., when user resets daily/monthly counter in settings).
    pub async fn reset_phone_data_usage(&self, reset_daily: bool, reset_monthly: bool) {
        let mut s = self.state.lock().await;
        if reset_daily {
            s.phone_daily_used_bytes = 0;
        }
        if reset_monthly {
            s.phone_monthly_used_bytes = 0;
        }
    }

    /// Clears Never-Worse Guard pause immediately (useful when user reconnects or tests links).
    pub async fn clear_boost_pause(&self) {
        let mut s = self.state.lock().await;
        s.boost_paused_until = None;
        s.last_boost_pause_at = None;
        s.boost_pause_reason = None;
        s.never_worse_breach_streak = 0;
        s.never_worse_last_step_at = None;
        s.recent_combined_samples.clear();
        s.recent_flow_outcomes.clear();
    }

    /// Applies per-interface `"Count this connection as limited data"` overrides (`interface_id -> bool`)
    /// to both the live registry and proxy policy state.
    pub async fn set_metered_overrides(&self, overrides: HashMap<String, bool>) {
        {
            let mut s = self.state.lock().await;
            s.metered_overrides = overrides.clone();
        }
        let mut reg = self.registry.lock().await;
        let ids: Vec<(String, String)> = reg
            .list_paths()
            .into_iter()
            .map(|p| (p.path_id, p.interface_id))
            .collect();
        for (_pid, iface_id) in ids {
            if let Some(&val) = overrides.get(&iface_id) {
                reg.set_interface_metered(&iface_id, val);
            }
        }
    }

    /// Selects which two interface IDs Mode A uses when more than two usable links exist.
    pub async fn set_selected_links(
        &self,
        primary_interface_id: Option<String>,
        secondary_interface_id: Option<String>,
    ) {
        let mut s = self.state.lock().await;
        s.selected_link_ids = match (primary_interface_id, secondary_interface_id) {
            (Some(a), Some(b)) if !a.trim().is_empty() && !b.trim().is_empty() && a != b => {
                Some((a, b))
            }
            _ => None,
        };
    }
}

/// Resolves the egress public IP address for a single physical `WanPathRecord` using a strict
/// pinned TCP socket (`IP_UNICAST_IF`). Used read-only by the Setup Wizard independence check.
pub async fn probe_path_public_ip(
    path: &WanPathRecord,
    timeout: Duration,
) -> Result<String, String> {
    let target: SocketAddr = SocketAddr::from(([1, 1, 1, 1], 80));
    let details = connect_pinned_tcp_socket(0, "INDEPENDENCE_CHECK", path, target, timeout)
        .await
        .map_err(|(err, _, _)| err)?;
    let mut stream = details.stream;
    tokio::io::AsyncWriteExt::write_all(
        &mut stream,
        b"GET /cdn-cgi/trace HTTP/1.1\r\nHost: 1.1.1.1\r\nConnection: close\r\n\r\n",
    )
    .await
    .map_err(|e| format!("public IP request failed: {e}"))?;
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(timeout, tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut buf))
        .await
        .map_err(|_| "public IP read timed out".to_string())?
        .map_err(|e| format!("public IP read failed: {e}"))?;
    let body = String::from_utf8_lossy(&buf);
    for line in body.lines() {
        if let Some(ip_str) = line.strip_prefix("ip=") {
            let trimmed = ip_str.trim();
            if !trimmed.is_empty() && trimmed.parse::<IpAddr>().is_ok() {
                return Ok(trimmed.to_string());
            }
        }
    }
    Err("public IP response missing ip= field".to_string())
}

impl LocalProxyServer {

    /// Benchmark-only: clears all adaptive/equal-share scheduler state (`path_throughput` including
    /// decayed peak data, `path_fair_state`, and floor-guard counters) so each benchmark trial starts
    /// clean. Do not call during normal user traffic.
    pub async fn reset_scheduler_state_for_benchmark(&self) {
        let mut s = self.state.lock().await;
        s.reset_generation = s.reset_generation.saturating_add(1);
        s.path_throughput.clear();
        s.path_fair_state.clear();
        s.path_rtt_jitter_ms.clear();
        s.host_sticky_path.clear();
        s.warm_pool.clear();
        s.path_recent_stalls.clear();
        s.path_recent_outcomes.clear();
        s.domain_affinity.clear();
        s.active_domain_flows.clear();
        s.flow_registrable_domains.clear();
        s.recent_combined_samples.clear();
        s.recent_flow_outcomes.clear();
        s.never_worse_breach_streak = 0;
        s.never_worse_last_step_at = None;
        s.boost_paused_until = None;
        s.last_boost_pause_at = None;
        s.boost_pause_reason = None;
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
        let mut s = self.state.lock().await;
        s.prune_warm_pool_at(Instant::now());
        let streaming_warm_pool_size = s.warm_pool_total_len();
        let boost_paused = s.is_boost_paused_now();
        let boost_pause_reason = if boost_paused {
            s.boost_pause_reason.clone()
        } else {
            None
        };
        let boost_pause_retry_in_secs = s.boost_paused_until.and_then(|until| {
            let now = Instant::now();
            (now < until).then(|| until.duration_since(now).as_secs().max(1))
        });
        let recent_error_rate_pct = s.recent_error_rate_pct();
        let (phone_usage_pct, phone_warn_80, phone_blocked_100) = s.phone_usage_status();
        let active_affinity_domains = if s.reliability.affinity_window_secs > 0 {
            let max_age = Duration::from_secs(s.reliability.affinity_window_secs);
            s.domain_affinity
                .values()
                .filter(|(_, ts)| ts.elapsed() <= max_age)
                .count()
        } else {
            0
        };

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
            boost_paused,
            boost_pause_reason,
            boost_pause_retry_in_secs,
            recent_error_rate_pct,
            phone_daily_used_bytes: s.phone_daily_used_bytes,
            phone_monthly_used_bytes: s.phone_monthly_used_bytes,
            phone_usage_pct,
            phone_warn_80,
            phone_blocked_100,
            bypass_routed_flows: s.bypass_routed_flows,
            active_affinity_domains,
            streaming_connect_races_total: s.streaming_connect_races_total,
            streaming_connect_race_fallback_wins: s.streaming_connect_race_fallback_wins,
            streaming_warm_pool_hits_total: s.streaming_warm_pool_hits_total,
            streaming_warm_pool_misses_total: s.streaming_warm_pool_misses_total,
            streaming_warm_pool_size,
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
        false,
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
        s.record_flow_outcome(false);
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
    let flow_gen = {
        let mut s = state.lock().await;
        s.active_flows += 1;
        s.total_flows += 1;
        s.socks5_flows += 1;
        *s.per_path_active.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        *s.per_path_total.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        s.reset_generation
    };

    let is_phone_path = state.lock().await.is_path_limited_data(&selected_path);
    let (tx_bytes, rx_bytes, remote_error) = relay_bidirectional_data_with_metrics(
        client,
        bound_socket,
        Some(RelayMetricsContext {
            state: Arc::clone(&state),
            path_id: selected_path.path_id.clone(),
            is_phone_path,
            idle_timeout: config.idle_timeout,
        }),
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
        let stream_ok = !remote_error && !(tx_bytes > 0 && rx_bytes == 0);
        s.record_flow_outcome_for_gen(flow_gen, !remote_error);
        let now = Instant::now();
        s.record_path_outcome_at(&selected_path.path_id, stream_ok, now);
        if !stream_ok || connect_ms >= STREAMING_STALL_CONNECT_THRESHOLD_MS {
            s.record_path_stall_at(&selected_path.path_id, now);
        }
        if !stream_ok && s.usage_profile == UsageProfile::Streaming {
            s.evict_streaming_path(&selected_path.path_id);
        }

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
            success: !remote_error && (rx_bytes > 0 || tx_bytes > 0),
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

    // Inspect headers for explicit interface-pinning directive, bulk exemption, or optional workload hint
    let mut pinned_if_index = None;
    let mut workload_hint_bytes: Option<u64> = None;
    let mut bulk_exempt = false;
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
        } else if lower.starts_with("x-multinet-bulk:") {
            if let Some(val) = line.split(':').nth(1) {
                let v = val.trim();
                bulk_exempt = v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes");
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
        bulk_exempt,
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
        s.record_flow_outcome(false);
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
    let flow_gen = {
        let mut s = state.lock().await;
        s.active_flows += 1;
        s.total_flows += 1;
        s.http_connect_flows += 1;
        *s.per_path_active.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        *s.per_path_total.entry(selected_path.path_id.clone()).or_insert(0) += 1;
        s.reset_generation
    };

    let is_phone_path = state.lock().await.is_path_limited_data(&selected_path);
    let (tx_bytes, rx_bytes, remote_error) = relay_bidirectional_data_with_metrics(
        client,
        bound_socket,
        Some(RelayMetricsContext {
            state: Arc::clone(&state),
            path_id: selected_path.path_id.clone(),
            is_phone_path,
            idle_timeout: config.idle_timeout,
        }),
    )
    .await;
    let completed_at_ms = crate::wan_registry::current_time_ms();
    let transfer_ms = transfer_instant.elapsed().as_secs_f64() * 1000.0;

    {
        let mut s = state.lock().await;
        s.active_flows = s.active_flows.saturating_sub(1);
        s.total_tx_bytes = s.total_tx_bytes.saturating_add(tx_bytes);
        s.total_rx_bytes = s.total_rx_bytes.saturating_add(rx_bytes);
        let stream_ok = !remote_error && !(tx_bytes > 0 && rx_bytes == 0);
        s.record_flow_outcome_for_gen(flow_gen, !remote_error);
        let now = Instant::now();
        s.record_path_outcome_at(&selected_path.path_id, stream_ok, now);
        if !stream_ok || connect_ms >= STREAMING_STALL_CONNECT_THRESHOLD_MS {
            s.record_path_stall_at(&selected_path.path_id, now);
        }
        if !stream_ok && s.usage_profile == UsageProfile::Streaming {
            s.evict_streaming_path(&selected_path.path_id);
        }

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
            success: !remote_error && (rx_bytes > 0 || tx_bytes > 0),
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

#[allow(clippy::too_many_arguments)]
async fn dispatch_outbound_connection(
    flow_id: u64,
    protocol: &str,
    target_dest: &str,
    registry: &Arc<Mutex<WanPathRegistry>>,
    state: &Arc<Mutex<ProxyState>>,
    timeout: Duration,
    pinned_if_index: Option<u32>,
    workload_hint_bytes: Option<u64>,
    bulk_exempt: bool,
) -> Result<(WanPathRecord, TcpStream, bool), String> {
    let total_start = Instant::now();

    let target_host = extract_target_host(target_dest);

    // 1. Select the best healthy physical WAN (either explicitly pinned or adaptive/round-robin)
    let (selected_path, fallback_path, streaming_mode, phone_blocked_100) = if let Some(target_idx) = pinned_if_index {
        let reg = registry.lock().await;
        let mut s = state.lock().await;
        let found = reg.list_paths().into_iter().find(|p| p.interface_index == target_idx);
        match found {
            Some(p) => {
                s.note_dispatch(flow_id, &p, workload_hint_bytes);
                (p, None, false, false)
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

        let candidate_paths: Vec<WanPathRecord> = if !healthy_paths.is_empty() {
            healthy_paths
        } else {
            // Fall back only to non-unhealthy available eligible paths if all remaining had transient fails >= 3
            reg.list_paths()
                .into_iter()
                .filter(|p| p.is_eligible && p.available && p.state != PathHealth::Unhealthy)
                .collect()
        };

        if candidate_paths.is_empty() {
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
            s.record_flow_outcome(false);
            return Err(err_msg);
        }

        let selected_candidates: Vec<WanPathRecord> =
            if let Some((ref primary_id, ref secondary_id)) = s.selected_link_ids {
                let matched: Vec<WanPathRecord> = candidate_paths
                    .iter()
                    .filter(|p| p.interface_id == *primary_id || p.interface_id == *secondary_id)
                    .cloned()
                    .collect();
                if !matched.is_empty() {
                    matched
                } else {
                    candidate_paths
                }
            } else {
                candidate_paths
            };

        // NM-08.R1 Bypass List ("Safe sites use Wi-Fi only") & Metered Data Cap enforcement.
        let is_bypass_domain = target_host.is_some_and(|host| {
            matches_bypass_domain(
                host,
                s.reliability.safe_sites_wifi_only,
                &s.reliability.custom_bypass_domains,
            )
        });
        let (_, _, phone_blocked_100) = s.phone_usage_status();
        let filtered_paths: Vec<WanPathRecord> = selected_candidates
            .into_iter()
            .filter(|p| {
                let is_limited = s.is_path_limited_data(p);
                !(is_limited && (is_bypass_domain || phone_blocked_100))
            })
            .collect();

        if filtered_paths.is_empty() {
            let err_msg = if is_bypass_domain {
                format!(
                    "Safe-site bypass rule keeps {} on Wi-Fi only, and no Wi-Fi/wired path is available",
                    target_dest
                )
            } else {
                "Phone data limit reached (100%); phone link stopped and no Wi-Fi/wired path is available".to_string()
            };
            s.record_flow_outcome(false);
            return Err(err_msg);
        }
        if is_bypass_domain {
            s.bypass_routed_flows = s.bypass_routed_flows.saturating_add(1);
        }

        let (sel, fb) = s.select_path_for_target_with_bulk(
            &filtered_paths,
            workload_hint_bytes,
            target_host,
            bulk_exempt,
        );
        let is_streaming = s.usage_profile == UsageProfile::Streaming;
        s.note_dispatch_for_target(flow_id, &sel, workload_hint_bytes, target_host);
        if is_streaming {
            if let Some(pooled) = s.pop_warm_socket_at(&sel.path_id, target_dest, Instant::now()) {
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&sel.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                s.streaming_warm_pool_hits_total = s.streaming_warm_pool_hits_total.saturating_add(1);
                s.path_consecutive_failures.insert(sel.path_id.clone(), 0);
                s.record_host_sticky_target(target_host, &sel.path_id);
                let total_dur = total_start.elapsed().as_secs_f64() * 1000.0;
                let pooled_addr = pooled.stream.peer_addr().ok();
                let if_verified = pooled.getsockopt_readback == Some(sel.interface_index)
                    || !cfg!(windows)
                    || sel.interface_index == 0
                    || pooled_addr.is_some_and(|a| a.ip().is_loopback());
                let diag = FlowDiagnosticRecord {
                    flow_id,
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    protocol: protocol.to_string(),
                    target_dest: target_dest.to_string(),
                    resolved_ip: pooled_addr,
                    selected_path_id: Some(sel.path_id.clone()),
                    selected_interface_name: Some(sel.interface_name.clone()),
                    selected_if_index: Some(sel.interface_index),
                    local_ip: Some(sel.local_ip),
                    socket_bind_result: format!("Warm pool hit ({})", pooled.bind_result),
                    setsockopt_result: pooled.setsockopt_result,
                    getsockopt_readback: pooled.getsockopt_readback,
                    raw_os_error: None,
                    io_error: None,
                    connect_latency_ms: 0.0,
                    total_attempt_duration_ms: total_dur,
                    failover_attempted: false,
                    failover_outcome: None,
                    success: true,
                };
                s.record_flow_diagnostic(diag);
                return Ok((sel, pooled.stream, if_verified));
            }
            s.streaming_warm_pool_misses_total = s.streaming_warm_pool_misses_total.saturating_add(1);
        }
        (sel, fb, is_streaming, phone_blocked_100)
    };

    let target_addr = match resolve_target_socket_addr(target_dest, selected_path.local_ip.is_ipv4()).await {
        Ok(addr) => addr,
        Err(e) => {
            let mut s = state.lock().await;
            s.release_domain_flow(flow_id);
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

    // 2. Attempt connection over selected physical path (or staggered connect race in Streaming mode)
    let primary_timeout = if fallback_path.is_some() {
        timeout.min(Duration::from_millis(2500))
    } else {
        timeout
    };

    if streaming_mode {
        if let Some(fb) = fallback_path.clone() {
            let fb_addr = if fb.local_ip.is_ipv4() == selected_path.local_ip.is_ipv4() {
                target_addr
            } else {
                resolve_target_socket_addr(target_dest, fb.local_ip.is_ipv4())
                    .await
                    .unwrap_or(target_addr)
            };
            let race_res = connect_streaming_race(
                flow_id,
                protocol,
                target_dest,
                target_host,
                selected_path.clone(),
                target_addr,
                fb,
                fb_addr,
                primary_timeout,
                timeout,
                total_start,
                workload_hint_bytes,
                state,
            )
            .await;
            if let Ok((ref winner_path, _, _)) = race_res {
                let winner_limited = state.lock().await.is_path_limited_data(winner_path);
                if !phone_blocked_100 || !winner_limited {
                    schedule_warm_pool_refill(
                        flow_id,
                        protocol.to_string(),
                        winner_path.clone(),
                        target_dest.to_string(),
                        if winner_path.path_id == selected_path.path_id { target_addr } else { fb_addr },
                        timeout.min(Duration::from_millis(2500)),
                        Arc::clone(state),
                    );
                }
            }
            return race_res;
        }
    }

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
            let selected_limited = s.is_path_limited_data(&selected_path);
            drop(s);
            if streaming_mode && (!phone_blocked_100 || !selected_limited) {
                schedule_warm_pool_refill(
                    flow_id,
                    protocol.to_string(),
                    selected_path.clone(),
                    target_dest.to_string(),
                    target_addr,
                    timeout.min(Duration::from_millis(2500)),
                    Arc::clone(state),
                );
            }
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
                        s.release_domain_flow(flow_id);
                        s.record_flow_outcome(false);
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
                s.release_domain_flow(flow_id);
                s.record_flow_outcome(false);
                Err(format!("Primary path {} failed and no healthy fallback WAN available: {primary_err}", selected_path.interface_name))
            }
        }
    }
}

/// Spawns a best-effort background TCP pre-connect (zero application bytes sent) to replenish the
/// bounded Streaming warm pool for the same `(path_id, target_dest)`.
fn schedule_warm_pool_refill(
    flow_id: u64,
    protocol: String,
    path: WanPathRecord,
    target_dest: String,
    target_addr: SocketAddr,
    timeout: Duration,
    state: Arc<Mutex<ProxyState>>,
) {
    tokio::spawn(async move {
        {
            let mut s = state.lock().await;
            s.prune_warm_pool_at(Instant::now());
            if s.usage_profile != UsageProfile::Streaming
                || s.warm_pool_key_len(&path.path_id, &target_dest) >= STREAMING_WARM_POOL_MAX_PER_KEY
                || s.warm_pool_total_len() >= STREAMING_WARM_POOL_MAX_TOTAL
            {
                return;
            }
        }
        if let Ok(details) = connect_pinned_tcp_socket(flow_id, &protocol, &path, target_addr, timeout).await {
            let mut s = state.lock().await;
            if s.usage_profile == UsageProfile::Streaming {
                s.insert_warm_socket_at(
                    &path.path_id,
                    &target_dest,
                    WarmPooledSocket {
                        stream: details.stream,
                        created_at: Instant::now(),
                        bind_result: details.bind_result,
                        setsockopt_result: details.setsockopt_result,
                        getsockopt_readback: details.getsockopt_readback,
                    },
                    Instant::now(),
                );
            }
        }
    });
}

#[allow(clippy::too_many_arguments)]
async fn finalize_streaming_connect_success(
    flow_id: u64,
    protocol: &str,
    target_dest: &str,
    target_host: Option<&str>,
    winner_path: &WanPathRecord,
    winner_addr: SocketAddr,
    details: SocketConnectDetails,
    bind_label: String,
    failover_attempted: bool,
    failover_outcome: Option<String>,
    failover_record: Option<FailoverRecord>,
    total_dur_ms: f64,
    loser_pending_release: Option<(&str, u64)>,
    state: &Arc<Mutex<ProxyState>>,
) -> (WanPathRecord, TcpStream, bool) {
    let mut s = state.lock().await;
    if let Some((loser_id, hint)) = loser_pending_release {
        let pending = s.per_path_pending_hint_bytes.entry(loser_id.to_string()).or_insert(0);
        *pending = pending.saturating_sub(hint);
        *s.per_path_pending_hint_bytes.entry(winner_path.path_id.clone()).or_insert(0) += hint;
    }
    s.path_consecutive_failures.insert(winner_path.path_id.clone(), 0);
    s.record_connect_rtt(&winner_path.path_id, details.connect_latency_ms);
    s.record_host_sticky_target(target_host, &winner_path.path_id);
    if let Some(record) = failover_record {
        s.failover_records.push(record);
    }
    let verified = details.getsockopt_readback == Some(winner_path.interface_index)
        || !cfg!(windows)
        || winner_path.interface_index == 0
        || winner_addr.ip().is_loopback();
    s.record_flow_diagnostic(FlowDiagnosticRecord {
        flow_id,
        timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
        protocol: protocol.to_string(),
        target_dest: target_dest.to_string(),
        resolved_ip: Some(winner_addr),
        selected_path_id: Some(winner_path.path_id.clone()),
        selected_interface_name: Some(winner_path.interface_name.clone()),
        selected_if_index: Some(winner_path.interface_index),
        local_ip: Some(winner_path.local_ip),
        socket_bind_result: bind_label,
        setsockopt_result: details.setsockopt_result,
        getsockopt_readback: details.getsockopt_readback,
        raw_os_error: None,
        io_error: None,
        connect_latency_ms: details.connect_latency_ms,
        total_attempt_duration_ms: total_dur_ms,
        failover_attempted,
        failover_outcome,
        success: true,
    });
    (winner_path.clone(), details.stream, verified)
}

/// Staggered TCP connect racing (`UsageProfile::Streaming`):
/// starts `primary_path` first; if still pending after `STREAMING_CONNECT_RACE_STAGGER_MS`, starts
/// `fallback_path` concurrently and adopts whichever succeeds first, cancelling the slower connect
/// without ever producing duplicate application requests.
#[allow(clippy::too_many_arguments)]
async fn connect_streaming_race(
    flow_id: u64,
    protocol: &str,
    target_dest: &str,
    target_host: Option<&str>,
    primary_path: WanPathRecord,
    primary_addr: SocketAddr,
    fallback_path: WanPathRecord,
    fallback_addr: SocketAddr,
    primary_timeout: Duration,
    fallback_timeout: Duration,
    total_start: Instant,
    workload_hint_bytes: Option<u64>,
    state: &Arc<Mutex<ProxyState>>,
) -> Result<(WanPathRecord, TcpStream, bool), String> {
    let p_clone = primary_path.clone();
    let p_fut = connect_pinned_tcp_socket(flow_id, protocol, &p_clone, primary_addr, primary_timeout);
    tokio::pin!(p_fut);

    let first_outcome = tokio::select! {
        res = &mut p_fut => Some(res),
        _ = tokio::time::sleep(Duration::from_millis(STREAMING_CONNECT_RACE_STAGGER_MS)) => None,
    };

    if let Some(Ok(details)) = first_outcome {
        {
            let mut s = state.lock().await;
            if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                *inflight = inflight.saturating_sub(1);
            }
        }
        let bind_label = details.bind_result.clone();
        return Ok(finalize_streaming_connect_success(
            flow_id,
            protocol,
            target_dest,
            target_host,
            &primary_path,
            primary_addr,
            details,
            bind_label,
            false,
            None,
            None,
            total_start.elapsed().as_secs_f64() * 1000.0,
            None,
            state,
        ).await);
    }

    if let Some(Err((primary_err, primary_raw_os, primary_latency))) = first_outcome {
        {
            let mut s = state.lock().await;
            if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                *inflight = inflight.saturating_sub(1);
            }
            if let Some(hint) = workload_hint_bytes {
                let pending = s.per_path_pending_hint_bytes.entry(primary_path.path_id.clone()).or_insert(0);
                *pending = pending.saturating_sub(hint);
            }
            let c = s.path_consecutive_failures.entry(primary_path.path_id.clone()).or_insert(0);
            *c = c.saturating_add(1);
            s.record_path_stall_at(&primary_path.path_id, Instant::now());
            s.record_path_outcome_at(&primary_path.path_id, false, Instant::now());
            *s.per_path_inflight_connects.entry(fallback_path.path_id.clone()).or_insert(0) += 1;
            if let Some(hint) = workload_hint_bytes {
                *s.per_path_pending_hint_bytes.entry(fallback_path.path_id.clone()).or_insert(0) += hint;
            }
        }
        let fail_record = FailoverRecord {
            timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
            failed_path_id: primary_path.path_id.clone(),
            failed_adapter_name: primary_path.interface_name.clone(),
            fallback_path_id: fallback_path.path_id.clone(),
            fallback_adapter_name: fallback_path.interface_name.clone(),
            detection_latency_ms: primary_latency,
            reason: format!("Streaming primary connect failed: {primary_err}"),
        };
        return match connect_pinned_tcp_socket(flow_id, protocol, &fallback_path, fallback_addr, fallback_timeout).await {
            Ok(fb_details) => {
                {
                    let mut s = state.lock().await;
                    if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                        *inflight = inflight.saturating_sub(1);
                    }
                }
                let bind_label = fb_details.bind_result.clone();
                Ok(finalize_streaming_connect_success(
                    flow_id,
                    protocol,
                    target_dest,
                    target_host,
                    &fallback_path,
                    fallback_addr,
                    fb_details,
                    bind_label,
                    true,
                    Some(format!("Recovered via Streaming fallback {}", fallback_path.interface_name)),
                    Some(fail_record),
                    total_start.elapsed().as_secs_f64() * 1000.0,
                    None,
                    state,
                ).await)
            }
            Err((fb_err, fb_raw_os, fb_latency)) => {
                let mut s = state.lock().await;
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                if let Some(hint) = workload_hint_bytes {
                    let pending = s.per_path_pending_hint_bytes.entry(fallback_path.path_id.clone()).or_insert(0);
                    *pending = pending.saturating_sub(hint);
                }
                let c = s.path_consecutive_failures.entry(fallback_path.path_id.clone()).or_insert(0);
                *c = c.saturating_add(1);
                s.failover_records.push(fail_record);
                s.release_domain_flow(flow_id);
                s.record_flow_outcome(false);
                s.record_path_outcome_at(&fallback_path.path_id, false, Instant::now());
                s.record_flow_diagnostic(FlowDiagnosticRecord {
                    flow_id,
                    timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                    protocol: protocol.to_string(),
                    target_dest: target_dest.to_string(),
                    resolved_ip: Some(fallback_addr),
                    selected_path_id: Some(fallback_path.path_id.clone()),
                    selected_interface_name: Some(fallback_path.interface_name.clone()),
                    selected_if_index: Some(fallback_path.interface_index),
                    local_ip: Some(fallback_path.local_ip),
                    socket_bind_result: "Fallback connect failed".to_string(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                    raw_os_error: fb_raw_os.or(primary_raw_os),
                    io_error: Some(format!("Primary: {primary_err}; Fallback: {fb_err}")),
                    connect_latency_ms: fb_latency,
                    total_attempt_duration_ms: total_start.elapsed().as_secs_f64() * 1000.0,
                    failover_attempted: true,
                    failover_outcome: Some(format!("Failed on fallback {}: {fb_err}", fallback_path.interface_name)),
                    success: false,
                });
                Err(format!("Both primary ({primary_err}) and fallback ({fb_err}) failed"))
            }
        };
    }

    // Stagger timer expired while primary is still connecting: launch fallback concurrently and race.
    {
        let mut s = state.lock().await;
        s.streaming_connect_races_total = s.streaming_connect_races_total.saturating_add(1);
        *s.per_path_inflight_connects.entry(fallback_path.path_id.clone()).or_insert(0) += 1;
    }

    let fb_clone = fallback_path.clone();
    let fb_fut = connect_pinned_tcp_socket(flow_id, protocol, &fb_clone, fallback_addr, fallback_timeout);
    tokio::pin!(fb_fut);

    enum RaceWinner {
        Primary(Result<SocketConnectDetails, (String, Option<i32>, f64)>),
        Fallback(Result<SocketConnectDetails, (String, Option<i32>, f64)>),
    }

    let first_leg = tokio::select! {
        res = &mut p_fut => RaceWinner::Primary(res),
        res = &mut fb_fut => RaceWinner::Fallback(res),
    };

    match first_leg {
        RaceWinner::Primary(Ok(details)) => {
            {
                let mut s = state.lock().await;
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
            }
            let bind_label = format!("Race primary won ({})", details.bind_result);
            Ok(finalize_streaming_connect_success(
                flow_id,
                protocol,
                target_dest,
                target_host,
                &primary_path,
                primary_addr,
                details,
                bind_label,
                false,
                None,
                None,
                total_start.elapsed().as_secs_f64() * 1000.0,
                None,
                state,
            ).await)
        }
        RaceWinner::Fallback(Ok(fb_details)) => {
            let detection_ms = total_start.elapsed().as_secs_f64() * 1000.0;
            {
                let mut s = state.lock().await;
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                s.streaming_connect_race_fallback_wins = s.streaming_connect_race_fallback_wins.saturating_add(1);
                s.record_path_stall_at(&primary_path.path_id, Instant::now());
            }
            let fail_record = FailoverRecord {
                timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                failed_path_id: primary_path.path_id.clone(),
                failed_adapter_name: primary_path.interface_name.clone(),
                fallback_path_id: fallback_path.path_id.clone(),
                fallback_adapter_name: fallback_path.interface_name.clone(),
                detection_latency_ms: detection_ms,
                reason: "Streaming connect race won by faster fallback".to_string(),
            };
            let bind_label = format!("Race fallback won ({})", fb_details.bind_result);
            Ok(finalize_streaming_connect_success(
                flow_id,
                protocol,
                target_dest,
                target_host,
                &fallback_path,
                fallback_addr,
                fb_details,
                bind_label,
                true,
                Some(format!("Race won by fallback {}", fallback_path.interface_name)),
                Some(fail_record),
                detection_ms,
                workload_hint_bytes.map(|h| (primary_path.path_id.as_str(), h)),
                state,
            ).await)
        }
        RaceWinner::Primary(Err((primary_err, _primary_raw_os, primary_latency))) => {
            {
                let mut s = state.lock().await;
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                let c = s.path_consecutive_failures.entry(primary_path.path_id.clone()).or_insert(0);
                *c = c.saturating_add(1);
                s.record_path_stall_at(&primary_path.path_id, Instant::now());
                s.record_path_outcome_at(&primary_path.path_id, false, Instant::now());
            }
            match fb_fut.await {
                Ok(fb_details) => {
                    {
                        let mut s = state.lock().await;
                        if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                            *inflight = inflight.saturating_sub(1);
                        }
                        s.streaming_connect_race_fallback_wins = s.streaming_connect_race_fallback_wins.saturating_add(1);
                    }
                    let fail_record = FailoverRecord {
                        timestamp_ms: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as u64,
                        failed_path_id: primary_path.path_id.clone(),
                        failed_adapter_name: primary_path.interface_name.clone(),
                        fallback_path_id: fallback_path.path_id.clone(),
                        fallback_adapter_name: fallback_path.interface_name.clone(),
                        detection_latency_ms: primary_latency,
                        reason: format!("Race primary errored: {primary_err}"),
                    };
                    let bind_label = fb_details.bind_result.clone();
                    Ok(finalize_streaming_connect_success(
                        flow_id,
                        protocol,
                        target_dest,
                        target_host,
                        &fallback_path,
                        fallback_addr,
                        fb_details,
                        bind_label,
                        true,
                        Some(format!("Recovered via fallback {}", fallback_path.interface_name)),
                        Some(fail_record),
                        total_start.elapsed().as_secs_f64() * 1000.0,
                        workload_hint_bytes.map(|h| (primary_path.path_id.as_str(), h)),
                        state,
                    ).await)
                }
                Err((fb_err, _, _)) => {
                    let mut s = state.lock().await;
                    if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                        *inflight = inflight.saturating_sub(1);
                    }
                    if let Some(hint) = workload_hint_bytes {
                        let pending = s.per_path_pending_hint_bytes.entry(primary_path.path_id.clone()).or_insert(0);
                        *pending = pending.saturating_sub(hint);
                    }
                    let c = s.path_consecutive_failures.entry(fallback_path.path_id.clone()).or_insert(0);
                    *c = c.saturating_add(1);
                    s.release_domain_flow(flow_id);
                    s.record_flow_outcome(false);
                    s.record_path_outcome_at(&fallback_path.path_id, false, Instant::now());
                    Err(format!("Both primary ({primary_err}) and fallback ({fb_err}) failed"))
                }
            }
        }
        RaceWinner::Fallback(Err((fb_err, _, _))) => {
            {
                let mut s = state.lock().await;
                if let Some(inflight) = s.per_path_inflight_connects.get_mut(&fallback_path.path_id) {
                    *inflight = inflight.saturating_sub(1);
                }
                let c = s.path_consecutive_failures.entry(fallback_path.path_id.clone()).or_insert(0);
                *c = c.saturating_add(1);
                s.record_path_outcome_at(&fallback_path.path_id, false, Instant::now());
            }
            match p_fut.await {
                Ok(details) => {
                    {
                        let mut s = state.lock().await;
                        if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                            *inflight = inflight.saturating_sub(1);
                        }
                    }
                    let bind_label = details.bind_result.clone();
                    Ok(finalize_streaming_connect_success(
                        flow_id,
                        protocol,
                        target_dest,
                        target_host,
                        &primary_path,
                        primary_addr,
                        details,
                        bind_label,
                        false,
                        None,
                        None,
                        total_start.elapsed().as_secs_f64() * 1000.0,
                        None,
                        state,
                    ).await)
                }
                Err((primary_err, _, _)) => {
                    let mut s = state.lock().await;
                    if let Some(inflight) = s.per_path_inflight_connects.get_mut(&primary_path.path_id) {
                        *inflight = inflight.saturating_sub(1);
                    }
                    if let Some(hint) = workload_hint_bytes {
                        let pending = s.per_path_pending_hint_bytes.entry(primary_path.path_id.clone()).or_insert(0);
                        *pending = pending.saturating_sub(hint);
                    }
                    let c = s.path_consecutive_failures.entry(primary_path.path_id.clone()).or_insert(0);
                    *c = c.saturating_add(1);
                    s.release_domain_flow(flow_id);
                    s.record_flow_outcome(false);
                    s.record_path_outcome_at(&primary_path.path_id, false, Instant::now());
                    Err(format!("Both primary ({primary_err}) and fallback ({fb_err}) failed"))
                }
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

struct RelayMetricsContext {
    state: Arc<Mutex<ProxyState>>,
    path_id: String,
    is_phone_path: bool,
    idle_timeout: Duration,
}

/// Transparently relays bidirectional stream data between client and remote target using fixed
/// 32 KiB streaming buffers (O(1) memory per flow), backpressure via `write_all`, an activity-resetting
/// idle timeout (so long transfers keep flowing without stalling), live phone byte accounting, and
/// periodic throughput EWMA sampling. Returns `(tx_bytes, rx_bytes, remote_error)`.
async fn relay_bidirectional_data_with_metrics(
    client: TcpStream,
    remote: TcpStream,
    metrics_ctx: Option<RelayMetricsContext>,
) -> (u64, u64, bool) {
    let relay_start = Instant::now();
    let (mut client_read, mut client_write) = client.into_split();
    let (mut remote_read, mut remote_write) = remote.into_split();
    let shared_window_bytes = if let Some(ref ctx) = metrics_ctx {
        ctx.state.lock().await.begin_path_relay(&ctx.path_id)
    } else {
        Arc::new(AtomicU64::new(0))
    };
    let track_phone = metrics_ctx.as_ref().is_some_and(|c| c.is_phone_path);
    let live_phone_bytes = Arc::new(AtomicU64::new(0));
    let last_activity_rel_ms = Arc::new(AtomicU64::new(0));
    let remote_error = Arc::new(AtomicBool::new(false));
    let idle_timeout = metrics_ctx
        .as_ref()
        .map(|c| c.idle_timeout)
        .unwrap_or(Duration::ZERO);

    let wb_tx = Arc::clone(&shared_window_bytes);
    let pb_tx = Arc::clone(&live_phone_bytes);
    let act_tx = Arc::clone(&last_activity_rel_ms);
    let rem_err_tx = Arc::clone(&remote_error);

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
                        rem_err_tx.store(true, Ordering::Relaxed);
                        break;
                    }
                    let u = n as u64;
                    total_tx = total_tx.saturating_add(u);
                    wb_tx.fetch_add(u, Ordering::Relaxed);
                    if track_phone {
                        pb_tx.fetch_add(u, Ordering::Relaxed);
                    }
                    act_tx.store(relay_start.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                Err(_) => break,
            }
        }
        total_tx
    });

    let wb_rx = Arc::clone(&shared_window_bytes);
    let pb_rx = Arc::clone(&live_phone_bytes);
    let act_rx = Arc::clone(&last_activity_rel_ms);
    let rem_err_rx = Arc::clone(&remote_error);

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
                    if track_phone {
                        pb_rx.fetch_add(u, Ordering::Relaxed);
                    }
                    act_rx.store(relay_start.elapsed().as_millis() as u64, Ordering::Relaxed);
                }
                Err(_) => {
                    rem_err_rx.store(true, Ordering::Relaxed);
                    break;
                }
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
            _ = ticker.tick(), if metrics_ctx.is_some() || !idle_timeout.is_zero() => {
                if let Some(ref ctx) = metrics_ctx {
                    let mut s = ctx.state.lock().await;
                    s.flush_path_window(&ctx.path_id, Duration::from_millis(220));
                    if ctx.is_phone_path {
                        let delta = live_phone_bytes.swap(0, Ordering::Relaxed);
                        s.record_phone_bytes(delta);
                    }
                }
                if !idle_timeout.is_zero() {
                    let idle_ms = (relay_start.elapsed().as_millis() as u64)
                        .saturating_sub(last_activity_rel_ms.load(Ordering::Relaxed));
                    if Duration::from_millis(idle_ms) >= idle_timeout {
                        debug!("Flow exceeded idle timeout {:?}; closing stalled relay cleanly", idle_timeout);
                        remote_error.store(true, Ordering::Relaxed);
                        if !tx_done {
                            client_to_remote.abort();
                        }
                        if !rx_done {
                            remote_to_client.abort();
                        }
                        break;
                    }
                }
            }
        }
    }

    if let Some(ctx) = metrics_ctx {
        let mut s = ctx.state.lock().await;
        if ctx.is_phone_path {
            let rem = live_phone_bytes.swap(0, Ordering::Relaxed);
            s.record_phone_bytes(rem);
        }
        s.end_path_relay(&ctx.path_id);
    }

    (final_tx, final_rx, remote_error.load(Ordering::Relaxed))
}

const HEALTH_PROBE_TARGETS: [&str; 2] = ["1.1.1.1:443", "8.8.8.8:443"];
const HEALTH_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const NEW_PATH_PROBE_GRACE: Duration = Duration::from_secs(10);
const NEW_PATH_PROBE_RETRY_INTERVAL: Duration = Duration::from_secs(2);

async fn probe_targets_any_success<F, Fut>(
    targets: &[SocketAddr],
    mut attempt_fn: F,
) -> Result<f64, String>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<f64, String>>,
{
    let mut last_err = String::from("no probe targets configured");
    for &target in targets {
        match attempt_fn(target).await {
            Ok(rtt_ms) => return Ok(rtt_ms),
            Err(err) => last_err = err,
        }
    }
    Err(last_err)
}

async fn probe_path_with_grace<F, Fut>(
    targets: &[SocketAddr],
    first_seen: Instant,
    grace_duration: Duration,
    retry_interval: Duration,
    mut attempt_fn: F,
) -> Result<f64, String>
where
    F: FnMut(SocketAddr) -> Fut,
    Fut: std::future::Future<Output = Result<f64, String>>,
{
    loop {
        match probe_targets_any_success(targets, &mut attempt_fn).await {
            Ok(rtt_ms) => return Ok(rtt_ms),
            Err(err) => {
                let elapsed = first_seen.elapsed();
                if elapsed >= grace_duration || retry_interval.is_zero() {
                    return Err(err);
                }
                let remaining = grace_duration.saturating_sub(elapsed);
                tokio::time::sleep(retry_interval.min(remaining)).await;
            }
        }
    }
}

/// Active WAN Health Probing & Maintenance:
/// Periodically evaluates physical adapter health via strict physical interface-pinned TCP 443 sockets.
/// - Probes multiple external targets (`1.1.1.1:443`, `8.8.8.8:443`); any one success counts.
/// - Newly-Up adapters receive a 10-second grace window with retries before being marked unavailable.
/// - Two consecutive failed probe cycles withdraw an established path (available = false, state = Unhealthy).
/// - Two consecutive successful probe cycles are strictly required before re-introducing an Unhealthy path (available = true, state = Healthy).
/// - Never passively marks an adapter healthy just because its link is UP or DHCP assigned a gateway.
async fn run_health_maintenance(
    registry: &Arc<Mutex<WanPathRegistry>>,
    state: &Arc<Mutex<ProxyState>>,
) {
    let classified = match interface_discovery::discover_interfaces_classified() {
        Ok(list) => list,
        Err(_) => return,
    };
    let ifaces: Vec<network_core::NetworkInterface> =
        classified.iter().map(|(i, _)| i.clone()).collect();
    let overrides_snapshot = state.lock().await.metered_overrides.clone();

    let (paths_to_probe, removed_or_changed_ids) = {
        let mut reg = registry.lock().await;
        let prev_ips: HashMap<String, IpAddr> = reg
            .list_paths()
            .into_iter()
            .map(|p| (p.path_id.clone(), p.local_ip))
            .collect();
        reg.prune_stale_interfaces(&ifaces);
        for (iface, meta) in &classified {
            reg.register_interface_with_metadata(
                iface,
                meta.category,
                meta.os_metered,
                &overrides_snapshot,
            );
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

    let probe_targets: Vec<SocketAddr> = HEALTH_PROBE_TARGETS
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();

    let mut non_loopback_probes = Vec::new();
    {
        let mut s = state.lock().await;
        for path in paths_to_probe {
            if !path.is_eligible || path.policy == crate::wan_registry::WanPolicy::Never {
                continue;
            }
            if path.interface_index == 0 || path.local_ip.is_loopback() {
                s.path_consecutive_failures.insert(path.path_id.clone(), 0);
                s.path_consecutive_successes.insert(path.path_id.clone(), 2);
                let mut reg = registry.lock().await;
                if let Some(p) = reg.find_by_interface_index_mut(path.interface_index) {
                    p.available = true;
                    p.state = crate::path_manager::PathHealth::Healthy;
                }
                continue;
            }
            let first_seen = *s
                .path_first_seen
                .entry(path.path_id.clone())
                .or_insert_with(Instant::now);
            non_loopback_probes.push((path, first_seen));
        }
    }

    let mut join_set = tokio::task::JoinSet::new();
    for (path, first_seen) in non_loopback_probes {
        let targets = probe_targets.clone();
        join_set.spawn(async move {
            let outcome = probe_path_with_grace(
                &targets,
                first_seen,
                NEW_PATH_PROBE_GRACE,
                NEW_PATH_PROBE_RETRY_INTERVAL,
                |target| {
                    let p_clone = path.clone();
                    async move {
                        match connect_pinned_tcp_socket(
                            0,
                            "HEALTH_PROBE",
                            &p_clone,
                            target,
                            HEALTH_PROBE_TIMEOUT,
                        )
                        .await
                        {
                            Ok(details) => {
                                let rtt = details.connect_latency_ms;
                                drop(details.stream);
                                Ok(rtt)
                            }
                            Err((err_msg, _, _)) => Err(err_msg),
                        }
                    }
                },
            )
            .await;
            (path, first_seen, outcome)
        });
    }

    while let Some(joined) = join_set.join_next().await {
        let Ok((path, first_seen, outcome)) = joined else {
            continue;
        };
        match outcome {
            Ok(probe_rtt_ms) => {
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
            }
            Err(last_err) => {
                let mut s = state.lock().await;
                s.path_consecutive_successes.insert(path.path_id.clone(), 0);
                let fails = {
                    let entry = s.path_consecutive_failures.entry(path.path_id.clone()).or_insert(0);
                    *entry = entry.saturating_add(1);
                    *entry
                };
                s.path_last_error.insert(path.path_id.clone(), last_err.clone());
                drop(s);

                let grace_expired = first_seen.elapsed() >= NEW_PATH_PROBE_GRACE;
                let mut reg = registry.lock().await;
                if let Some(p) = reg.find_by_interface_index_mut(path.interface_index) {
                    if fails >= 2 || (!p.available && grace_expired) {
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

    #[test]
    fn r1_session_affinity_pins_same_domain_repins_on_dead_and_spreads_across_different_domains() {
        assert_eq!(extract_registrable_domain("cdn1.video.example.com:443"), "example.com");
        assert_eq!(extract_registrable_domain("netbanking.hdfcbank.co.in:443"), "hdfcbank.co.in");
        assert_eq!(extract_registrable_domain("192.168.1.10:8080"), "192.168.1.10");

        let mut s = ProxyState::new();
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 30.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        // Warm up both paths so cold-start probe is already complete.
        for _ in 0..3 {
            s.record_throughput_sample("wan-wifi", 4_000_000, Duration::from_secs(1)); // 32 Mbps
            s.record_throughput_sample("wan-usb", 2_000_000, Duration::from_secs(1));  // 16 Mbps
        }

        // First connection to *.example.com binds example.com to a path.
        let (first, _) = s.select_path_for_target(&paths, None, Some("img1.example.com:443"));
        // Even with load on that path and multiple subdomains, connections stay pinned within 5 min.
        s.per_path_active.insert(first.path_id.clone(), 4);
        for sub in ["api.example.com:443", "cdn2.example.com:443", "static.example.com:443"] {
            let (next, _) = s.select_path_for_target(&paths, None, Some(sub));
            assert_eq!(
                next.path_id, first.path_id,
                "same registrable domain ({sub}) must stick to pinned path"
            );
        }

        // Different domains must still be able to use the OTHER healthy link when the first is loaded!
        let mut seen_paths = std::collections::HashSet::new();
        seen_paths.insert(first.path_id.clone());
        for dom in ["alpha.com:443", "beta.org:443", "gamma.net:443", "delta.io:443"] {
            let (pick, _) = s.select_path_for_target(&paths, None, Some(dom));
            seen_paths.insert(pick.path_id);
        }
        assert_eq!(
            seen_paths.len(),
            2,
            "affinity must never block different domains from using both healthy paths"
        );

        // If pinned path dies / leaves healthy pool, same domain re-pins cleanly to live path.
        let live_only: Vec<WanPathRecord> = paths
            .iter()
            .filter(|p| p.path_id != first.path_id)
            .cloned()
            .collect();
        let (repinned, _) = s.select_path_for_target(&live_only, None, Some("api.example.com:443"));
        assert_ne!(repinned.path_id, first.path_id);

        // Once old path recovers later, new pin remains active for example.com.
        let (after_recovery, _) = s.select_path_for_target(&paths, None, Some("cdn9.example.com:443"));
        assert_eq!(after_recovery.path_id, repinned.path_id);
    }

    #[test]
    fn r1_never_worse_guard_pauses_on_slowdown_and_error_rate_and_auto_retries() {
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        // 1. Error rate > 2% trips Never-Worse Guard and pauses Boost onto best single link.
        let mut s = ProxyState::new();
        s.record_throughput_sample("wan-wifi", 4_500_000, Duration::from_secs(1)); // 36 Mbps
        s.record_throughput_sample("wan-usb", 1_500_000, Duration::from_secs(1));  // 12 Mbps
        for _ in 0..9 {
            s.record_flow_outcome(true);
        }
        assert!(!s.is_boost_paused_now());
        s.record_flow_outcome(false); // 1 / 10 = 10% > 2%
        assert!(s.is_boost_paused_now(), "10% failure rate must pause Boost");
        for i in 0..10 {
            let host = format!("site{i}.test:443");
            let (sel, _) = s.select_path_for_target(&paths, None, Some(&host));
            assert_eq!(sel.path_id, "wan-wifi", "paused Boost must route all flows to best single path");
        }

        // Once retry cooldown elapses, Boost automatically clears pause and resumes dual-path routing.
        s.boost_paused_until = Some(Instant::now() - Duration::from_secs(1));
        assert!(!s.is_boost_paused_now(), "expired cooldown must re-enable Boost automatically");

        // 2. Saturated dual-path throughput genuinely worse than 95% of best single peak across 3 hysteresis steps.
        let mut s2 = ProxyState::new();
        let now = Instant::now();
        s2.process_epoch = now - Duration::from_secs(300);
        // Seed healthy 40 Mbps baseline peak on Wi-Fi (>= 3 samples).
        for i in 0..3 {
            s2.record_throughput_sample_at(
                "wan-wifi",
                5_000_000,
                Duration::from_secs(1),
                now - Duration::from_secs(20 + i),
                4,
            );
        }
        s2.recent_combined_samples.clear();
        // Saturate 4 concurrent flows continuously across 10 active seconds with worse combined rate (20 + 8 = 28 < 38 Mbps),
        // spaced so hysteresis reaches >= 3 checks (at -5s, -3s, -1s).
        for sec_ago in [10u64, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0] {
            let t = now - Duration::from_secs(sec_ago);
            s2.record_throughput_sample_at("wan-wifi", 2_500_000, Duration::from_secs(1), t, 4);
            s2.record_throughput_sample_at("wan-usb", 1_000_000, Duration::from_secs(1), t, 4);
        }
        assert!(s2.is_boost_paused_now(), "sustained saturated regression must trigger pause");
        assert_eq!(
            s2.boost_pause_reason.as_deref(),
            Some("Boost paused: no gain right now")
        );
        assert!(!s2.boost_pause_log.is_empty());
    }

    #[test]
    fn r1b_smart_affinity_pins_first_n_then_spills_and_honors_off_strict_and_bulk_exempt() {
        let wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        let usb = test_path("wan-usb", "Ethernet 2", 30.0, PathHealth::Healthy, true);
        let paths = vec![wifi.clone(), usb.clone()];

        // 1. Default Smart mode (max 2 concurrent flows per domain):
        //    First 2 flows to same domain stick to initial path; flows 3..8 spill across Adaptive!
        let mut s = ProxyState::new();
        for _ in 0..3 {
            s.record_throughput_sample("wan-wifi", 4_000_000, Duration::from_secs(1)); // 32 Mbps
            s.record_throughput_sample("wan-usb", 2_000_000, Duration::from_secs(1));  // 16 Mbps
        }
        let mut first_two = Vec::new();
        for fid in 1..=2u64 {
            let (sel, _) = s.select_path_for_target_with_bulk(&paths, None, Some("cdn.bulk.com:443"), false);
            s.note_dispatch_for_target(fid, &sel, None, Some("cdn.bulk.com:443"));
            *s.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            first_two.push(sel.path_id);
        }
        assert_eq!(first_two[0], first_two[1], "first 2 concurrent flows must stay pinned in Smart mode");
        assert_eq!(s.active_domain_flows.get("bulk.com").copied(), Some(2));

        // Flows 3..=8 exceed N=2 so Smart delegates them to normal Adaptive -> both paths used!
        let mut all_picks = first_two.clone();
        for fid in 3..=8u64 {
            let (sel, _) = s.select_path_for_target_with_bulk(&paths, None, Some("cdn.bulk.com:443"), false);
            s.note_dispatch_for_target(fid, &sel, None, Some("cdn.bulk.com:443"));
            *s.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            all_picks.push(sel.path_id);
        }
        assert!(all_picks.iter().any(|id| id == "wan-wifi"));
        assert!(all_picks.iter().any(|id| id == "wan-usb"), "flows #3+ must spill to secondary link");

        // Releasing flows decrements active_domain_flows cleanly to zero.
        for fid in 1..=8u64 {
            s.release_domain_flow(fid);
        }
        assert!(s.active_domain_flows.is_empty());

        // 2. Bulk exemption flag (X-Multinet-Bulk: 1) bypasses affinity even for flows #1 and #2!
        s.per_path_active.clear();
        let mut bulk_picks = Vec::new();
        for fid in 10..=15u64 {
            let (sel, _) = s.select_path_for_target_with_bulk(&paths, None, Some("single.example.com:443"), true);
            s.note_dispatch_for_target(fid, &sel, None, Some("single.example.com:443"));
            *s.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            bulk_picks.push(sel.path_id);
        }
        assert!(bulk_picks.iter().any(|id| id == "wan-wifi"));
        assert!(bulk_picks.iter().any(|id| id == "wan-usb"), "bulk-exempt flows must use both links immediately");

        // 3. Strict mode pins ALL concurrent non-bulk flows to the same domain; Off mode never pins.
        let mut strict = ProxyState::new();
        strict.reliability.affinity_mode = AffinityMode::Strict;
        for _ in 0..3 {
            strict.record_throughput_sample("wan-wifi", 4_000_000, Duration::from_secs(1));
            strict.record_throughput_sample("wan-usb", 2_000_000, Duration::from_secs(1));
        }
        for fid in 1..=6u64 {
            let (sel, _) = strict.select_path_for_target_with_bulk(&paths, None, Some("strict.site:443"), false);
            strict.note_dispatch_for_target(fid, &sel, None, Some("strict.site:443"));
            *strict.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            assert_eq!(sel.path_id, "wan-wifi", "Strict must keep all 6 flows pinned");
        }

        let mut off = ProxyState::new();
        off.reliability.affinity_mode = AffinityMode::Off;
        for _ in 0..3 {
            off.record_throughput_sample("wan-wifi", 4_000_000, Duration::from_secs(1));
            off.record_throughput_sample("wan-usb", 2_000_000, Duration::from_secs(1));
        }
        let mut off_picks = std::collections::HashSet::new();
        for _fid in 1..=4u64 {
            let (sel, _) = off.select_path_for_target_with_bulk(&paths, None, Some("off.site:443"), false);
            *off.per_path_active.entry(sel.path_id.clone()).or_insert(0) += 1;
            off_picks.insert(sel.path_id);
        }
        assert_eq!(off_picks.len(), 2, "Off mode must not restrict concurrent flows");
        assert!(off.domain_affinity.is_empty());
    }

    #[test]
    fn r1b_never_worse_demand_awareness_hysteresis_and_max_pause_frequency() {
        let now = Instant::now();

        // A. Low-demand video-like traffic (1 active flow, bursty / low Mbps) NEVER pauses Boost.
        let mut low = ProxyState::new();
        low.process_epoch = now - Duration::from_secs(300);
        for i in 0..3 {
            low.record_throughput_sample_at("wan-wifi", 5_000_000, Duration::from_secs(1), now - Duration::from_secs(20 + i), 4);
        }
        low.recent_combined_samples.clear();
        for sec_ago in [8u64, 5, 2, 0] {
            let t = now - Duration::from_secs(sec_ago);
            low.record_throughput_sample_at("wan-wifi", 500_000, Duration::from_secs(1), t, 1);
            low.record_throughput_sample_at("wan-usb", 250_000, Duration::from_secs(1), t, 1);
        }
        assert!(!low.is_boost_paused_now(), "low-demand video pattern must NEVER trigger pause");
        assert_eq!(low.boost_pause_events_total, 0);

        // B. Wi-Fi +-30% RF fluctuation alone (40 Mbps oscillating 28 <-> 52 Mbps with +8 Mbps Eth2) NEVER pauses Boost.
        let mut fluct = ProxyState::new();
        fluct.process_epoch = now - Duration::from_secs(300);
        for i in 0..3 {
            fluct.record_throughput_sample_at("wan-wifi", 5_000_000, Duration::from_secs(1), now - Duration::from_secs(20 + i), 4);
        }
        fluct.recent_combined_samples.clear();
        let wifi_cycle_bytes = [3_500_000u64, 6_500_000, 3_500_000, 6_500_000, 3_500_000, 6_500_000, 3_500_000, 6_500_000];
        for (idx, wb) in wifi_cycle_bytes.iter().enumerate() {
            let t = now - Duration::from_secs((wifi_cycle_bytes.len() - idx) as u64);
            fluct.record_throughput_sample_at("wan-wifi", *wb, Duration::from_secs(1), t, 4);
            fluct.record_throughput_sample_at("wan-usb", 1_000_000, Duration::from_secs(1), t, 4);
        }
        assert!(!fluct.is_boost_paused_now(), "Wi-Fi +-30% fluctuation alone must NOT pause Boost");
        assert_eq!(fluct.boost_pause_events_total, 0);

        // C. Max pause frequency: no more than once per 2 minutes (120 s).
        let mut freq = ProxyState::new();
        freq.process_epoch = now - Duration::from_secs(500);
        for i in 0..3 {
            freq.record_throughput_sample_at("wan-wifi", 5_000_000, Duration::from_secs(1), now - Duration::from_secs(20 + i), 4);
        }
        freq.recent_combined_samples.clear();
        for sec_ago in [10u64, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0] {
            let t = now - Duration::from_secs(sec_ago);
            freq.record_throughput_sample_at("wan-wifi", 2_000_000, Duration::from_secs(1), t, 4);
            freq.record_throughput_sample_at("wan-usb", 500_000, Duration::from_secs(1), t, 4);
        }
        assert_eq!(freq.boost_pause_events_total, 1);

        // Simulate cooldown expiring only 30s after the first pause (< 120s max-frequency limit).
        freq.boost_paused_until = Some(now - Duration::from_secs(1));
        freq.last_boost_pause_at = Some(now - Duration::from_secs(30));
        assert!(!freq.is_boost_paused_now());
        for sec_ago in [10u64, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0] {
            let t = now - Duration::from_secs(sec_ago);
            freq.record_throughput_sample_at("wan-wifi", 2_000_000, Duration::from_secs(1), t, 4);
            freq.record_throughput_sample_at("wan-usb", 500_000, Duration::from_secs(1), t, 4);
        }
        assert_eq!(
            freq.boost_pause_events_total, 1,
            "second pause within 120 s must be suppressed by max pause frequency"
        );
        assert!(!freq.is_boost_paused_now());
    }

    #[tokio::test]
    async fn r1_bypass_list_keeps_safe_sites_on_wifi_only() {
        let mut wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        wifi.kind = network_core::InterfaceKind::Wifi;
        let mut usb = test_path("wan-usb", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        usb.is_metered = true;
        usb.interface_id = "Remote NDIS USB Tethering".into();

        assert!(!is_phone_tethered_path(&wifi));
        assert!(is_phone_tethered_path(&usb));
        assert!(matches_bypass_domain("netbanking.hdfcbank.com:443", true, &[]));
        assert!(matches_bypass_domain("accounts.google.com:443", true, &[]));
        assert!(matches_bypass_domain("store.steampowered.com:443", true, &[]));
        assert!(!matches_bypass_domain("speed.cloudflare.com:443", true, &[]));
        assert!(matches_bypass_domain(
            "portal.mycompany.internal:443",
            false,
            &["mycompany.internal".to_string()]
        ));

        let mut reg = WanPathRegistry::new();
        reg.insert_path_record(wifi.clone());
        reg.insert_path_record(usb.clone());
        let registry = Arc::new(Mutex::new(reg));

        let cfg = LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            auto_discovery: false,
            ..Default::default()
        };
        let server = LocalProxyServer::new(cfg, registry);

        // Even with USB loaded with huge fake speed and Wi-Fi heavily loaded, safe sites must exclude USB.
        server.seed_path_throughput_sample("wan-usb", 100_000_000.0).await;
        server.seed_path_throughput_sample("wan-wifi", 10_000_000.0).await;

        let filtered: Vec<WanPathRecord> = {
            let r = server.registry.lock().await;
            let s = server.state.lock().await;
            let is_bypass = matches_bypass_domain(
                "netbanking.hdfcbank.com:443",
                s.reliability.safe_sites_wifi_only,
                &s.reliability.custom_bypass_domains,
            );
            assert!(is_bypass);
            r.list_paths()
                .into_iter()
                .filter(|p| !(is_phone_tethered_path(p) && is_bypass))
                .collect()
        };
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].path_id, "wan-wifi");

        // Also test dispatch failure message when ONLY phone path exists for a safe site.
        let mut phone_only_reg = WanPathRegistry::new();
        phone_only_reg.insert_path_record(usb);
        let phone_only_server = LocalProxyServer::new(LocalProxyConfig::default(), Arc::new(Mutex::new(phone_only_reg)));
        let err = dispatch_outbound_connection(
            999,
            "HTTP CONNECT",
            "netbanking.hdfcbank.com:443",
            &phone_only_server.registry,
            &phone_only_server.state,
            Duration::from_secs(2),
            None,
            None,
            false,
        )
        .await
        .expect_err("safe site must never use phone link when no Wi-Fi/wired path exists");
        assert!(err.contains("Safe-site bypass"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn r1_phone_data_budget_warns_at_80_and_stops_phone_at_100() {
        let mut wifi = test_path("wan-wifi", "Wi-Fi", 20.0, PathHealth::Healthy, true);
        wifi.kind = network_core::InterfaceKind::Wifi;
        let mut usb = test_path("wan-usb", "Ethernet 2", 40.0, PathHealth::Healthy, true);
        usb.is_metered = true;

        let mut reg = WanPathRegistry::new();
        reg.insert_path_record(wifi);
        reg.insert_path_record(usb);
        let server = LocalProxyServer::new(
            LocalProxyConfig {
                auto_discovery: false,
                ..Default::default()
            },
            Arc::new(Mutex::new(reg)),
        );

        server
            .set_reliability_settings(ReliabilitySettings {
                phone_daily_limit_mib: 100,
                ..Default::default()
            })
            .await;

        // 80 MiB used out of 100 MiB -> warn at 80%, not blocked yet.
        server
            .seed_phone_data_usage(80 * 1_048_576, 80 * 1_048_576)
            .await;
        let t80 = server.snapshot_telemetry().await;
        assert!(t80.phone_warn_80);
        assert!(!t80.phone_blocked_100);
        assert!((t80.phone_usage_pct - 80.0).abs() < 0.01);

        // 100 MiB used out of 100 MiB -> blocked at 100%, only Wi-Fi stays eligible.
        server
            .seed_phone_data_usage(100 * 1_048_576, 100 * 1_048_576)
            .await;
        let t100 = server.snapshot_telemetry().await;
        assert!(t100.phone_warn_80);
        assert!(t100.phone_blocked_100);

        // Dispatch check: only wan-wifi can be selected once phone_blocked_100 is true.
        let mut s = server.state.lock().await;
        let blocked = s.phone_usage_status().2;
        assert!(blocked);
        let paths = server.registry.lock().await.list_paths();
        let allowed: Vec<WanPathRecord> = paths
            .into_iter()
            .filter(|p| !(is_phone_tethered_path(p) && blocked))
            .collect();
        assert_eq!(allowed.len(), 1);
        assert_eq!(allowed[0].path_id, "wan-wifi");
        let (sel, _) = s.select_path_for_target(&allowed, None, Some("example.com:443"));
        assert_eq!(sel.path_id, "wan-wifi");
        drop(s);

        // Reset clears counters cleanly.
        server.reset_phone_data_usage(true, true).await;
        let t_reset = server.snapshot_telemetry().await;
        assert_eq!(t_reset.phone_daily_used_bytes, 0);
        assert!(!t_reset.phone_warn_80);
        assert!(!t_reset.phone_blocked_100);
    }

    #[tokio::test]
    async fn r1_idle_timeout_allows_active_transfer_and_closes_stalled_connection() {
        // Case A: Active transfer sending periodic chunks longer than idle_timeout succeeds without stalling.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        let server_task = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut sock, _) = echo_listener.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });

        let proxy_state = Arc::new(Mutex::new(ProxyState::new()));

        // Active stream: 5 chunks spaced 100ms apart (500ms total > 350ms idle timeout).
        let client_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client_addr = client_listener.local_addr().unwrap();
        let active_client = tokio::spawn(async move {
            let mut stream = TcpStream::connect(client_addr).await.unwrap();
            let mut total = 0usize;
            for _ in 0..5 {
                stream.write_all(b"chunk_data_123456").await.unwrap();
                let mut rb = [0u8; 32];
                let n = stream.read(&mut rb).await.unwrap();
                total += n;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            total
        });
        let (proxy_client_a, _) = client_listener.accept().await.unwrap();
        let remote_a = TcpStream::connect(echo_addr).await.unwrap();
        let (tx_a, rx_a, err_a) = relay_bidirectional_data_with_metrics(
            proxy_client_a,
            remote_a,
            Some(RelayMetricsContext {
                state: Arc::clone(&proxy_state),
                path_id: "wan-wifi".into(),
                is_phone_path: false,
                idle_timeout: Duration::from_millis(350),
            }),
        )
        .await;
        let client_total = active_client.await.unwrap();
        assert_eq!(client_total, 85);
        assert_eq!(tx_a, 85);
        assert_eq!(rx_a, 85);
        assert!(!err_a, "active streaming connection must not trip idle timeout");

        // Case B: Completely silent connection is reaped right around idle_timeout (350ms).
        let stall_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stall_addr = stall_listener.local_addr().unwrap();
        let _idle_client = tokio::spawn(async move {
            let s = TcpStream::connect(stall_addr).await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(s);
        });
        let (proxy_client_b, _) = stall_listener.accept().await.unwrap();
        let remote_b = TcpStream::connect(echo_addr).await.unwrap();
        let start = Instant::now();
        let (_, _, err_b) = tokio::time::timeout(
            Duration::from_secs(2),
            relay_bidirectional_data_with_metrics(
                proxy_client_b,
                remote_b,
                Some(RelayMetricsContext {
                    state: Arc::clone(&proxy_state),
                    path_id: "wan-wifi".into(),
                    is_phone_path: false,
                    idle_timeout: Duration::from_millis(350),
                }),
            ),
        )
        .await
        .expect("stalled relay must close promptly at idle_timeout");
        assert!(err_b, "stalled connection closed by idle timeout must report remote_error=true");
        assert!(start.elapsed() >= Duration::from_millis(300));
        server_task.abort();
    }

    #[tokio::test]
    async fn x3_connect_racing_picks_first_success_and_cancels_loser() {
        // Reserve an unbound port where Windows TCP connect stalls ~2s before refusing, plus a live listener.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let live_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let accept_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accept_count_srv = Arc::clone(&accept_count);
        let srv = tokio::spawn(async move {
            while let Ok((mut s, _)) = live_listener.accept().await {
                accept_count_srv.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = [0u8; 64];
                    let _ = s.read(&mut buf).await;
                    let _ = s.write_all(b"OK_ONCE").await;
                });
            }
        });

        let state = Arc::new(Mutex::new(ProxyState::new()));
        let mut wifi = test_path("wan-wifi", "Wi-Fi", 10.0, PathHealth::Healthy, true);
        wifi.interface_index = 0;
        let mut eth = test_path("wan-eth2", "Ethernet 2", 30.0, PathHealth::Healthy, true);
        eth.interface_index = 0;

        {
            let mut s = state.lock().await;
            s.usage_profile = UsageProfile::Streaming;
            s.note_dispatch_for_target(7001, &wifi, None, Some("video.example.com"));
        }

        let started = Instant::now();
        let (winner, mut stream, _) = connect_streaming_race(
            7001,
            "HTTP CONNECT",
            "video.example.com:443",
            Some("video.example.com"),
            wifi.clone(),
            dead_addr,
            eth.clone(),
            live_addr,
            Duration::from_millis(1200),
            Duration::from_millis(1200),
            started,
            None,
            &state,
        )
        .await
        .expect("connect race must succeed on live fallback");

        let elapsed = started.elapsed();
        assert_eq!(winner.path_id, "wan-eth2", "fallback must win race over slow/stalled primary");
        assert!(
            elapsed < Duration::from_millis(600),
            "connect race should adopt staggered fallback well before 1200ms primary timeout (took {elapsed:?})"
        );

        stream.write_all(b"GET /seg HTTP/1.1\r\n\r\n").await.unwrap();
        let mut resp = [0u8; 16];
        let n = stream.read(&mut resp).await.unwrap();
        assert_eq!(&resp[..n], b"OK_ONCE");
        assert_eq!(
            accept_count.load(Ordering::Relaxed),
            1,
            "connect race must never duplicate application connections/requests"
        );

        let s = state.lock().await;
        assert_eq!(s.streaming_connect_races_total, 1);
        assert_eq!(s.streaming_connect_race_fallback_wins, 1);
        assert_eq!(s.per_path_inflight_connects.get("wan-wifi").copied().unwrap_or(0), 0);
        assert_eq!(s.per_path_inflight_connects.get("wan-eth2").copied().unwrap_or(0), 0);
        drop(s);
        srv.abort();
    }

    #[tokio::test]
    async fn x3_warm_pool_ttl_limits_and_dead_socket_eviction() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let mut peers = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                peers.push(sock);
                if peers.len() > 64 {
                    break;
                }
            }
        });

        let mut st = ProxyState::new();
        st.usage_profile = UsageProfile::Streaming;
        let now = Instant::now();

        // 1. Per-key cap = STREAMING_WARM_POOL_MAX_PER_KEY (2).
        for i in 0..3 {
            let sock = TcpStream::connect(addr).await.unwrap();
            let inserted = st.insert_warm_socket_at(
                "wan-wifi",
                "cdn.video.test:443",
                WarmPooledSocket {
                    stream: sock,
                    created_at: now,
                    bind_result: format!("s{i}"),
                    setsockopt_result: None,
                    getsockopt_readback: Some(9),
                },
                now,
            );
            assert_eq!(inserted, i < STREAMING_WARM_POOL_MAX_PER_KEY);
        }
        assert_eq!(
            st.warm_pool_key_len("wan-wifi", "cdn.video.test:443"),
            STREAMING_WARM_POOL_MAX_PER_KEY
        );

        // 2. TTL eviction removes stale sockets older than STREAMING_WARM_POOL_TTL_SECS.
        st.warm_pool.clear();
        let stale_sock = TcpStream::connect(addr).await.unwrap();
        let stale_ts = now - Duration::from_secs(STREAMING_WARM_POOL_TTL_SECS + 1);
        assert!(st.insert_warm_socket_at(
            "wan-wifi",
            "ttl.video.test:443",
            WarmPooledSocket {
                stream: stale_sock,
                created_at: stale_ts,
                bind_result: "stale".into(),
                setsockopt_result: None,
                getsockopt_readback: Some(9),
            },
            stale_ts,
        ));
        assert!(
            st.pop_warm_socket_at("wan-wifi", "ttl.video.test:443", now).is_none(),
            "expired warm socket beyond TTL must be evicted before reuse"
        );

        // 3. Dead peer socket is skipped automatically and live socket behind it is returned.
        let dead_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        let dead_sock = TcpStream::connect(dead_addr).await.unwrap();
        let (peer_sock, _) = dead_listener.accept().await.unwrap();
        drop(peer_sock);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let live_sock = TcpStream::connect(addr).await.unwrap();
        assert!(st.insert_warm_socket_at(
            "wan-wifi",
            "mix.video.test:443",
            WarmPooledSocket {
                stream: dead_sock,
                created_at: now,
                bind_result: "dead".into(),
                setsockopt_result: None,
                getsockopt_readback: None,
            },
            now,
        ));
        assert!(st.insert_warm_socket_at(
            "wan-wifi",
            "mix.video.test:443",
            WarmPooledSocket {
                stream: live_sock,
                created_at: now,
                bind_result: "live".into(),
                setsockopt_result: None,
                getsockopt_readback: None,
            },
            now,
        ));
        let popped = st
            .pop_warm_socket_at("wan-wifi", "mix.video.test:443", now)
            .expect("live socket behind dead peer must be returned");
        assert_eq!(popped.bind_result, "live");

        // 4. Global cap <= STREAMING_WARM_POOL_MAX_TOTAL (24).
        st.warm_pool.clear();
        for k in 0..30 {
            let s = TcpStream::connect(addr).await.unwrap();
            let ok = st.insert_warm_socket_at(
                "wan-wifi",
                &format!("h{k}.video.test:443"),
                WarmPooledSocket {
                    stream: s,
                    created_at: now,
                    bind_result: "cap".into(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                },
                now,
            );
            assert_eq!(ok, k < STREAMING_WARM_POOL_MAX_TOTAL);
        }
        assert_eq!(st.warm_pool_total_len(), STREAMING_WARM_POOL_MAX_TOTAL);

        // 5. Runtime switch back to Download drains the warm pool cleanly.
        let cfg = LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(2),
            idle_timeout: Duration::from_secs(5),
            max_consecutive_failures: 3,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let server = LocalProxyServer::new(cfg, Arc::new(Mutex::new(WanPathRegistry::new())));
        server.set_usage_profile(UsageProfile::Streaming).await;
        {
            let sock = TcpStream::connect(addr).await.unwrap();
            let mut ps = server.state.lock().await;
            ps.insert_warm_socket_at(
                "wan-wifi",
                "switch.video.test:443",
                WarmPooledSocket {
                    stream: sock,
                    created_at: Instant::now(),
                    bind_result: "sw".into(),
                    setsockopt_result: None,
                    getsockopt_readback: None,
                },
                Instant::now(),
            );
            assert_eq!(ps.warm_pool_total_len(), 1);
        }
        server.set_usage_profile(UsageProfile::Download).await;
        assert_eq!(server.snapshot_telemetry().await.streaming_warm_pool_size, 0);
        srv.abort();
    }

    #[test]
    fn x3_streaming_path_scoring_prefers_low_jitter_low_stall_low_loss_path() {
        let mut steady_wifi = test_path("wan-wifi", "Wi-Fi", 18.0, PathHealth::Healthy, true);
        steady_wifi.jitter_ms = 2.0;
        steady_wifi.loss_pct = 0.0;

        let mut noisy_cell = test_path("wan-eth2", "Ethernet 2", 75.0, PathHealth::Healthy, true);
        noisy_cell.jitter_ms = 55.0;
        noisy_cell.loss_pct = 4.0;

        let paths = vec![steady_wifi.clone(), noisy_cell.clone()];
        let mut st = ProxyState::new();
        let now = Instant::now();

        // Give noisy_cell much higher bulk throughput than steady_wifi, plus jitter, stalls, and loss.
        for _ in 0..4 {
            st.record_throughput_sample("wan-wifi", 3_500_000, Duration::from_secs(1)); // 28 Mbps
            st.record_throughput_sample("wan-eth2", 9_000_000, Duration::from_secs(1)); // 72 Mbps
            st.record_connect_rtt("wan-wifi", 18.0);
        }
        for rtt in [20.0, 140.0, 25.0, 160.0] {
            st.record_connect_rtt("wan-eth2", rtt);
        }
        st.record_path_stall_at("wan-eth2", now);
        st.record_path_stall_at("wan-eth2", now);
        st.record_path_outcome_at("wan-eth2", false, now);

        // Under Download, higher bulk bandwidth wins.
        st.usage_profile = UsageProfile::Download;
        let (dl_pick, _) = st.select_path_for_target(&paths, None, Some("bulk.example.com"));
        assert_eq!(dl_pick.path_id, "wan-eth2", "Download must prioritize higher throughput");

        // Under Streaming, stability (low RTT/jitter/stalls/loss) beats raw throughput.
        st.usage_profile = UsageProfile::Streaming;
        let wifi_score = st.streaming_path_score_at(&steady_wifi, now);
        let cell_score = st.streaming_path_score_at(&noisy_cell, now);
        assert!(
            wifi_score > cell_score * 3.0,
            "Streaming score must strongly prefer steady path ({wifi_score:.2}) over jittery/stalled path ({cell_score:.2})"
        );
        let (st_pick, _) = st.select_path_for_target(&paths, None, Some("stream.example.com"));
        assert_eq!(st_pick.path_id, "wan-wifi");
    }

    #[tokio::test]
    async fn t1_health_probe_uses_tcp_443_and_any_target_success() {
        assert!(
            HEALTH_PROBE_TARGETS.iter().all(|t| t.ends_with(":443")),
            "Health probes must use TCP port 443: {:?}",
            HEALTH_PROBE_TARGETS
        );
        assert!(HEALTH_PROBE_TARGETS.len() >= 2);

        let live_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let live_addr = live_listener.local_addr().unwrap();
        let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead_listener.local_addr().unwrap();
        drop(dead_listener);

        let accept_task = tokio::spawn(async move {
            let _ = live_listener.accept().await;
        });

        let rtt = probe_targets_any_success(&[dead_addr, live_addr], |target| async move {
            let start = Instant::now();
            match tokio::net::TcpStream::connect(target).await {
                Ok(s) => {
                    drop(s);
                    Ok(start.elapsed().as_secs_f64() * 1000.0)
                }
                Err(e) => Err(e.to_string()),
            }
        })
        .await
        .expect("Any reachable probe target must succeed");
        assert!(rtt >= 0.0);
        accept_task.abort();
    }

    #[tokio::test]
    async fn t1_health_probe_grace_period_retries_newly_up_adapter_and_expires() {
        let targets = vec!["127.0.0.1:443".parse().unwrap()];
        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));

        let a1 = std::sync::Arc::clone(&attempts);
        let res_ok = probe_path_with_grace(
            &targets,
            Instant::now(),
            Duration::from_millis(300),
            Duration::from_millis(20),
            move |_| {
                let c = std::sync::Arc::clone(&a1);
                async move {
                    let n = c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if n < 3 {
                        Err("simulated tether bring-up timeout".to_string())
                    } else {
                        Ok(42.0)
                    }
                }
            },
        )
        .await;
        assert_eq!(res_ok, Ok(42.0));
        assert!(attempts.load(std::sync::atomic::Ordering::SeqCst) >= 3);

        let fail_attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let a2 = std::sync::Arc::clone(&fail_attempts);
        let res_err = probe_path_with_grace(
            &targets,
            Instant::now(),
            Duration::from_millis(120),
            Duration::from_millis(25),
            move |_| {
                let c = std::sync::Arc::clone(&a2);
                async move {
                    c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err("still unreachable".to_string())
                }
            },
        )
        .await;
        assert!(res_err.is_err());
        assert!(
            fail_attempts.load(std::sync::atomic::Ordering::SeqCst) >= 2,
            "Grace window must retry before giving up"
        );
    }

    #[test]
    fn t1_never_worse_ignores_transient_sec0_burst_peak() {
        let now = Instant::now();
        let mut s = ProxyState::new();
        s.process_epoch = now - Duration::from_secs(60);

        s.record_throughput_sample_at("wan-wifi", 8_750_000, Duration::from_secs(1), now - Duration::from_secs(20), 8);
        for sec_ago in [18u64, 16, 14, 12, 10] {
            s.record_throughput_sample_at("wan-wifi", 5_000_000, Duration::from_secs(1), now - Duration::from_secs(sec_ago), 8);
        }
        s.recent_combined_samples.clear();
        for sec_ago in [9u64, 7, 5, 3, 1, 0] {
            let t = now - Duration::from_secs(sec_ago);
            s.record_throughput_sample_at("wan-wifi", 5_000_000, Duration::from_secs(1), t, 8);
            s.record_throughput_sample_at("wan-usb", 1_500_000, Duration::from_secs(1), t, 8);
        }
        assert!(
            !s.is_boost_paused_now(),
            "Transient sec-0 burst peak (70 Mbps) must not cause false Boost pause when steady combined (52 Mbps) beats steady Wi-Fi EWMA (~40 Mbps)"
        );
        assert_eq!(s.boost_pause_events_total, 0);
    }

    #[tokio::test]
    async fn t1_benchmark_reset_generation_blocks_stale_flow_outcomes() {
        let server = LocalProxyServer::new(LocalProxyConfig::default(), Arc::new(Mutex::new(WanPathRegistry::new())));
        let old_gen = {
            let mut s = server.state.lock().await;
            for _ in 0..9 {
                s.record_flow_outcome(true);
            }
            s.reset_generation
        };
        server.reset_scheduler_state_for_benchmark().await;
        {
            let mut s = server.state.lock().await;
            for _ in 0..10 {
                s.record_flow_outcome_for_gen(old_gen, false);
            }
            assert!(!s.is_boost_paused_now(), "Stale pre-reset flow errors must be ignored after benchmark reset");
            assert_eq!(s.boost_pause_events_total, 0);

            let cur_gen = s.reset_generation;
            for _ in 0..9 {
                s.record_flow_outcome_for_gen(cur_gen, true);
            }
            s.record_flow_outcome_for_gen(cur_gen, false);
            assert!(s.is_boost_paused_now(), "Current-generation >2% error rate must still pause Boost");
        }
    }

    #[tokio::test]
    async fn h1_metered_wifi_and_user_override_and_two_link_selection() {
        // 1. OS-metered Wi-Fi hotspot (`kind=Wifi`, `is_metered=true`, plain name "Wi-Fi") must obey
        //    80%/100% limits and safe-sites bypass just like Phone (USB).
        let mut wifi_main = test_path("wan-eth", "Ethernet", 20.0, PathHealth::Healthy, true);
        wifi_main.kind = network_core::InterfaceKind::Ethernet;
        wifi_main.interface_id = "{eth-guid}".into();
        wifi_main.is_metered = false;

        let mut wifi_hotspot = test_path("wan-wifi-hot", "Wi-Fi", 40.0, PathHealth::Healthy, true);
        wifi_hotspot.kind = network_core::InterfaceKind::Wifi;
        wifi_hotspot.interface_id = "{wifi-hot-guid}".into();
        wifi_hotspot.is_metered = true; // Set from OS NetworkCostType::Fixed/Variable

        assert!(!is_metered_limited_path(&wifi_main));
        assert!(is_metered_limited_path(&wifi_hotspot));

        let mut reg = WanPathRegistry::new();
        reg.insert_path_record(wifi_main.clone());
        reg.insert_path_record(wifi_hotspot.clone());
        let server = LocalProxyServer::new(
            LocalProxyConfig {
                auto_discovery: false,
                ..Default::default()
            },
            Arc::new(Mutex::new(reg)),
        );
        server
            .set_reliability_settings(ReliabilitySettings {
                safe_sites_wifi_only: true,
                phone_daily_limit_mib: 10,
                ..Default::default()
            })
            .await;
        server
            .seed_phone_data_usage(10 * 1_048_576, 10 * 1_048_576)
            .await;

        {
            let mut s = server.state.lock().await;
            let blocked = s.phone_usage_status().2;
            assert!(blocked);
            let paths = server.registry.lock().await.list_paths();
            let allowed: Vec<WanPathRecord> = paths
                .into_iter()
                .filter(|p| !(s.is_path_limited_data(p) && blocked))
                .collect();
            assert_eq!(allowed.len(), 1);
            assert_eq!(allowed[0].path_id, "wan-eth");

            // User override OFF on metered Wi-Fi lifts limited-data restriction.
            s.metered_overrides.insert("{wifi-hot-guid}".into(), false);
            assert!(!s.is_path_limited_data(&wifi_hotspot));
            // User override ON on Ethernet applies limited-data restriction + safe-sites bypass.
            s.metered_overrides.insert("{eth-guid}".into(), true);
            assert!(s.is_path_limited_data(&wifi_main));
            drop(s);
        }

        // Verify dispatch_outbound_connection honors override=true on Ethernet for safe-site bypass
        // even when only Ethernet is registered!
        let mut eth_only = WanPathRegistry::new();
        eth_only.insert_path_record(wifi_main.clone());
        let eth_server = LocalProxyServer::new(LocalProxyConfig::default(), Arc::new(Mutex::new(eth_only)));
        let mut ov = HashMap::new();
        ov.insert("{eth-guid}".into(), true);
        eth_server.set_metered_overrides(ov).await;
        let err = dispatch_outbound_connection(
            1234,
            "HTTP CONNECT",
            "netbanking.hdfcbank.com:443",
            &eth_server.registry,
            &eth_server.state,
            Duration::from_secs(1),
            None,
            None,
            false,
        )
        .await
        .expect_err("overridden metered link must obey safe-sites bypass");
        assert!(err.contains("Safe-site bypass"), "unexpected error: {err}");

        // 2. Two-link selection (`set_selected_links`): with 3 healthy links, only the 2 selected IDs stay eligible.
        let mut link3 = test_path("wan-usb", "Ethernet 3", 30.0, PathHealth::Healthy, true);
        link3.interface_id = "{usb-guid}".into();
        let mut three_reg = WanPathRegistry::new();
        three_reg.insert_path_record(wifi_main);
        three_reg.insert_path_record(wifi_hotspot);
        three_reg.insert_path_record(link3);
        let three_server = LocalProxyServer::new(
            LocalProxyConfig {
                auto_discovery: false,
                ..Default::default()
            },
            Arc::new(Mutex::new(three_reg)),
        );
        three_server
            .set_selected_links(Some("{eth-guid}".into()), Some("{usb-guid}".into()))
            .await;
        let s3 = three_server.state.lock().await;
        let all3 = three_server.registry.lock().await.list_paths();
        let pair = s3.selected_link_ids.as_ref().unwrap();
        let chosen: Vec<String> = all3
            .into_iter()
            .filter(|p| p.interface_id == pair.0 || p.interface_id == pair.1)
            .map(|p| p.path_id)
            .collect();
        assert_eq!(chosen.len(), 2);
        assert!(chosen.contains(&"wan-eth".to_string()));
        assert!(chosen.contains(&"wan-usb".to_string()));
        assert!(!chosen.contains(&"wan-wifi-hot".to_string()));
    }

    #[tokio::test]
    async fn h1b_metered_default_and_end_to_end_usbtether_budget_with_os_false() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Synthetic adapter matching this machine's real phone tether ("Ethernet 3", os_metered=Some(false))
        // plus normal Wi-Fi (`os_metered=Some(false)` or `Some(true)`).
        let usb_iface = network_core::NetworkInterface {
            id: "{eth3-rndis-guid}".into(),
            name: "Ethernet 3".into(),
            description: "Remote NDIS Compatible Device".into(),
            kind: network_core::InterfaceKind::Ethernet,
            if_type: 6,
            is_up: true,
            operational_status: network_core::OperationalStatus::Up,
            interface_index: 0, // Loopback-compatible in-process proxy test
            ipv6_interface_index: 0,
            addresses: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))],
            gateways: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            mac_address: Some("1a:be:96:82:30:02".into()),
            mtu: Some(1500),
            transmit_link_speed_bps: Some(425_984_000),
            receive_link_speed_bps: Some(425_984_000),
            is_physical: true,
            ipv4_metric: Some(25),
            is_default_route: true,
        };
        let wifi_iface = network_core::NetworkInterface {
            id: "{wifi-realtek-guid}".into(),
            name: "Wi-Fi".into(),
            description: "Realtek RTL8822CE 802.11ac PCIe Adapter".into(),
            kind: network_core::InterfaceKind::Wifi,
            if_type: 71,
            is_up: true,
            operational_status: network_core::OperationalStatus::Up,
            interface_index: 0,
            ipv6_interface_index: 0,
            addresses: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            gateways: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
            mac_address: Some("90:0f:0c:78:7d:9d".into()),
            mtu: Some(1500),
            transmit_link_speed_bps: Some(520_000_000),
            receive_link_speed_bps: Some(520_000_000),
            is_physical: true,
            ipv4_metric: Some(50),
            is_default_route: false,
        };

        // 1. UsbTether + os_metered=Some(false) + no override -> limited = true.
        let usb_meta = interface_discovery::classify_network_interface(
            &usb_iface,
            Some(interface_discovery::NDIS_PHYSICAL_MEDIUM_802_3),
            Some(false),
            Some("Ethernet 3".into()),
        );
        assert_eq!(usb_meta.category, network_core::AdapterCategory::UsbTether);
        let usb_res = interface_discovery::resolve_metered_status(usb_meta.category, Some(false), None);
        assert!(usb_res.is_metered, "UsbTether + os_metered=Some(false) must still default to limited=true");

        // 2. User override OFF -> limited = false.
        let usb_off = interface_discovery::resolve_metered_status(usb_meta.category, Some(false), Some(false));
        assert!(!usb_off.is_metered, "user override OFF must beat category default");

        // 3. Normal Wi-Fi + os_metered=Some(true) -> limited = true.
        let wifi_meta = interface_discovery::classify_network_interface(
            &wifi_iface,
            Some(interface_discovery::NDIS_PHYSICAL_MEDIUM_NATIVE_802_11),
            Some(true),
            Some("Phone Hotspot".into()),
        );
        let wifi_hotspot_res = interface_discovery::resolve_metered_status(wifi_meta.category, Some(true), None);
        assert!(wifi_hotspot_res.is_metered, "Wi-Fi + os_metered=Some(true) must default to limited=true");

        // 4. Register in WanPathRegistry with os_metered=Some(false) and verify ProxyState + live proxy cutoff.
        let mut reg = WanPathRegistry::new();
        let no_overrides = HashMap::new();
        let usb_pid = reg
            .register_interface_with_metadata(&usb_iface, usb_meta.category, Some(false), &no_overrides)
            .expect("usb registered");
        assert!(reg.get_path(&usb_pid).unwrap().is_metered, "WanPathRecord.is_metered must be true for Ethernet 3 even with os_metered=false");

        // H1b Item 1 requirement checks:
        // - UsbTether + os_metered=Some(false) + no override => limited = true
        // - UsbTether + user_override=Some(false) => limited = false
        // - Normal Wi-Fi + os_metered=Some(true) => limited = true
        let mut override_off = std::collections::HashMap::new();
        override_off.insert(usb_iface.id.clone(), false);
        let mut reg_audit = WanPathRegistry::new();
        let pid_off = reg_audit
            .register_interface_with_metadata(&usb_iface, network_core::AdapterCategory::UsbTether, Some(false), &override_off)
            .expect("usb override off registered");
        assert!(!reg_audit.get_path(&pid_off).unwrap().is_metered, "user_override=false must override UsbTether default");
        let pid_wifi_metered = reg_audit
            .register_interface_with_metadata(&wifi_iface, network_core::AdapterCategory::Wifi, Some(true), &no_overrides)
            .expect("metered wifi registered");
        assert!(reg_audit.get_path(&pid_wifi_metered).unwrap().is_metered, "Wi-Fi with os_metered=Some(true) must be limited");

        let _ = reg.record_probe_success(&usb_pid, 10.0, 1_000);
        let _ = reg.record_probe_success(&usb_pid, 10.0, 1_000);

        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = echo_listener.accept().await {
                tokio::spawn(async move {
                    let mut req = [0u8; 256];
                    let _ = sock.read(&mut req).await;
                    let chunk = vec![b'X'; 300_000];
                    let _ = sock.write_all(&chunk).await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        let server = LocalProxyServer::new(
            LocalProxyConfig {
                listen_addr: "127.0.0.1:0".parse().unwrap(),
                auto_discovery: false,
                ..Default::default()
            },
            Arc::new(Mutex::new(reg)),
        );
        server
            .set_reliability_settings(ReliabilitySettings {
                phone_daily_limit_mib: 1, // 1 MiB cutoff
                affinity_mode: AffinityMode::Off,
                ..Default::default()
            })
            .await;
        server.start().await.expect("start proxy");
        let proxy_addr = server.bound_addr().await;

        // Check ProxyState::is_path_limited_data & override flip directly.
        {
            let r = server.registry.lock().await;
            let usb_rec = r.get_path(&usb_pid).unwrap().clone();
            let s = server.state.lock().await;
            assert!(s.is_path_limited_data(&usb_rec));
        }

        // Seed 600 KiB (~57%) on Ethernet 3, then pull 300 KiB + 300 KiB through live HTTP CONNECT proxy
        // pinned explicitly to usb_pid (`127.0.0.2`), proving live byte accounting crosses 80% then 100%!
        server.seed_phone_data_usage(600 * 1024, 600 * 1024).await;
        for step in 0..2 {
            let mut client = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
            let req = format!(
                "CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\nX-Interface-Id: {usb_pid}\r\n\r\n"
            );
            client.write_all(req.as_bytes()).await.unwrap();
            let mut hdr = vec![0u8; 256];
            let n = client.read(&mut hdr).await.unwrap();
            assert!(String::from_utf8_lossy(&hdr[..n]).contains("200"));
            client.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
            let mut body = Vec::new();
            let _ = client.read_to_end(&mut body).await;
            assert_eq!(body.len(), 300_000);
            drop(client);
            tokio::time::sleep(Duration::from_millis(30)).await;
            if step == 0 {
                // ~893 KiB / 1024 KiB => >= 80% warning
                let t80 = server.snapshot_telemetry().await;
                assert!(t80.phone_warn_80, "must trigger >=80% warn (used={})", t80.phone_daily_used_bytes);
                assert!(!t80.phone_blocked_100);
            }
        }

        let t100 = server.snapshot_telemetry().await;
        assert!(t100.phone_blocked_100, "UsbTether with os_metered=Some(false) must trigger 100% phone cutoff (used={})", t100.phone_daily_used_bytes);

        // Now bring Wi-Fi online; next auto-scheduled flow MUST avoid Ethernet 3 (even though it's still Healthy) and land on Wi-Fi!
        let wifi_pid = {
            let mut r = server.registry.lock().await;
            let pid = r
                .register_interface_with_metadata(&wifi_iface, network_core::AdapterCategory::Wifi, Some(false), &no_overrides)
                .expect("wifi registered");
            assert!(!r.get_path(&pid).unwrap().is_metered);
            let _ = r.record_probe_success(&pid, 10.0, 1_000);
            let _ = r.record_probe_success(&pid, 10.0, 1_000);
            pid
        };
        let usb_flows_before = t100.per_path_total_flows.get(&usb_pid).copied().unwrap_or(0);
        let wifi_flows_before = t100.per_path_total_flows.get(&wifi_pid).copied().unwrap_or(0);
        let mut next_client = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
        let req2 = format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n");
        next_client.write_all(req2.as_bytes()).await.unwrap();
        let mut hdr2 = vec![0u8; 256];
        let _ = next_client.read(&mut hdr2).await.unwrap();
        next_client.write_all(b"GET / HTTP/1.0\r\n\r\n").await.unwrap();
        let mut body2 = Vec::new();
        let _ = next_client.read_to_end(&mut body2).await;
        assert_eq!(body2.len(), 300_000);
        drop(next_client);
        tokio::time::sleep(Duration::from_millis(30)).await;

        let t_after = server.snapshot_telemetry().await;
        assert_eq!(t_after.per_path_total_flows.get(&usb_pid).copied().unwrap_or(0), usb_flows_before, "stopped UsbTether path must receive 0 new auto flows after 100%");
        assert_eq!(t_after.per_path_total_flows.get(&wifi_pid).copied().unwrap_or(0), wifi_flows_before + 1, "post-cutoff traffic must route cleanly to Wi-Fi");

        server.stop();
        echo_task.abort();
    }
}
