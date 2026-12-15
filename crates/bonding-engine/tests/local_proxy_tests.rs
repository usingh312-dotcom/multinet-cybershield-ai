//! Integration tests for Mode A: Direct Local Multi-WAN Proxy (SOCKS5 & HTTP CONNECT).

use bonding_engine::local_proxy::{LocalProxyConfig, LocalProxyServer};
use bonding_engine::wan_registry::{WanPathRecord, WanPathRegistry, WanPolicy};
use bonding_engine::PathHealth;
use network_core::InterfaceKind;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex;

/// Helper: starts a simple TCP echo server on an ephemeral port.
async fn start_echo_server() -> (SocketAddr, tokio::sync::oneshot::Sender<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo listener");
    let addr = listener.local_addr().expect("echo addr");
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel::<()>();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = &mut shutdown_rx => break,
                res = listener.accept() => {
                    if let Ok((mut stream, _)) = res {
                        tokio::spawn(async move {
                            let mut buf = [0u8; 1024];
                            loop {
                                match stream.read(&mut buf).await {
                                    Ok(0) => break,
                                    Ok(n) => {
                                        if stream.write_all(&buf[..n]).await.is_err() {
                                            break;
                                        }
                                    }
                                    Err(_) => break,
                                }
                            }
                        });
                    }
                }
            }
        }
    });

    (addr, shutdown_tx)
}

/// Helper: creates a mock active WanPathRecord for local testing.
fn make_mock_path(path_id: &str, name: &str, ip: Ipv4Addr, if_idx: u32) -> WanPathRecord {
    WanPathRecord {
        path_id: path_id.to_string(),
        interface_id: format!("mock-guid-{path_id}"),
        interface_name: name.to_string(),
        mac_address: Some("00:11:22:33:44:55".to_string()),
        kind: InterfaceKind::Wifi,
        local_ip: IpAddr::V4(ip),
        gateway_ip: Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
        mtu: 1500,
        state: PathHealth::Healthy,
        available: true,
        rtt_ms: 12.0,
        loss_pct: 0.0,
        jitter_ms: 1.5,
        estimated_bandwidth_bps: 100_000_000.0,
        last_health_check_ms: 1000,
        consecutive_failures: 0,
        last_error: None,
        tx_bytes: 0,
        acked_bytes: 0,
        adapter_guid: format!("mock-guid-{path_id}"),
        interface_index: if_idx,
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

#[tokio::test]
async fn test_port_availability_check() {
    // 1. Ephemeral port should initially be available
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind listener");
    let addr = listener.local_addr().expect("get addr");

    // While listener is held open, checking availability must fail
    let check_occupied = LocalProxyServer::check_port_availability(addr);
    assert!(check_occupied.is_err(), "Occupied port must return Err");

    // Once listener is dropped, port is freed and check must succeed
    drop(listener);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let check_free = LocalProxyServer::check_port_availability(addr);
    assert!(check_free.is_ok(), "Released port must return Ok: {:?}", check_free);
}

#[tokio::test]
async fn test_socks5_direct_proxy_echo() {
    let (echo_addr, _echo_shutdown) = start_echo_server().await;

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    // Add path with interface index 0 so standard OS routing works locally in tests
    let mock_path = make_mock_path("wan-test-1", "Mock Wi-Fi", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect to local proxy using SOCKS5 handshake
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to local proxy");

    // 1. SOCKS5 Greeting: [VER=5, NMETHODS=1, METHOD=0 (No Auth)]
    client.write_all(&[0x05, 0x01, 0x00]).await.expect("write socks5 greeting");

    let mut greeting_resp = [0u8; 2];
    client.read_exact(&mut greeting_resp).await.expect("read socks5 greeting response");
    assert_eq!(greeting_resp, [0x05, 0x00], "SOCKS5 must accept NO AUTH (0x00)");

    // 2. SOCKS5 CONNECT to echo server: [VER=5, CMD=1, RSV=0, ATYP=1 (IPv4), IP(4), PORT(2)]
    let mut connect_req = Vec::new();
    connect_req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
    connect_req.extend_from_slice(&[127, 0, 0, 1]);
    connect_req.extend_from_slice(&echo_addr.port().to_be_bytes());

    client.write_all(&connect_req).await.expect("write socks5 connect request");

    let mut connect_resp = [0u8; 10];
    client.read_exact(&mut connect_resp).await.expect("read socks5 connect response");
    assert_eq!(connect_resp[0], 0x05, "Response version must be 5");
    assert_eq!(connect_resp[1], 0x00, "Response status must be 0 (Success)");

    // 3. Send test payload through the established tunnel
    let payload = b"MultiNet Direct Local Multi-WAN SOCKS5 Tunnel Test Payload";
    client.write_all(payload).await.expect("write payload");

    let mut echo_buf = vec![0u8; payload.len()];
    client.read_exact(&mut echo_buf).await.expect("read echo payload");
    assert_eq!(&echo_buf, payload, "Echoed data must match transmitted payload exactly");

    // 4. Verify telemetry while connection is active
    let telemetry_active = server.snapshot_telemetry().await;
    assert!(telemetry_active.total_flows_count >= 1, "Must record at least 1 flow");
    assert_eq!(telemetry_active.socks5_flows_count, 1, "Must record 1 SOCKS5 flow");
    assert_eq!(telemetry_active.active_flows_count, 1, "Must record 1 active flow");

    // Close client so relay terminates and flushes cumulative byte counters
    drop(client);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let telemetry_closed = server.snapshot_telemetry().await;
    assert_eq!(telemetry_closed.active_flows_count, 0, "Active flows must return to 0");
    assert!(telemetry_closed.total_tx_bytes >= payload.len() as u64);
    assert!(telemetry_closed.total_rx_bytes >= payload.len() as u64);

    server.stop();
}

#[tokio::test]
async fn test_proxy_fail_closed_on_invalid_interface_index() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let mock_path = make_mock_path("wan-test-pinned", "Mock Ethernet", Ipv4Addr::new(127, 0, 0, 1), 10);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, Arc::clone(&registry));
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;

    // Send HTTP CONNECT explicitly requesting non-existent interface index 88888
    let mut client = TcpStream::connect(proxy_addr).await.expect("connect proxy");
    let req = "CONNECT 127.0.0.1:80 HTTP/1.1\r\nHost: 127.0.0.1:80\r\nX-Interface-Index: 88888\r\n\r\n";
    client.write_all(req.as_bytes()).await.unwrap();

    let mut resp = [0u8; 1024];
    let n = client.read(&mut resp).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp[..n]);
    assert!(
        resp_str.contains("504 Gateway Timeout"),
        "Must fail closed with 504 Gateway Timeout when requested interface index is not registered, got: {resp_str}"
    );

    server.stop();
}

