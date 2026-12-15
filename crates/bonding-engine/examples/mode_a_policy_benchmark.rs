//! MultiNet CyberShield AI — NM-08.A1 Live Mode A Policy Benchmark Runner
//!
//! Standalone Cargo example (not a unit test) that benchmarks Mode A scheduling
//! policies (`Adaptive`, `BalancedEqualShare`, `RoundRobin`) alongside dynamic
//! single-adapter baselines (`single_a`, `single_b`) on live Windows physical adapters.
//!
//! Usage:
//!   cargo run --release -p bonding-engine --example mode_a_policy_benchmark -- \
//!     --modes single_a --profile large --rounds 1 --duration-secs 8 --idle-secs 3 --output-tag plumbing

use bonding_engine::local_proxy::{
    AffinityMode, LocalProxyConfig, LocalProxyServer, ProxySchedulingPolicy, ReliabilitySettings,
    UsageProfile,
};
use bonding_engine::wan_registry::{WanPathRecord, WanPathRegistry, WanPolicy};
use bonding_engine::PathHealth;
use interface_discovery::{discover_interfaces, discover_interfaces_classified, AdapterMetadata};
use network_core::{AdapterCategory, InterfaceKind, NetworkInterface, OperationalStatus};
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
const UPLOAD_TARGET_URL: &str = "https://speed.cloudflare.com/__up";
const TRACE_URL: &str = "https://1.1.1.1/cdn-cgi/trace";
const SMALL_CHUNK_BYTES: usize = 524_288; // 512 KiB
const LARGE_CHUNK_BYTES: usize = 4_194_304; // 4 MiB
const STREAMING_SEGMENT_BYTES: usize = 3_145_728; // 3 MiB (2-4 MB adaptive video segment)
const STREAMING_STALL_THRESHOLD_SECS: f64 = 4.0; // 4 s playback window at 8 Mbps

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Workload {
    SingleConn,
    MultiConn,
    Streaming,
    UploadSingle,
    UploadMulti,
}

impl Workload {
    fn as_str(self) -> &'static str {
        match self {
            Workload::SingleConn => "single-conn",
            Workload::MultiConn => "multi-conn",
            Workload::Streaming => "streaming",
            Workload::UploadSingle => "upload-single",
            Workload::UploadMulti => "upload-multi",
        }
    }

    fn is_upload(self) -> bool {
        matches!(self, Workload::UploadSingle | Workload::UploadMulti)
    }
}

