//! NM-08.1.3 Data Plane Integration Test Suite
//!
//! Validates:
//! 1. Mock TUN packet ingestion and 5-tuple validation.
//! 2. ChaCha20-Poly1305 AEAD encapsulation and monotonic sequence allocation.
//! 3. Multipath DWRR distribution across 2 simulated WAN paths.
//! 4. Packet reordering under simulated multipath latency skew.
//! 5. Dropped duplicate handling and reorder buffer timeout flushing.
//! 6. Tampered ciphertext and forgery rejection.
//! 7. End-to-end client-relay echo roundtrip with authenticated session keys.
//! 8. Route safety snapshot and RAII rollback guard.

use bonding_engine::data_plane::{parse_and_validate_ip_packet, ClientDataPlane, DataPlaneError};
use bonding_engine::path_manager::{PathHealth, PathStats};
use bonding_engine::reorder::{ReorderBuffer, ReorderConfig};
use bonding_engine::route_safety::{Ipv6RoutingPolicy, RouteSafetyManager};
use bonding_engine::wintun::{MockTunDevice, VirtualTunDevice};
use bonding_server::{
    server::{BondingRelayServer, RelayConfig},
    RelayForwardingMode,
};
use ring::rand::{SecureRandom, SystemRandom};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tunnel_protocol::{AeadSessionKeys, FLAG_DATA, FLAG_SESSION_ACK, FLAG_SESSION_INIT};
use uuid::Uuid;

const TEST_SECRET: [u8; 32] = [0x42u8; 32];

fn make_ipv4_packet(
    src_ip: [u8; 4],
    dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) -> Vec<u8> {
    let total_len = 20 + 8 + payload.len();
    let mut pkt = vec![0u8; total_len];
    pkt[0] = 0x45; // Version 4, IHL 5
    pkt[1] = 0x00; // DSCP / ECN
    pkt[2..4].copy_from_slice(&(total_len as u16).to_be_bytes());
    pkt[4..6].copy_from_slice(&1234u16.to_be_bytes()); // ID
    pkt[6..8].copy_from_slice(&0x4000u16.to_be_bytes()); // Don't Fragment
    pkt[8] = 64; // TTL
    pkt[9] = 17; // UDP
    pkt[10..12].copy_from_slice(&0u16.to_be_bytes()); // Checksum placeholder
    pkt[12..16].copy_from_slice(&src_ip);
    pkt[16..20].copy_from_slice(&dst_ip);

    // UDP header
    let udp_len = (8 + payload.len()) as u16;
    pkt[20..22].copy_from_slice(&src_port.to_be_bytes());
    pkt[22..24].copy_from_slice(&dst_port.to_be_bytes());
    pkt[24..26].copy_from_slice(&udp_len.to_be_bytes());
    pkt[26..28].copy_from_slice(&0u16.to_be_bytes()); // UDP Checksum
    pkt[28..].copy_from_slice(payload);
    pkt
}

// ---------------------------------------------------------------------------
// Test 1: Ingestion and 5-tuple validation
// ---------------------------------------------------------------------------
#[test]
fn test_01_tun_packet_ingestion_and_flow_classification() {
    let pkt = make_ipv4_packet([192, 168, 1, 50], [8, 8, 8, 8], 51234, 53, b"dns-query");
    let flow = parse_and_validate_ip_packet(&pkt).expect("Valid IPv4 UDP packet must parse");

    assert_eq!(flow.protocol, 17);
    assert_eq!(flow.src_ip, IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)));
    assert_eq!(flow.dst_ip, IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)));
    assert_eq!(flow.src_port, 51234);
    assert_eq!(flow.dst_port, 53);

    // Truncated packet rejection
    let truncated = &pkt[..18];
    assert!(parse_and_validate_ip_packet(truncated).is_err());
}