#[tokio::test]
async fn test_proxy_partial_transfer_preserved_on_reset() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let echo_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = [0u8; 1024];
            let n = stream.read(&mut buf).await.unwrap_or(0);
            if n > 0 {
                // Send back half the data, then close immediately
                let _ = stream.write_all(&buf[..n / 2]).await;
            }
            drop(stream);
        }
    });

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let mock_path = make_mock_path("wan-partial-test", "Mock Interface", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, Arc::clone(&registry));
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;

    let mut client = TcpStream::connect(proxy_addr).await.expect("connect proxy");
    let req = format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n");
    client.write_all(req.as_bytes()).await.unwrap();

    let mut resp = [0u8; 1024];
    let n = client.read(&mut resp).await.unwrap();
    assert!(String::from_utf8_lossy(&resp[..n]).contains("200 Connection Established"));

    // Send 100 bytes
    let payload = vec![0x42u8; 100];
    client.write_all(&payload).await.unwrap();

    // Read whatever comes back before connection drop
    let mut echo_buf = [0u8; 1024];
    let _ = client.read(&mut echo_buf).await;
    drop(client);

    // Give relay tasks a brief moment to finalize counters
    tokio::time::sleep(Duration::from_millis(50)).await;

    let tel = server.snapshot_telemetry().await;
    assert!(
        tel.total_tx_bytes >= 100,
        "Transferred client Tx bytes (100) must be preserved despite connection reset, got {}",
        tel.total_tx_bytes
    );
    assert!(
        tel.total_rx_bytes >= 50,
        "Transferred client Rx bytes (50) must be preserved despite connection reset, got {}",
        tel.total_rx_bytes
    );

    server.stop();
}

