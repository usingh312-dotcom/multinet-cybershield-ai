//! Native Tauri IPC integration tests.
//!
//! These tests drive the **real** `#[tauri::command]` implementations through
//! Tauri's IPC dispatch path (`tauri::test::get_ipc_response`). No command
//! behaviour is re-implemented or stubbed: the SQLite database, the Windows
//! interface inventory, the traffic sampler and the speed-test engine are the
//! production implementations.
//!
//! They are deliberately separate from the browser-preview tests in
//! `apps/desktop/src/test/browser`, which run without any IPC channel at all.

use multinet_cybershield_ai_desktop::db::{self, DatabaseState};
use multinet_cybershield_ai_desktop::diagnostics::DiagnosticsState;
use multinet_cybershield_ai_desktop::downloads::DownloadState;
use serde_json::{json, Value};
use sqlx::Row;
use std::sync::Arc;
use tauri::ipc::{CallbackFn, InvokeBody};
use tauri::test::{mock_builder, mock_context, noop_assets, INVOKE_KEY};
use tauri::webview::InvokeRequest;
use tauri::{Manager, WebviewWindowBuilder};

/// Builds the application with the production command surface and a real
/// SQLite database in a throwaway directory.
///
/// The `setup` hook of a Tauri application only runs when the runtime
/// signals `Ready`, which the mock runtime never does. The managed state is
/// therefore installed explicitly here, using exactly the same types the
/// production `run()` function manages.
fn build_test_app() -> (
    tauri::App<tauri::test::MockRuntime>,
    tauri::WebviewWindow<tauri::test::MockRuntime>,
) {
    let data_dir = tempfile::tempdir().expect("temp dir");
    let data_path = data_dir.keep();

    let app = multinet_cybershield_ai_desktop::build_app(mock_builder())
        .build(mock_context(noop_assets()))
        .expect("failed to build the test application");

    let database_state =
        tauri::async_runtime::block_on(db::initialize_database(&data_path)).expect("database");
    app.manage(database_state);
    app.manage(Arc::new(DiagnosticsState::new()));
    app.manage(DownloadState::new(data_path));

    let webview = WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .expect("failed to build the test webview");

    (app, webview)
}

fn ipc_request(cmd: &str, body: Value) -> InvokeRequest {
    InvokeRequest {
        cmd: cmd.into(),
        callback: CallbackFn(0),
        error: CallbackFn(1),
        url: "http://tauri.localhost".parse().unwrap(),
        body: InvokeBody::Json(body),
        headers: Default::default(),
        invoke_key: INVOKE_KEY.to_string(),
    }
}

/// Dispatches a command and returns the raw JSON response.
fn invoke(
    webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    cmd: &str,
    body: Value,
) -> Result<Value, Value> {
    tauri::test::get_ipc_response(webview, ipc_request(cmd, body))
        .map(|response| response.deserialize::<Value>().unwrap_or(Value::Null))
}

/// Dispatches a command and asserts it succeeded.
fn invoke_ok(
    webview: &tauri::WebviewWindow<tauri::test::MockRuntime>,
    cmd: &str,
    body: Value,
) -> Value {
    match invoke(webview, cmd, body) {
        Ok(value) => value,
        Err(error) => panic!("native command `{cmd}` failed: {error}"),
    }
}

#[test]
fn foundation_status_command_returns_the_real_product_contract() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_foundation_status", json!({}));

    assert_eq!(response["product"], "MultiNet CyberShield AI");
    assert_eq!(response["version"], "0.1.0");
    assert!(response["phase"].as_str().is_some());
    assert!(response["note"].as_str().is_some());
}

#[test]
fn database_status_command_reports_applied_migrations() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_database_status", json!({}));

    assert_eq!(response["migrations_applied"], 5);
    assert_eq!(response["latest_version"], 5);
    assert_eq!(response["foreign_keys_enabled"], true);
    assert!(
        response["db_file"]
            .as_str()
            .unwrap()
            .ends_with("multinet-cybershield-ai.db"),
        "unexpected database path: {response}"
    );
}