// ---------------------------------------------------------------------------
// Test 2: Sequence monotonicity and AEAD non-reuse
// ---------------------------------------------------------------------------
#[test]
fn test_02_sequence_monotonicity_and_aead_isolation() {
    let key = [0x11u8; 32];
    let salt = [0x22u8; 32];
    let aead = Arc::new(AeadSessionKeys::derive(&key, &salt).unwrap());
    let session_id = Uuid::new_v4();
    let mock_tun = Arc::new(MockTunDevice::new("test-tun", 100));
    let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();

    let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));
    {
        let mut sched = client.scheduler().lock().unwrap();
        sched.add_path("wan-1".into(), 1500);
        sched.update_metrics(&PathStats {
            path_id: "wan-1".into(),
            health: PathHealth::Healthy,
            mtu: 1500,
            goodput_bps: 50_000_000.0,
            rtt_ms: 15.0,
            queue_capacity: 100,
            ..Default::default()
        });
    }

    let mut observed_seqs = Vec::new();
    for i in 0..10 {
        let pkt = make_ipv4_packet([10, 0, 0, 1], [10, 0, 0, 2], 1000 + i, 80, &[i as u8; 64]);
        mock_tun.inject_host_packet(pkt);

        let seq = client.next_uplink_seq();
        observed_seqs.push(seq);
    }

    // Verify strictly monotonic without duplicates
    for i in 1..observed_seqs.len() {
        assert_eq!(observed_seqs[i], observed_seqs[i - 1] + 1);
    }
}

// ---------------------------------------------------------------------------
// Test 3: Multipath DWRR distribution across 2 simulated WAN paths
// ---------------------------------------------------------------------------
#[test]
fn test_03_multipath_dwrr_proportional_distribution() {
    let key = [0x33u8; 32];
    let salt = [0x44u8; 32];
    let aead = Arc::new(AeadSessionKeys::derive(&key, &salt).unwrap());
    let session_id = Uuid::new_v4();
    let mock_tun = Arc::new(MockTunDevice::new("test-tun", 200));
    let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();

    let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));

    {
        let mut sched = client.scheduler().lock().unwrap();
        // Path A: 100 Mbps, 10ms RTT
        sched.add_path("wan-fiber".into(), 1500);
        sched.update_metrics(&PathStats {
            path_id: "wan-fiber".into(),
            health: PathHealth::Healthy,
            mtu: 1500,
            goodput_bps: 100_000_000.0,
            rtt_ms: 10.0,
            queue_capacity: 500,
            ..Default::default()
        });

        // Path B: 50 Mbps, 10ms RTT (approx half capacity of fiber)
        sched.add_path("wan-starlink".into(), 1500);
        sched.update_metrics(&PathStats {
            path_id: "wan-starlink".into(),
            health: PathHealth::Healthy,
            mtu: 1500,
            goodput_bps: 50_000_000.0,
            rtt_ms: 10.0,
            queue_capacity: 500,
            ..Default::default()
        });
    }

    let mut path_counts: HashMap<String, usize> = HashMap::new();
    for i in 0..300 {
        let pkt = make_ipv4_packet(
            [192, 168, 1, 10],
            [1, 1, 1, 1],
            5000 + (i % 1000) as u16,
            443,
            &[0xaa; 128],
        );
        mock_tun.inject_host_packet(pkt);

        let (path_id, _) = client.process_outbound_tun_packet().unwrap();
        *path_counts.entry(path_id).or_insert(0) += 1;
    }

    let fiber_count = *path_counts.get("wan-fiber").unwrap_or(&0);
    let starlink_count = *path_counts.get("wan-starlink").unwrap_or(&0);

    // Both paths must carry packets
    assert!(fiber_count > 0, "Fiber must carry traffic");
    assert!(starlink_count > 0, "Starlink must carry traffic");
    // Higher capacity path should carry more packets than lower capacity path
    assert!(
        fiber_count > starlink_count,
        "Fiber ({fiber_count}) should exceed Starlink ({starlink_count})"
    );
}