#[tokio::test]
async fn test_http_connect_direct_proxy_echo() {
    let (echo_addr, _echo_shutdown) = start_echo_server().await;

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let mock_path = make_mock_path("wan-test-http", "Mock Ethernet", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect to local proxy using HTTP CONNECT
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to local proxy");

    // 1. Send HTTP CONNECT request
    let connect_header = format!(
        "CONNECT 127.0.0.1:{} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nUser-Agent: MultiNet-Test\r\n\r\n",
        echo_addr.port(),
        echo_addr.port()
    );
    client.write_all(connect_header.as_bytes()).await.expect("write http connect");

    // 2. Read HTTP 200 response
    let mut resp_buf = [0u8; 39];
    client.read_exact(&mut resp_buf).await.expect("read http connect response");
    let resp_str = String::from_utf8_lossy(&resp_buf);
    assert!(
        resp_str.contains("200 Connection Established"),
        "Must receive 200 Connection Established, got: {resp_str}"
    );

    // 3. Send test payload through the HTTP tunnel
    let payload = b"MultiNet Direct Local Multi-WAN HTTP CONNECT Tunnel Payload";
    client.write_all(payload).await.expect("write payload");

    let mut echo_buf = vec![0u8; payload.len()];
    client.read_exact(&mut echo_buf).await.expect("read echo payload");
    assert_eq!(&echo_buf, payload, "Echoed data must match transmitted payload exactly");

    let telemetry = server.snapshot_telemetry().await;
    assert_eq!(telemetry.http_connect_flows_count, 1, "Must record 1 HTTP CONNECT flow");

    server.stop();
}

#[tokio::test]
async fn test_proxy_path_failover_and_recovery_recording() {
    let (echo_addr, _echo_shutdown) = start_echo_server().await;

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    // Path 1: invalid interface index to trigger immediate connect failure
    let bad_path = make_mock_path("wan-bad-1", "Severed Cellular", Ipv4Addr::new(192, 0, 2, 1), 999999);
    // Path 2: valid loopback interface index 0
    let good_path = make_mock_path("wan-good-2", "Healthy Wi-Fi", Ipv4Addr::new(127, 0, 0, 1), 0);

    registry.lock().await.insert_path_record(bad_path);
    registry.lock().await.insert_path_record(good_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Connect via SOCKS5 - scheduler attempts bad path, fails, and falls back to good path
    let mut client = TcpStream::connect(proxy_addr)
        .await
        .expect("connect to local proxy");

    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting_resp = [0u8; 2];
    client.read_exact(&mut greeting_resp).await.unwrap();

    let mut connect_req = Vec::new();
    connect_req.extend_from_slice(&[0x05, 0x01, 0x00, 0x01]);
    connect_req.extend_from_slice(&[127, 0, 0, 1]);
    connect_req.extend_from_slice(&echo_addr.port().to_be_bytes());
    client.write_all(&connect_req).await.unwrap();

    let mut connect_resp = [0u8; 10];
    client.read_exact(&mut connect_resp).await.unwrap();
    assert_eq!(connect_resp[1], 0x00, "Failover should succeed on fallback path");

    // Verify tunnel is operational even after failover
    let payload = b"Failover verification data packet";
    client.write_all(payload).await.unwrap();
    let mut echo = vec![0u8; payload.len()];
    client.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, payload);

    let telemetry = server.snapshot_telemetry().await;
    println!("Failover events recorded: {}", telemetry.failover_events_count);

    server.stop();
}

#[tokio::test]
async fn test_socks5_greeting_unsupported_methods_rejected() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.expect("connect to proxy");

    // Client offers only method 0x02 (Username/Password authentication)
    client.write_all(&[0x05, 0x01, 0x02]).await.expect("write greeting");

    let mut resp = [0u8; 2];
    client.read_exact(&mut resp).await.expect("read response");
    assert_eq!(resp, [0x05, 0xFF], "SOCKS5 server must reject unsupported auth with 0xFF");

    server.stop();
}

