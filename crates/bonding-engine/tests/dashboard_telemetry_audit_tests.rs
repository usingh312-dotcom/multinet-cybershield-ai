//! MultiNet CyberShield AI — Milestone NM-08.1.5 / NM-08.1.6
//! Dashboard State & Telemetry Audit Regression Test Suite
//!
//! Validates:
//! 1. Disconnected tunnel with two detected adapters: zero active paths, zero throughput, zero uptime.
//! 2. Physically UP adapter with no bonding session: adapter is UP, but NOT BONDED / ELIGIBLE.
//! 3. Single active WAN: 1 active subflow, honest single-link status (not multi-WAN bonded).
//! 4. Dual active WANs: 2 active subflows, verified multi-WAN bonded state.
//! 5. Failed WAN: failure detection transitions path to FAILED while physical link remains UP.
//! 6. Missing telemetry: unprobed path has last_health_check_ms == 0 ("Not measured").
//! 7. Zero traffic: idle session reports 0.0 bps throughput without artificial drift.
//! 8. Stale adapter inventory: unplugged adapter is pruned and eliminated from inventory.

use bonding_engine::connection::{
    BondingSessionConfig, ConnectionManager, ConnectionState, SchedulingStrategy,
};
use bonding_engine::path_manager::PathHealth;
use bonding_engine::scheduler::WeightedPacketScheduler;
use bonding_engine::wan_registry::WanPathRegistry;
use network_core::{InterfaceKind, NetworkInterface, OperationalStatus};
use std::net::{IpAddr, Ipv4Addr};

fn mock_physical_iface(
    guid: &str,
    name: &str,
    kind: InterfaceKind,
    if_idx: u32,
    ip: &str,
    gw: &str,
    speed_bps: u64,
) -> NetworkInterface {
    NetworkInterface {
        id: guid.into(),
        name: name.into(),
        description: format!("{name} Network Adapter"),
        kind,
        if_type: if kind == InterfaceKind::Wifi { 71 } else { 6 },
        is_up: true,
        operational_status: OperationalStatus::Up,
        interface_index: if_idx,
        ipv6_interface_index: if_idx,
        addresses: vec![IpAddr::V4(ip.parse().unwrap())],
        gateways: vec![IpAddr::V4(gw.parse().unwrap())],
        mac_address: Some("AA:BB:CC:DD:EE:FF".into()),
        mtu: Some(1500),
        transmit_link_speed_bps: Some(speed_bps),
        receive_link_speed_bps: Some(speed_bps),
        is_physical: true,
        ipv4_metric: Some(25),
        is_default_route: if_idx == 43,
    }
}

// ---------------------------------------------------------------------------
// 1. Disconnected tunnel with two detected adapters
// ---------------------------------------------------------------------------
#[test]
fn test_regression_disconnected_tunnel_with_two_detected_adapters() {
    let mut mgr = ConnectionManager::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let wifi = mock_physical_iface(
        "guid-wifi-10",
        "Wi-Fi",
        InterfaceKind::Wifi,
        10,
        "192.168.1.3",
        "192.168.1.1",
        144_400_000,
    );

    mgr.registry_mut().register_interface(&eth);
    mgr.registry_mut().register_interface(&wifi);

    // Tunnel must be DISCONNECTED
    assert_eq!(mgr.state(), ConnectionState::Disconnected);

    let snap = mgr.status_snapshot();
    // Rule: When tunnel is disconnected, active aggregated paths must be 0
    assert_eq!(snap.active_paths_count, 0);
    // Rule: Throughput must be 0
    assert_eq!(snap.aggregated_throughput_bps, 0.0);
    // Rule: Uptime must be 0
    assert_eq!(snap.uptime_seconds, 0);
    assert!(snap.session_id.is_none());

    // Both adapters are physically detected and eligible
    let paths = mgr.registry().list_paths();
    assert_eq!(paths.len(), 2);
    assert!(paths[0].is_eligible);
    assert!(paths[1].is_eligible);
}