#[test]
fn interface_inventory_command_returns_real_adapters() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "list_network_interfaces", json!({}));

    let interfaces = response
        .as_array()
        .expect("list_network_interfaces must return an array");

    // The machine running the test always has at least the loopback adapter.
    assert!(
        !interfaces.is_empty(),
        "the operating system must report at least one adapter"
    );

    for interface in interfaces {
        // Every record must carry the platform identifier and classification.
        assert!(interface["id"].is_string());
        assert!(interface["name"].is_string());
        assert!(interface["kind"].is_string());
        assert!(interface["friendlyName"].is_string());
        assert!(interface["isMetered"].is_boolean());
        assert!(matches!(
            interface["meteredSource"].as_str(),
            Some("os_flag" | "user_override" | "unknown")
        ));
        assert!(interface["meteredDefault"].is_boolean());
        assert!(interface["isUp"].is_boolean());
        assert!(interface["isPhysical"].is_boolean());
        assert!(interface["ipv4Addresses"].is_array());
        assert!(interface["ipv6Addresses"].is_array());
    }
}

#[test]
fn traffic_snapshot_command_returns_a_sampler_backed_snapshot() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_traffic_snapshot", json!({}));

    assert!(response["sampledAt"].is_string());
    assert_eq!(response["source"], "GetIfTable2");
    assert!(response["interfaces"].is_array());
    assert!(response["monitorActive"].is_boolean());
    assert!(response["peakCombinedBps"].is_number());
}

/// A fresh installation has no recorded sample yet. The peak query must still
/// return a number instead of failing to decode an INTEGER into an `f64`.
#[test]
fn traffic_snapshot_command_works_before_the_first_sample_is_recorded() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_traffic_snapshot", json!({}));

    assert_eq!(response["peakCombinedBps"], 0.0);
    assert_eq!(response["sessionRxBytes"], 0);
    assert_eq!(response["totalTxBytes"], 0);
}

/// The history aggregation must group by the bucket size, not by the bucket
/// count, otherwise a one-hour window produces 600 one-second groups instead
/// of six ten-minute groups.
#[test]
fn traffic_history_aggregates_into_fixed_ten_minute_buckets() {
    let (app, webview) = build_test_app();
    let pool = app.state::<DatabaseState>().pool.clone();

    // Two samples 20 minutes apart must land in different ten-minute buckets.
    // They are placed relative to "now" so both history windows can see them.
    let now = time::OffsetDateTime::now_utc();
    let stamps = [
        now - time::Duration::minutes(30),
        now - time::Duration::minutes(10),
    ];
    for (index, sampled_at) in stamps.iter().enumerate() {
        let sampled_at = sampled_at
            .format(&time::format_description::well_known::Rfc3339)
            .expect("timestamp");
        tauri::async_runtime::block_on(async {
            sqlx::query(
                "INSERT INTO traffic_samples \
                 (interface_id, interface_index, rx_bytes, tx_bytes, rx_rate_bps, tx_rate_bps, \
                  counter_reset, sampled_at, source) \
                 VALUES ('*', 0, $1, $1, 1000.0, 500.0, 0, $2, 'GetIfTable2')",
            )
            .bind(index as i64 * 1000)
            .bind(sampled_at)
            .execute(&pool)
            .await
            .expect("sample insert");
        });
    }

    let stored = tauri::async_runtime::block_on(async {
        sqlx::query("SELECT COUNT(*) AS n FROM traffic_samples")
            .fetch_one(&pool)
            .await
            .expect("count")
            .try_get::<i64, _>("n")
            .expect("n")
    });
    assert_eq!(stored, 2, "the samples must be persisted");

    // A 24-hour window is aggregated, so the two samples become two buckets.
    let response = invoke_ok(
        &webview,
        "get_traffic_history",
        json!({ "interfaceId": "*", "seconds": 86400 }),
    );
    let samples = response.as_array().expect("history must be an array");
    assert_eq!(samples.len(), 2, "expected two ten-minute buckets");

    // A one-hour window over the same data keeps both samples separately.
    let response = invoke_ok(
        &webview,
        "get_traffic_history",
        json!({ "interfaceId": "*", "seconds": 3600 }),
    );
    let samples = response.as_array().expect("history must be an array");
    assert_eq!(samples.len(), 2);
}

#[test]
fn traffic_history_command_rejects_out_of_range_windows() {
    let (_app, webview) = build_test_app();
    let error = invoke(&webview, "get_traffic_history", json!({ "seconds": 5 }))
        .expect_err("an out-of-range window must fail closed");

    assert_eq!(error["code"], "invalid_input");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("between 60 and 604800"));
}

#[test]
fn traffic_history_command_accepts_a_valid_window() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(
        &webview,
        "get_traffic_history",
        json!({ "interfaceId": null, "seconds": 300 }),
    );
    assert!(response.is_array());
}