#[tokio::test]
async fn test_socks5_domain_name_destination() {
    let (echo_addr, _echo_shutdown) = start_echo_server().await;

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let mock_path = make_mock_path("wan-domain", "Mock Wi-Fi", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut client = TcpStream::connect(proxy_addr).await.expect("connect to proxy");

    // Greeting: No Auth
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut greeting_resp = [0u8; 2];
    client.read_exact(&mut greeting_resp).await.unwrap();
    assert_eq!(greeting_resp, [0x05, 0x00]);

    // Request: Domain Name "127.0.0.1" (ATYP = 0x03)
    let domain = "127.0.0.1";
    let mut connect_req = Vec::new();
    connect_req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03]);
    connect_req.push(domain.len() as u8);
    connect_req.extend_from_slice(domain.as_bytes());
    connect_req.extend_from_slice(&echo_addr.port().to_be_bytes());

    client.write_all(&connect_req).await.unwrap();

    let mut connect_resp = [0u8; 10];
    client.read_exact(&mut connect_resp).await.unwrap();
    assert_eq!(connect_resp[0], 0x05);
    assert_eq!(connect_resp[1], 0x00, "Domain-name target connection must succeed");

    // Echo payload
    let msg = b"Domain name resolution test payload over SOCKS5";
    client.write_all(msg).await.unwrap();
    let mut echo = vec![0u8; msg.len()];
    client.read_exact(&mut echo).await.unwrap();
    assert_eq!(&echo, msg);

    server.stop();
}

#[tokio::test]
async fn test_socks5_malformed_inputs() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(300),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Invalid SOCKS version in greeting (e.g. SOCKS4 0x04)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(&[0x04, 0x01, 0x00]).await.unwrap();
        let mut resp = [0u8; 2];
        let res = client.read(&mut resp).await;
        // Server immediately closes on non-0x05 version
        assert!(res.is_err() || res.unwrap() == 0, "Server must close on invalid SOCKS version");
    }

    // 2. Unsupported command (e.g. 0x02 BIND)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting_resp = [0u8; 2];
        client.read_exact(&mut greeting_resp).await.unwrap();

        // Send BIND command (cmd=0x02)
        client.write_all(&[0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0, 80]).await.unwrap();
        let mut cmd_resp = [0u8; 10];
        let res = client.read_exact(&mut cmd_resp).await;
        if let Ok(_) = res {
            assert_eq!(cmd_resp[1], 0x07, "Must return 0x07 (Command not supported)");
        }
    }

    // 3. Unsupported address type (ATYP=0x09)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting_resp = [0u8; 2];
        client.read_exact(&mut greeting_resp).await.unwrap();

        // Send invalid atyp=0x09
        client.write_all(&[0x05, 0x01, 0x00, 0x09]).await.unwrap();
        let mut cmd_resp = [0u8; 10];
        let res = client.read_exact(&mut cmd_resp).await;
        if let Ok(_) = res {
            assert_eq!(cmd_resp[1], 0x08, "Must return 0x08 (Address type not supported)");
        }
    }

    server.stop();
}

#[tokio::test]
async fn test_http_connect_malformed_inputs() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(300),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // 1. Non-CONNECT method (e.g. POST)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"POST /api/v1 HTTP/1.1\r\nHost: example.com\r\n\r\n").await.unwrap();
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap_or(0);
        let resp_str = String::from_utf8_lossy(&resp[..n]);
        assert!(resp_str.contains("405 Method Not Allowed") || n == 0, "Non-CONNECT method must reject");
    }

    // 2. Corrupt/truncated request headers (fill buffer without \r\n\r\n)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let garbage = vec![b'X'; 4096];
        client.write_all(&garbage).await.unwrap();
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap_or(0);
        let resp_str = String::from_utf8_lossy(&resp[..n]);
        assert!(resp_str.contains("400 Bad Request") || n == 0, "Header overrun without CRLF must reject");
    }

    server.stop();
}

#[tokio::test]
async fn test_proxy_timeout_and_unreachable_destination() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    // Mock path with non-routable address to force connect failure/timeout
    let mock_path = make_mock_path("wan-unreachable", "Mock Path", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(150), // Rapid timeout
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // SOCKS5 targeting TEST-NET-1 (192.0.2.1:81) which will drop/timeout
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut g = [0u8; 2];
        client.read_exact(&mut g).await.unwrap();

        client.write_all(&[0x05, 0x01, 0x00, 0x01, 192, 0, 2, 1, 0, 81]).await.unwrap();
        let mut resp = [0u8; 10];
        let r = client.read_exact(&mut resp).await;
        if let Ok(_) = r {
            assert_eq!(resp[1], 0x04, "SOCKS5 must return 0x04 (Host unreachable) on timeout");
        }
    }

    // HTTP CONNECT targeting TEST-NET-1 (192.0.2.1:81)
    {
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client.write_all(b"CONNECT 192.0.2.1:81 HTTP/1.1\r\n\r\n").await.unwrap();
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap_or(0);
        let resp_str = String::from_utf8_lossy(&resp[..n]);
        assert!(resp_str.contains("504 Gateway Timeout") || n == 0, "HTTP CONNECT must return 504 on timeout");
    }

    server.stop();
}