fn default_bench_results_dir() -> PathBuf {
    let now = time::OffsetDateTime::now_utc();
    let date_dir = format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    );
    PathBuf::from("bench_results").join(date_dir)
}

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum TrialMode {
    SingleA,
    SingleB,
    Adaptive,
    AdaptiveAffinityOff,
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

    fn from_slug(s: &str) -> Result<Self, String> {
        match s.trim().to_lowercase().as_str() {
            "single_a" | "wifi-only" | "wifi_only" => Ok(TrialMode::SingleA),
            "single_b" | "eth2-only" | "eth2_only" => Ok(TrialMode::SingleB),
            "adaptive" | "mode-a" | "mode_a" => Ok(TrialMode::Adaptive),
            "adaptive_affinity_off" | "mode-a-affinity-off" | "mode_a_affinity_off" => {
                Ok(TrialMode::AdaptiveAffinityOff)
            }
            "balanced_equal_share" => Ok(TrialMode::BalancedEqualShare),
            "round_robin" => Ok(TrialMode::RoundRobin),
            other => Err(format!(
                "invalid mode '{other}' (expected single_a,single_b,adaptive,adaptive_affinity_off,balanced_equal_share,round_robin)"
            )),
        }
    }

    fn slug(self) -> &'static str {
        match self {
            TrialMode::SingleA => "single_a",
            TrialMode::SingleB => "single_b",
            TrialMode::Adaptive => "adaptive",
            TrialMode::AdaptiveAffinityOff => "adaptive_affinity_off",
            TrialMode::BalancedEqualShare => "balanced_equal_share",
            TrialMode::RoundRobin => "round_robin",
        }
    }

    fn policy(self) -> ProxySchedulingPolicy {
        match self {
            TrialMode::SingleA
            | TrialMode::SingleB
            | TrialMode::Adaptive
            | TrialMode::AdaptiveAffinityOff => ProxySchedulingPolicy::Adaptive,
            TrialMode::BalancedEqualShare => ProxySchedulingPolicy::BalancedEqualShare,
            TrialMode::RoundRobin => ProxySchedulingPolicy::RoundRobin,
        }
    }

    fn affinity_mode(self) -> AffinityMode {
        match self {
            TrialMode::AdaptiveAffinityOff => AffinityMode::Off,
            _ => AffinityMode::Smart,
        }
    }

    fn is_dual(self) -> bool {
        matches!(
            self,
            TrialMode::Adaptive
                | TrialMode::AdaptiveAffinityOff
                | TrialMode::BalancedEqualShare
                | TrialMode::RoundRobin
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedUpstream {
    Same,
    Independent,
}

#[derive(Debug, Clone)]
struct CliConfig {
    profile: Profile,
    usage_profile: UsageProfile,
    workload: Workload,
    target_url: String,
    modes: Vec<TrialMode>,
    duration_secs: u64,
    rounds: usize,
    idle_secs: u64,
    workers: usize,
    output_dir: PathBuf,
    output_tag: Option<String>,
    expect_upstream: Option<ExpectedUpstream>,
    max_adapter_b_mib: u64,
    prior_adapter_b_mib: f64,
    upload_mib: u64,
    preflight_only: bool,
    no_bookend: bool,
    list_adapters: bool,
    adapter_a_name: Option<String>,
    adapter_b_name: Option<String>,
    adapter_a_ifindex: Option<u32>,
    adapter_b_ifindex: Option<u32>,
    show_help: bool,
}

fn print_help() {
    println!(
        "Usage: mode_a_policy_benchmark [OPTIONS]\n\
         \n\
         Options:\n\
           --mode <wifi-only|eth2-only|mode-a>   Single mode selector (shorthand for --modes)\n\
           --modes <csv>                         Comma-separated modes: single_a,single_b,adaptive,balanced_equal_share,round_robin (default: all)\n\
           --workload <single-conn|multi-conn|streaming>  Traffic workload (default: multi-conn)\n\
           --usage-profile <download|streaming>  Mode A UsageProfile tuning (default: download)\n\
           --profile <small|large>               Chunk size for non-streaming workloads (small=524288 B, large=4194304 B; default: small)\n\
           --url <url>                           Configurable public HTTP(S) test endpoint (default: https://speed.cloudflare.com/__down)\n\
           --workers <n>                         Parallel workers for multi-conn workload (default: 8)\n\
           --duration, --duration-secs <n>       Active seconds per trial (default: 120)\n\
           --trials, --rounds <n>                Interleaved trials/rounds (default: 5)\n\
           --idle-secs <n>                       Idle pre-check / inter-trial gap seconds (default: 10)\n\
           --output-dir <path>                   Output directory for CSVs and JSON (default: bench_results/YYYY-MM-DD/)\n\
           --output-tag <string>                 Suffix tag appended to CSV and summary filenames\n\
           --expect-upstream <same|independent>  Abort before any trial if detected public-IP upstream contradicts expectation\n\
           --max-adapter-b-mib <n>               Abort session cleanly (saving partial results) if Adapter B RX exceeds N MiB (default: 600)\n\
           --adapter-a-name <name>               Select primary adapter by OS name (or substring) instead of classification order\n\
           --adapter-b-name <name>               Select secondary adapter by OS name (or substring, e.g. \"Ethernet 3\")\n\
           --adapter-a-ifindex <n>               Select primary adapter by OS ifIndex\n\
           --adapter-b-ifindex <n>               Select secondary adapter by OS ifIndex\n\
           --list-adapters                       Enumerate all OS adapters (INCLUDED/EXCLUDED + reason, masked IP) and exit\n\
           --help, -h                            Show this help message and exit"
    );
}

fn parse_cli() -> Result<CliConfig, String> {
    let mut cfg = CliConfig {
        profile: Profile::Small,
        usage_profile: UsageProfile::Download,
        workload: Workload::MultiConn,
        target_url: TARGET_BASE_URL.to_string(),
        modes: TrialMode::ALL.to_vec(),
        duration_secs: 120,
        rounds: 5,
        idle_secs: 10,
        workers: 8,
        output_dir: default_bench_results_dir(),
        output_tag: None,
        expect_upstream: None,
        max_adapter_b_mib: 2400,
        prior_adapter_b_mib: 0.0,
        upload_mib: 16,
        preflight_only: false,
        no_bookend: false,
        list_adapters: false,
        adapter_a_name: None,
        adapter_b_name: None,
        adapter_a_ifindex: None,
        adapter_b_ifindex: None,
        show_help: false,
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
            "--help" | "-h" => {
                cfg.show_help = true;
                return Ok(cfg);
            }
            "--list-adapters" => {
                cfg.list_adapters = true;
                i += 1;
            }
            "--preflight-only" => {
                cfg.preflight_only = true;
                i += 1;
            }
            "--no-bookend" => {
                cfg.no_bookend = true;
                i += 1;
            }
            "--upload-mib" => {
                cfg.upload_mib = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --upload-mib: {e}"))?;
                i += 2;
            }
            "--max-adapter-b-mib" => {
                cfg.max_adapter_b_mib = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --max-adapter-b-mib: {e}"))?;
                i += 2;
            }
            "--prior-adapter-b-mib" => {
                cfg.prior_adapter_b_mib = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid --prior-adapter-b-mib: {e}"))?;
                i += 2;
            }
            "--expect-upstream" => {
                let v = next_val(i)?;
                cfg.expect_upstream = Some(match v {
                    "same" => ExpectedUpstream::Same,
                    "independent" => ExpectedUpstream::Independent,
                    other => {
                        return Err(format!(
                            "invalid --expect-upstream '{other}' (use same|independent)"
                        ))
                    }
                });
                i += 2;
            }
            "--workload" => {
                let v = next_val(i)?;
                cfg.workload = match v {
                    "single-conn" | "single_conn" => Workload::SingleConn,
                    "multi-conn" | "multi_conn" => Workload::MultiConn,
                    "streaming" => Workload::Streaming,
                    "upload-single" | "upload_single" => Workload::UploadSingle,
                    "upload-multi" | "upload_multi" => Workload::UploadMulti,
                    other => {
                        return Err(format!(
                            "invalid --workload '{other}' (use single-conn|multi-conn|streaming|upload-single|upload-multi)"
                        ))
                    }
                };
                i += 2;
            }
            "--url" => {
                let v = next_val(i)?.trim();
                if !v.starts_with("http://") && !v.starts_with("https://") {
                    return Err(format!("invalid --url '{v}' (must start with http:// or https://)"));
                }
                cfg.target_url = v.to_string();
                i += 2;
            }
            "--mode" => {
                let v = next_val(i)?;
                let mapped = match v {
                    "wifi-only" | "wifi_only" | "single_a" => TrialMode::SingleA,
                    "eth2-only" | "eth2_only" | "single_b" => TrialMode::SingleB,
                    "mode-a" | "mode_a" | "adaptive" => TrialMode::Adaptive,
                    "balanced_equal_share" => TrialMode::BalancedEqualShare,
                    "round_robin" => TrialMode::RoundRobin,
                    other => {
                        return Err(format!(
                            "invalid --mode '{other}' (use wifi-only|eth2-only|mode-a)"
                        ))
                    }
                };
                cfg.modes = vec![mapped];
                i += 2;
            }
            "--usage-profile" => {
                let v = next_val(i)?;
                cfg.usage_profile = match v {
                    "download" => UsageProfile::Download,
                    "streaming" => UsageProfile::Streaming,
                    other => {
                        return Err(format!(
                            "invalid --usage-profile '{other}' (use download|streaming)"
                        ))
                    }
                };
                i += 2;
            }
            "--profile" => {
                let v = next_val(i)?;
                cfg.profile = match v {
                    "small" => Profile::Small,
                    "large" => Profile::Large,
                    other => return Err(format!("invalid --profile '{other}' (use small|large)")),
                };
                i += 2;
            }
            "--modes" => {
                let v = next_val(i)?;
                let mut parsed = Vec::new();
                for part in v.split(',') {
                    if !part.trim().is_empty() {
                        parsed.push(TrialMode::from_slug(part)?);
                    }
                }
                if parsed.is_empty() {
                    return Err("--modes must specify at least one mode".to_string());
                }
                cfg.modes = parsed;
                i += 2;
            }
            "--duration" | "--duration-secs" => {
                cfg.duration_secs = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid {key}: {e}"))?;
                i += 2;
            }
            "--trials" | "--rounds" => {
                cfg.rounds = next_val(i)?
                    .parse()
                    .map_err(|e| format!("invalid {key}: {e}"))?;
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
            "--adapter-a-name" => {
                cfg.adapter_a_name = Some(next_val(i)?.trim().to_string());
                i += 2;
            }
            "--adapter-b-name" => {
                cfg.adapter_b_name = Some(next_val(i)?.trim().to_string());
                i += 2;
            }
            "--adapter-a-ifindex" => {
                cfg.adapter_a_ifindex = Some(
                    next_val(i)?
                        .parse()
                        .map_err(|e| format!("invalid --adapter-a-ifindex: {e}"))?,
                );
                i += 2;
            }
            "--adapter-b-ifindex" => {
                cfg.adapter_b_ifindex = Some(
                    next_val(i)?
                        .parse()
                        .map_err(|e| format!("invalid --adapter-b-ifindex: {e}"))?,
                );
                i += 2;
            }
            "--output-tag" => {
                let raw = next_val(i)?.trim();
                if raw.is_empty() {
                    return Err("--output-tag cannot be empty".to_string());
                }
                let sanitized: String = raw
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                cfg.output_tag = Some(sanitized);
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

#[derive(Debug, Clone, Serialize)]
struct AdapterDescriptor {
    role: String,
    interface_id: String,
    path_id: String,
    name: String,
    description: String,
    kind: String,
    if_index: u32,
    local_ip: String,
    gateway: Option<String>,
    public_ip_masked: String,
    reachable: bool,
}

#[derive(Debug, Clone)]
struct LiveAdapter {
    interface_id: String,
    path_id: String,
    name: String,
    description: String,
    if_index: u32,
    ipv4: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
    kind: InterfaceKind,
    role_tag: &'static str,
}

/// Selects active physical WAN adapters by classification (`Wifi` / `UsbTether` / `MobileBroadband` / `Ethernet`)
/// with optional explicit `--adapter-a-*` / `--adapter-b-*` name or `ifIndex` overrides — never hardcoded names.
fn select_physical_adapters(
    classified: Vec<(NetworkInterface, AdapterMetadata)>,
    adapter_a_name: Option<&str>,
    adapter_b_name: Option<&str>,
    adapter_a_ifindex: Option<u32>,
    adapter_b_ifindex: Option<u32>,
) -> Vec<LiveAdapter> {
    let matches_selector = |a: &LiveAdapter, name_opt: Option<&str>, idx_opt: Option<u32>| -> bool {
        if let Some(idx) = idx_opt {
            if a.if_index == idx {
                return true;
            }
        }
        if let Some(needle) = name_opt {
            let nl = needle.trim().to_lowercase();
            if !nl.is_empty() && (a.name.to_lowercase() == nl || a.name.to_lowercase().contains(&nl)) {
                return true;
            }
        }
        false
    };

    let mut adapters = Vec::new();
    for (iface, meta) in classified {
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

        let explicitly_selected = adapter_a_ifindex == Some(iface.interface_index)
            || adapter_b_ifindex == Some(iface.interface_index)
            || adapter_a_name
                .map(|n| iface.name.eq_ignore_ascii_case(n.trim()))
                .unwrap_or(false)
            || adapter_b_name
                .map(|n| iface.name.eq_ignore_ascii_case(n.trim()))
                .unwrap_or(false);

        if meta.category.is_excluded() {
            continue;
        }
        if meta.category == AdapterCategory::BluetoothPan && !explicitly_selected {
            continue;
        }

        let (kind, role_tag) = match meta.category {
            AdapterCategory::Wifi => (InterfaceKind::Wifi, "wifi"),
            AdapterCategory::UsbTether => (InterfaceKind::Ethernet, "usb_tether"),
            AdapterCategory::MobileBroadband => (InterfaceKind::Ethernet, "mobile_broadband"),
            AdapterCategory::BluetoothPan => (InterfaceKind::Ethernet, "bluetooth"),
            AdapterCategory::Ethernet => (InterfaceKind::Ethernet, "ethernet"),
            AdapterCategory::Virtual => continue,
        };

        let stable_id = if iface.id.is_empty() {
            format!("if-{}", iface.interface_index)
        } else {
            iface.id.clone()
        };
        let path_id = format!("{role_tag}-if{}", iface.interface_index);

        adapters.push(LiveAdapter {
            interface_id: stable_id,
            path_id,
            name: iface.name,
            description: iface.description,
            if_index: iface.interface_index,
            ipv4,
            gateway,
            kind,
            role_tag,
        });
    }

    // Deterministic order: Wi-Fi first (Adapter A), then USB tethering / Cellular / Ethernet (Adapter B+)
    adapters.sort_by_key(|a| match a.role_tag {
        "wifi" => (0u8, a.if_index),
        "usb_tether" => (1u8, a.if_index),
        "mobile_broadband" => (2u8, a.if_index),
        "ethernet" => (3u8, a.if_index),
        _ => (4u8, a.if_index),
    });

    if adapter_a_name.is_some() || adapter_a_ifindex.is_some() {
        if let Some(pos) = adapters
            .iter()
            .position(|a| matches_selector(a, adapter_a_name, adapter_a_ifindex))
        {
            let chosen = adapters.remove(pos);
            adapters.insert(0, chosen);
        }
    }
    if adapter_b_name.is_some() || adapter_b_ifindex.is_some() {
        if let Some(pos) = adapters
            .iter()
            .enumerate()
            .find(|(idx, a)| *idx != 0 && matches_selector(a, adapter_b_name, adapter_b_ifindex))
            .map(|(idx, _)| idx)
        {
            let chosen = adapters.remove(pos);
            let target_idx = if adapters.is_empty() { 0 } else { 1 };
            adapters.insert(target_idx, chosen);
        }
    }

    adapters
}

/// Dynamically enumerates all active physical WAN-capable adapters via `interface-discovery` classification.
fn discover_physical_adapters_with_overrides(
    adapter_a_name: Option<&str>,
    adapter_b_name: Option<&str>,
    adapter_a_ifindex: Option<u32>,
    adapter_b_ifindex: Option<u32>,
) -> Result<Vec<LiveAdapter>, String> {
    let classified = discover_interfaces_classified()
        .map_err(|e| format!("discover_interfaces_classified failed: {e}"))?;
    Ok(select_physical_adapters(
        classified,
        adapter_a_name,
        adapter_b_name,
        adapter_a_ifindex,
        adapter_b_ifindex,
    ))
}

/// Prints all OS network interfaces with INCLUDED / EXCLUDED status, classification category, and masked IPv4.
fn list_all_adapters_diagnostic() -> Result<(), String> {
    let ifaces = discover_interfaces().map_err(|e| format!("discover_interfaces failed: {e}"))?;
    let classified = discover_interfaces_classified().ok();
    println!("=== Discovered OS Network Interfaces ({}) ===", ifaces.len());
    for iface in &ifaces {
        let meta = classified
            .as_ref()
            .and_then(|list| {
                list.iter()
                    .find(|(c, _)| c.interface_index == iface.interface_index)
                    .map(|(_, m)| m.clone())
            })
            .unwrap_or_else(|| interface_discovery::classify_network_interface(iface, None, None, None));
        let first_v4 = iface.addresses.iter().find_map(|ip| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(*v4),
            _ => None,
        });
        let masked_ip = first_v4
            .map(|ip| mask_public_ip(&ip.to_string()))
            .unwrap_or_else(|| "none".to_string());

        let (status, reason) = if !iface.is_up || iface.operational_status != OperationalStatus::Up
        {
            (
                "EXCLUDED",
                format!("not operational (is_up={}, status={:?})", iface.is_up, iface.operational_status),
            )
        } else if first_v4.is_none() {
            ("EXCLUDED", "no non-loopback/non-link-local IPv4".to_string())
        } else {
            match meta.category {
                AdapterCategory::Virtual | AdapterCategory::BluetoothPan => (
                    "EXCLUDED",
                    format!("category={} adapter", meta.category.as_str()),
                ),
                AdapterCategory::Wifi => (
                    "INCLUDED",
                    format!("category=wifi ({}) os_metered={:?}", meta.friendly_name, meta.os_metered),
                ),
                AdapterCategory::UsbTether => (
                    "INCLUDED",
                    format!("category=usb_tether ({}) os_metered={:?}", meta.friendly_name, meta.os_metered),
                ),
                AdapterCategory::MobileBroadband => (
                    "INCLUDED",
                    format!("category=mobile_broadband ({}) os_metered={:?}", meta.friendly_name, meta.os_metered),
                ),
                AdapterCategory::Ethernet => (
                    "INCLUDED",
                    format!("category=ethernet ({}) os_metered={:?}", meta.friendly_name, meta.os_metered),
                ),
            }
        };

        println!(
            "  [{status}] ifIndex={:<3} | name={:<28} | ip={:<15} | id={} | desc={} | reason={}",
            iface.interface_index,
            iface.name,
            masked_ip,
            if iface.id.is_empty() { "-" } else { &iface.id },
            iface.description,
            reason
        );
    }
    Ok(())
}

fn to_wan_record(a: &LiveAdapter) -> WanPathRecord {
    WanPathRecord {
        path_id: a.path_id.clone(),
        interface_id: a.interface_id.clone(),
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
        adapter_guid: a.interface_id.clone(),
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
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(60))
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
    enabled_ids: &[&str],
) {
    let mut reg = registry.lock().await;
    let all_ids: Vec<String> = reg.list_paths().into_iter().map(|p| p.path_id).collect();
    for id in all_ids {
        let on = enabled_ids.iter().any(|&e| e == id);
        if let Some(p) = reg.get_path_mut(&id) {
            p.available = on;
            p.state = if on {
                PathHealth::Healthy
            } else {
                PathHealth::Unhealthy
            };
        }
    }
}

#[derive(Debug, Default)]
struct WorkerCounters {
    app_rx_bytes: AtomicU64,
    app_tx_bytes: AtomicU64,
    req_ok: AtomicU64,
    req_http_429: AtomicU64,
    req_http_other: AtomicU64,
    req_conn_err: AtomicU64,
    req_incomplete: AtomicU64,
    req_cancelled: AtomicU64,
    streaming_segments: AtomicU64,
    streaming_stalls: AtomicU64,
    streaming_max_fetch_ms: AtomicU64,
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
    wifi_ewma_mbps: f64,
    eth_ewma_mbps: f64,
    wifi_flows_total: u64,
    eth_flows_total: u64,
    wifi_inflight: usize,
    eth_inflight: usize,
    floor_guard_forced_total: u64,
    floor_guard_explore_total: u64,
    boost_paused: bool,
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
    active_window_secs: f64,
    drain_window_secs: f64,
    idle_bg_wifi_rx_mbps: f64,
    idle_bg_eth_rx_mbps: f64,
    idle_bg_wifi_tx_mbps: f64,
    idle_bg_eth_tx_mbps: f64,
    proxy_rx_bytes_total: u64,
    app_rx_bytes_total: u64,
    os_net_rx_bytes_total: u64,
    os_wifi_rx_bytes: u64,
    os_eth_rx_bytes: u64,
    proxy_wifi_mbps: f64,
    proxy_eth_mbps: f64,
    proxy_total_mbps: f64,
    app_payload_mbps: f64,
    os_wifi_rx_mbps: f64,
    os_eth_rx_mbps: f64,
    os_net_total_rx_mbps: f64,
    proxy_vs_os_diff_pct: f64,
    app_vs_os_diff_pct: f64,
    proxy_vs_app_diff_pct: f64,
    os_diff_warning: bool,
    steady_os_wifi_median_mbps: f64,
    steady_os_eth_median_mbps: f64,
    steady_os_total_avg_mbps: f64,
    steady_os_total_median_mbps: f64,
    steady_os_total_p05_mbps: f64,
    steady_os_total_p10_mbps: f64,
    steady_os_total_p90_mbps: f64,
    steady_os_total_p95_mbps: f64,
    steady_os_total_min_mbps: f64,
    steady_os_total_max_mbps: f64,
    steady_os_wifi_share_pct: f64,
    steady_os_eth_share_pct: f64,
    rolling_5s_wifi_share_min_pct: f64,
    rolling_5s_wifi_share_max_pct: f64,
    share_in_band: bool,
    steady_os_imbalance_median_mbps: f64,
    steady_os_imbalance_p90_mbps: f64,
    steady_proxy_imbalance_median_mbps: f64,
    steady_proxy_imbalance_p90_mbps: f64,
    settle_sec: Option<u64>,
    streaming_segments: u64,
    streaming_stalls: u64,
    streaming_max_fetch_ms: u64,
    wifi_flows_dispatched: u64,
    eth_flows_dispatched: u64,
    wifi_max_inflight: usize,
    eth_max_inflight: usize,
    floor_guard_forced_total: u64,
    floor_guard_explore_total: u64,
    boost_pause_count: u64,
    boost_pause_events: Vec<String>,
    app_tx_bytes_total: u64,
    proxy_wifi_tx_bytes: u64,
    proxy_eth_tx_bytes: u64,
    os_wifi_tx_bytes: u64,
    os_eth_tx_bytes: u64,
    app_tx_mbps: f64,
    os_wifi_tx_mbps: f64,
    os_eth_tx_mbps: f64,
    os_net_total_tx_mbps: f64,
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
    workload: String,
    usage_profile: UsageProfile,
    target_url: String,
    profile: String,
    chunk_bytes: usize,
    workers: usize,
    duration_secs: u64,
    rounds: usize,
    idle_secs: u64,
    output_tag: Option<String>,
    modes_requested: Vec<String>,
    accounting_note: String,
    adapters: Vec<AdapterDescriptor>,
    topology_label: String,
    same_upstream: Option<bool>,
    dynamic_best_single_os_mbps: f64,
    dynamic_total_floor_os_mbps: f64,
    aggregation_efficiency_definition: String,
    independent_sum_baseline_os_mbps: Option<f64>,
    aggregation_efficiency_pct: Option<f64>,
    single_a_drift_pct: Option<f64>,
    single_b_drift_pct: Option<f64>,
    baseline_status: String,
    max_adapter_b_mib: u64,
    total_adapter_b_os_rx_bytes: u64,
    adapter_b_cap_exceeded: bool,
    total_os_rx_bytes_all_trials: u64,
    total_app_rx_bytes_all_trials: u64,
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

fn pct_diff(a: f64, b: f64) -> f64 {
    let denom = a.max(b);
    if denom > 0.001 {
        ((a - b).abs() / denom) * 100.0
    } else {
        0.0
    }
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
    adapter_a: Option<&LiveAdapter>,
    adapter_b: Option<&LiveAdapter>,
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

    let read_pair = |m: &HashMap<u32, (u64, u64)>, ad: Option<&LiveAdapter>| -> (u64, u64) {
        ad.and_then(|a| m.get(&a.if_index).copied()).unwrap_or((0, 0))
    };

    let (w_idle_in0, w_idle_out0) = read_pair(&os_idle_start, adapter_a);
    let (w_idle_in1, w_idle_out1) = read_pair(&os_idle_end, adapter_a);
    let (e_idle_in0, e_idle_out0) = read_pair(&os_idle_start, adapter_b);
    let (e_idle_in1, e_idle_out1) = read_pair(&os_idle_end, adapter_b);

    let idle_bg_wifi_rx_mbps =
        (w_idle_in1.saturating_sub(w_idle_in0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_wifi_tx_mbps =
        (w_idle_out1.saturating_sub(w_idle_out0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_eth_rx_mbps =
        (e_idle_in1.saturating_sub(e_idle_in0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);
    let idle_bg_eth_tx_mbps =
        (e_idle_out1.saturating_sub(e_idle_out0) as f64 * 8.0) / (idle_elapsed * 1_000_000.0);

    // 2. Configure adapter availability, policy, and clean benchmark scheduler state
    let mut enabled_ids: Vec<&str> = Vec::new();
    match mode {
        TrialMode::SingleA => {
            if let Some(a) = adapter_a {
                enabled_ids.push(&a.path_id);
            }
        }
        TrialMode::SingleB => {
            if let Some(b) = adapter_b {
                enabled_ids.push(&b.path_id);
            }
        }
        _ => {
            if let Some(a) = adapter_a {
                enabled_ids.push(&a.path_id);
            }
            if let Some(b) = adapter_b {
                enabled_ids.push(&b.path_id);
            }
        }
    }
    set_registry_availability(registry, &enabled_ids).await;
    proxy.set_scheduling_policy(mode.policy()).await;
    proxy.set_usage_profile(cfg.usage_profile).await;
    let rel = ReliabilitySettings {
        affinity_mode: mode.affinity_mode(),
        ..ReliabilitySettings::default()
    };
    proxy.set_reliability_settings(rel).await;
    proxy.reset_scheduler_state_for_benchmark().await;

    let a_id = adapter_a.map(|a| a.path_id.as_str()).unwrap_or("");
    let b_id = adapter_b.map(|b| b.path_id.as_str()).unwrap_or("");

    let base_tel = proxy.snapshot_telemetry().await;
    let base_wifi_rx = base_tel.per_path_rx_bytes.get(a_id).copied().unwrap_or(0);
    let base_eth_rx = base_tel.per_path_rx_bytes.get(b_id).copied().unwrap_or(0);
    let base_wifi_tx = base_tel.per_path_tx_bytes.get(a_id).copied().unwrap_or(0);
    let base_eth_tx = base_tel.per_path_tx_bytes.get(b_id).copied().unwrap_or(0);
    let base_wifi_flows = base_tel.per_path_total_flows.get(a_id).copied().unwrap_or(0);
    let base_eth_flows = base_tel.per_path_total_flows.get(b_id).copied().unwrap_or(0);
    let mut seen_span_ids: HashMap<u64, bool> = base_tel
        .recent_flow_spans
        .iter()
        .map(|sp| (sp.flow_id, sp.ip_unicast_if_verified))
        .collect();
    let baseline_span_count = seen_span_ids.len();

    let os_start = read_os_octets()?;
    let (mut prev_os_w_in, mut prev_os_w_out) = read_pair(&os_start, adapter_a);
    let (mut prev_os_e_in, mut prev_os_e_out) = read_pair(&os_start, adapter_b);
    let start_os_w_in = prev_os_w_in;
    let start_os_w_out = prev_os_w_out;
    let start_os_e_in = prev_os_e_in;
    let start_os_e_out = prev_os_e_out;

    let stop_flag = Arc::new(AtomicBool::new(false));
    let workers_done = Arc::new(AtomicU64::new(0));
    let counters = Arc::new(WorkerCounters::default());
    let expected_bytes: u64 = match cfg.workload {
        Workload::Streaming => STREAMING_SEGMENT_BYTES as u64,
        Workload::SingleConn | Workload::MultiConn => cfg.profile.chunk_bytes() as u64,
        Workload::UploadSingle | Workload::UploadMulti => {
            let total = cfg.upload_mib.saturating_mul(1024 * 1024);
            if cfg.workload == Workload::UploadMulti {
                (total / cfg.workers.max(1) as u64).max(1024 * 1024)
            } else {
                total.max(1024 * 1024)
            }
        }
    };
    let effective_workers = match cfg.workload {
        Workload::SingleConn | Workload::Streaming | Workload::UploadSingle => 1,
        Workload::MultiConn | Workload::UploadMulti => cfg.workers,
    };
    let is_upload = cfg.workload.is_upload();
    let use_cf_query = !is_upload && cfg.target_url.contains("speed.cloudflare.com/__down");
    let url = if is_upload {
        if cfg.target_url == TARGET_BASE_URL {
            UPLOAD_TARGET_URL.to_string()
        } else {
            cfg.target_url.clone()
        }
    } else if use_cf_query {
        if cfg.target_url.contains('?') {
            cfg.target_url.clone()
        } else {
            format!("{}?bytes={expected_bytes}", cfg.target_url)
        }
    } else {
        cfg.target_url.clone()
    };
    let is_streaming = cfg.workload == Workload::Streaming;

    // 3. Launch HTTPS worker(s) through LocalProxyServer
    let mut handles = Vec::with_capacity(effective_workers);
    for worker_idx in 0..effective_workers {
        let stop = Arc::clone(&stop_flag);
        let done_ctr = Arc::clone(&workers_done);
        let c = Arc::clone(&counters);
        let req_url = url.clone();
        let client = build_proxy_client(proxy_addr)?;
        handles.push(tokio::spawn(async move {
            if is_upload {
                let payload = vec![(0x41u8).wrapping_add(worker_idx as u8); expected_bytes as usize];
                let req_builder = client
                    .post(&req_url)
                    .header(
                        "User-Agent",
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120.0.0.0 Safari/537.36",
                    )
                    .header("Accept", "*/*")
                    .header("Referer", "https://speed.cloudflare.com/")
                    .header("Origin", "https://speed.cloudflare.com")
                    .header("Connection", "close")
                    .header("X-Workload-Bytes", expected_bytes.to_string())
                    .body(payload);
                match req_builder.send().await {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        if status >= 200 && status < 300 {
                            let _ = resp.bytes().await;
                            c.app_tx_bytes.fetch_add(expected_bytes, Ordering::Relaxed);
                            c.req_ok.fetch_add(1, Ordering::Relaxed);
                        } else {
                            if status == 429 {
                                c.req_http_429.fetch_add(1, Ordering::Relaxed);
                            } else {
                                c.req_http_other.fetch_add(1, Ordering::Relaxed);
                            }
                            let mut map = c.http_status_counts.lock().await;
                            *map.entry(status).or_insert(0) += 1;
                        }
                    }
                    Err(_) => {
                        if stop.load(Ordering::Relaxed) {
                            c.req_cancelled.fetch_add(1, Ordering::Relaxed);
                        } else {
                            c.req_conn_err.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                done_ctr.fetch_add(1, Ordering::Relaxed);
                return;
            }
            while !stop.load(Ordering::Relaxed) {
                let seg_t0 = Instant::now();
                let mut req_builder = client
                    .get(&req_url)
                    .header(
                        "User-Agent",
                        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120.0.0.0 Safari/537.36",
                    )
                    .header("Accept", "*/*")
                    .header("Referer", "https://speed.cloudflare.com/")
                    .header("Origin", "https://speed.cloudflare.com")
                    .header("Connection", "close");
                if !use_cf_query {
                    req_builder = req_builder
                        .header("Range", format!("bytes=0-{}", expected_bytes.saturating_sub(1)));
                }
                let send_fut = req_builder.send();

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
                if status != 200 && status != 206 {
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
                    if is_streaming {
                        let seg_secs = seg_t0.elapsed().as_secs_f64();
                        let seg_ms = (seg_secs * 1000.0).round() as u64;
                        c.streaming_segments.fetch_add(1, Ordering::Relaxed);
                        c.streaming_max_fetch_ms.fetch_max(seg_ms, Ordering::Relaxed);
                        if seg_secs > STREAMING_STALL_THRESHOLD_SECS {
                            c.streaming_stalls.fetch_add(1, Ordering::Relaxed);
                        }
                    }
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
    let mut prev_boost_paused = false;
    let mut boost_pause_count = 0u64;
    let mut boost_pause_events: Vec<String> = Vec::new();
    let mut aborted = false;
    let mut abort_reason: Option<String> = None;

    for sec in 0..cfg.duration_secs {
        if is_upload && workers_done.load(Ordering::Acquire) >= effective_workers as u64 {
            break;
        }
        let target = trial_t0 + Duration::from_secs(sec + 1);
        loop {
            let now = Instant::now();
            if now >= target {
                break;
            }
            if is_upload && workers_done.load(Ordering::Acquire) >= effective_workers as u64 {
                break;
            }
            tokio::time::sleep((target - now).min(Duration::from_millis(100))).await;
        }
        let tick_now = Instant::now();
        let dt = tick_now.duration_since(prev_tick).as_secs_f64().max(0.001);
        prev_tick = tick_now;

        let tel = proxy.snapshot_telemetry().await;
        for sp in &tel.recent_flow_spans {
            seen_span_ids
                .entry(sp.flow_id)
                .or_insert(sp.ip_unicast_if_verified);
        }
        let cur_w_rx = tel.per_path_rx_bytes.get(a_id).copied().unwrap_or(0);
        let cur_e_rx = tel.per_path_rx_bytes.get(b_id).copied().unwrap_or(0);
        let cur_w_flows = tel
            .per_path_total_flows
            .get(a_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(base_wifi_flows);
        let cur_e_flows = tel
            .per_path_total_flows
            .get(b_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(base_eth_flows);
        let w_inflight = tel.per_path_active_flows.get(a_id).copied().unwrap_or(0);
        let e_inflight = tel.per_path_active_flows.get(b_id).copied().unwrap_or(0);
        wifi_max_inflight = wifi_max_inflight.max(w_inflight);
        eth_max_inflight = eth_max_inflight.max(e_inflight);

        let wifi_ewma_mbps = tel.per_path_measured_bps.get(a_id).copied().unwrap_or(0.0) / 1_000_000.0;
        let eth_ewma_mbps = tel.per_path_measured_bps.get(b_id).copied().unwrap_or(0.0) / 1_000_000.0;

        let cur_app_rx = counters.app_rx_bytes.load(Ordering::Relaxed);
        let wifi_mbps = (cur_w_rx.saturating_sub(prev_w_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        let eth_mbps = (cur_e_rx.saturating_sub(prev_e_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        let app_mbps = (cur_app_rx.saturating_sub(prev_app_rx) as f64 * 8.0) / (dt * 1_000_000.0);
        prev_w_rx = cur_w_rx;
        prev_e_rx = cur_e_rx;
        prev_app_rx = cur_app_rx;

        let os_now = read_os_octets().unwrap_or_default();
        let (os_w_in, os_w_out) = read_pair(&os_now, adapter_a);
        let (os_e_in, os_e_out) = read_pair(&os_now, adapter_b);
        let os_wifi_mbps = (os_w_in.saturating_sub(prev_os_w_in) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_eth_mbps = (os_e_in.saturating_sub(prev_os_e_in) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_wifi_tx_mbps =
            (os_w_out.saturating_sub(prev_os_w_out) as f64 * 8.0) / (dt * 1_000_000.0);
        let os_eth_tx_mbps =
            (os_e_out.saturating_sub(prev_os_e_out) as f64 * 8.0) / (dt * 1_000_000.0);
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
        if tel.boost_paused && !prev_boost_paused {
            boost_pause_count = boost_pause_count.saturating_add(1);
            let reason = tel.boost_pause_reason.as_deref().unwrap_or("unspecified");
            boost_pause_events.push(format!(
                "round={round} sec={sec} reason={reason} app_mbps={app_mbps:.2} inflight={}",
                w_inflight + e_inflight
            ));
        }
        prev_boost_paused = tel.boost_paused;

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
            wifi_ewma_mbps,
            eth_ewma_mbps,
            wifi_flows_total: cur_w_flows,
            eth_flows_total: cur_e_flows,
            wifi_inflight: w_inflight,
            eth_inflight: e_inflight,
            floor_guard_forced_total: tel.floor_guard_forced_total,
            floor_guard_explore_total: tel.floor_guard_explore_total,
            boost_paused: tel.boost_paused,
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
        if is_upload && workers_done.load(Ordering::Acquire) >= effective_workers as u64 {
            break;
        }
    }

    // 5. Stop workers, safely drain/abort outstanding flows, then capture ALL three final byte
    //    counters at the same post-drain boundary so proxy, app, and OS totals cover the same window.
    stop_flag.store(true, Ordering::Relaxed);
    let active_window_secs = trial_t0.elapsed().as_secs_f64().max(0.001);
    for h in handles {
        let abort_handle = h.abort_handle();
        if tokio::time::timeout(Duration::from_millis(1500), h).await.is_err() {
            abort_handle.abort();
        }
    }
    // Wait briefly until proxy active_flows hits 0 (up to 1s) so flow-end per_path_rx_bytes commits.
    let drain_deadline = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < drain_deadline {
        if proxy.snapshot_telemetry().await.active_flows_count == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let drain_window_secs = trial_t0.elapsed().as_secs_f64().max(0.001);
    let os_end = read_os_octets().unwrap_or_default();
    let end_tel = proxy.snapshot_telemetry().await;
    for sp in &end_tel.recent_flow_spans {
        seen_span_ids
            .entry(sp.flow_id)
            .or_insert(sp.ip_unicast_if_verified);
    }

    let proxy_w_bytes = end_tel
        .per_path_rx_bytes
        .get(a_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(base_wifi_rx);
    let proxy_e_bytes = end_tel
        .per_path_rx_bytes
        .get(b_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(base_eth_rx);
    let proxy_rx_bytes_total = proxy_w_bytes.saturating_add(proxy_e_bytes);

    let proxy_wifi_tx_bytes = end_tel
        .per_path_tx_bytes
        .get(a_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(base_wifi_tx);
    let proxy_eth_tx_bytes = end_tel
        .per_path_tx_bytes
        .get(b_id)
        .copied()
        .unwrap_or(0)
        .saturating_sub(base_eth_tx);

    let app_rx_bytes_total = counters.app_rx_bytes.load(Ordering::Relaxed);
    let app_tx_bytes_total = counters.app_tx_bytes.load(Ordering::Relaxed);

    let (end_os_w_in, end_os_w_out) = read_pair(&os_end, adapter_a);
    let (end_os_e_in, end_os_e_out) = read_pair(&os_end, adapter_b);
    let os_wifi_rx_bytes = end_os_w_in.saturating_sub(start_os_w_in);
    let os_eth_rx_bytes = end_os_e_in.saturating_sub(start_os_e_in);
    let os_wifi_tx_bytes = end_os_w_out.saturating_sub(start_os_w_out);
    let os_eth_tx_bytes = end_os_e_out.saturating_sub(start_os_e_out);

    let bg_w_tx_bytes = ((idle_bg_wifi_tx_mbps * 1_000_000.0 / 8.0) * drain_window_secs) as u64;
    let bg_e_tx_bytes = ((idle_bg_eth_tx_mbps * 1_000_000.0 / 8.0) * drain_window_secs) as u64;
    let os_net_w_tx_bytes = os_wifi_tx_bytes.saturating_sub(bg_w_tx_bytes);
    let os_net_e_tx_bytes = os_eth_tx_bytes.saturating_sub(bg_e_tx_bytes);
    let app_tx_mbps = (app_tx_bytes_total as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_wifi_tx_mbps = (os_net_w_tx_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_eth_tx_mbps = (os_net_e_tx_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_net_total_tx_mbps = os_wifi_tx_mbps + os_eth_tx_mbps;

    // Subtract expected idle background bytes over the same drain_window_secs
    let bg_w_bytes = ((idle_bg_wifi_rx_mbps * 1_000_000.0 / 8.0) * drain_window_secs) as u64;
    let bg_e_bytes = ((idle_bg_eth_rx_mbps * 1_000_000.0 / 8.0) * drain_window_secs) as u64;
    let os_net_w_bytes = os_wifi_rx_bytes.saturating_sub(bg_w_bytes);
    let os_net_e_bytes = os_eth_rx_bytes.saturating_sub(bg_e_bytes);
    let os_net_rx_bytes_total = os_net_w_bytes.saturating_add(os_net_e_bytes);

    // Compute Mbps over active_window_secs (when workers were actively pulling)
    let proxy_wifi_mbps = (proxy_w_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let proxy_eth_mbps = (proxy_e_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let proxy_total_mbps = proxy_wifi_mbps + proxy_eth_mbps;
    let app_payload_mbps = (app_rx_bytes_total as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_wifi_rx_mbps = (os_net_w_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_eth_rx_mbps = (os_net_e_bytes as f64 * 8.0) / (active_window_secs * 1_000_000.0);
    let os_net_total_rx_mbps = os_wifi_rx_mbps + os_eth_rx_mbps;

    let proxy_vs_os_diff_pct = pct_diff(proxy_rx_bytes_total as f64, os_net_rx_bytes_total as f64);
    let app_vs_os_diff_pct = pct_diff(app_rx_bytes_total as f64, os_net_rx_bytes_total as f64);
    let proxy_vs_app_diff_pct = pct_diff(proxy_rx_bytes_total as f64, app_rx_bytes_total as f64);

    // Steady-state statistics (exclude sec 0..=4 when duration > 5s; OS counters are primary)
    let steady: Vec<&SecondSample> = if samples.len() > 5 {
        samples.iter().filter(|s| s.sec >= 5).collect()
    } else {
        samples.iter().collect()
    };
    let st_os_w: Vec<f64> = steady.iter().map(|s| s.os_wifi_mbps).collect();
    let st_os_e: Vec<f64> = steady.iter().map(|s| s.os_eth_mbps).collect();
    let st_os_tot: Vec<f64> = steady.iter().map(|s| s.os_wifi_mbps + s.os_eth_mbps).collect();
    let st_os_imb: Vec<f64> = steady.iter().map(|s| s.os_abs_imbalance_mbps).collect();
    let st_proxy_imb: Vec<f64> = steady.iter().map(|s| s.abs_imbalance_mbps).collect();

    // Balance-share metrics over steady-state OS counters (sec >= 5):
    // overall share per link, min/max Wi-Fi share over rolling 5-second windows,
    // and share_in_band (overall 45..=55% and every 5 s rolling window 40..=60%).
    let sum_st_w: f64 = st_os_w.iter().sum();
    let sum_st_e: f64 = st_os_e.iter().sum();
    let sum_st_tot = sum_st_w + sum_st_e;
    let steady_os_wifi_share_pct = if sum_st_tot > 0.001 {
        (sum_st_w / sum_st_tot) * 100.0
    } else {
        0.0
    };
    let steady_os_eth_share_pct = if sum_st_tot > 0.001 {
        (sum_st_e / sum_st_tot) * 100.0
    } else {
        0.0
    };
    let mut roll_min = 100.0_f64;
    let mut roll_max = 0.0_f64;
    let mut roll_count = 0usize;
    if steady.len() >= 5 {
        for win in steady.windows(5) {
            let ww: f64 = win.iter().map(|s| s.os_wifi_mbps).sum();
            let we: f64 = win.iter().map(|s| s.os_eth_mbps).sum();
            let wt = ww + we;
            if wt > 0.001 {
                let pct = (ww / wt) * 100.0;
                roll_min = roll_min.min(pct);
                roll_max = roll_max.max(pct);
                roll_count += 1;
            }
        }
    }
    let (rolling_5s_wifi_share_min_pct, rolling_5s_wifi_share_max_pct) = if roll_count > 0 {
        (roll_min, roll_max)
    } else {
        (steady_os_wifi_share_pct, steady_os_wifi_share_pct)
    };
    let share_in_band = (45.0..=55.0).contains(&steady_os_wifi_share_pct)
        && (40.0..=60.0).contains(&rolling_5s_wifi_share_min_pct)
        && (40.0..=60.0).contains(&rolling_5s_wifi_share_max_pct);

    let steady_os_total_median_mbps = percentile(&st_os_tot, 0.50);
    let settle_sec = samples.iter().find_map(|s| {
        if steady_os_total_median_mbps > 0.1
            && (s.os_wifi_mbps + s.os_eth_mbps - steady_os_total_median_mbps).abs()
                <= steady_os_total_median_mbps * 0.10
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
    let spans_ip_unicast_if_verified = total_verified
        .saturating_sub(baseline_span_count)
        .min(spans_seen);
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
        active_window_secs,
        drain_window_secs,
        idle_bg_wifi_rx_mbps,
        idle_bg_eth_rx_mbps,
        idle_bg_wifi_tx_mbps,
        idle_bg_eth_tx_mbps,
        proxy_rx_bytes_total,
        app_rx_bytes_total,
        os_net_rx_bytes_total,
        os_wifi_rx_bytes,
        os_eth_rx_bytes,
        proxy_wifi_mbps,
        proxy_eth_mbps,
        proxy_total_mbps,
        app_payload_mbps,
        os_wifi_rx_mbps,
        os_eth_rx_mbps,
        os_net_total_rx_mbps,
        proxy_vs_os_diff_pct,
        app_vs_os_diff_pct,
        proxy_vs_app_diff_pct,
        os_diff_warning: proxy_vs_os_diff_pct > 5.0,
        steady_os_wifi_median_mbps: percentile(&st_os_w, 0.50),
        steady_os_eth_median_mbps: percentile(&st_os_e, 0.50),
        steady_os_total_avg_mbps: if st_os_tot.is_empty() {
            0.0
        } else {
            st_os_tot.iter().sum::<f64>() / st_os_tot.len() as f64
        },
        steady_os_total_median_mbps,
        steady_os_total_p05_mbps: percentile(&st_os_tot, 0.05),
        steady_os_total_p10_mbps: percentile(&st_os_tot, 0.10),
        steady_os_total_p90_mbps: percentile(&st_os_tot, 0.90),
        steady_os_total_p95_mbps: percentile(&st_os_tot, 0.95),
        steady_os_total_min_mbps: st_os_tot.iter().copied().fold(f64::INFINITY, f64::min).min(steady_os_total_median_mbps),
        steady_os_total_max_mbps: st_os_tot.iter().copied().fold(0.0_f64, f64::max),
        steady_os_wifi_share_pct,
        steady_os_eth_share_pct,
        rolling_5s_wifi_share_min_pct,
        rolling_5s_wifi_share_max_pct,
        share_in_band,
        steady_os_imbalance_median_mbps: percentile(&st_os_imb, 0.50),
        steady_os_imbalance_p90_mbps: percentile(&st_os_imb, 0.90),
        steady_proxy_imbalance_median_mbps: percentile(&st_proxy_imb, 0.50),
        steady_proxy_imbalance_p90_mbps: percentile(&st_proxy_imb, 0.90),
        settle_sec,
        streaming_segments: counters.streaming_segments.load(Ordering::Relaxed),
        streaming_stalls: counters.streaming_stalls.load(Ordering::Relaxed),
        streaming_max_fetch_ms: counters.streaming_max_fetch_ms.load(Ordering::Relaxed),
        wifi_flows_dispatched: end_tel
            .per_path_total_flows
            .get(a_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(base_wifi_flows),
        eth_flows_dispatched: end_tel
            .per_path_total_flows
            .get(b_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(base_eth_flows),
        wifi_max_inflight,
        eth_max_inflight,
        floor_guard_forced_total: end_tel.floor_guard_forced_total,
        floor_guard_explore_total: end_tel.floor_guard_explore_total,
        boost_pause_count,
        boost_pause_events,
        app_tx_bytes_total,
        proxy_wifi_tx_bytes,
        proxy_eth_tx_bytes,
        os_wifi_tx_bytes,
        os_eth_tx_bytes,
        app_tx_mbps,
        os_wifi_tx_mbps,
        os_eth_tx_mbps,
        os_net_total_tx_mbps,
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
        "round,sec,wifi_mbps,eth_mbps,total_mbps,app_mbps,os_wifi_mbps,os_eth_mbps,os_wifi_tx_mbps,os_eth_tx_mbps,abs_imbalance_mbps,os_abs_imbalance_mbps,wifi_ewma_mbps,eth_ewma_mbps,wifi_flows_total,eth_flows_total,wifi_inflight,eth_inflight,floor_guard_forced_total,floor_guard_explore_total,boost_paused,req_ok,req_fail,req_cancelled"
    )
    .map_err(|e| format!("write header: {e}"))?;
    for r in rows {
        writeln!(
            f,
            "{},{},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{:.3},{},{},{},{},{},{},{},{},{},{}",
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
            r.wifi_ewma_mbps,
            r.eth_ewma_mbps,
            r.wifi_flows_total,
            r.eth_flows_total,
            r.wifi_inflight,
            r.eth_inflight,
            r.floor_guard_forced_total,
            r.floor_guard_explore_total,
            r.boost_paused,
            r.req_ok,
            r.req_fail,
            r.req_cancelled
        )
        .map_err(|e| format!("write row: {e}"))?;
    }
    Ok(())
}

fn tagged_filename(stem: &str, ext: &str, tag: Option<&str>) -> String {
    match tag {
        Some(t) => format!("{stem}_{t}.{ext}"),
        None => format!("{stem}.{ext}"),
    }
}

#[tokio::main]
async fn main() -> Result<(), String> {
    let cfg = parse_cli()?;
    if cfg.show_help {
        print_help();
        return Ok(());
    }
    if cfg.list_adapters {
        return list_all_adapters_diagnostic();
    }
    create_dir_all(&cfg.output_dir).map_err(|e| format!("create_dir_all: {e}"))?;

    let adapters = discover_physical_adapters_with_overrides(
        cfg.adapter_a_name.as_deref(),
        cfg.adapter_b_name.as_deref(),
        cfg.adapter_a_ifindex,
        cfg.adapter_b_ifindex,
    )?;
    let needs_dual = cfg.modes.iter().any(|m| m.is_dual());
    let needs_a = needs_dual || cfg.modes.contains(&TrialMode::SingleA);
    let needs_b = needs_dual || cfg.modes.contains(&TrialMode::SingleB);

    let adapter_a = adapters.first();
    let adapter_b = adapters.get(1);

    if needs_a && adapter_a.is_none() {
        return Err("Missing primary physical adapter (Adapter A / Wi-Fi not Up with IPv4)".to_string());
    }
    if needs_b && adapter_b.is_none() {
        let found_desc = adapter_a
            .map(|a| format!("{} (ifIndex={}, {})", a.name, a.if_index, a.role_tag))
            .unwrap_or_else(|| "none".to_string());
        return Err(format!(
            "Dual-adapter or single_b mode requested, but second physical adapter (Ethernet / USB tethering) is missing or disconnected. Active physical adapter(s) found: [{found_desc}]"
        ));
    }

    let mut reg = WanPathRegistry::new();
    for a in &adapters {
        reg.insert_path_record(to_wan_record(a));
    }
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

    // Pre-check: verify internet reachability independently via each active physical adapter
    let mut descriptors = Vec::new();
    let mut raw_ips: Vec<Option<String>> = Vec::new();
    for (idx, a) in adapters.iter().enumerate() {
        let should_probe = (idx == 0 && needs_a) || (idx == 1 && needs_b) || adapters.len() >= 2;
        if !should_probe {
            continue;
        }
        set_registry_availability(&registry, &[a.path_id.as_str()]).await;
        let mut probe = probe_public_ip(proxy_addr).await;
        if let Err(ref first_err) = probe {
            eprintln!("  [precheck] {} public IP probe attempt 1 failed: {first_err}; retrying once...", a.name);
            tokio::time::sleep(Duration::from_millis(500)).await;
            probe = probe_public_ip(proxy_addr).await;
        }
        let (reachable, masked, raw_opt) = match probe {
            Ok(ip) => (true, mask_public_ip(&ip), Some(ip)),
            Err(ref e) => {
                eprintln!("  [precheck] {} public IP probe failed: {e}", a.name);
                (false, "unreachable".to_string(), None)
            }
        };
        raw_ips.push(raw_opt);
        descriptors.push(AdapterDescriptor {
            role: if idx == 0 {
                format!("adapter_a ({})", a.role_tag)
            } else {
                format!("adapter_b ({})", a.role_tag)
            },
            interface_id: a.interface_id.clone(),
            path_id: a.path_id.clone(),
            name: a.name.clone(),
            description: a.description.clone(),
            kind: format!("{:?}", a.kind),
            if_index: a.if_index,
            local_ip: a.ipv4.to_string(),
            gateway: a.gateway.map(|g| g.to_string()),
            public_ip_masked: masked,
            reachable,
        });
    }

    let same_upstream = match (raw_ips.first().and_then(|o| o.as_ref()), raw_ips.get(1).and_then(|o| o.as_ref())) {
        (Some(ip_a), Some(ip_b)) => Some(ip_a == ip_b),
        _ => None,
    };
    let topology_label = match (adapters.len(), same_upstream) {
        (1, _) => "SINGLE_ADAPTER (plumbing/baseline only — dual-WAN not active)".to_string(),
        (n, Some(true)) => format!("SHARED_UPSTREAM ({n} adapters, same public IP — same-NAT load balancing, NOT true bandwidth aggregation)"),
        (n, Some(false)) => format!("INDEPENDENT_UPSTREAMS ({n} adapters, distinct public IPs)"),
        (n, None) => format!("UNDETERMINED ({n} adapters, at least one adapter failed reachability probe)"),
    };
    let commit_hash = git_short_head();

    println!("=== NM-08.A1 / NM-08.W1 Mode A Policy Benchmark ===");
    println!(
        "Commit: {} | Workload: {} | Profile: {} ({} B) | Workers: {} | Duration: {}s | Trials: {} | Idle: {}s | URL: {} | Tag: {}",
        commit_hash,
        cfg.workload.as_str(),
        cfg.profile.as_str(),
        if cfg.workload == Workload::Streaming {
            STREAMING_SEGMENT_BYTES
        } else {
            cfg.profile.chunk_bytes()
        },
        if cfg.workload == Workload::MultiConn { cfg.workers } else { 1 },
        cfg.duration_secs,
        cfg.rounds,
        cfg.idle_secs,
        cfg.target_url,
        cfg.output_tag.as_deref().unwrap_or("<none>")
    );
    for d in &descriptors {
        println!(
            "  {} | {} | id={} | ifIndex={} | local_ip={} | public_ip={} | reachable={}",
            d.role, d.name, d.interface_id, d.if_index, d.local_ip, d.public_ip_masked, d.reachable
        );
    }
    println!("Topology: {topology_label}");

    if let Some(expected) = cfg.expect_upstream {
        match (expected, same_upstream) {
            (ExpectedUpstream::Same, Some(true))
            | (ExpectedUpstream::Independent, Some(false)) => {}
            (ExpectedUpstream::Same, Some(false)) => {
                proxy.stop();
                return Err("ABORTED (--expect-upstream same): adapters reported distinct public IPs (independent upstreams)".to_string());
            }
            (ExpectedUpstream::Independent, Some(true)) => {
                proxy.stop();
                return Err("BLOCKED: shared upstream (both adapters reported the same public IP)".to_string());
            }
            (_, None) => {
                proxy.stop();
                return Err("ABORTED (--expect-upstream): could not verify public IPs on both adapters before trials".to_string());
            }
        }
    }

    if cfg.preflight_only {
        proxy.stop();
        let preflight_name = tagged_filename("preflight", "json", cfg.output_tag.as_deref());
        let preflight_path = cfg.output_dir.join(preflight_name);
        let preflight_json = serde_json::json!({
            "commit_hash": commit_hash,
            "topology_label": topology_label,
            "same_upstream": same_upstream,
            "adapters": descriptors,
        });
        std::fs::write(
            &preflight_path,
            serde_json::to_string_pretty(&preflight_json).unwrap_or_default(),
        )
        .map_err(|e| format!("write preflight.json: {e}"))?;
        println!("Pre-flight passed cleanly; saved {:?}", preflight_path);
        return Ok(());
    }

    let mut all_trials = Vec::new();
    let mut csv_by_mode: HashMap<TrialMode, Vec<SecondSample>> = HashMap::new();
    let mut total_os_rx_bytes_all_trials = 0u64;
    let mut total_app_rx_bytes_all_trials = 0u64;
    let mut total_adapter_b_os_rx_bytes =
        (cfg.prior_adapter_b_mib.max(0.0) * 1024.0 * 1024.0).round() as u64;
    let max_adapter_b_bytes = cfg.max_adapter_b_mib.saturating_mul(1024 * 1024);
    let mut adapter_b_cap_exceeded = total_adapter_b_os_rx_bytes >= max_adapter_b_bytes;

    'rounds: for round in 1..=cfg.rounds {
        if adapter_b_cap_exceeded {
            println!(
                "  !! ADAPTER B DATA CAP ALREADY REACHED ({:.2} MiB >= {} MiB): aborting before starting trials.",
                total_adapter_b_os_rx_bytes as f64 / (1024.0 * 1024.0),
                cfg.max_adapter_b_mib
            );
            break 'rounds;
        }
        let offset = (round - 1) % cfg.modes.len();
        for idx in 0..cfg.modes.len() {
            let mode = cfg.modes[(offset + idx) % cfg.modes.len()];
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
                adapter_a,
                adapter_b,
                mode,
                round,
                &cfg,
            )
            .await?;

            total_os_rx_bytes_all_trials = total_os_rx_bytes_all_trials
                .saturating_add(tr.os_wifi_rx_bytes)
                .saturating_add(tr.os_eth_rx_bytes);
            total_app_rx_bytes_all_trials =
                total_app_rx_bytes_all_trials.saturating_add(tr.app_rx_bytes_total);
            total_adapter_b_os_rx_bytes = total_adapter_b_os_rx_bytes
                .saturating_add(tr.os_eth_rx_bytes)
                .saturating_add(tr.os_eth_tx_bytes);
            let adapter_b_cum_mib = total_adapter_b_os_rx_bytes as f64 / (1024.0 * 1024.0);

            println!(
                "  -> OS_NET={:.2} Mbps (w={:.2}, e={:.2}, bg={:.2}) | OS_TX={:.2} Mbps (w={:.2}, e={:.2}) | APP={:.2} Mbps (TX={:.2}) | PROXY={:.2} Mbps (w={:.2}, e={:.2})",
                tr.os_net_total_rx_mbps,
                tr.os_wifi_rx_mbps,
                tr.os_eth_rx_mbps,
                tr.idle_bg_wifi_rx_mbps + tr.idle_bg_eth_rx_mbps,
                tr.os_net_total_tx_mbps,
                tr.os_wifi_tx_mbps,
                tr.os_eth_tx_mbps,
                tr.app_payload_mbps,
                tr.app_tx_mbps,
                tr.proxy_total_mbps,
                tr.proxy_wifi_mbps,
                tr.proxy_eth_mbps
            );
            if tr.boost_pause_count > 0 {
                println!(
                    "  -> Never-Worse pauses: count={} | events={:?}",
                    tr.boost_pause_count, tr.boost_pause_events
                );
            }
            println!(
                "  -> Bytes: proxy={} B | app={} B | os_net={} B (raw_os_w={} B, raw_os_e={} B) | diffs: proxy_vs_os={:.2}%, app_vs_os={:.2}%, proxy_vs_app={:.2}%{}",
                tr.proxy_rx_bytes_total,
                tr.app_rx_bytes_total,
                tr.os_net_rx_bytes_total,
                tr.os_wifi_rx_bytes,
                tr.os_eth_rx_bytes,
                tr.proxy_vs_os_diff_pct,
                tr.app_vs_os_diff_pct,
                tr.proxy_vs_app_diff_pct,
                if tr.os_diff_warning { " [DIAG_WARN >5%]" } else { "" }
            );
            println!(
                "  -> Est. data used: {:.2} MiB (OS raw RX) | Adapter B cumulative: {:.2} / {} MiB | flows=(w:{}, e:{}) max_inflight=(w:{}, e:{}) | fg=(forced:{}, explore:{}) | ok={} fail=(429:{}, http_other:{}, conn:{}, inc:{}) cancel={} | pin={:.1}%{}",
                (tr.os_wifi_rx_bytes + tr.os_eth_rx_bytes) as f64 / (1024.0 * 1024.0),
                adapter_b_cum_mib,
                cfg.max_adapter_b_mib,
                tr.wifi_flows_dispatched,
                tr.eth_flows_dispatched,
                tr.wifi_max_inflight,
                tr.eth_max_inflight,
                tr.floor_guard_forced_total,
                tr.floor_guard_explore_total,
                tr.req_ok,
                tr.req_http_429,
                tr.req_http_other,
                tr.req_conn_err,
                tr.req_incomplete,
                tr.req_cancelled,
                tr.pinning_verified_pct,
                if tr.invalid { " [INVALID]" } else { "" }
            );

            csv_by_mode.entry(mode).or_default().extend(rows);
            all_trials.push(tr);

            if total_adapter_b_os_rx_bytes > max_adapter_b_bytes {
                adapter_b_cap_exceeded = true;
                println!(
                    "  !! ADAPTER B DATA CAP EXCEEDED ({:.2} MiB > {} MiB): aborting remaining trials cleanly and saving partial results.",
                    adapter_b_cum_mib, cfg.max_adapter_b_mib
                );
                break 'rounds;
            }
        }
    }

    // Bookend closing baselines when both dual modes and single_a/single_b were requested,
    // so link drift across the session can be quantified (>15% marks dual results "unstable baseline").
    let mut bookend_a_steady: Option<f64> = None;
    let mut bookend_b_steady: Option<f64> = None;
    if needs_dual && !cfg.no_bookend && !adapter_b_cap_exceeded {
        for bm in [TrialMode::SingleA, TrialMode::SingleB] {
            if !cfg.modes.contains(&bm) {
                continue;
            }
            println!(
                "\n[Bookend] Repeating {} baseline at end of session ({}s active, {}s idle pre-check)...",
                bm.slug(),
                cfg.duration_secs,
                cfg.idle_secs.max(2)
            );
            let (mut tr, rows) = run_single_trial(
                &proxy,
                proxy_addr,
                &registry,
                adapter_a,
                adapter_b,
                bm,
                cfg.rounds + 1,
                &cfg,
            )
            .await?;
            total_os_rx_bytes_all_trials = total_os_rx_bytes_all_trials
                .saturating_add(tr.os_wifi_rx_bytes)
                .saturating_add(tr.os_eth_rx_bytes);
            total_app_rx_bytes_all_trials =
                total_app_rx_bytes_all_trials.saturating_add(tr.app_rx_bytes_total);
            total_adapter_b_os_rx_bytes =
                total_adapter_b_os_rx_bytes.saturating_add(tr.os_eth_rx_bytes);
            let adapter_b_cum_mib = total_adapter_b_os_rx_bytes as f64 / (1024.0 * 1024.0);
            if bm == TrialMode::SingleA {
                bookend_a_steady = Some(tr.steady_os_total_median_mbps);
            } else {
                bookend_b_steady = Some(tr.steady_os_total_median_mbps);
            }
            tr.mode = format!("{}_bookend", bm.slug());
            println!(
                "  -> Bookend {}: OS_STEADY={:.2} Mbps (p05={:.2}, p95={:.2}) | APP={:.2} Mbps | Adapter B cumulative: {:.2} / {} MiB",
                bm.slug(),
                tr.steady_os_total_median_mbps,
                tr.steady_os_total_p05_mbps,
                tr.steady_os_total_p95_mbps,
                tr.app_payload_mbps,
                adapter_b_cum_mib,
                cfg.max_adapter_b_mib
            );
            csv_by_mode.entry(bm).or_default().extend(rows);
            all_trials.push(tr);
            if total_adapter_b_os_rx_bytes > max_adapter_b_bytes {
                adapter_b_cap_exceeded = true;
                println!(
                    "  !! ADAPTER B DATA CAP EXCEEDED ({:.2} MiB > {} MiB): stopping bookends and saving partial results.",
                    adapter_b_cum_mib, cfg.max_adapter_b_mib
                );
                break;
            }
        }
    }

    proxy.stop();

    for &mode in &cfg.modes {
        let fname = tagged_filename(
            &format!("nm08_a1_bench_{}", mode.slug()),
            "csv",
            cfg.output_tag.as_deref(),
        );
        let path = cfg.output_dir.join(fname);
        let rows = csv_by_mode.get(&mode).map(|v| v.as_slice()).unwrap_or(&[]);
        write_mode_csv(&path, rows)?;
    }

    // Dynamic steady-state baseline from measured single_a / single_b (OS counters primary, excluding sec 0..=4)
    let single_a_vals: Vec<f64> = all_trials
        .iter()
        .filter(|t| t.mode == "single_a")
        .map(|t| t.steady_os_total_median_mbps)
        .collect();
    let single_b_vals: Vec<f64> = all_trials
        .iter()
        .filter(|t| t.mode == "single_b")
        .map(|t| t.steady_os_total_median_mbps)
        .collect();
    let single_a_steady = percentile(&single_a_vals, 0.50);
    let single_b_steady = percentile(&single_b_vals, 0.50);
    let best_single = single_a_steady.max(single_b_steady);
    let total_floor = best_single * 0.95;

    let single_a_drift_pct = bookend_a_steady.and_then(|end_val| {
        if single_a_steady > 0.1 {
            Some(((end_val - single_a_steady).abs() / single_a_steady) * 100.0)
        } else {
            None
        }
    });
    let single_b_drift_pct = bookend_b_steady.and_then(|end_val| {
        if single_b_steady > 0.1 {
            Some(((end_val - single_b_steady).abs() / single_b_steady) * 100.0)
        } else {
            None
        }
    });
    let max_drift = single_a_drift_pct
        .unwrap_or(0.0)
        .max(single_b_drift_pct.unwrap_or(0.0));
    let baseline_status = if !needs_dual {
        "single_adapter_only".to_string()
    } else if max_drift > 15.0 {
        "unstable baseline".to_string()
    } else {
        "stable".to_string()
    };

    let aggregation_efficiency_definition =
        "combined_steady_os_mbps / (single_a_steady_os_mbps + single_b_steady_os_mbps) * 100 (same-session baselines)".to_string();
    let independent_sum_baseline_os_mbps = if same_upstream == Some(false)
        && single_a_steady > 0.1
        && single_b_steady > 0.1
    {
        Some(single_a_steady + single_b_steady)
    } else {
        None
    };
    let best_dual_steady = all_trials
        .iter()
        .filter(|t| t.mode == "adaptive" || t.mode == "balanced_equal_share" || t.mode == "round_robin")
        .map(|t| t.steady_os_total_median_mbps)
        .fold(0.0_f64, f64::max);
    let aggregation_efficiency_pct = independent_sum_baseline_os_mbps.and_then(|sum| {
        if best_dual_steady > 0.0 && sum > 0.1 {
            Some((best_dual_steady / sum) * 100.0)
        } else {
            None
        }
    });

    let accounting_note = "Primary balance/imbalance source is Windows GetIfTable2 OS counters (os_wifi_mbps, os_eth_mbps, os_abs_imbalance_mbps), which update continuously. LocalProxyTelemetry.per_path_rx_bytes updates only at flow end (local_proxy.rs:1334,1590), so 1 Hz proxy deltas are bursty for large flows; >5% OS-vs-proxy delta is a diagnostic warning accounting for TCP/TLS/IP framing overhead and background traffic.".to_string();

    println!("\n=== Summary (Primary: OS Steady-State Counters | Dynamic best_single={best_single:.2} Mbps, 95% floor={total_floor:.2} Mbps | baseline={baseline_status}) ===");
    println!("Aggregation efficiency formula: {aggregation_efficiency_definition}");
    if let (Some(sum), Some(eff)) = (independent_sum_baseline_os_mbps, aggregation_efficiency_pct) {
        println!("Independent-link sum baseline: {sum:.2} Mbps | Best dual steady-state aggregation efficiency: {eff:.1}%");
    }
    if single_a_drift_pct.is_some() || single_b_drift_pct.is_some() {
        println!(
            "Bookend baseline drift: single_a={:?}%, single_b={:?}% (threshold <= 15% -> {})",
            single_a_drift_pct.map(|v| format!("{v:.1}")),
            single_b_drift_pct.map(|v| format!("{v:.1}")),
            baseline_status
        );
    }
    println!("Note: {accounting_note}");
    println!(
        "{:<22} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>7} {:>6} {:>5} {:>8}",
        "Mode", "AvgMbps", "MedMbps", "P10", "P90", "Min", "Max", "AppTot", "Stalls", "Errs", "WifiSh%"
    );
    for &mode in &cfg.modes {
        let ts: Vec<&TrialResult> = all_trials.iter().filter(|t| t.mode == mode.slug()).collect();
        let o_avg = percentile(&ts.iter().map(|t| t.steady_os_total_avg_mbps).collect::<Vec<_>>(), 0.50);
        let o_med = percentile(&ts.iter().map(|t| t.steady_os_total_median_mbps).collect::<Vec<_>>(), 0.50);
        let o_p10 = percentile(&ts.iter().map(|t| t.steady_os_total_p10_mbps).collect::<Vec<_>>(), 0.50);
        let o_p90 = percentile(&ts.iter().map(|t| t.steady_os_total_p90_mbps).collect::<Vec<_>>(), 0.50);
        let o_min = ts.iter().map(|t| t.steady_os_total_min_mbps).fold(f64::INFINITY, f64::min).min(o_med);
        let o_max = ts.iter().map(|t| t.steady_os_total_max_mbps).fold(0.0_f64, f64::max);
        let a_tot = percentile(&ts.iter().map(|t| t.app_payload_mbps).collect::<Vec<_>>(), 0.50);
        let stalls: u64 = ts.iter().map(|t| t.streaming_stalls).sum();
        let errs: u64 = ts
            .iter()
            .map(|t| t.req_http_429 + t.req_http_other + t.req_conn_err + t.req_incomplete)
            .sum();
        let w_sh = percentile(&ts.iter().map(|t| t.steady_os_wifi_share_pct).collect::<Vec<_>>(), 0.50);
        println!(
            "{:<22} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>7.2} {:>6} {:>5} {:>7.1}%",
            mode.slug(),
            o_avg,
            o_med,
            o_p10,
            o_p90,
            o_min,
            o_max,
            a_tot,
            stalls,
            errs,
            w_sh
        );
    }
    println!(
        "Total estimated data received across all trials: {:.2} MiB OS raw ({} B) | Adapter B: {:.2} MiB ({} B, cap {} MiB, exceeded={}) | {:.2} MiB app payload ({} B)",
        total_os_rx_bytes_all_trials as f64 / (1024.0 * 1024.0),
        total_os_rx_bytes_all_trials,
        total_adapter_b_os_rx_bytes as f64 / (1024.0 * 1024.0),
        total_adapter_b_os_rx_bytes,
        cfg.max_adapter_b_mib,
        adapter_b_cap_exceeded,
        total_app_rx_bytes_all_trials as f64 / (1024.0 * 1024.0),
        total_app_rx_bytes_all_trials
    );

    let summary = BenchmarkSummary {
        commit_hash,
        timestamp_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0),
        workload: cfg.workload.as_str().to_string(),
        usage_profile: cfg.usage_profile,
        target_url: cfg.target_url.clone(),
        profile: cfg.profile.as_str().to_string(),
        chunk_bytes: cfg.profile.chunk_bytes(),
        workers: cfg.workers,
        duration_secs: cfg.duration_secs,
        rounds: cfg.rounds,
        idle_secs: cfg.idle_secs,
        output_tag: cfg.output_tag.clone(),
        modes_requested: cfg.modes.iter().map(|m| m.slug().to_string()).collect(),
        accounting_note,
        adapters: descriptors,
        topology_label,
        same_upstream,
        dynamic_best_single_os_mbps: best_single,
        dynamic_total_floor_os_mbps: total_floor,
        aggregation_efficiency_definition,
        independent_sum_baseline_os_mbps,
        aggregation_efficiency_pct,
        single_a_drift_pct,
        single_b_drift_pct,
        baseline_status,
        max_adapter_b_mib: cfg.max_adapter_b_mib,
        total_adapter_b_os_rx_bytes,
        adapter_b_cap_exceeded,
        total_os_rx_bytes_all_trials,
        total_app_rx_bytes_all_trials,
        trials: all_trials,
    };

    let summary_name = tagged_filename("summary", "json", cfg.output_tag.as_deref());
    let summary_path = cfg.output_dir.join(summary_name);
    let json = serde_json::to_string_pretty(&summary).map_err(|e| format!("json serialize: {e}"))?;
    std::fs::write(&summary_path, json).map_err(|e| format!("write summary.json: {e}"))?;
    println!("Wrote CSVs and summary to {:?}", summary_path);

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use interface_discovery::classify_network_interface;

    fn synthetic_iface(
        id: &str,
        name: &str,
        desc: &str,
        kind: InterfaceKind,
        if_index: u32,
        ipv4: &str,
    ) -> NetworkInterface {
        NetworkInterface {
            id: id.into(),
            name: name.into(),
            description: desc.into(),
            kind,
            if_type: if kind == InterfaceKind::Wifi { 71 } else { 6 },
            operational_status: OperationalStatus::Up,
            is_up: true,
            is_physical: kind != InterfaceKind::Virtual && kind != InterfaceKind::Loopback,
            interface_index: if_index,
            ipv6_interface_index: if_index,
            addresses: vec![ipv4.parse().unwrap()],
            gateways: vec![],
            mac_address: Some("00:11:22:33:44:55".into()),
            mtu: Some(1500),
            transmit_link_speed_bps: Some(100_000_000),
            receive_link_speed_bps: Some(100_000_000),
            ipv4_metric: Some(25),
            is_default_route: false,
        }
    }

    #[test]
    fn h1b_select_physical_adapters_works_with_renamed_ethernet_3_and_wireless_2() {
        let wifi = synthetic_iface(
            "{w}",
            "Wireless 2",
            "Intel(R) Wi-Fi 6E AX211",
            InterfaceKind::Wifi,
            19,
            "192.168.1.44",
        );
        let usb = synthetic_iface(
            "{u}",
            "Ethernet 3",
            "Remote NDIS Compatible Device",
            InterfaceKind::Ethernet,
            42,
            "172.20.10.2",
        );
        let virt = synthetic_iface(
            "{v}",
            "vEthernet (WSL)",
            "Hyper-V Virtual Ethernet Adapter",
            InterfaceKind::Virtual,
            99,
            "172.18.0.1",
        );
        let classified = vec![virt, usb, wifi]
            .into_iter()
            .map(|iface| {
                let meta = classify_network_interface(&iface, None, Some(false), None);
                (iface, meta)
            })
            .collect();

        let selected = select_physical_adapters(classified, None, None, None, None);
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].name, "Wireless 2");
        assert_eq!(selected[0].role_tag, "wifi");
        assert_eq!(selected[1].name, "Ethernet 3");
        assert_eq!(selected[1].role_tag, "usb_tether");
        assert_eq!(selected[1].if_index, 42);
    }

    #[test]
    fn h1b_select_physical_adapters_honors_adapter_b_name_and_ifindex_overrides() {
        let wifi = synthetic_iface(
            "{w}",
            "Wireless 2",
            "Intel(R) Wi-Fi 6E AX211",
            InterfaceKind::Wifi,
            19,
            "192.168.1.44",
        );
        let usb3 = synthetic_iface(
            "{u3}",
            "Ethernet 3",
            "Remote NDIS Compatible Device",
            InterfaceKind::Ethernet,
            42,
            "172.20.10.2",
        );
        let usb4 = synthetic_iface(
            "{u4}",
            "Ethernet 4",
            "Remote NDIS based Internet Sharing Device",
            InterfaceKind::Ethernet,
            51,
            "10.15.37.2",
        );
        let classified: Vec<_> = vec![wifi, usb3, usb4]
            .into_iter()
            .map(|iface| {
                let meta = classify_network_interface(&iface, None, Some(false), None);
                (iface, meta)
            })
            .collect();

        let by_name = select_physical_adapters(classified.clone(), None, Some("Ethernet 4"), None, None);
        assert_eq!(by_name[1].name, "Ethernet 4");

        let by_idx = select_physical_adapters(classified, None, None, None, Some(51));
        assert_eq!(by_idx[1].name, "Ethernet 4");
        assert_eq!(by_idx[1].if_index, 51);
    }
}