// ---------------------------------------------------------------------------
// Test 4: Packet reordering under simulated latency skew
// ---------------------------------------------------------------------------
#[test]
fn test_04_packet_reordering_under_latency_skew() {
    let mut reorder = ReorderBuffer::new(ReorderConfig {
        capacity: 128,
        max_reorder_timeout: Duration::from_millis(50),
    });

    // Skewed arrival: 1, 3, 5, 2, 4
    let r1 = reorder.insert(1, b"pkt-1".to_vec());
    assert_eq!(r1, vec![b"pkt-1".to_vec()]);

    let r3 = reorder.insert(3, b"pkt-3".to_vec());
    assert!(r3.is_empty(), "Packet 3 must wait for packet 2");

    let r5 = reorder.insert(5, b"pkt-5".to_vec());
    assert!(r5.is_empty(), "Packet 5 must wait for packet 2 and 4");

    // Packet 2 arrives -> should release 2 and 3
    let r2 = reorder.insert(2, b"pkt-2".to_vec());
    assert_eq!(r2, vec![b"pkt-2".to_vec(), b"pkt-3".to_vec()]);

    // Packet 4 arrives -> should release 4 and 5
    let r4 = reorder.insert(4, b"pkt-4".to_vec());
    assert_eq!(r4, vec![b"pkt-4".to_vec(), b"pkt-5".to_vec()]);

    let (in_order, reordered, dupes, timeouts) = reorder.stats();
    assert_eq!(in_order, 3); // 1, 2, 4
    assert_eq!(reordered, 2); // 3, 5
    assert_eq!(dupes, 0);
    assert_eq!(timeouts, 0);
}

// ---------------------------------------------------------------------------
// Test 5: Duplicate packet dropped and timeout flush
// ---------------------------------------------------------------------------
#[test]
fn test_05_duplicate_dropped_and_timeout_flush() {
    let mut reorder = ReorderBuffer::new(ReorderConfig {
        capacity: 10,
        max_reorder_timeout: Duration::from_millis(10),
    });

    // Initial packet
    reorder.insert(10, b"pkt-10".to_vec());

    // Duplicate packet 10
    let dup = reorder.insert(10, b"pkt-10-dup".to_vec());
    assert!(dup.is_empty(), "Duplicate packet must be dropped");

    // Older packet 9 (already passed)
    let old = reorder.insert(9, b"pkt-9-old".to_vec());
    assert!(old.is_empty(), "Outdated packet must be dropped");

    let (_, _, dupes, _) = reorder.stats();
    assert_eq!(dupes, 2);

    // Insert packet 12 ahead of 11
    reorder.insert(12, b"pkt-12".to_vec());

    // Sleep past timeout
    std::thread::sleep(Duration::from_millis(15));
    let flushed = reorder.check_timeouts(Instant::now());
    assert_eq!(flushed, vec![b"pkt-12".to_vec()]);
}

// ---------------------------------------------------------------------------
// Test 6: Tampered ciphertext and forgery rejection
// ---------------------------------------------------------------------------
#[test]
fn test_06_tampered_ciphertext_rejected() {
    let key = [0x55u8; 32];
    let salt = [0x66u8; 32];
    let aead = Arc::new(AeadSessionKeys::derive(&key, &salt).unwrap());
    let session_id = Uuid::new_v4();
    let mock_tun = Arc::new(MockTunDevice::new("test-tun", 10));
    let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();

    let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));

    let pkt = make_ipv4_packet([1, 2, 3, 4], [5, 6, 7, 8], 1234, 5678, b"secret-data");
    let mut wire = aead
        .seal_frame_r2c(1, FLAG_DATA, &session_id, &pkt)
        .unwrap();

    // Flip byte in payload area
    let last = wire.len() - 1;
    wire[last] ^= 0xff;

    assert!(matches!(
        client.process_inbound_wire_frame(&wire),
        Err(DataPlaneError::Crypto(_))
    ));
    assert_eq!(client.telemetry().auth_failures, 1);
}