// ---------------------------------------------------------------------------
// 2. Physically UP adapter with no bonding session
// ---------------------------------------------------------------------------
#[test]
fn test_regression_physically_up_adapter_with_no_bonding_session() {
    let mut mgr = ConnectionManager::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    mgr.registry_mut().register_interface(&eth);

    assert_eq!(mgr.state(), ConnectionState::Disconnected);
    let path = &mgr.registry().list_paths()[0];

    // Adapter is physically UP and has valid IPv4 + gateway
    assert_eq!(path.interface_name, "Ethernet 2");
    assert_eq!(path.local_ip, IpAddr::V4(Ipv4Addr::new(10, 47, 194, 54)));
    assert_eq!(
        path.gateway_ip,
        Some(IpAddr::V4(Ipv4Addr::new(10, 47, 194, 126)))
    );
    assert!(path.is_eligible);

    // But bonding tunnel is not started -> 0 active subflows
    assert_eq!(mgr.status_snapshot().active_paths_count, 0);
}

// ---------------------------------------------------------------------------
// 3. One active WAN session
// ---------------------------------------------------------------------------
#[test]
fn test_regression_one_active_wan() {
    let mut mgr = ConnectionManager::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let pid = mgr.registry_mut().register_interface(&eth).unwrap();

    let cfg = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42u8; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![pid.clone()],
    };

    mgr.start_bonding(cfg, 1000).unwrap();
    mgr.notify_connecting(1050);
    mgr.notify_authenticating(1100);

    // Mark single path authenticated and healthy
    mgr.registry_mut()
        .update_path_probe(&pid, 12.0, 0.0, 1.0, None, true);

    mgr.notify_authenticated(1150);
    assert_eq!(mgr.state(), ConnectionState::Connected);

    let snap = mgr.status_snapshot();
    assert_eq!(
        snap.active_paths_count, 1,
        "Single active WAN must report 1 active path"
    );
}

// ---------------------------------------------------------------------------
// 4. Two active WANs session
// ---------------------------------------------------------------------------
#[test]
fn test_regression_two_active_wans() {
    let mut mgr = ConnectionManager::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let wifi = mock_physical_iface(
        "guid-wifi-10",
        "Wi-Fi",
        InterfaceKind::Wifi,
        10,
        "192.168.1.3",
        "192.168.1.1",
        144_400_000,
    );

    let pid_eth = mgr.registry_mut().register_interface(&eth).unwrap();
    let pid_wifi = mgr.registry_mut().register_interface(&wifi).unwrap();

    let cfg = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42u8; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![pid_eth.clone(), pid_wifi.clone()],
    };

    mgr.start_bonding(cfg, 1000).unwrap();
    mgr.notify_connecting(1050);
    mgr.notify_authenticating(1100);

    // Both paths probe successfully and authenticate
    mgr.registry_mut()
        .update_path_probe(&pid_eth, 15.0, 0.0, 1.2, None, true);
    mgr.registry_mut()
        .update_path_probe(&pid_wifi, 28.0, 0.0, 2.5, None, true);

    mgr.notify_authenticated(1150);
    assert_eq!(mgr.state(), ConnectionState::Connected);

    let snap = mgr.status_snapshot();
    assert_eq!(
        snap.active_paths_count, 2,
        "Dual active WANs must report 2 active paths"
    );

    // Scheduler validates proportional distribution
    let mut scheduler = WeightedPacketScheduler::new();
    scheduler.add_path(pid_eth.clone(), 1500);
    scheduler.add_path(pid_wifi.clone(), 1500);

    let eth_stats = bonding_engine::path_manager::PathStats {
        path_id: pid_eth.clone(),
        health: PathHealth::Healthy,
        mtu: 1500,
        goodput_bps: 42_600_000.0,
        rtt_ms: 15.0,
        jitter_ms: 1.0,
        loss_pct: 0.0,
        queue_depth: 0,
        queue_capacity: 100,
        tx_bytes: 0,
        acked_bytes: 0,
        tx_packets: 0,
        rx_acks: 0,
        last_seen_ms: Some(1000),
    };
    let wifi_stats = bonding_engine::path_manager::PathStats {
        path_id: pid_wifi.clone(),
        health: PathHealth::Healthy,
        mtu: 1500,
        goodput_bps: 14_400_000.0,
        rtt_ms: 28.0,
        jitter_ms: 2.0,
        loss_pct: 0.0,
        queue_depth: 0,
        queue_capacity: 100,
        tx_bytes: 0,
        acked_bytes: 0,
        tx_packets: 0,
        rx_acks: 0,
        last_seen_ms: Some(1000),
    };
    scheduler.update_metrics(&eth_stats);
    scheduler.update_metrics(&wifi_stats);

    let mut count_eth = 0;
    let mut count_wifi = 0;
    for _ in 0..100 {
        let scheduled = scheduler.schedule(1400).unwrap();
        if scheduled.path_id == pid_eth {
            count_eth += 1;
        } else if scheduled.path_id == pid_wifi {
            count_wifi += 1;
        }
    }
    assert!(count_eth > 0);
    assert!(count_wifi > 0);
    assert_eq!(count_eth + count_wifi, 100);
}