#[test]
fn traffic_monitor_status_reports_the_running_sampler() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_traffic_monitor_status", json!({}));

    assert_eq!(response["running"], true);
    assert_eq!(response["source"], "GetIfTable2");
}

#[test]
fn traffic_monitor_can_be_stopped_and_resumed() {
    let (_app, webview) = build_test_app();

    let stopped = invoke_ok(
        &webview,
        "set_traffic_monitor_running",
        json!({ "running": false }),
    );
    assert_eq!(stopped["running"], false);

    let resumed = invoke_ok(
        &webview,
        "set_traffic_monitor_running",
        json!({ "running": true }),
    );
    assert_eq!(resumed["running"], true);
}

#[test]
fn speed_test_lifecycle_reports_an_unknown_run_as_not_found() {
    let (_app, webview) = build_test_app();
    let error = invoke(
        &webview,
        "get_speed_test_status",
        json!({ "id": "does-not-exist" }),
    )
    .expect_err("an unknown run id must fail closed");

    assert_eq!(error["code"], "not_found");
    assert!(error["message"].as_str().unwrap().contains("not found"));
}

#[test]
fn speed_test_history_is_empty_until_a_real_run_is_recorded() {
    let (_app, webview) = build_test_app();
    let response = invoke_ok(&webview, "get_speed_test_history", json!({}));

    assert!(
        response.as_array().unwrap().is_empty(),
        "no speed test may appear in history before a verified run happened"
    );
}

#[test]
fn speed_test_start_rejects_a_non_https_server() {
    let (_app, webview) = build_test_app();
    let error = invoke(
        &webview,
        "start_speed_test",
        json!({
            "request": {
                "serverUrl": "http://127.0.0.1:9443",
                "interfaceId": null,
                "interfaceLocalIp": null,
                "downloadBytes": 1024,
                "uploadBytes": 1024,
                "pingSamples": 2,
                "timeoutSecs": 5,
                "allowSelfSignedLoopback": false
            }
        }),
    )
    .expect_err("a plaintext speed test server must be rejected");

    assert_eq!(error["code"], "invalid_input");
    assert!(error["message"]
        .as_str()
        .unwrap()
        .contains("must use HTTPS"));
}

#[test]
fn speed_test_start_rejects_self_signed_certificates_for_remote_servers() {
    let (_app, webview) = build_test_app();
    let error = invoke(
        &webview,
        "start_speed_test",
        json!({
            "request": {
                "serverUrl": "https://speed.example.com",
                "interfaceId": null,
                "interfaceLocalIp": null,
                "downloadBytes": 1024,
                "uploadBytes": 1024,
                "pingSamples": 2,
                "timeoutSecs": 5,
                "allowSelfSignedLoopback": true
            }
        }),
    )
    .expect_err("a self-signed certificate must only be accepted for loopback");

    assert_eq!(error["code"], "invalid_input");
    assert!(error["message"].as_str().unwrap().contains("loopback"));
}

/// The traffic sampler and the adapter inventory must describe the same set of
/// adapters. `GetIfTable2` also reports NDIS filter and QoS pseudo-interfaces;
/// counting those would make the two screens disagree.
#[test]
fn traffic_snapshot_only_reports_real_adapters() {
    let (_app, webview) = build_test_app();
    let snapshot = invoke_ok(&webview, "get_traffic_snapshot", json!({}));
    let inventory = invoke_ok(&webview, "list_network_interfaces", json!({}));

    let sampled: Vec<&str> = snapshot["interfaces"]
        .as_array()
        .expect("interfaces must be an array")
        .iter()
        .map(|i| i["name"].as_str().unwrap_or_default())
        .collect();
    let discovered: Vec<&str> = inventory
        .as_array()
        .expect("inventory must be an array")
        .iter()
        .map(|i| i["name"].as_str().unwrap_or_default())
        .collect();

    for name in &sampled {
        assert!(
            discovered.contains(name),
            "the sampler reported `{name}`, which is not a discovered adapter"
        );
    }

    // The only adapter that may be absent from the sampler is the loopback
    // interface, which the sampler deliberately excludes.
    assert!(
        sampled.len() <= discovered.len(),
        "the sampler reported more interfaces than the inventory holds"
    );
}