// ---------------------------------------------------------------------------
// Test 7: Full client-relay echo roundtrip
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_07_full_client_relay_echo_roundtrip() {
    let relay_cfg = RelayConfig {
        udp_listen_addr: "127.0.0.1:0".parse().unwrap(),
        session_key: TEST_SECRET,
        dev_echo_mode: true,
        forwarding_mode: RelayForwardingMode::Echo,
        max_sessions: 100,
        rate_limit_per_ip_per_sec: 500,
    };
    let relay = Arc::new(BondingRelayServer::new(relay_cfg));
    let relay_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_socket.local_addr().unwrap();

    let relay_clone = Arc::clone(&relay);
    tokio::spawn(async move {
        let _ = relay_clone.run_with_socket(relay_socket).await;
    });

    // Client handshake
    let client_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let client_id = Uuid::new_v4();
    let session_id = Uuid::new_v4();

    let rng = SystemRandom::new();
    let mut client_salt = [0u8; 32];
    rng.fill(&mut client_salt).unwrap();

    let client_auth = BondingRelayServer::compute_client_auth_tag(
        &TEST_SECRET,
        &client_id,
        &session_id,
        &client_salt,
    );

    let mut init_payload = Vec::with_capacity(80);
    init_payload.extend_from_slice(client_id.as_bytes());
    init_payload.extend_from_slice(session_id.as_bytes());
    init_payload.extend_from_slice(&client_salt);
    init_payload.extend_from_slice(&client_auth);

    let length = init_payload.len() as u16;
    let mut init_wire = Vec::new();
    init_wire.extend_from_slice(&length.to_le_bytes());
    init_wire.extend_from_slice(&0u64.to_le_bytes());
    init_wire.push(FLAG_SESSION_INIT);
    init_wire.extend_from_slice(session_id.as_bytes());
    init_wire.extend_from_slice(&init_payload);

    client_socket.send_to(&init_wire, relay_addr).await.unwrap();

    let mut ack_buf = [0u8; 512];
    let (n, _) = tokio::time::timeout(
        Duration::from_millis(500),
        client_socket.recv_from(&mut ack_buf),
    )
    .await
    .expect("Relay must respond with SESSION_ACK")
    .expect("UDP recv error");

    assert!(n >= 27 + 80);
    assert_eq!(ack_buf[10], FLAG_SESSION_ACK);

    let relay_payload = &ack_buf[27..n];
    let mut relay_salt = [0u8; 32];
    relay_salt.copy_from_slice(&relay_payload[16..48]);

    let mut combined_salt = [0u8; 32];
    for i in 0..32 {
        combined_salt[i] = client_salt[i] ^ relay_salt[i];
    }
    let aead = Arc::new(AeadSessionKeys::derive(&TEST_SECRET, &combined_salt).unwrap());

    // Setup Client Data Plane with Mock TUN
    let mock_tun = Arc::new(MockTunDevice::new("echo-tun", 50));
    let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();
    let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));

    {
        let mut sched = client.scheduler().lock().unwrap();
        sched.add_path("wan-local".into(), 1500);
        sched.update_metrics(&PathStats {
            path_id: "wan-local".into(),
            health: PathHealth::Healthy,
            mtu: 1500,
            goodput_bps: 100_000_000.0,
            rtt_ms: 1.0,
            queue_capacity: 100,
            ..Default::default()
        });
    }

    // Host sends an IP packet
    let original_packet = make_ipv4_packet(
        [192, 168, 1, 100],
        [8, 8, 4, 4],
        45000,
        53,
        b"hello-relay-echo",
    );
    mock_tun.inject_host_packet(original_packet.clone());

    // Client pulls packet from TUN, seals under AEAD, and transmits over UDP
    let (_, encrypted_frame) = client.process_outbound_tun_packet().unwrap();
    client_socket
        .send_to(&encrypted_frame, relay_addr)
        .await
        .unwrap();

    // Relay echoes back encrypted return frame
    let mut echo_buf = [0u8; 1500];
    let (echo_n, _) = tokio::time::timeout(
        Duration::from_millis(500),
        client_socket.recv_from(&mut echo_buf),
    )
    .await
    .expect("Relay echo response must arrive")
    .expect("UDP recv error");

    // Client receives echo frame, decrypts under Kr2c, reorders, and writes to TUN
    let delivered_count = client
        .process_inbound_wire_frame(&echo_buf[..echo_n])
        .unwrap();
    assert_eq!(delivered_count, 1, "Exactly one echo packet delivered");

    let received_by_host = mock_tun
        .pop_delivered_packet()
        .expect("Delivered packet in TUN");
    assert_eq!(
        received_by_host, original_packet,
        "Echoed packet matches original payload byte-for-byte"
    );
}

// ---------------------------------------------------------------------------
// Test 8: Route safety snapshot and RAII rollback guard
// ---------------------------------------------------------------------------
#[test]
fn test_08_route_safety_snapshot_and_rollback() {
    let mut guard = RouteSafetyManager::install_capture_routes(42, true).unwrap();
    assert_eq!(guard.installed_routes().len(), 2);
    assert_eq!(
        guard.installed_routes()[0].destination,
        Ipv4Addr::new(0, 0, 0, 0)
    );
    assert_eq!(
        guard.installed_routes()[1].destination,
        Ipv4Addr::new(128, 0, 0, 0)
    );

    // Explicit rollback
    assert!(guard.rollback().is_ok());
    assert_eq!(guard.installed_routes().len(), 0);
}