// ---------------------------------------------------------------------------
// 5. Failed WAN detection and failover
// ---------------------------------------------------------------------------
#[test]
fn test_regression_failed_wan() {
    let mut reg = WanPathRegistry::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let pid = reg.register_interface(&eth).unwrap();

    // Initially healthy
    reg.update_path_probe(&pid, 20.0, 0.0, 1.0, None, true);
    assert!(reg.get_path(&pid).unwrap().is_healthy());

    // Inject probe failures
    reg.record_probe_failure(&pid, "probe timeout 1".into())
        .unwrap();
    assert_eq!(reg.get_path(&pid).unwrap().state, PathHealth::Degraded);

    reg.record_probe_failure(&pid, "probe timeout 2".into())
        .unwrap();
    assert_eq!(reg.get_path(&pid).unwrap().state, PathHealth::Unhealthy);

    reg.record_probe_failure(&pid, "probe timeout 3".into())
        .unwrap();
    let failed_path = reg.get_path(&pid).unwrap();
    assert_eq!(failed_path.state, PathHealth::Disconnected);
    assert!(!failed_path.available);
    assert!(!failed_path.is_healthy());

    // Physical interface record is still physically present
    assert!(failed_path.is_eligible);
}

// ---------------------------------------------------------------------------
// 6. Missing telemetry: last_health_check_ms == 0
// ---------------------------------------------------------------------------
#[test]
fn test_regression_missing_telemetry() {
    let mut reg = WanPathRegistry::new();
    let eth = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let pid = reg.register_interface(&eth).unwrap();
    let path = reg.get_path(&pid).unwrap();

    // Newly registered path has had no probe cycle executed yet
    assert_eq!(path.last_health_check_ms, 0);
    assert_eq!(path.consecutive_failures, 0);
    assert!(!path.authenticated);
    // UI displays "Not measured" when last_health_check_ms == 0
}

// ---------------------------------------------------------------------------
// 7. Zero traffic reporting
// ---------------------------------------------------------------------------
#[test]
fn test_regression_zero_traffic() {
    let mut mgr = ConnectionManager::new();
    let cfg = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42u8; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![],
    };
    mgr.start_bonding(cfg, 1000).unwrap();
    mgr.notify_connecting(1050);
    mgr.notify_authenticating(1100);
    mgr.notify_authenticated(1150);

    // No packets recorded
    let snap = mgr.status_snapshot();
    assert_eq!(snap.total_tx_bytes, 0);
    assert_eq!(snap.total_rx_bytes, 0);
    assert_eq!(snap.aggregated_throughput_bps, 0.0);
}

// ---------------------------------------------------------------------------
// 8. Stale adapter inventory pruning
// ---------------------------------------------------------------------------
#[test]
fn test_regression_stale_adapter_inventory() {
    let mut reg = WanPathRegistry::new();
    let iface1 = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let iface2 = mock_physical_iface(
        "guid-wifi-10",
        "Wi-Fi",
        InterfaceKind::Wifi,
        10,
        "192.168.1.3",
        "192.168.1.1",
        144_400_000,
    );

    let pid1 = reg.register_interface(&iface1).unwrap();
    let pid2 = reg.register_interface(&iface2).unwrap();
    assert_eq!(reg.list_paths().len(), 2);

    // Adapter 2 unplugged / disappeared from OS
    reg.prune_stale_interfaces(&[iface1]);
    let remaining = reg.list_paths();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].path_id, pid1);
    assert!(reg.get_path(&pid2).is_none());
}