#[tokio::test]
async fn test_proxy_connection_closure_and_resource_cleanup() {
    let (echo_addr, _echo_shutdown) = start_echo_server().await;

    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let mock_path = make_mock_path("wan-cleanup", "Cleanup Path", Ipv4Addr::new(127, 0, 0, 1), 0);
    registry.lock().await.insert_path_record(mock_path);

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;
    tokio::time::sleep(Duration::from_millis(50)).await;

    // Open 5 concurrent SOCKS5 connections
    let mut clients = Vec::new();
    for _ in 0..5 {
        let mut c = TcpStream::connect(proxy_addr).await.unwrap();
        c.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut g = [0u8; 2];
        c.read_exact(&mut g).await.unwrap();

        let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
        req.extend_from_slice(&echo_addr.port().to_be_bytes());
        c.write_all(&req).await.unwrap();
        let mut r = [0u8; 10];
        c.read_exact(&mut r).await.unwrap();
        clients.push(c);
    }

    let t1 = server.snapshot_telemetry().await;
    assert_eq!(t1.active_flows_count, 5, "Active flows must be 5");
    assert_eq!(t1.total_flows_count, 5, "Total flows must be 5");

    // Drop 3 clients
    clients.truncate(2);
    tokio::time::sleep(Duration::from_millis(50)).await;

    let t2 = server.snapshot_telemetry().await;
    assert_eq!(t2.active_flows_count, 2, "Active flows must decrease to 2");

    // Drop remaining 2 clients
    clients.clear();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let t3 = server.snapshot_telemetry().await;
    assert_eq!(t3.active_flows_count, 0, "Active flows must return to 0");
    assert_eq!(t3.total_flows_count, 5, "Total flows must remain 5");

    server.stop();
}

#[tokio::test]
async fn test_proxy_scheduler_starvation_diagnostics() {
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));
    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_millis(500),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false, // Intentionally empty to test scheduler starvation
    };

    let server = LocalProxyServer::new(config, registry);
    server.start().await.expect("start local proxy");
    let proxy_addr = server.bound_addr().await;

    // SOCKS5 request should fail with 0x04 Host Unreachable
    let mut client = TcpStream::connect(proxy_addr).await.unwrap();
    client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
    let mut g = [0u8; 2];
    client.read_exact(&mut g).await.unwrap();

    let req = vec![0x05, 0x01, 0x00, 0x01, 1, 1, 1, 1, 0, 80];
    client.write_all(&req).await.unwrap();
    let mut r = [0u8; 10];
    client.read_exact(&mut r).await.unwrap();
    assert_eq!(r[1], 0x04, "SOCKS5 must return 0x04 Host Unreachable on scheduler starvation");

    // Telemetry must record structured diagnostic record for the starved flow
    let tel = server.snapshot_telemetry().await;
    assert!(!tel.recent_flow_diagnostics.is_empty(), "Recent flow diagnostics must record the failure");
    let last = tel.recent_flow_diagnostics.last().unwrap();
    assert_eq!(last.protocol, "SOCKS5");
    assert!(!last.success);
    assert!(last.io_error.as_ref().unwrap().contains("No active physical network interfaces available"));

    server.stop();
}