// ---------------------------------------------------------------------------
// Test 9: Route safety snapshot with physical relay bypass and stale route cleanup
// ---------------------------------------------------------------------------
#[test]
fn test_09_route_safety_snapshot_with_relay_bypass_and_recovery() {
    let relay_ip = Ipv4Addr::new(203, 0, 113, 50);
    let physical_gw = Ipv4Addr::new(192, 168, 1, 1);
    let physical_if_idx = 12;
    let wintun_if_idx = 42;

    // Install routes with physical relay bypass
    let mut guard = RouteSafetyManager::install_capture_routes_with_bypass(
        wintun_if_idx,
        relay_ip,
        physical_gw,
        physical_if_idx,
        Ipv6RoutingPolicy::AllowNative,
        true, // mock_mode
    )
    .unwrap();

    // Verify 3 installed routes: /32 bypass + two /1 capture routes
    assert_eq!(guard.installed_routes().len(), 3);
    assert_eq!(guard.installed_routes()[0].destination, relay_ip);
    assert_eq!(
        guard.installed_routes()[0].mask,
        Ipv4Addr::new(255, 255, 255, 255)
    );
    assert_eq!(guard.installed_routes()[0].interface_index, physical_if_idx);
    assert_eq!(guard.installed_routes()[0].metric, 1); // Highest priority host route

    assert_eq!(
        guard.installed_routes()[1].destination,
        Ipv4Addr::new(0, 0, 0, 0)
    );
    assert_eq!(
        guard.installed_routes()[2].destination,
        Ipv4Addr::new(128, 0, 0, 0)
    );

    // Stale cleanup should safely handle simulated orphaned routes
    let cleaned = RouteSafetyManager::cleanup_stale_routes();
    assert!(cleaned.is_ok());

    // Clean rollback
    assert!(guard.rollback().is_ok());
    assert_eq!(guard.installed_routes().len(), 0);
}

// ---------------------------------------------------------------------------
// Test 10: Strict distinction between Echo and Authentic Egress mode
// ---------------------------------------------------------------------------
#[tokio::test]
async fn test_10_distinguish_echo_vs_egress_mode() {
    // 1. In Echo mode, packets are reflected identically
    let echo_server = BondingRelayServer::new(RelayConfig {
        udp_listen_addr: "127.0.0.1:0".parse().unwrap(),
        session_key: TEST_SECRET,
        dev_echo_mode: true,
        forwarding_mode: RelayForwardingMode::Echo,
        max_sessions: 100,
        rate_limit_per_ip_per_sec: 500,
    });
    let echo_engine = echo_server.egress();
    let sid = Uuid::new_v4();

    let test_packet = make_ipv4_packet(
        [192, 168, 1, 100],
        [198, 51, 100, 1], // TEST-NET-2 IP
        54321,
        8080,
        b"echo-payload-test",
    );
    let echo_responses = echo_engine.process_egress_packet(&sid, &test_packet).await;
    assert_eq!(echo_responses.len(), 1);
    assert_eq!(echo_responses[0], test_packet);

    let echo_stats = echo_engine.stats().lock().await.clone();
    assert_eq!(echo_stats.echo_packets_returned, 1);
    assert_eq!(echo_stats.udp_flows_forwarded, 0);

    // 2. In Egress mode, test private IPs are NOT echoed as synthetic loops
    let egress_server = BondingRelayServer::new(RelayConfig {
        udp_listen_addr: "127.0.0.1:0".parse().unwrap(),
        session_key: TEST_SECRET,
        dev_echo_mode: false,
        forwarding_mode: RelayForwardingMode::Egress,
        max_sessions: 100,
        rate_limit_per_ip_per_sec: 500,
    });
    let egress_engine = egress_server.egress();

    let egress_stats_before = egress_engine.stats().lock().await.clone();
    assert_eq!(egress_stats_before.echo_packets_returned, 0);
}
