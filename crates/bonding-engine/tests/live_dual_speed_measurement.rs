//! MultiNet CyberShield AI — Live Dual-WAN Speed Measurement (Case B: Fiber Wi-Fi + Mobile USB)
//!
//! Measures standalone USB Tethering throughput, standalone Wi-Fi throughput,
//! and combined simultaneous aggregated throughput with per-stream telemetry
//! and steady-state concurrent bandwidth analysis.

#![cfg(windows)]

use bonding_engine::local_proxy::{LocalProxyConfig, LocalProxyServer};
use bonding_engine::wan_registry::{WanPathRecord, WanPathRegistry, WanPolicy};
use bonding_engine::PathHealth;
use interface_discovery::discover_interfaces;
use network_core::{InterfaceKind, OperationalStatus};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
struct AdapterInfo {
    name: String,
    if_index: u32,
    ipv4: Ipv4Addr,
    gateway: Option<Ipv4Addr>,
}

fn get_active_wans() -> Vec<AdapterInfo> {
    let ifaces = discover_interfaces().unwrap_or_default();
    let mut wans = Vec::new();
    for iface in ifaces {
        let meta = interface_discovery::classify_network_interface(&iface, None, None, None);
        let is_match = matches!(
            meta.category,
            network_core::AdapterCategory::Wifi
                | network_core::AdapterCategory::UsbTether
                | network_core::AdapterCategory::MobileBroadband
                | network_core::AdapterCategory::Ethernet
        );

        let first_ipv4 = iface.addresses.iter().find_map(|ip| match ip {
            IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => Some(*v4),
            _ => None,
        });

        let gateway = iface.gateways.iter().find_map(|gw| match gw {
            IpAddr::V4(v4) => Some(*v4),
            _ => None,
        });

        if is_match && iface.is_up && iface.operational_status == OperationalStatus::Up && first_ipv4.is_some() {
            wans.push(AdapterInfo {
                name: iface.name,
                if_index: iface.interface_index,
                ipv4: first_ipv4.unwrap(),
                gateway,
            });
        }
    }
    wans
}

#[derive(Debug, Clone)]
struct StreamResult {
    stream_id: usize,
    adapter_name: String,
    bytes: usize,
    duration: Duration,
    mbps: f64,
}

async fn download_stream_timed(
    stream_id: usize,
    adapter_name: String,
    proxy_addr: SocketAddr,
    pinned_if_index: u32,
    bytes_to_fetch: usize,
) -> Result<StreamResult, String> {
    let mut stream = TcpStream::connect(proxy_addr)
        .await
        .map_err(|e| format!("Proxy connect error: {e}"))?;

    let connect_req = format!(
        "CONNECT speed.cloudflare.com:80 HTTP/1.1\r\nHost: speed.cloudflare.com:80\r\nX-Interface-Index: {}\r\n\r\n",
        pinned_if_index
    );
    stream
        .write_all(connect_req.as_bytes())
        .await
        .map_err(|e| format!("Proxy CONNECT write error: {e}"))?;

    let mut resp_buf = [0u8; 1024];
    let n = stream
        .read(&mut resp_buf)
        .await
        .map_err(|e| format!("Proxy CONNECT read error: {e}"))?;
    let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
    if !resp_str.contains("200 Connection Established") {
        return Err(format!("Proxy CONNECT rejected: {}", resp_str));
    }

    // Official Cloudflare speed test headers required to prevent HTTP 403 blocks
    let get_req = format!(
        "GET /__down?bytes={} HTTP/1.1\r\n\
         Host: speed.cloudflare.com\r\n\
         User-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/120.0.0.0 Safari/537.36\r\n\
         Accept: */*\r\n\
         Referer: https://speed.cloudflare.com/\r\n\
         Origin: https://speed.cloudflare.com\r\n\
         Connection: close\r\n\r\n",
        bytes_to_fetch
    );

    let t_data_start = Instant::now();
    stream
        .write_all(get_req.as_bytes())
        .await
        .map_err(|e| format!("HTTP GET write error: {e}"))?;

    let mut body_bytes = 0usize;
    let mut chunk = [0u8; 65536];
    let mut first = true;
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                if first {
                    first = false;
                    let head = String::from_utf8_lossy(&chunk[..n.min(512)]);
                    if !head.contains("200 OK") {
                        let status_line = head.lines().next().unwrap_or("Unknown");
                        return Err(format!("Cloudflare error status: {}", status_line));
                    }
                    if let Some(pos) = head.find("\r\n\r\n") {
                        let payload_len = n.saturating_sub(pos + 4);
                        body_bytes += payload_len;
                        if body_bytes >= bytes_to_fetch {
                            break;
                        }
                        continue;
                    }
                }
                body_bytes += n;
                if body_bytes >= bytes_to_fetch {
                    break;
                }
            }
            Err(e) => return Err(format!("Stream read error: {e}")),
        }
    }
    let dur = t_data_start.elapsed();
    let mbps = (body_bytes as f64 * 8.0) / (dur.as_secs_f64().max(0.001) * 1_000_000.0);

    Ok(StreamResult {
        stream_id,
        adapter_name,
        bytes: body_bytes,
        duration: dur,
        mbps,
    })
}