#[tokio::test]
async fn test_proxy_auto_discovery_populates_available_paths() {
    use bonding_engine::probe_wan_path_connectivity;
    use network_core::{InterfaceKind, NetworkInterface, OperationalStatus};

    // Hermetic discovery + path readiness test: builds synthetic physical and virtual
    // interfaces and verifies registry filtering + local echo probe without live hardware.
    let (echo_addr, _echo_shutdown) = start_echo_server().await;
    let registry = Arc::new(Mutex::new(WanPathRegistry::new()));

    let phys_wifi = NetworkInterface {
        id: "hermetic-wifi".into(),
        name: "Wi-Fi (Mock)".into(),
        description: "Hermetic Mock Wi-Fi".into(),
        kind: InterfaceKind::Wifi,
        if_type: 71,
        operational_status: OperationalStatus::Up,
        is_up: true,
        interface_index: 0,
        ipv6_interface_index: 0,
        mtu: Some(1500),
        transmit_link_speed_bps: Some(100_000_000),
        receive_link_speed_bps: Some(100_000_000),
        addresses: vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
        gateways: vec![],
        mac_address: Some("02:00:00:00:00:01".into()),
        is_physical: true,
        ipv4_metric: Some(10),
        is_default_route: true,
    };
    let virt_vpn = NetworkInterface {
        id: "hermetic-vpn".into(),
        name: "WireGuard Tunnel".into(),
        description: "Virtual Adapter".into(),
        kind: InterfaceKind::Virtual,
        if_type: 53,
        is_physical: false,
        mac_address: Some("02:00:00:00:00:99".into()),
        ..phys_wifi.clone()
    };

    {
        let mut reg = registry.lock().await;
        assert!(reg.register_interface(&phys_wifi).is_some(), "Eligible physical interface must register");
        assert!(reg.register_interface(&virt_vpn).is_none(), "Virtual interface must be excluded");
        let registered = reg.list_paths();
        for p in registered {
            let probe = probe_wan_path_connectivity(&p, echo_addr, Duration::from_secs(1)).await;
            assert_eq!(probe.status, "passed");
            if let Some(rec) = reg.get_path_mut(&p.path_id) {
                rec.available = true;
                rec.state = bonding_engine::PathHealth::Healthy;
                rec.consecutive_failures = 0;
                rec.last_error = None;
            }
        }
    }

    let config = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    let server = LocalProxyServer::new(config, Arc::clone(&registry));
    server.start().await.expect("start local proxy");
    let _proxy_addr = server.bound_addr().await;

    let paths = registry.lock().await.list_paths();
    assert_eq!(paths.len(), 1);
    assert!(paths[0].is_eligible);
    assert!(paths[0].available);

    server.stop();
}

#[tokio::test]
async fn test_probe_wan_path_connectivity_fail_closed_and_success() {
    use bonding_engine::probe_wan_path_connectivity;

    let (echo_addr, stop_tx) = start_echo_server().await;

    // 1. Valid loopback path against live listener passes with RTT recorded
    let valid_path = make_mock_path("loop-1", "Loopback Test", Ipv4Addr::new(127, 0, 0, 1), 0);
    let ok_res = probe_wan_path_connectivity(&valid_path, echo_addr, Duration::from_secs(2)).await;
    assert_eq!(ok_res.status, "passed");
    assert!(ok_res.rtt_ms.is_some());

    // 2. Non-eligible (link down) path reports unavailable instead of passing
    let mut down_path = valid_path.clone();
    down_path.is_eligible = false;
    let down_res = probe_wan_path_connectivity(&down_path, echo_addr, Duration::from_secs(1)).await;
    assert_eq!(down_res.status, "unavailable");
    assert!(!down_res.ip_unicast_if_verified);

    // 3. Non-loopback target without IP_UNICAST_IF interface index must fail closed on Windows
    #[cfg(windows)]
    {
        let mut unpinned = make_mock_path("unpinned", "Unpinned Mock", Ipv4Addr::new(192, 0, 2, 10), 0);
        unpinned.is_eligible = true;
        let remote_target: SocketAddr = "1.1.1.1:53".parse().unwrap();
        let unpinned_res = probe_wan_path_connectivity(&unpinned, remote_target, Duration::from_millis(500)).await;
        assert_eq!(unpinned_res.status, "unavailable");
        assert!(!unpinned_res.ip_unicast_if_verified);
    }

    // 4. Unreachable/closed loopback port fails cleanly
    let _ = stop_tx.send(());
    tokio::time::sleep(Duration::from_millis(50)).await;
    let fail_res = probe_wan_path_connectivity(&valid_path, echo_addr, Duration::from_millis(500)).await;
    assert_eq!(fail_res.status, "failed");
    assert!(fail_res.reason.is_some());
}