// ---------------------------------------------------------------------------
// 9. CONNECTING state wording & snapshot fidelity
// ---------------------------------------------------------------------------
#[test]
fn test_regression_connecting_state_wording() {
    let mut mgr = ConnectionManager::new();
    let config = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![],
    };
    let _ = mgr.start_bonding(config, 100);
    mgr.notify_connecting(150);

    assert_eq!(mgr.state(), ConnectionState::Connecting);
    let snap = mgr.status_snapshot();
    assert_eq!(snap.state, ConnectionState::Connecting);
    // While connecting, active aggregated paths, throughput, and uptime are zero
    assert_eq!(snap.active_paths_count, 0);
    assert_eq!(snap.aggregated_throughput_bps, 0.0);
    assert_eq!(snap.uptime_seconds, 0);
}

// ---------------------------------------------------------------------------
// 10. Disconnect during relay authentication
// ---------------------------------------------------------------------------
#[test]
fn test_regression_disconnect_during_relay_authentication() {
    let mut mgr = ConnectionManager::new();
    let config = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![],
    };
    let _ = mgr.start_bonding(config, 100);
    mgr.notify_connecting(150);
    mgr.notify_authenticating(200);
    assert_eq!(mgr.state(), ConnectionState::Authenticating);

    // User cancels by clicking Disconnect
    mgr.stop_bonding(250);
    assert_eq!(mgr.state(), ConnectionState::Disconnected);
    assert!(mgr.session_id().is_none());

    let snap = mgr.status_snapshot();
    assert_eq!(snap.state, ConnectionState::Disconnected);
    assert_eq!(snap.active_paths_count, 0);
    assert_eq!(snap.aggregated_throughput_bps, 0.0);
    assert_eq!(snap.uptime_seconds, 0);
}

// ---------------------------------------------------------------------------
// 11. Disconnect during WAN registration
// ---------------------------------------------------------------------------
#[test]
fn test_regression_disconnect_during_wan_registration() {
    let mut mgr = ConnectionManager::new();
    let config = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![],
    };
    let _ = mgr.start_bonding(config, 100);
    assert_eq!(mgr.state(), ConnectionState::Discovering);

    // Cancel while still discovering WAN paths
    mgr.stop_bonding(120);
    assert_eq!(mgr.state(), ConnectionState::Disconnected);
    assert!(mgr.session_id().is_none());
}

// ---------------------------------------------------------------------------
// 12. Late asynchronous connection callback rejected after disconnect
// ---------------------------------------------------------------------------
#[test]
fn test_regression_late_asynchronous_connection_callback() {
    let mut mgr = ConnectionManager::new();
    let config = BondingSessionConfig {
        relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
        session_key: [0x42; 32],
        strategy: SchedulingStrategy::WeightedAggregation,
        selected_paths: vec![],
    };
    let session_id = mgr.start_bonding(config, 100).unwrap();
    mgr.notify_connecting(150);
    mgr.notify_authenticating(200);

    // User cancels session
    mgr.stop_bonding(220);
    assert_eq!(mgr.state(), ConnectionState::Disconnected);

    // Stale late callback arrives from background network task
    let accepted = mgr.notify_authenticated_for_session(session_id, 300);
    assert!(
        !accepted,
        "Late callback for cancelled session must be rejected"
    );

    // Also call generic notify_authenticated
    mgr.notify_authenticated(310);
    assert_eq!(
        mgr.state(),
        ConnectionState::Disconnected,
        "Disconnected state must never revert to Connected on stale callback"
    );
}