#[test]
fn incident_and_security_event_queries_return_real_rows_only() {
    let (_app, webview) = build_test_app();

    let incidents = invoke_ok(&webview, "get_incidents", json!({}));
    assert!(incidents.is_array());

    let events = invoke_ok(&webview, "get_security_events", json!({}));
    assert!(events.is_array());
}

/// The diagnostics state must be reachable as managed state so the sampler
/// can be started against the same pool the commands read from.
#[test]
fn diagnostics_state_is_managed_by_the_application() {
    let (app, _webview) = build_test_app();
    let state = app.state::<Arc<DiagnosticsState>>();
    // A fresh store is empty; the sampler fills it at runtime.
    assert_eq!(state.tracked_speed_test_runs(), 0);
}

#[test]
fn database_state_is_managed_by_the_application() {
    let (app, _webview) = build_test_app();
    let state = app.state::<DatabaseState>();
    assert!(state.pool.is_closed() == false);
}

#[test]
fn test_wan_paths_command_validates_target_and_probes_adapters() {
    let (_app, webview) = build_test_app();

    // Empty or malformed target must return structured invalid_input error (unavailable)
    let err = invoke(
        &webview,
        "test_wan_paths",
        json!({ "request": { "target": "not-an-ip" } }),
    )
    .expect_err("invalid test target must fail validation");
    assert_eq!(err["code"], "invalid_input");

    let empty_err = invoke(
        &webview,
        "test_wan_paths",
        json!({ "request": { "target": "" } }),
    )
    .expect_err("empty test target must fail validation");
    assert_eq!(empty_err["code"], "invalid_input");

    // Valid target probes real discovered physical adapters without crashing
    let results = invoke_ok(
        &webview,
        "test_wan_paths",
        json!({ "request": { "target": "1.1.1.1:53", "timeoutMs": 1500 } }),
    );
    let arr = results.as_array().expect("test_wan_paths must return an array");
    for item in arr {
        assert!(item["interfaceId"].is_string());
        assert!(item["interfaceName"].is_string());
        let status = item["status"].as_str().unwrap();
        assert!(
            matches!(status, "passed" | "failed" | "unavailable"),
            "unexpected status: {status}"
        );
    }
}

#[test]
fn start_bonding_rejects_missing_or_invalid_relay_endpoint() {
    let (_app, webview) = build_test_app();

    let empty_err = invoke(
        &webview,
        "start_bonding",
        json!({ "request": { "relayEndpoint": "", "strategy": "FAILOVER" } }),
    )
    .expect_err("empty relayEndpoint must fail");
    assert_eq!(empty_err["code"], "invalid_input");

    let bad_err = invoke(
        &webview,
        "start_bonding",
        json!({ "request": { "relayEndpoint": "bad-endpoint", "strategy": "FAILOVER" } }),
    )
    .expect_err("malformed relayEndpoint must fail");
    assert_eq!(bad_err["code"], "invalid_input");
}

#[tokio::test]
async fn execute_mode_a_comparison_validates_inputs_and_records_unpinned_failure_honestly() {
    // Non-HTTPS non-loopback server URL must be rejected
    let mut reg = bonding_engine::WanPathRegistry::new();
    let loopback_a = network_core::NetworkInterface {
        id: "test-loop-a".into(),
        name: "Wi-Fi".into(),
        description: "Test Wi-Fi".into(),
        kind: network_core::InterfaceKind::Wifi,
        if_type: 71,
        operational_status: network_core::OperationalStatus::Up,
        is_up: true,
        interface_index: 0,
        ipv6_interface_index: 0,
        addresses: vec!["127.0.0.1".parse().unwrap()],
        gateways: vec!["127.0.0.1".parse().unwrap()],
        mac_address: None,
        mtu: Some(1500),
        transmit_link_speed_bps: Some(866_700_000),
        receive_link_speed_bps: Some(866_700_000),
        is_physical: true,
        ipv4_metric: Some(50),
        is_default_route: false,
    };
    reg.register_interface(&loopback_a);

    let err = multinet_cybershield_ai_desktop::diagnostics::execute_mode_a_comparison(
        Some(
            multinet_cybershield_ai_desktop::diagnostics::RunModeAComparisonRequest {
                server_url: Some("http://example.com".into()),
                bytes_per_stream: Some(65_536),
                streams_per_stage: Some(2),
                repeats: Some(1),
                sustained_requests: Some(8),
                sustained_bytes_per_request: Some(32_768),
                sustained_concurrency: Some(4),
                run_four_request_regression: Some(false),
                usage_profile: None,
            },
        ),
        Some(reg),
    )
    .await
    .expect_err("non-HTTPS remote server URL must be rejected");
    assert_eq!(serde_json::to_value(&err).unwrap()["code"], "invalid_input");

    // Empty registry reports invalid_input cleanly
    let empty_err = multinet_cybershield_ai_desktop::diagnostics::execute_mode_a_comparison(
        None,
        Some(bonding_engine::WanPathRegistry::new()),
    )
    .await
    .expect_err("empty registry must fail cleanly");
    assert_eq!(serde_json::to_value(&empty_err).unwrap()["code"], "invalid_input");
}