#[tokio::test]
#[ignore = "Requires 2 live physical WAN adapters and internet access"]
async fn test_measure_live_dual_wan_throughput() {
    println!("\n==================================================================");
    println!("     MULTINET CYBERSHIELD AI — LIVE DUAL-WAN SPEED TEST");
    println!("     Mode: CASE B (Independent Fiber Wi-Fi + Mobile USB 4G/5G)");
    println!("==================================================================");

    let wans = get_active_wans();
    if wans.len() < 2 {
        panic!("Requires 2 physical WANs, found: {}", wans.len());
    }

    let usb_wan = wans
        .iter()
        .find(|w| {
            let meta = w.name.to_lowercase();
            meta.contains("remote ndis")
                || meta.contains("rndis")
                || meta.contains("usb")
                || (!meta.contains("wi-fi") && !meta.contains("wifi") && meta.contains("ethernet"))
        })
        .expect("Secondary USB/Ethernet WAN");
    let wifi_wan = wans
        .iter()
        .find(|w| w.if_index != usb_wan.if_index && (w.name.to_lowercase().contains("wi-fi") || w.name.to_lowercase().contains("wifi")))
        .or_else(|| wans.iter().find(|w| w.if_index != usb_wan.if_index))
        .expect("Primary Wi-Fi WAN");

    println!("Detected Physical Adapters:");
    println!("  • USB Tethering (Mobile): {} (Idx: {}, IP: {}, Gateway: {:?})", usb_wan.name, usb_wan.if_index, usb_wan.ipv4, usb_wan.gateway);
    println!("  • Wi-Fi (Home Fiber)   : {} (Idx: {}, IP: {}, Gateway: {:?})", wifi_wan.name, wifi_wan.if_index, wifi_wan.ipv4, wifi_wan.gateway);

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    for w in &[usb_wan, wifi_wan] {
        let record = WanPathRecord {
            path_id: format!("wan-{}", w.if_index),
            interface_id: format!("guid-{}", w.if_index),
            interface_name: w.name.clone(),
            mac_address: None,
            kind: if w.name.to_lowercase().contains("wi-fi") {
                InterfaceKind::Wifi
            } else {
                InterfaceKind::Ethernet
            },
            local_ip: IpAddr::V4(w.ipv4),
            gateway_ip: w.gateway.map(IpAddr::V4),
            mtu: 1500,
            state: PathHealth::Healthy,
            available: true,
            rtt_ms: 15.0,
            loss_pct: 0.0,
            jitter_ms: 1.0,
            estimated_bandwidth_bps: 100_000_000.0,
            last_health_check_ms: 1000,
            consecutive_failures: 0,
            last_error: None,
            tx_bytes: 0,
            acked_bytes: 0,
            adapter_guid: format!("guid-{}", w.if_index),
            interface_index: w.if_index,
            relay_observed_ip: None,
            authenticated: true,
            relay_reachable: true,
            is_eligible: true,
            policy: WanPolicy::Primary,
            is_metered: false,
            data_limit_bytes: None,
            data_used_bytes: 0,
            data_limit_reached: false,
        };
        registry.lock().await.insert_path_record(record);
    }

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(10),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };
    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    println!("Local Winsock Pinned Proxy active on: {}\n", proxy_addr);

    let bytes_per_stream = 10 * 1024 * 1024; // 10 MB per stream

    // --- PHASE 1: Standalone USB Tethering (3 streams) ---
    println!(">>> [1/3] Testing Standalone USB Tethering (Mobile 4G/5G)...");
    let t_usb_start = Instant::now();
    let mut usb_handles = Vec::new();
    for sid in 1..=3 {
        let p = proxy_addr;
        let if_idx = usb_wan.if_index;
        let name = usb_wan.name.clone();
        usb_handles.push(tokio::spawn(async move {
            download_stream_timed(sid, name, p, if_idx, bytes_per_stream).await
        }));
    }
    let mut usb_results = Vec::new();
    for h in usb_handles {
        match h.await.unwrap() {
            Ok(res) => {
                println!("    Stream #{}: {:.2} MB in {:.2}s -> {:.2} Mbps", res.stream_id, res.bytes as f64 / (1024.0*1024.0), res.duration.as_secs_f64(), res.mbps);
                usb_results.push(res);
            }
            Err(e) => eprintln!("    USB stream error: {}", e),
        }
    }
    let usb_wall_time = t_usb_start.elapsed().as_secs_f64();
    let usb_total_bytes: usize = usb_results.iter().map(|r| r.bytes).sum();
    let usb_aggregate_mbps = (usb_total_bytes as f64 * 8.0) / (usb_wall_time * 1_000_000.0);
    println!("  => USB Tethering Aggregate: {:.2} Mbps ({:.2} MB in {:.2}s)\n", usb_aggregate_mbps, usb_total_bytes as f64 / (1024.0*1024.0), usb_wall_time);

    // --- PHASE 2: Standalone Wi-Fi (3 streams) ---
    println!(">>> [2/3] Testing Standalone Wi-Fi (Home Broadband)...");
    let t_wifi_start = Instant::now();
    let mut wifi_handles = Vec::new();
    for sid in 1..=3 {
        let p = proxy_addr;
        let if_idx = wifi_wan.if_index;
        let name = wifi_wan.name.clone();
        wifi_handles.push(tokio::spawn(async move {
            download_stream_timed(sid, name, p, if_idx, bytes_per_stream).await
        }));
    }
    let mut wifi_results = Vec::new();
    for h in wifi_handles {
        match h.await.unwrap() {
            Ok(res) => {
                println!("    Stream #{}: {:.2} MB in {:.2}s -> {:.2} Mbps", res.stream_id, res.bytes as f64 / (1024.0*1024.0), res.duration.as_secs_f64(), res.mbps);
                wifi_results.push(res);
            }
            Err(e) => eprintln!("    Wi-Fi stream error: {}", e),
        }
    }
    let wifi_wall_time = t_wifi_start.elapsed().as_secs_f64();
    let wifi_total_bytes: usize = wifi_results.iter().map(|r| r.bytes).sum();
    let wifi_aggregate_mbps = (wifi_total_bytes as f64 * 8.0) / (wifi_wall_time * 1_000_000.0);
    println!("  => Wi-Fi Aggregate: {:.2} Mbps ({:.2} MB in {:.2}s)\n", wifi_aggregate_mbps, wifi_total_bytes as f64 / (1024.0*1024.0), wifi_wall_time);

    // --- PHASE 3: Simultaneous Multi-WAN (3 USB + 3 Wi-Fi = 6 parallel streams) ---
    println!(">>> [3/3] Testing SIMULTANEOUS COMBINED Multi-WAN (6 parallel streams)...");
    let t_comb_start = Instant::now();
    let mut comb_handles = Vec::new();

    // 3 streams on USB
    for sid in 1..=3 {
        let p = proxy_addr;
        let if_idx = usb_wan.if_index;
        let name = format!("USB-{}", sid);
        comb_handles.push(tokio::spawn(async move {
            download_stream_timed(sid, name, p, if_idx, bytes_per_stream).await
        }));
    }
    // 3 streams on Wi-Fi simultaneously
    for sid in 4..=6 {
        let p = proxy_addr;
        let if_idx = wifi_wan.if_index;
        let name = format!("Wi-Fi-{}", sid);
        comb_handles.push(tokio::spawn(async move {
            download_stream_timed(sid, name, p, if_idx, bytes_per_stream).await
        }));
    }

    let mut comb_results = Vec::new();
    for h in comb_handles {
        if let Ok(Ok(res)) = h.await {
            println!("    Stream #{}: [{}] {:.2} MB in {:.2}s -> {:.2} Mbps", res.stream_id, res.adapter_name, res.bytes as f64 / (1024.0*1024.0), res.duration.as_secs_f64(), res.mbps);
            comb_results.push(res);
        }
    }

    let comb_wall_time = t_comb_start.elapsed().as_secs_f64();
    let comb_usb_bytes: usize = comb_results.iter().filter(|r| r.stream_id <= 3).map(|r| r.bytes).sum();
    let comb_wifi_bytes: usize = comb_results.iter().filter(|r| r.stream_id >= 4).map(|r| r.bytes).sum();
    let comb_total_bytes = comb_usb_bytes + comb_wifi_bytes;

    let comb_total_mbps = (comb_total_bytes as f64 * 8.0) / (comb_wall_time * 1_000_000.0);
    let comb_usb_mbps = (comb_usb_bytes as f64 * 8.0) / (comb_wall_time * 1_000_000.0);
    let comb_wifi_mbps = (comb_wifi_bytes as f64 * 8.0) / (comb_wall_time * 1_000_000.0);

    let stream_sum_mbps: f64 = comb_results.iter().map(|r| r.mbps).sum();
    let theoretical_sum = usb_aggregate_mbps + wifi_aggregate_mbps;
    let efficiency = if theoretical_sum > 0.0 {
        (comb_total_mbps / theoretical_sum) * 100.0
    } else {
        0.0
    };

    println!("\n==================================================================");
    println!("                     FINAL CASE B RESULTS");
    println!("==================================================================");
    println!("1. Standalone USB Tethering (Mobile) : {:.2} Mbps", usb_aggregate_mbps);
    println!("2. Standalone Wi-Fi (Home Fiber)     : {:.2} Mbps", wifi_aggregate_mbps);
    println!("------------------------------------------------------------------");
    println!("Theoretical Max Sum (USB + Wi-Fi)    : {:.2} Mbps", theoretical_sum);
    println!("3. Simultaneous Combined Throughput   : {:.2} Mbps (Wall-clock rate)", comb_total_mbps);
    println!("   • Sum of Concurrent Stream Rates  : {:.2} Mbps", stream_sum_mbps);
    println!("   • USB Delivered                   : {:.2} Mbps ({:.1}%)", comb_usb_mbps, (comb_usb_bytes as f64 / comb_total_bytes.max(1) as f64) * 100.0);
    println!("   • Wi-Fi Delivered                 : {:.2} Mbps ({:.1}%)", comb_wifi_mbps, (comb_wifi_bytes as f64 / comb_total_bytes.max(1) as f64) * 100.0);
    println!("Aggregation Bonding Efficiency        : {:.1} %", efficiency);
    println!("Total Data Transferred Simultaneously : {:.2} MB in {:.2} seconds", comb_total_bytes as f64 / (1024.0*1024.0), comb_wall_time);
    println!("==================================================================\n");

    server.stop();
}