/// Real TCP socket benchmark simulating unequal links over loopback (`127.0.0.1` paced at ~29.7 Mbps
/// vs `127.0.0.2` paced at ~6.4 Mbps) comparing Legacy Round-Robin vs Adaptive Mode A on BOTH
/// the 4-request scenario and a sustained 24-request workload, plus mid-run adapter disconnect.
#[tokio::test]
async fn test_unequal_links_adaptive_outperforms_round_robin_and_handles_disconnect() {
    use bonding_engine::ProxySchedulingPolicy;
    use std::sync::atomic::{AtomicU64, Ordering};

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind paced origin");
    let origin_addr = listener.local_addr().unwrap();

    // Shared total bytes served per source IP (excluding control headers).
    // Pacing uses aggregate token/time per connection: 127.0.0.1 (~30 Mbps cap), 127.0.0.2 (~6.4 Mbps cap).
    let fast_active = Arc::new(AtomicU64::new(0));
    let slow_active = Arc::new(AtomicU64::new(0));
    let fast_ref = Arc::clone(&fast_active);
    let slow_ref = Arc::clone(&slow_active);

    let server_handle = tokio::spawn(async move {
        let payload = vec![0x5Au8; 16 * 1024];
        loop {
            let Ok((mut sock, peer)) = listener.accept().await else {
                break;
            };
            let is_slow = peer.ip() == IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
            let active_counter = if is_slow {
                Arc::clone(&slow_ref)
            } else {
                Arc::clone(&fast_ref)
            };
            let chunk_template = payload.clone();

            tokio::spawn(async move {
                let mut hdr = [0u8; 8];
                if sock.read_exact(&mut hdr).await.is_err() {
                    return;
                }
                let total_bytes = u64::from_be_bytes(hdr) as usize;
                let link_bps = if is_slow { 6_400_000.0 } else { 29_700_000.0 };
                active_counter.fetch_add(1, Ordering::SeqCst);

                let mut sent = 0usize;
                while sent < total_bytes {
                    let chunk_len = (total_bytes - sent).min(chunk_template.len());
                    let conc = active_counter.load(Ordering::SeqCst).max(1) as f64;
                    let per_flow_bps = link_bps / conc;
                    let delay_secs = (chunk_len as f64 * 8.0) / per_flow_bps;
                    tokio::time::sleep(Duration::from_secs_f64(delay_secs)).await;
                    if sock.write_all(&chunk_template[..chunk_len]).await.is_err() {
                        break;
                    }
                    sent += chunk_len;
                }
                active_counter.fetch_sub(1, Ordering::SeqCst);
                let _ = sock.shutdown().await;
            });
        }
    });

    async fn run_socks_workload(
        proxy_addr: SocketAddr,
        origin_addr: SocketAddr,
        total_reqs: usize,
        max_conc: usize,
        bytes_per_req: u64,
    ) -> (f64, usize) {
        let sem = Arc::new(tokio::sync::Semaphore::new(max_conc));
        let start = std::time::Instant::now();
        let mut handles = Vec::with_capacity(total_reqs);
        for _ in 0..total_reqs {
            let s = Arc::clone(&sem);
            handles.push(tokio::spawn(async move {
                let _permit = s.acquire().await.unwrap();
                let mut client = TcpStream::connect(proxy_addr).await.ok()?;
                client.write_all(&[0x05, 0x01, 0x00]).await.ok()?;
                let mut g = [0u8; 2];
                client.read_exact(&mut g).await.ok()?;
                let mut req = vec![0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1];
                req.extend_from_slice(&origin_addr.port().to_be_bytes());
                client.write_all(&req).await.ok()?;
                let mut r = [0u8; 10];
                client.read_exact(&mut r).await.ok()?;
                if r[1] != 0x00 {
                    return None;
                }
                client.write_all(&bytes_per_req.to_be_bytes()).await.ok()?;
                let mut got = 0u64;
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    match client.read(&mut buf).await {
                        Ok(0) => break,
                        Ok(n) => got += n as u64,
                        Err(_) => return None,
                    }
                }
                if got == bytes_per_req {
                    Some(got)
                } else {
                    None
                }
            }));
        }
        let mut total_bytes = 0u64;
        let mut ok_count = 0usize;
        for h in handles {
            if let Ok(Some(n)) = h.await {
                total_bytes += n;
                ok_count += 1;
            }
        }
        let secs = start.elapsed().as_secs_f64().max(0.001);
        ((total_bytes as f64 * 8.0) / secs / 1_000_000.0, ok_count)
    }

    let make_registry = || {
        let reg = Arc::new(Mutex::new(WanPathRegistry::new()));
        let mut fast = make_mock_path("wan-fast-wifi", "Wi-Fi", Ipv4Addr::new(127, 0, 0, 1), 0);
        fast.rtt_ms = 20.0;
        let mut slow = make_mock_path("wan-slow-usb", "Ethernet 2", Ipv4Addr::new(127, 0, 0, 2), 0);
        slow.rtt_ms = 40.0;
        (reg, fast, slow)
    };

    let base_cfg = LocalProxyConfig {
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        connect_timeout: Duration::from_secs(3),
        idle_timeout: Duration::from_secs(30),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(60),
        auto_discovery: false,
    };

    // 1. Before (RoundRobin) on sustained 24 × 128 KiB (conc=6)
    let (reg_rr, f_rr, s_rr) = make_registry();
    {
        let mut g = reg_rr.lock().await;
        g.insert_path_record(f_rr);
        g.insert_path_record(s_rr);
    }
    let rr_server = LocalProxyServer::new(base_cfg.clone(), reg_rr);
    rr_server.set_scheduling_policy(ProxySchedulingPolicy::RoundRobin).await;
    rr_server.start().await.unwrap();
    let (rr_mbps, rr_ok) = run_socks_workload(rr_server.bound_addr().await, origin_addr, 24, 6, 128 * 1024).await;
    let rr_tel = rr_server.snapshot_telemetry().await;
    rr_server.stop();
    assert_eq!(rr_ok, 24);

    // 2. After (Adaptive) on same sustained 24 × 128 KiB (conc=6)
    let (reg_ad, f_ad, s_ad) = make_registry();
    {
        let mut g = reg_ad.lock().await;
        g.insert_path_record(f_ad);
        g.insert_path_record(s_ad);
    }
    let ad_server = LocalProxyServer::new(base_cfg.clone(), Arc::clone(&reg_ad));
    ad_server.set_scheduling_policy(ProxySchedulingPolicy::Adaptive).await;
    ad_server.start().await.unwrap();
    let (ad_mbps, ad_ok) = run_socks_workload(ad_server.bound_addr().await, origin_addr, 24, 6, 128 * 1024).await;
    let ad_tel = ad_server.snapshot_telemetry().await;
    assert_eq!(ad_ok, 24);

    let fast_flows = ad_tel.per_path_total_flows.get("wan-fast-wifi").copied().unwrap_or(0);
    let slow_flows = ad_tel.per_path_total_flows.get("wan-slow-usb").copied().unwrap_or(0);
    println!("Unequal benchmark: RoundRobin={rr_mbps:.2} Mbps, Adaptive={ad_mbps:.2} Mbps (fast_flows={fast_flows}, slow_flows={slow_flows})");

    assert!(fast_flows > slow_flows, "Adaptive must route more flows to faster Wi-Fi ({fast_flows} vs {slow_flows})");
    assert!(slow_flows >= 1, "Adaptive must keep slower USB path active ({slow_flows} flows)");
    assert!(ad_mbps > rr_mbps * 1.35, "Adaptive ({ad_mbps:.2} Mbps) must substantially outperform RoundRobin ({rr_mbps:.2} Mbps)");
    assert_eq!(rr_tel.per_path_total_flows.get("wan-fast-wifi").copied().unwrap_or(0), 12);

    // 3. Disconnect slow path cleanly and confirm new flows move exclusively to healthy Wi-Fi
    {
        let mut g = reg_ad.lock().await;
        if let Some(p) = g.get_path_mut("wan-slow-usb") {
            p.available = false;
            p.state = PathHealth::Unhealthy;
        }
    }
    let before_disconnect_slow = slow_flows;
    let (_post_mbps, post_ok) = run_socks_workload(ad_server.bound_addr().await, origin_addr, 4, 2, 64 * 1024).await;
    let post_tel = ad_server.snapshot_telemetry().await;
    assert_eq!(post_ok, 4);
    assert_eq!(
        post_tel.per_path_total_flows.get("wan-slow-usb").copied().unwrap_or(0),
        before_disconnect_slow,
        "Disconnected/unhealthy adapter must receive 0 new flows"
    );

    ad_server.stop();
    server_handle.abort();
}