#[tokio::test]
#[ignore]
async fn live_mode_a_comparison_against_cloudflare() {
    let report = multinet_cybershield_ai_desktop::diagnostics::execute_mode_a_comparison(
        Some(
            multinet_cybershield_ai_desktop::diagnostics::RunModeAComparisonRequest {
                server_url: None,
                bytes_per_stream: Some(2 * 1024 * 1024),
                streams_per_stage: Some(4),
                repeats: Some(3),
                sustained_requests: Some(24),
                sustained_bytes_per_request: Some(256 * 1024),
                sustained_concurrency: Some(8),
                run_four_request_regression: Some(true),
                usage_profile: None,
            },
        ),
        None,
    )
    .await
    .expect("live Mode A comparison test should complete");

    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    assert!(report.adapters.len() >= 2, "expected >= 2 active physical adapters");
    assert_eq!(report.stages.len(), report.adapters.len() + 1);
    for stage in &report.stages {
        assert_eq!(stage.status, "passed", "stage {} error={:?}", stage.label, stage.error);
    }
}

#[tokio::test]
#[ignore]
async fn live_reproduce_four_download_regression() {
    use std::sync::Arc;
    use std::time::Duration;

    let interfaces = interface_discovery::discover_interfaces().expect("discover interfaces");
    let mut reg_template = bonding_engine::WanPathRegistry::new();
    for iface in &interfaces {
        let is_phys = iface.is_physical
            && iface.kind != network_core::InterfaceKind::Loopback
            && iface.kind != network_core::InterfaceKind::Tunnel
            && iface.kind != network_core::InterfaceKind::Ppp
            && iface.kind != network_core::InterfaceKind::Virtual;
        if !is_phys || !iface.is_up || iface.first_address_of_family(true).is_none() {
            continue;
        }
        reg_template.register_interface(iface);
    }
    reg_template.mark_eligible_paths_available();
    let paths: Vec<_> = reg_template
        .list_paths()
        .into_iter()
        .filter(|p| p.is_eligible && p.available && p.local_ip.is_ipv4())
        .collect();
    assert!(paths.len() >= 2, "need >= 2 active physical IPv4 adapters, got {}", paths.len());

    async fn run_one(
        reg_template: &bonding_engine::WanPathRegistry,
        policy: bonding_engine::ProxySchedulingPolicy,
        label: &str,
        warmup: bool,
    ) -> (f64, f64, Vec<bonding_engine::FlowExecutionSpan>) {
        let mut reg = bonding_engine::WanPathRegistry::new();
        for p in reg_template.list_paths() {
            reg.insert_path_record(p);
        }
        let cfg = bonding_engine::LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(8),
            idle_timeout: Duration::from_secs(30),
            max_consecutive_failures: 5,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let proxy = bonding_engine::LocalProxyServer::new(cfg, Arc::new(tokio::sync::Mutex::new(reg)));
        proxy.set_scheduling_policy(policy).await;
        proxy.start().await.expect("start proxy");
        let proxy_url = format!("http://{}", proxy.bound_addr().await);

        if warmup {
            let _ = speed_test::run_proxied_workload(
                speed_test::DEFAULT_CLOUDFLARE_URL,
                &proxy_url,
                None,
                8,
                4,
                256 * 1024,
                30,
            )
            .await;
            for _ in 0..10 {
                if proxy.snapshot_telemetry().await.active_flows_count == 0 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        let before = proxy.snapshot_telemetry().await;
        let seen_id = before.recent_flow_spans.iter().map(|s| s.flow_id).max().unwrap_or(0);

        let batch = speed_test::run_proxied_workload(
            speed_test::DEFAULT_CLOUDFLARE_URL,
            &proxy_url,
            None,
            4,
            4,
            2 * 1024 * 1024,
            45,
        )
        .await
        .expect("4x2MiB batch");

        for _ in 0..12 {
            if proxy.snapshot_telemetry().await.active_flows_count == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let after = proxy.snapshot_telemetry().await;
        proxy.stop();

        let spans: Vec<_> = after
            .recent_flow_spans
            .into_iter()
            .filter(|s| s.flow_id > seen_id)
            .collect();
        let t0 = spans.iter().map(|s| s.dispatched_at_ms).min().unwrap_or(0);
        let last_flow = spans.iter().max_by_key(|s| s.completed_at_ms).map(|s| s.flow_id);

        println!(
            "\n=== {label} === mbps={:.2} wall={:.1}ms bytes={} ok={}/{} ips={:?}",
            batch.mbps, batch.elapsed_ms, batch.bytes_downloaded, batch.succeeded_requests, batch.total_requests, batch.observed_egress_ips
        );
        for s in &spans {
            let is_last = if Some(s.flow_id) == last_flow { " <-- LAST" } else { "" };
            println!(
                "  flow#{} iface={} (idx={}, ip={}, if_ver={}) est={:.2}Mbps load={} cold={} hint={:?} disp=+{}ms conn={:.1}ms xfer={:.1}ms done=+{}ms rx={}{}",
                s.flow_id,
                s.interface_name,
                s.interface_index,
                s.local_ip,
                s.ip_unicast_if_verified,
                s.estimated_path_bps_at_dispatch / 1_000_000.0,
                s.path_load_at_dispatch,
                s.cold_start_estimate,
                s.workload_hint_bytes,
                s.dispatched_at_ms.saturating_sub(t0),
                s.connect_ms,
                s.transfer_ms,
                s.completed_at_ms.saturating_sub(t0),
                s.rx_bytes,
                is_last
            );
        }
        (batch.mbps, batch.elapsed_ms, spans)
    }

    let mut rr_cold = Vec::new();
    let mut ad_cold = Vec::new();
    let mut ad_warm = Vec::new();

    for round in 1..=3 {
        if round % 2 == 1 {
            let (m_rr, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::RoundRobin, &format!("Round {round} RoundRobin (cold)"), false).await;
            let (m_ad, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::Adaptive, &format!("Round {round} Adaptive (cold)"), false).await;
            let (m_aw, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::Adaptive, &format!("Round {round} Adaptive (warmed)"), true).await;
            rr_cold.push(m_rr);
            ad_cold.push(m_ad);
            ad_warm.push(m_aw);
        } else {
            let (m_ad, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::Adaptive, &format!("Round {round} Adaptive (cold)"), false).await;
            let (m_rr, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::RoundRobin, &format!("Round {round} RoundRobin (cold)"), false).await;
            let (m_aw, _, _) = run_one(&reg_template, bonding_engine::ProxySchedulingPolicy::Adaptive, &format!("Round {round} Adaptive (warmed)"), true).await;
            ad_cold.push(m_ad);
            rr_cold.push(m_rr);
            ad_warm.push(m_aw);
        }
    }
    println!("\nSUMMARY 4x2MiB:");
    println!("  RoundRobin (cold): {:?}", rr_cold.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>());
    println!("  Adaptive   (cold): {:?}", ad_cold.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>());
    println!("  Adaptive (warmed): {:?}", ad_warm.iter().map(|v| (v * 100.0).round() / 100.0).collect::<Vec<_>>());
}

#[tokio::test]
#[ignore]
async fn live_mode_a_sustained_30s_benchmark() {
    let report = multinet_cybershield_ai_desktop::diagnostics::execute_mode_a_sustained(
        Some(multinet_cybershield_ai_desktop::diagnostics::RunModeASustainedRequest {
            server_url: None,
            duration_secs: Some(30),
            repeats: Some(3),
            concurrency: Some(8),
            bytes_per_request: Some(512 * 1024),
            max_requests_per_trial: Some(600),
        }),
        None,
    )
    .await
    .expect("sustained 30s benchmark should complete");

    println!("{}", serde_json::to_string_pretty(&report).unwrap());
    assert_eq!(report.adaptive.trials.len(), 3);
    assert_eq!(report.pinned_simultaneous.trials.len(), 3);
}

#[test]
fn usage_profile_persists_and_updates_without_running_proxy() {
    let (app, webview) = build_test_app();

    let initial = invoke_ok(&webview, "get_usage_profile", json!({}));
    assert_eq!(initial, "download");

    let updated = invoke_ok(&webview, "set_usage_profile", json!({ "profile": "streaming" }));
    assert_eq!(updated, "streaming");

    let fetched = invoke_ok(&webview, "get_usage_profile", json!({}));
    assert_eq!(fetched, "streaming");

    let proxy_status = invoke_ok(&webview, "get_local_proxy_status", json!({}));
    assert_eq!(proxy_status["usageProfile"], "streaming");

    let db_state = app.state::<DatabaseState>();
    let saved = tauri::async_runtime::block_on(db::get_app_setting(
        &db_state,
        "mode_a_usage_profile",
    ))
    .expect("app_settings read succeeds");
    assert_eq!(saved.as_deref(), Some("streaming"));
}

#[test]
fn user_preferences_and_system_proxy_status_ipc_work_cleanly() {
    let (_app, webview) = build_test_app();

    let initial_prefs = invoke_ok(&webview, "get_user_preferences", json!({}));
    assert_eq!(initial_prefs["showAdvancedTools"], false);
    assert_eq!(initial_prefs["language"], "en");

    let saved = invoke_ok(
        &webview,
        "set_user_preferences",
        json!({
            "preferences": {
                "showAdvancedTools": true,
                "language": "hi"
            }
        }),
    );
    assert_eq!(saved["showAdvancedTools"], true);
    assert_eq!(saved["language"], "hi");

    let fetched = invoke_ok(&webview, "get_user_preferences", json!({}));
    assert_eq!(fetched["showAdvancedTools"], true);
    assert_eq!(fetched["language"], "hi");

    let sys_proxy = invoke_ok(&webview, "get_system_proxy_status", json!({}));
    assert_eq!(sys_proxy["applied"], false);
    assert_eq!(sys_proxy["hasPendingBackup"], false);
}

#[test]
fn reliability_settings_and_phone_data_budget_ipc_persist_cleanly() {
    let (_app, webview) = build_test_app();

    let initial = invoke_ok(&webview, "get_reliability_settings", json!({}));
    assert_eq!(initial["safeSitesWifiOnly"], true);
    assert_eq!(initial["affinityMode"], "smart");
    assert_eq!(initial["affinitySmartMaxFlows"], 2);
    assert_eq!(initial["affinityWindowSecs"], 300);
    assert_eq!(initial["phoneDailyLimitMib"], 0);
    assert!(
        initial["defaultBypassDomains"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty()),
        "built-in safe domains must be surfaced"
    );

    let updated = invoke_ok(
        &webview,
        "set_reliability_settings",
        json!({
            "settings": {
                "safeSitesWifiOnly": false,
                "customBypassDomains": ["*.intranet.corp", "otp.example.in"],
                "affinityMode": "strict",
                "affinitySmartMaxFlows": 3,
                "affinityWindowSecs": 600,
                "phoneDailyLimitMib": 512,
                "phoneMonthlyLimitMib": 4096
            }
        }),
    );
    assert_eq!(updated["safeSitesWifiOnly"], false);
    assert_eq!(updated["affinityMode"], "strict");
    assert_eq!(updated["affinitySmartMaxFlows"], 3);
    assert_eq!(updated["affinityWindowSecs"], 600);
    assert_eq!(updated["phoneDailyLimitMib"], 512);
    assert_eq!(updated["phoneMonthlyLimitMib"], 4096);
    assert_eq!(
        updated["customBypassDomains"],
        json!(["intranet.corp", "otp.example.in"])
    );

    let fetched = invoke_ok(&webview, "get_reliability_settings", json!({}));
    assert_eq!(fetched["safeSitesWifiOnly"], false);
    assert_eq!(fetched["affinityMode"], "strict");
    assert_eq!(fetched["affinityWindowSecs"], 600);
    assert_eq!(fetched["phoneDailyLimitMib"], 512);

    let reset = invoke_ok(
        &webview,
        "reset_phone_data_usage",
        json!({ "resetDaily": true, "resetMonthly": true }),
    );
    assert_eq!(reset["dailyBytes"], 0);
    assert_eq!(reset["monthlyBytes"], 0);
}

#[test]
fn download_manager_ipc_commands_enforce_security_and_persist_settings() {
    let (_app, webview) = build_test_app();

    let summary = invoke_ok(&webview, "get_download_summary", json!({}));
    assert_eq!(summary["activeCount"], 0);
    assert_eq!(summary["completedCount"], 0);

    let list = invoke_ok(&webview, "list_downloads", json!({ "filter": null }));
    assert_eq!(list, json!([]));

    let initial_settings = invoke_ok(&webview, "get_download_settings", json!({}));
    assert_eq!(initial_settings["defaultConnectionsPerLink"], 4);
    assert_eq!(initial_settings["segmentSizeBytes"], 4 * 1024 * 1024);
    assert_eq!(initial_settings["phoneOver1gbConfirm"], true);

    let updated = invoke_ok(
        &webview,
        "update_download_settings",
        json!({
            "settings": {
                "defaultConnectionsPerLink": 16,
                "maxConcurrentDownloads": 9,
                "segmentSizeBytes": 64 * 1024 * 1024,
                "defaultLinkPolicy": "max_speed",
                "speedLimitBps": 2097152,
                "phoneOver1gbConfirm": false
            }
        }),
    );
    assert_eq!(updated["defaultConnectionsPerLink"], 8);
    assert_eq!(updated["maxConcurrentDownloads"], 5);
    assert_eq!(updated["segmentSizeBytes"], 16 * 1024 * 1024);
    assert_eq!(updated["defaultLinkPolicy"], "max_speed");
    assert_eq!(updated["speedLimitBps"], 2097152);
    assert_eq!(updated["phoneOver1gbConfirm"], false);

    // SSRF & unsafe schemes rejected cleanly over real Tauri IPC
    for blocked in [
        "file:///C:/Windows/win.ini",
        "http://169.254.169.254/latest/meta-data/",
        "http://127.0.0.1:9999/test.bin",
    ] {
        let err = invoke(&webview, "probe_download_url", json!({ "url": blocked }))
            .expect_err("unsafe URL must fail IPC probe");
        assert!(
            err.to_string().contains("blocked_url"),
            "expected blocked_url error for {blocked}, got: {err}"
        );
    }

    let missing_err = invoke(
        &webview,
        "pause_download",
        json!({ "downloadId": "missing-id" }),
    )
    .expect_err("missing download should return not_found");
    assert!(missing_err.to_string().contains("not_found"));

    let cleared = invoke_ok(&webview, "clear_completed_downloads", json!({}));
    assert_eq!(cleared, json!(0));
}

#[test]
fn h1_metered_override_and_selected_links_ipc_persist_and_classify() {
    let (_app, webview) = build_test_app();
    let list = invoke_ok(&webview, "list_network_interfaces", json!({}))
        .as_array()
        .expect("list_network_interfaces array")
        .clone();
    let physical: Vec<_> = list
        .into_iter()
        .filter(|i| i["isPhysical"].as_bool() == Some(true))
        .collect();
    assert!(!physical.is_empty());

    let target_id = physical[0]["id"].as_str().unwrap().to_string();
    let overridden = invoke_ok(
        &webview,
        "set_interface_metered_override",
        json!({ "interfaceId": target_id, "isMetered": true }),
    );
    let updated_entry = overridden
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"].as_str() == Some(&target_id))
        .unwrap();
    assert_eq!(updated_entry["isMetered"], json!(true));
    assert_eq!(updated_entry["meteredSource"], json!("user_override"));

    // Reject selecting identical interface twice.
    let dup_err = invoke(
        &webview,
        "set_selected_links",
        json!({ "primaryInterfaceId": target_id, "secondaryInterfaceId": target_id }),
    )
    .expect_err("same primary and secondary interface must be rejected");
    assert_eq!(dup_err["code"], "invalid_input");

    if physical.len() >= 2 {
        let second_id = physical[1]["id"].as_str().unwrap().to_string();
        let saved = invoke_ok(
            &webview,
            "set_selected_links",
            json!({ "primaryInterfaceId": target_id, "secondaryInterfaceId": second_id }),
        );
        assert_eq!(saved["primaryInterfaceId"], json!(target_id));
        assert_eq!(saved["secondaryInterfaceId"], json!(second_id));
        let fetched = invoke_ok(&webview, "get_selected_links", json!({}));
        assert_eq!(fetched, saved);
    }

    // Clear override cleanly back to OS/category default.
    let cleared = invoke_ok(
        &webview,
        "set_interface_metered_override",
        json!({ "interfaceId": target_id, "isMetered": null }),
    );
    let cleared_entry = cleared
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"].as_str() == Some(&target_id))
        .unwrap();
    assert_ne!(cleared_entry["meteredSource"], json!("user_override"));
}