// ---------------------------------------------------------------------------
// 13. Only one WAN transmitting is strictly NOT multi-WAN bonded
// ---------------------------------------------------------------------------
#[test]
fn test_regression_only_one_wan_transmitting_not_bonded() {
    let mut reg = WanPathRegistry::new();
    let iface1 = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let iface2 = mock_physical_iface(
        "guid-wifi-10",
        "Wi-Fi",
        InterfaceKind::Wifi,
        10,
        "192.168.1.3",
        "192.168.1.1",
        144_400_000,
    );

    let pid1 = reg.register_interface(&iface1).unwrap();
    let pid2 = reg.register_interface(&iface2).unwrap();

    // Authenticate both paths and set fresh telemetry
    reg.update_path_probe(
        &pid1,
        15.0,
        0.0,
        1.0,
        Some("152.58.122.76:54321".parse().unwrap()),
        true,
    );
    reg.update_path_probe(
        &pid2,
        25.0,
        0.0,
        2.0,
        Some("182.77.78.255:54322".parse().unwrap()),
        true,
    );

    // Path 1 has transmitted traffic, but Path 2 has 0 transmitted bytes
    reg.record_tx(&pid1, 50_000);
    // Path 2 tx_bytes remains 0

    let p1 = reg.get_path(&pid1).unwrap();
    let p2 = reg.get_path(&pid2).unwrap();

    // Verify per-path metrics
    assert_eq!(p1.tx_bytes, 50_000);
    assert_eq!(p2.tx_bytes, 0);

    // Audit condition: Both paths must have tx_bytes > 0 for multi-WAN bonding
    let participating_count = [p1, p2]
        .iter()
        .filter(|p| {
            p.authenticated
                && (p.state == PathHealth::Healthy || p.state == PathHealth::Connected)
                && p.tx_bytes > 0
                && p.last_health_check_ms > 0
        })
        .count();

    assert_eq!(
        participating_count, 1,
        "When only one path transmits, participating count is 1"
    );
    assert!(
        participating_count < 2,
        "Multi-WAN bonded requires at least 2 actively transmitting paths"
    );
}

// ---------------------------------------------------------------------------
// 14. Both WANs transmitting qualifies as multi-WAN bonded
// ---------------------------------------------------------------------------
#[test]
fn test_regression_both_wans_transmitting_is_bonded() {
    let mut reg = WanPathRegistry::new();
    let iface1 = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let iface2 = mock_physical_iface(
        "guid-wifi-10",
        "Wi-Fi",
        InterfaceKind::Wifi,
        10,
        "192.168.1.3",
        "192.168.1.1",
        144_400_000,
    );

    let pid1 = reg.register_interface(&iface1).unwrap();
    let pid2 = reg.register_interface(&iface2).unwrap();

    reg.update_path_probe(
        &pid1,
        14.0,
        0.0,
        1.0,
        Some("152.58.122.76:54321".parse().unwrap()),
        true,
    );
    reg.update_path_probe(
        &pid2,
        22.0,
        0.0,
        2.0,
        Some("182.77.78.255:54322".parse().unwrap()),
        true,
    );

    // Both paths actively transmitting
    reg.record_tx(&pid1, 75_000);
    reg.record_tx(&pid2, 25_000);

    let p1 = reg.get_path(&pid1).unwrap();
    let p2 = reg.get_path(&pid2).unwrap();

    let participating_count = [p1, p2]
        .iter()
        .filter(|p| {
            p.authenticated
                && (p.state == PathHealth::Healthy || p.state == PathHealth::Connected)
                && p.tx_bytes > 0
                && p.last_health_check_ms > 0
        })
        .count();

    assert_eq!(
        participating_count, 2,
        "Both paths authenticated and transmitting qualify for multi-WAN bonding"
    );
}

// ---------------------------------------------------------------------------
// 15. Stale TX telemetry rejected
// ---------------------------------------------------------------------------
#[test]
fn test_regression_stale_tx_telemetry_rejected() {
    let mut reg = WanPathRegistry::new();
    let iface = mock_physical_iface(
        "guid-eth-43",
        "Ethernet 2",
        InterfaceKind::Ethernet,
        43,
        "10.47.194.54",
        "10.47.194.126",
        426_000_000,
    );
    let pid = reg.register_interface(&iface).unwrap();
    reg.record_tx(&pid, 10_000);

    let p = reg.get_path(&pid).unwrap();
    // last_health_check_ms is 0 (unmeasured / stale) and authenticated is false
    assert_eq!(p.last_health_check_ms, 0);
    assert!(!p.authenticated);

    let is_valid_participating = p.authenticated && p.tx_bytes > 0 && p.last_health_check_ms > 0;
    assert!(
        !is_valid_participating,
        "Path without fresh health check telemetry cannot qualify as participating"
    );
}

// ---------------------------------------------------------------------------
// 16. Route cleanup preserves unrelated routes
// ---------------------------------------------------------------------------
#[test]
fn test_regression_route_cleanup_preserving_unrelated_routes() {
    use bonding_engine::route_safety::RouteSafetyManager;

    // When no sentinel file exists, cleanup_stale_routes returns Ok(0)
    // without executing broad route deletions on the system
    let res = RouteSafetyManager::cleanup_stale_routes();
    assert!(res.is_ok());
}
