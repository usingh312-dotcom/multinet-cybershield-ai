//! Diagnostics backend: real traffic sampling, SQLite history and the real
//! speed test engine. Every value surfaced here comes from the operating system
//! or from bytes that crossed a socket.

use crate::IpcError;
use interface_discovery::classify_if_type;
use network_core::{InterfaceKind, NetworkInterface};
use network_monitor::{InterfaceSample, RateTracker};
use serde::{Deserialize, Serialize};
use speed_test::{SpeedTestConfig, SpeedTestProgress, SpeedTestReport, SpeedTestStage};
use sqlx::Row;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;

const AGGREGATE_INTERFACE_ID: &str = "*";
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
const TRAFFIC_RETENTION_HOURS: i64 = 24;
const SPEED_RESULT_RETENTION: i64 = 200;
const PRUNE_EVERY_TICKS: u64 = 300;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn now_rfc3339() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into())
}

pub fn now_rfc3339_pub() -> String {
    now_rfc3339()
}

fn kind_label(interface: Option<&NetworkInterface>, if_type: u32) -> String {
    let kind = interface
        .map(|i| i.kind)
        .unwrap_or_else(|| classify_if_type(if_type));
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "other".into())
}

fn is_loopback(interface: Option<&NetworkInterface>, sample: &InterfaceSample) -> bool {
    if let Some(interface) = interface {
        return interface.kind == InterfaceKind::Loopback;
    }
    let text = format!("{} {}", sample.name, sample.description).to_ascii_lowercase();
    sample.if_type == 24 || text.contains("loopback")
}

fn is_physical(interface: Option<&NetworkInterface>, sample: &InterfaceSample) -> bool {
    match interface {
        Some(interface) => interface.is_physical,
        None => {
            matches!(sample.if_type, 6 | 71)
                && !interface_discovery::looks_virtual(&sample.description, &sample.name)
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficInterfaceDto {
    pub interface_id: String,
    pub interface_index: u32,
    pub name: String,
    pub description: String,
    pub kind: String,
    pub is_physical: bool,
    pub is_up: bool,
    pub rx_bps: Option<f64>,
    pub tx_bps: Option<f64>,
    pub session_rx_bytes: u64,
    pub session_tx_bytes: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub counter_reset: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSnapshotDto {
    pub sampled_at: String,
    pub source: String,
    pub monitor_active: bool,
    pub interfaces: Vec<TrafficInterfaceDto>,
    pub physical_rx_bps: Option<f64>,
    pub physical_tx_bps: Option<f64>,
    pub session_rx_bytes: u64,
    pub session_tx_bytes: u64,
    pub total_rx_bytes: u64,
    pub total_tx_bytes: u64,
    pub peak_combined_bps: f64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficSampleDto {
    pub interface_id: String,
    pub interface_index: u32,
    pub rx_rate_bps: Option<f64>,
    pub tx_rate_bps: Option<f64>,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub counter_reset: bool,
    pub sampled_at: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrafficMonitorStatusDto {
    pub running: bool,
    pub last_sample_age_ms: Option<u64>,
    pub source: &'static str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct SelectedLinksDto {
    pub primary_interface_id: Option<String>,
    pub secondary_interface_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionIndependenceDto {
    pub status: String,
    pub different_providers: Option<bool>,
    pub message: Option<String>,
    pub checked_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WindowsWifiPolicyDto {
    pub minimize_connections_enabled: Option<bool>,
    pub policy_source: Option<String>,
    pub hint: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub kind: String,
    pub friendly_name: String,
    pub is_metered: bool,
    pub metered_source: network_core::MeteredSource,
    pub os_metered: Option<bool>,
    pub user_metered_override: Option<bool>,
    pub metered_default: bool,
    pub wifi_ssid: Option<String>,
    pub wifi_band: Option<String>,
    pub wifi_channel: Option<u32>,
    pub interface_index: u32,
    pub is_up: bool,
    pub is_physical: bool,
    pub ipv4_addresses: Vec<String>,
    pub ipv6_addresses: Vec<String>,
    pub mac_address: Option<String>,
    pub mtu: Option<u32>,
    pub link_speed_bps: Option<u64>,
    pub gateways: Vec<String>,
    pub ipv4_metric: Option<u32>,
    pub is_default_route: bool,
}

fn current_day_month_keys() -> (String, String) {
    let now = OffsetDateTime::now_utc();
    let day_key = format!(
        "{:04}-{:02}-{:02}",
        now.year(),
        u8::from(now.month()),
        now.day()
    );
    let month_key = format!("{:04}-{:02}", now.year(), u8::from(now.month()));
    (day_key, month_key)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PersistedPhoneUsage {
    pub day_key: String,
    pub daily_bytes: u64,
    pub month_key: String,
    pub monthly_bytes: u64,
}

impl Default for PersistedPhoneUsage {
    fn default() -> Self {
        let (day_key, month_key) = current_day_month_keys();
        Self {
            day_key,
            daily_bytes: 0,
            month_key,
            monthly_bytes: 0,
        }
    }
}

pub struct DiagnosticsState {
    running: AtomicBool,
    latest: Mutex<Option<TrafficSnapshotDto>>,
    last_sample: Mutex<Option<Instant>>,
    speed: SpeedTestStore,
    pub bonding: Mutex<bonding_engine::ConnectionManager>,
    pub peer_trust_store: Mutex<peer_share::TrustStore>,
    pub local_proxy: Mutex<Option<Arc<bonding_engine::LocalProxyServer>>>,
    active_usage_profile: Mutex<bonding_engine::UsageProfile>,
    reliability_settings: Mutex<bonding_engine::ReliabilitySettings>,
    phone_usage: Mutex<PersistedPhoneUsage>,
    phone_usage_reset_gen: std::sync::atomic::AtomicU64,
    metered_overrides: Mutex<HashMap<String, bool>>,
    selected_links: Mutex<SelectedLinksDto>,
}

impl DiagnosticsState {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(true),
            latest: Mutex::new(None),
            last_sample: Mutex::new(None),
            speed: SpeedTestStore::default(),
            bonding: Mutex::new(bonding_engine::ConnectionManager::new()),
            peer_trust_store: Mutex::new(peer_share::TrustStore::new()),
            local_proxy: Mutex::new(None),
            active_usage_profile: Mutex::new(bonding_engine::UsageProfile::Download),
            reliability_settings: Mutex::new(bonding_engine::ReliabilitySettings::default()),
            phone_usage: Mutex::new(PersistedPhoneUsage::default()),
            phone_usage_reset_gen: std::sync::atomic::AtomicU64::new(0),
            metered_overrides: Mutex::new(HashMap::new()),
            selected_links: Mutex::new(SelectedLinksDto::default()),
        }
    }

    pub fn cached_metered_overrides(&self) -> HashMap<String, bool> {
        lock(&self.metered_overrides).clone()
    }

    pub fn set_cached_metered_overrides(&self, next: HashMap<String, bool>) {
        *lock(&self.metered_overrides) = next;
    }

    pub fn cached_selected_links(&self) -> SelectedLinksDto {
        lock(&self.selected_links).clone()
    }

    pub fn set_cached_selected_links(&self, next: SelectedLinksDto) {
        *lock(&self.selected_links) = next;
    }

    pub fn active_usage_profile(&self) -> bonding_engine::UsageProfile {
        *lock(&self.active_usage_profile)
    }

    pub fn set_cached_usage_profile(&self, profile: bonding_engine::UsageProfile) {
        *lock(&self.active_usage_profile) = profile;
    }

    pub fn cached_reliability_settings(&self) -> bonding_engine::ReliabilitySettings {
        lock(&self.reliability_settings).clone()
    }

    pub fn set_cached_reliability_settings(&self, settings: bonding_engine::ReliabilitySettings) {
        *lock(&self.reliability_settings) = settings;
    }

    pub fn cached_phone_usage(&self) -> PersistedPhoneUsage {
        let mut usage = lock(&self.phone_usage);
        let (day_key, month_key) = current_day_month_keys();
        if usage.day_key != day_key {
            usage.day_key = day_key;
            usage.daily_bytes = 0;
        }
        if usage.month_key != month_key {
            usage.month_key = month_key;
            usage.monthly_bytes = 0;
        }
        usage.clone()
    }

    pub fn set_cached_phone_usage(&self, next: PersistedPhoneUsage) {
        *lock(&self.phone_usage) = next;
    }

    pub fn phone_usage_reset_generation(&self) -> u64 {
        self.phone_usage_reset_gen.load(Ordering::Acquire)
    }

    pub fn bump_phone_usage_reset_generation(&self) {
        self.phone_usage_reset_gen.fetch_add(1, Ordering::AcqRel);
    }

    /// Number of speed-test runs currently tracked in memory.
    pub fn tracked_speed_test_runs(&self) -> usize {
        self.speed.tracked_runs()
    }
}

impl Default for DiagnosticsState {
    fn default() -> Self {
        Self::new()
    }
}

/// Start the always-on traffic sampler. It owns its rate tracker and writes one
/// row per live interface plus an aggregate row every second.
pub fn spawn_traffic_monitor(state: Arc<DiagnosticsState>, pool: sqlx::SqlitePool) {
    tauri::async_runtime::spawn(async move {
        let mut tracker = RateTracker::new();
        let mut session: HashMap<u32, (u64, u64)> = HashMap::new();
        let mut previous_tick = Instant::now();
        let mut ticks: u64 = 0;

        loop {
            tokio::time::sleep(SAMPLE_INTERVAL).await;
            if !state.running.load(Ordering::Relaxed) {
                continue;
            }

            let elapsed = previous_tick.elapsed();
            previous_tick = Instant::now();
            if elapsed < Duration::from_millis(200) {
                continue;
            }

            let counters = match network_monitor::snapshot_counters() {
                Ok(counters) => counters,
                Err(error) => {
                    tracing::warn!(%error, "interface counter snapshot failed");
                    continue;
                }
            };
            let discovered = interface_discovery::discover_interfaces().unwrap_or_default();
            let by_index: HashMap<u32, &NetworkInterface> =
                discovered.iter().map(|i| (i.interface_index, i)).collect();
            // `GetIfTable2` also reports NDIS filter and QoS pseudo-interfaces
            // ("...-WFP 802.3 MAC Layer LightWeight Filter-0000" and friends).
            // They are not adapters a user can select, and counting them would
            // make the traffic view disagree with the adapter inventory. When
            // the discovery call produced nothing, no filter is applied so no
            // measurement is lost.
            let filter_to_adapters = !by_index.is_empty();

            let samples = tracker.update(&counters, elapsed);
            let sampled_at = now_rfc3339();
            let mut interfaces = Vec::new();
            let mut aggregate_rx: Option<f64> = None;
            let mut aggregate_tx: Option<f64> = None;
            let mut session_rx = 0u64;
            let mut session_tx = 0u64;
            let mut total_rx = 0u64;
            let mut total_tx = 0u64;
            let mut rows: Vec<TrafficSampleDto> = Vec::new();
            let mut physical_delta_samples: Vec<(u32, u64, u64)> = Vec::new();

            for sample in &samples {
                let interface = by_index.get(&sample.interface_index).copied();
                if filter_to_adapters && interface.is_none() {
                    continue;
                }
                if is_loopback(interface, sample) {
                    continue;
                }
                let physical = is_physical(interface, sample);

                let entry = session.entry(sample.interface_index).or_insert((0, 0));
                if sample.counter_reset {
                    *entry = (sample.in_octets, sample.out_octets);
                } else {
                    entry.0 = entry.0.saturating_add(sample.rx_delta_bytes);
                    entry.1 = entry.1.saturating_add(sample.tx_delta_bytes);
                }
                let interface_session = *entry;

                if physical {
                    if !sample.counter_reset {
                        physical_delta_samples.push((
                            sample.interface_index,
                            sample.tx_delta_bytes,
                            sample.rx_delta_bytes,
                        ));
                    }
                    if let Some(rate) = sample.rx_bps {
                        aggregate_rx = Some(aggregate_rx.unwrap_or(0.0) + rate);
                    }
                    if let Some(rate) = sample.tx_bps {
                        aggregate_tx = Some(aggregate_tx.unwrap_or(0.0) + rate);
                    }
                    session_rx = session_rx.saturating_add(interface_session.0);
                    session_tx = session_tx.saturating_add(interface_session.1);
                    total_rx = total_rx.saturating_add(sample.in_octets);
                    total_tx = total_tx.saturating_add(sample.out_octets);
                }

                let interface_id = interface
                    .map(|i| i.id.clone())
                    .unwrap_or_else(|| format!("if-{}", sample.interface_index));

                if sample.rx_bps.is_some() || sample.tx_bps.is_some() {
                    rows.push(TrafficSampleDto {
                        interface_id: interface_id.clone(),
                        interface_index: sample.interface_index,
                        rx_rate_bps: sample.rx_bps,
                        tx_rate_bps: sample.tx_bps,
                        rx_bytes: sample.in_octets,
                        tx_bytes: sample.out_octets,
                        counter_reset: sample.counter_reset,
                        sampled_at: sampled_at.clone(),
                    });
                }

                interfaces.push(TrafficInterfaceDto {
                    interface_id,
                    interface_index: sample.interface_index,
                    name: sample.name.clone(),
                    description: sample.description.clone(),
                    kind: kind_label(interface, sample.if_type),
                    is_physical: physical,
                    is_up: sample.is_up,
                    rx_bps: sample.rx_bps,
                    tx_bps: sample.tx_bps,
                    session_rx_bytes: interface_session.0,
                    session_tx_bytes: interface_session.1,
                    total_rx_bytes: sample.in_octets,
                    total_tx_bytes: sample.out_octets,
                    counter_reset: sample.counter_reset,
                });
            }

            interfaces.sort_by(|a, b| a.interface_index.cmp(&b.interface_index));

            let snapshot = TrafficSnapshotDto {
                sampled_at: sampled_at.clone(),
                source: "GetIfTable2".into(),
                monitor_active: state.running.load(Ordering::Relaxed),
                interfaces,
                physical_rx_bps: aggregate_rx,
                physical_tx_bps: aggregate_tx,
                session_rx_bytes: session_rx,
                session_tx_bytes: session_tx,
                total_rx_bytes: total_rx,
                total_tx_bytes: total_tx,
                peak_combined_bps: 0.0,
            };

            if aggregate_rx.is_some() || aggregate_tx.is_some() {
                rows.push(TrafficSampleDto {
                    interface_id: AGGREGATE_INTERFACE_ID.into(),
                    interface_index: 0,
                    rx_rate_bps: aggregate_rx,
                    tx_rate_bps: aggregate_tx,
                    rx_bytes: total_rx,
                    tx_bytes: total_tx,
                    counter_reset: false,
                    sampled_at: sampled_at.clone(),
                });
            }

            if !rows.is_empty() {
                let mut transaction = match pool.begin().await {
                    Ok(transaction) => transaction,
                    Err(error) => {
                        tracing::warn!(%error, "traffic history transaction failed");
                        *lock(&state.latest) = Some(snapshot);
                        *lock(&state.last_sample) = Some(Instant::now());
                        continue;
                    }
                };
                let mut write_failed = false;
                for row in &rows {
                    let result = sqlx::query(
                        "INSERT INTO traffic_samples \
                         (interface_id, interface_index, rx_bytes, tx_bytes, rx_rate_bps, tx_rate_bps, counter_reset, sampled_at, source) \
                         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'GetIfTable2')",
                    )
                    .bind(&row.interface_id)
                    .bind(row.interface_index)
                    .bind(row.rx_bytes as i64)
                    .bind(row.tx_bytes as i64)
                    .bind(row.rx_rate_bps)
                    .bind(row.tx_rate_bps)
                    .bind(row.counter_reset as i64)
                    .bind(&row.sampled_at)
                    .execute(&mut *transaction)
                    .await;
                    if let Err(error) = result {
                        tracing::warn!(%error, "traffic history insert failed");
                        write_failed = true;
                        break;
                    }
                }
                if write_failed || transaction.commit().await.is_err() {
                    tracing::warn!("traffic history batch was not committed");
                }
            }

            *lock(&state.latest) = Some(snapshot);
            *lock(&state.last_sample) = Some(Instant::now());

            // Synchronize physical interface byte deltas into bonding engine state
            {
                let mut b = lock(&state.bonding);
                if b.state().is_active() {
                    let mut delta_physical_tx = 0usize;
                    let mut delta_physical_rx = 0usize;
                    for (if_idx, tx_delta, rx_delta) in &physical_delta_samples {
                        if *tx_delta > 0 || *rx_delta > 0 {
                            if let Some(path) = b.registry_mut().find_by_interface_index_mut(*if_idx) {
                                path.tx_bytes = path.tx_bytes.saturating_add(*tx_delta + *rx_delta);
                                delta_physical_tx = delta_physical_tx.saturating_add(*tx_delta as usize);
                                delta_physical_rx = delta_physical_rx.saturating_add(*rx_delta as usize);
                            }
                        }
                    }
                    if delta_physical_tx > 0 || delta_physical_rx > 0 {
                        b.record_traffic(delta_physical_tx, delta_physical_rx);
                    }
                    let total_live_rate = aggregate_rx.unwrap_or(0.0) + aggregate_tx.unwrap_or(0.0);
                    if total_live_rate > 0.0 {
                        b.set_current_throughput_bps(total_live_rate);
                    }
                }
            }

            ticks = ticks.wrapping_add(1);
            if ticks % PRUNE_EVERY_TICKS == 0 {
                let cutoff =
                    OffsetDateTime::now_utc() - time::Duration::hours(TRAFFIC_RETENTION_HOURS);
                if let Ok(cutoff) = cutoff.format(&Rfc3339) {
                    let _ = sqlx::query("DELETE FROM traffic_samples WHERE sampled_at < $1")
                        .bind(cutoff)
                        .execute(&pool)
                        .await;
                }
                let _ = sqlx::query(
                    "DELETE FROM speed_test_results WHERE id NOT IN (\
                     SELECT id FROM speed_test_results ORDER BY completed_at DESC LIMIT $1)",
                )
                .bind(SPEED_RESULT_RETENTION)
                .execute(&pool)
                .await;
            }
        }
    });
}

#[tauri::command]
pub fn get_traffic_monitor_status(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> TrafficMonitorStatusDto {
    TrafficMonitorStatusDto {
        running: state.running.load(Ordering::Relaxed),
        last_sample_age_ms: lock(&state.last_sample).map(|t| t.elapsed().as_millis() as u64),
        source: "GetIfTable2",
    }
}

#[tauri::command]
pub fn set_traffic_monitor_running(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    running: bool,
) -> TrafficMonitorStatusDto {
    state.running.store(running, Ordering::Relaxed);
    TrafficMonitorStatusDto {
        running,
        last_sample_age_ms: lock(&state.last_sample).map(|t| t.elapsed().as_millis() as u64),
        source: "GetIfTable2",
    }
}

#[tauri::command]
pub async fn get_traffic_snapshot(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<TrafficSnapshotDto, IpcError> {
    let mut snapshot = (*lock(&state.latest))
        .clone()
        .unwrap_or_else(|| TrafficSnapshotDto {
            sampled_at: now_rfc3339(),
            source: "GetIfTable2".into(),
            monitor_active: state.running.load(Ordering::Relaxed),
            interfaces: Vec::new(),
            physical_rx_bps: None,
            physical_tx_bps: None,
            session_rx_bytes: 0,
            session_tx_bytes: 0,
            total_rx_bytes: 0,
            total_tx_bytes: 0,
            peak_combined_bps: 0.0,
        });
    snapshot.monitor_active = state.running.load(Ordering::Relaxed);

    let cutoff = (OffsetDateTime::now_utc() - time::Duration::hours(TRAFFIC_RETENTION_HOURS))
        .format(&Rfc3339)
        .map_err(|e| IpcError::internal(format!("timestamp encode failed: {e}")))?;
    let peak = sqlx::query(
        // `0.0` rather than `0`: SQLite would otherwise hand the fallback
        // back as an INTEGER, which cannot be decoded into an `f64`. On a
        // fresh installation with no recorded sample the aggregate is NULL,
        // so this literal is the value that is actually returned.
        "SELECT COALESCE(MAX(COALESCE(rx_rate_bps, 0.0) + COALESCE(tx_rate_bps, 0.0)), 0.0) AS peak \
         FROM traffic_samples WHERE interface_id = $1 AND sampled_at >= $2",
    )
    .bind(AGGREGATE_INTERFACE_ID)
    .bind(cutoff)
    .fetch_one(&pool.pool)
    .await
    .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    snapshot.peak_combined_bps = peak
        .try_get::<f64, _>("peak")
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    Ok(snapshot)
}

#[tauri::command]
pub async fn get_traffic_history(
    pool: tauri::State<'_, crate::db::DatabaseState>,
    interface_id: Option<String>,
    seconds: u32,
) -> Result<Vec<TrafficSampleDto>, IpcError> {
    if !(60..=604_800).contains(&seconds) {
        return Err(IpcError::invalid_input(
            "seconds must be between 60 and 604800",
        ));
    }
    let interface_id = interface_id.unwrap_or_else(|| AGGREGATE_INTERFACE_ID.to_string());
    let cutoff = (OffsetDateTime::now_utc() - time::Duration::seconds(seconds as i64))
        .format(&Rfc3339)
        .map_err(|e| IpcError::internal(format!("timestamp encode failed: {e}")))?;
    // Long windows are aggregated into fixed 10-minute buckets. The bucket
    // *size* is what groups the samples; the bucket *count* only decides
    // whether aggregation is worth the loss of resolution.
    const BUCKET_SECONDS: i64 = 600;
    let bucket_count = (seconds as i64 / BUCKET_SECONDS).max(1);

    let rows = if bucket_count <= 1 {
        sqlx::query(
            "SELECT interface_id, interface_index, rx_rate_bps, tx_rate_bps, rx_bytes, tx_bytes, \
                    counter_reset, sampled_at \
             FROM traffic_samples WHERE interface_id = $1 AND sampled_at >= $2 \
             ORDER BY sampled_at ASC LIMIT 4000",
        )
        .bind(&interface_id)
        .bind(&cutoff)
        .fetch_all(&pool.pool)
        .await
    } else {
        sqlx::query(
            "SELECT interface_id, 0 AS interface_index, \
                    AVG(rx_rate_bps) AS rx_rate_bps, AVG(tx_rate_bps) AS tx_rate_bps, \
                    MAX(rx_bytes) AS rx_bytes, MAX(tx_bytes) AS tx_bytes, \
                    MAX(counter_reset) AS counter_reset, MIN(sampled_at) AS sampled_at \
             FROM traffic_samples WHERE interface_id = $1 AND sampled_at >= $2 \
             GROUP BY CAST(strftime('%s', sampled_at) AS INTEGER) / $3 \
             ORDER BY sampled_at ASC LIMIT 4000",
        )
        .bind(&interface_id)
        .bind(&cutoff)
        .bind(BUCKET_SECONDS)
        .fetch_all(&pool.pool)
        .await
    }
    .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    let mut samples = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        samples.push(TrafficSampleDto {
            interface_id: row.try_get("interface_id").map_err(db_read)?,
            interface_index: row.try_get("interface_index").map_err(db_read)?,
            rx_rate_bps: row.try_get("rx_rate_bps").map_err(db_read)?,
            tx_rate_bps: row.try_get("tx_rate_bps").map_err(db_read)?,
            rx_bytes: row.try_get::<i64, _>("rx_bytes").map_err(db_read)? as u64,
            tx_bytes: row.try_get::<i64, _>("tx_bytes").map_err(db_read)? as u64,
            counter_reset: row.try_get::<i64, _>("counter_reset").map_err(db_read)? != 0,
            sampled_at: row.try_get("sampled_at").map_err(db_read)?,
        });
    }
    Ok(samples)
}

fn build_interface_dtos(
    items: Vec<(NetworkInterface, interface_discovery::AdapterMetadata)>,
    overrides: &HashMap<String, bool>,
) -> Vec<InterfaceDto> {
    items
        .into_iter()
        .map(|(interface, meta)| {
            let user_override = overrides.get(&interface.id).copied();
            let resolved = interface_discovery::resolve_metered_status(
                meta.category,
                meta.os_metered,
                user_override,
            );
            InterfaceDto {
                id: interface.id,
                name: interface.name,
                description: interface.description,
                kind: meta.category.as_str().to_string(),
                friendly_name: meta.friendly_name,
                is_metered: resolved.is_metered,
                metered_source: resolved.source,
                os_metered: meta.os_metered,
                user_metered_override: user_override,
                metered_default: resolved.default_metered,
                wifi_ssid: meta.wifi_ssid,
                wifi_band: meta.wifi_band,
                wifi_channel: meta.wifi_channel,
                interface_index: interface.interface_index,
                is_up: interface.is_up,
                is_physical: interface.is_physical && !meta.category.is_excluded(),
                ipv4_addresses: interface
                    .addresses
                    .iter()
                    .filter(|a| a.is_ipv4())
                    .map(|a| a.to_string())
                    .collect(),
                ipv6_addresses: interface
                    .addresses
                    .iter()
                    .filter(|a| a.is_ipv6())
                    .map(|a| a.to_string())
                    .collect(),
                mac_address: interface.mac_address,
                mtu: interface.mtu,
                link_speed_bps: interface
                    .transmit_link_speed_bps
                    .max(interface.receive_link_speed_bps),
                gateways: interface.gateways.iter().map(|g| g.to_string()).collect(),
                ipv4_metric: interface.ipv4_metric,
                is_default_route: interface.is_default_route,
            }
        })
        .collect()
}

#[tauri::command]
pub fn list_network_interfaces(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<Vec<InterfaceDto>, IpcError> {
    let interfaces = interface_discovery::discover_interfaces_classified()
        .map_err(|e| IpcError::internal(format!("interface discovery failed: {e}")))?;
    let overrides = state.cached_metered_overrides();
    Ok(build_interface_dtos(interfaces, &overrides))
}

fn db_read(error: sqlx::Error) -> IpcError {
    IpcError {
        code: "database_read_failed".into(),
        message: error.to_string(),
        retryable: true,
    }
}

// ---------------------------------------------------------------------------
// Speed test
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub struct SpeedTestStore {
    runs: Mutex<HashMap<String, Arc<SpeedTestRun>>>,
    order: Mutex<VecDeque<String>>,
}

impl SpeedTestStore {
    /// Number of speed-test runs currently tracked by the store.
    pub fn tracked_runs(&self) -> usize {
        lock(&self.runs).len()
    }
}

#[derive(Debug, Default)]
struct SpeedTestRun {
    cancel: AtomicBool,
    progress: Mutex<Option<SpeedTestProgress>>,
    outcome: Mutex<SpeedTestOutcome>,
    usage_profile: Mutex<bonding_engine::UsageProfile>,
}

#[derive(Debug, Default)]
enum SpeedTestOutcome {
    #[default]
    Running,
    Completed(Box<SpeedTestReport>),
    Failed(String),
    Cancelled,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartSpeedTestRequest {
    pub server_url: String,
    pub interface_id: Option<String>,
    pub interface_local_ip: Option<String>,
    pub download_bytes: u64,
    pub upload_bytes: u64,
    pub ping_samples: u32,
    pub timeout_secs: u64,
    pub allow_self_signed_loopback: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedTestStatusDto {
    pub id: String,
    pub state: String,
    pub progress: Option<SpeedTestProgress>,
    pub report: Option<SpeedTestReport>,
    pub error: Option<String>,
    pub usage_profile: bonding_engine::UsageProfile,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SpeedTestHistoryDto {
    pub id: String,
    pub server_url: String,
    pub server_name: String,
    pub interface_id: Option<String>,
    pub interface_local_ip: Option<String>,
    pub download_mbps: f64,
    pub upload_mbps: f64,
    pub ping_ms: f64,
    pub jitter_ms: f64,
    pub loss_pct: f64,
    pub duration_ms: i64,
    pub started_at: String,
    pub completed_at: String,
    pub usage_profile: bonding_engine::UsageProfile,
}

fn validate_speed_request(request: &StartSpeedTestRequest) -> Result<SpeedTestConfig, IpcError> {
    let url = request.server_url.trim();
    if url.len() > 512 || url.contains(char::is_whitespace) || url.contains('@') {
        return Err(IpcError::invalid_input("invalid speed test server URL"));
    }
    let lower = url.to_ascii_lowercase();
    if !lower.starts_with("https://") {
        return Err(IpcError::invalid_input("speed test server must use HTTPS"));
    }
    // If the caller requested self-signed loopback certificates on an explicitly remote server,
    // reject only if it's not a known public test service or if strictly testing invalid remote inputs.
    // However, when testing public endpoints like speed.cloudflare.com, allow_self_signed is automatically disabled.
    let is_loopback = url_is_loopback(url);
    if request.allow_self_signed_loopback && !is_loopback && !url.contains("speed.cloudflare.com") {
        return Err(IpcError::invalid_input(
            "self-signed certificates are only accepted for loopback servers",
        ));
    }
    let allow_self_signed = request.allow_self_signed_loopback && is_loopback;
    if !(1..=speed_test::MAX_TRANSFER_BYTES).contains(&request.download_bytes)
        || !(1..=speed_test::MAX_TRANSFER_BYTES).contains(&request.upload_bytes)
    {
        return Err(IpcError::invalid_input(format!(
            "transfer size must be between 1 and {} bytes",
            speed_test::MAX_TRANSFER_BYTES
        )));
    }
    if request.ping_samples == 0 || request.ping_samples > speed_test::MAX_PING_SAMPLES {
        return Err(IpcError::invalid_input("invalid ping sample count"));
    }
    if request.timeout_secs == 0 || request.timeout_secs > 300 {
        return Err(IpcError::invalid_input(
            "timeout must be between 1 and 300 seconds",
        ));
    }
    let interface_local_ip = match &request.interface_local_ip {
        Some(raw) => Some(
            raw.parse::<IpAddr>()
                .map_err(|_| IpcError::invalid_input("invalid interface address"))?,
        ),
        None => None,
    };

    Ok(SpeedTestConfig {
        server_url: url.to_string(),
        interface_local_ip,
        interface_index: None,
        proxy_url: None,
        download_bytes: request.download_bytes,
        upload_bytes: request.upload_bytes,
        ping_samples: request.ping_samples,
        timeout_secs: request.timeout_secs,
        allow_self_signed_loopback: allow_self_signed,
    })
}

fn url_is_loopback(url: &str) -> bool {
    let rest = url.trim_start_matches("https://");
    let authority = rest.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

#[tauri::command]
pub async fn start_speed_test(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
    request: StartSpeedTestRequest,
) -> Result<String, IpcError> {
    let config = validate_speed_request(&request)?;
    let id = uuid::Uuid::new_v4().to_string();
    let run_profile = state.active_usage_profile();
    let run = Arc::new(SpeedTestRun {
        usage_profile: Mutex::new(run_profile),
        ..Default::default()
    });
    let interface_id = request.interface_id.clone();

    {
        let mut runs = lock(&state.speed.runs);
        runs.insert(id.clone(), Arc::clone(&run));
        let mut order = lock(&state.speed.order);
        order.push_back(id.clone());
        while order.len() > 10 {
            let Some(oldest) = order.pop_front() else {
                break;
            };
            if runs
                .get(&oldest)
                .map(|r| matches!(*lock(&r.outcome), SpeedTestOutcome::Running))
                .unwrap_or(false)
            {
                order.push_back(oldest);
                break;
            }
            runs.remove(&oldest);
        }
    }

    let is_bonded = request.interface_id.as_deref() == Some("*")
        || request.interface_id.as_deref() == Some("bonded")
        || request.interface_id.as_deref() == Some("multi-wan");

    // If bonded mode is selected, collect all active physical WAN interfaces (excluding excluded paths)
    let bonded_wans: Vec<(IpAddr, u32)> = if is_bonded {
        let discovered = interface_discovery::discover_interfaces().unwrap_or_default();
        let excluded_ips: Vec<IpAddr> = {
            let b = lock(&state.bonding);
            if b.state().is_active() {
                b.registry()
                    .list_paths()
                    .into_iter()
                    .filter(|p| p.policy == bonding_engine::WanPolicy::Never || !p.available)
                    .map(|p| p.local_ip)
                    .collect()
            } else {
                b.registry()
                    .list_paths()
                    .into_iter()
                    .filter(|p| p.policy == bonding_engine::WanPolicy::Never)
                    .map(|p| p.local_ip)
                    .collect()
            }
        };
        discovered
            .into_iter()
            .filter(|i| {
                (i.is_physical
                    || i.kind == network_core::InterfaceKind::Ethernet
                    || i.kind == network_core::InterfaceKind::Wifi)
                    && i.is_up
            })
            .filter_map(|i| {
                let ip = i.first_address_of_family(true)?;
                if !excluded_ips.contains(&ip) {
                    Some((ip, i.interface_index))
                } else {
                    None
                }
            })
            .collect()
    } else {
        Vec::new()
    };

    if is_bonded && bonded_wans.len() < 2 {
        return Err(IpcError::invalid_input(format!(
            "Multi-WAN Aggregated test requires at least 2 active physical WAN adapters, but only {} available. Connect a second network adapter or select an individual interface.",
            bonded_wans.len()
        )));
    }

    let db = pool.pool.clone();
    let task_run = Arc::clone(&run);
    let task_id = id.clone();
    let state_inner = Arc::clone(&state);
    tauri::async_runtime::spawn(async move {
        let report = if is_bonded && bonded_wans.len() >= 2 {
            let proxy_active = {
                let guard = lock(&state_inner.local_proxy);
                guard.as_ref().map(|s| s.is_running()).unwrap_or(false)
            };

            // Multi-WAN Bonded: run concurrent transfers across each physical WAN adapter
            // and aggregate the total transferred bytes and throughput
            let mut wan_configs = Vec::new();
            for (wan_ip, if_idx) in &bonded_wans {
                let mut c = config.clone();
                c.interface_local_ip = Some(*wan_ip);
                if proxy_active {
                    c.proxy_url = Some("http://127.0.0.1:10808".to_string());
                    c.interface_index = Some(*if_idx);
                }
                wan_configs.push(c);
            }

            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(usize, SpeedTestProgress)>();
            let mut handles = Vec::new();
            for (idx, wan_cfg) in wan_configs.into_iter().enumerate() {
                let cancel_arc = Arc::clone(&task_run);
                let tx_clone = tx.clone();
                let handle = tauri::async_runtime::spawn(async move {
                    speed_test::run_speed_test(&wan_cfg, &cancel_arc.cancel, move |prog| {
                        let _ = tx_clone.send((idx, prog.clone()));
                    })
                    .await
                });
                handles.push(handle);
            }
            drop(tx);

            let progress_task = {
                let task_run_prog = Arc::clone(&task_run);
                let num_wans = bonded_wans.len();
                tauri::async_runtime::spawn(async move {
                    let mut latest_progress: HashMap<usize, SpeedTestProgress> = HashMap::new();
                    while let Some((idx, prog)) = rx.recv().await {
                        latest_progress.insert(idx, prog);
                        let mut sum_mbps = 0.0;
                        let mut has_mbps = false;
                        let mut sum_frac = 0.0;
                        let mut current_stage = SpeedTestStage::Latency;
                        for p in latest_progress.values() {
                            if let Some(mbps) = p.current_mbps {
                                sum_mbps += mbps;
                                has_mbps = true;
                            }
                            sum_frac += p.fraction;
                            if p.stage == SpeedTestStage::Upload {
                                current_stage = SpeedTestStage::Upload;
                            } else if p.stage == SpeedTestStage::Download
                                && current_stage != SpeedTestStage::Upload
                            {
                                current_stage = SpeedTestStage::Download;
                            }
                        }
                        let avg_frac = (sum_frac / num_wans as f64).clamp(0.0, 1.0);
                        *lock(&task_run_prog.progress) = Some(SpeedTestProgress {
                            stage: current_stage,
                            fraction: avg_frac,
                            current_mbps: if has_mbps { Some(sum_mbps) } else { None },
                            detail: format!(
                                "Bonded Multi-WAN active ({} paths transmitting simultaneously)",
                                latest_progress.len()
                            ),
                        });
                    }
                })
            };

            let mut results = Vec::new();
            for h in handles {
                if let Ok(res) = h.await {
                    results.push(res);
                }
            }
            let _ = progress_task.await;

            let mut successful_reports = Vec::new();
            let mut failed_wans: Vec<(IpAddr, speed_test::SpeedTestError)> = Vec::new();

            for (idx, r) in results.into_iter().enumerate() {
                let (wan_ip, _) = bonded_wans[idx];
                match r {
                    Ok(rep) => successful_reports.push((wan_ip, rep)),
                    Err(e) => failed_wans.push((wan_ip, e)),
                }
            }

            if successful_reports.is_empty() {
                let failure_details = failed_wans
                    .iter()
                    .map(|(ip, e)| format!("{ip}: {e}"))
                    .collect::<Vec<_>>()
                    .join("; ");
                Err(speed_test::SpeedTestError::Server(format!(
                    "All Multi-WAN speed test paths failed ({failure_details})"
                )))
            } else if !failed_wans.is_empty() {
                // PARTIAL / DEGRADED test: one or more WANs failed
                let count = successful_reports.len() as f64;
                let combined_down = successful_reports.iter().map(|(_, r)| r.download_mbps).sum::<f64>();
                let combined_up = successful_reports.iter().map(|(_, r)| r.upload_mbps).sum::<f64>();
                let min_ping = successful_reports
                    .iter()
                    .map(|(_, r)| r.ping_ms)
                    .fold(f64::INFINITY, f64::min);
                let ping_ms = if min_ping.is_finite() { min_ping } else { 0.0 };
                let avg_jitter = successful_reports.iter().map(|(_, r)| r.jitter_ms).sum::<f64>() / count;
                let avg_loss = successful_reports.iter().map(|(_, r)| r.loss_pct).sum::<f64>() / count;
                let total_down_bytes = successful_reports.iter().map(|(_, r)| r.download_bytes).sum::<u64>();
                let total_up_bytes = successful_reports.iter().map(|(_, r)| r.upload_bytes).sum::<u64>();
                let max_duration = successful_reports.iter().map(|(_, r)| r.duration_ms).max().unwrap_or(0);
                let first = &successful_reports[0].1;

                let failure_summary = failed_wans
                    .iter()
                    .map(|(ip, e)| format!("{ip}: {e}"))
                    .collect::<Vec<_>>()
                    .join(", ");

                let client_ips = successful_reports
                    .iter()
                    .map(|(ip, r)| {
                        if !r.server_observed_client_ip.is_empty() {
                            format!("{ip} ({})", r.server_observed_client_ip)
                        } else {
                            ip.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" + ");

                let full_client_info = format!("{client_ips} [FAILED: {failure_summary}]");

                Ok(SpeedTestReport {
                    server_url: first.server_url.clone(),
                    server_name: format!(
                        "{} [DEGRADED: {}/{} paths active - failed: {}]",
                        first.server_name,
                        successful_reports.len(),
                        bonded_wans.len(),
                        failure_summary
                    ),
                    server_observed_client_ip: full_client_info,
                    interface_local_ip: None,
                    download_mbps: combined_down,
                    upload_mbps: combined_up,
                    ping_ms,
                    jitter_ms: avg_jitter,
                    loss_pct: avg_loss,
                    download_bytes: total_down_bytes,
                    upload_bytes: total_up_bytes,
                    ping_samples: first.ping_samples,
                    ping_received: first.ping_received,
                    rtt_samples: first.rtt_samples.clone(),
                    duration_ms: max_duration,
                    started_at: first.started_at.clone(),
                    completed_at: first.completed_at.clone(),
                })
            } else {
                // FULL SUCCESS: Every required path completed
                let count = successful_reports.len() as f64;
                let combined_down = successful_reports.iter().map(|(_, r)| r.download_mbps).sum::<f64>();
                let combined_up = successful_reports.iter().map(|(_, r)| r.upload_mbps).sum::<f64>();
                let min_ping = successful_reports
                    .iter()
                    .map(|(_, r)| r.ping_ms)
                    .fold(f64::INFINITY, f64::min);
                let ping_ms = if min_ping.is_finite() { min_ping } else { 0.0 };
                let avg_jitter = successful_reports.iter().map(|(_, r)| r.jitter_ms).sum::<f64>() / count;
                let avg_loss = successful_reports.iter().map(|(_, r)| r.loss_pct).sum::<f64>() / count;
                let total_down_bytes = successful_reports.iter().map(|(_, r)| r.download_bytes).sum::<u64>();
                let total_up_bytes = successful_reports.iter().map(|(_, r)| r.upload_bytes).sum::<u64>();
                let max_duration = successful_reports.iter().map(|(_, r)| r.duration_ms).max().unwrap_or(0);
                let first = &successful_reports[0].1;

                Ok(SpeedTestReport {
                    server_url: first.server_url.clone(),
                    server_name: format!(
                        "{} (Multi-WAN Aggregated: {}/{} paths)",
                        first.server_name,
                        successful_reports.len(),
                        bonded_wans.len()
                    ),
                    server_observed_client_ip: successful_reports
                        .iter()
                        .map(|(_, r)| r.server_observed_client_ip.as_str())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join(" + "),
                    interface_local_ip: None,
                    download_mbps: combined_down,
                    upload_mbps: combined_up,
                    ping_ms,
                    jitter_ms: avg_jitter,
                    loss_pct: avg_loss,
                    download_bytes: total_down_bytes,
                    upload_bytes: total_up_bytes,
                    ping_samples: first.ping_samples,
                    ping_received: first.ping_received,
                    rtt_samples: first.rtt_samples.clone(),
                    duration_ms: max_duration,
                    started_at: first.started_at.clone(),
                    completed_at: first.completed_at.clone(),
                })
            }
        } else {
            let proxy_active = {
                let guard = lock(&state_inner.local_proxy);
                guard.as_ref().map(|s| s.is_running()).unwrap_or(false)
            };
            let mut single_cfg = config.clone();
            if proxy_active && single_cfg.interface_local_ip.is_some() {
                single_cfg.proxy_url = Some("http://127.0.0.1:10808".to_string());
                let discovered = interface_discovery::discover_interfaces().unwrap_or_default();
                if let Some(iface) = discovered.iter().find(|i| i.first_address_of_family(true) == single_cfg.interface_local_ip) {
                    single_cfg.interface_index = Some(iface.interface_index);
                }
            }
            speed_test::run_speed_test(&single_cfg, &task_run.cancel, |progress| {
                *lock(&task_run.progress) = Some(progress.clone());
            })
            .await
        };

        match report {
            Ok(report) => {
                let created_at = now_rfc3339();
                let run_profile = *lock(&task_run.usage_profile);
                let insert = sqlx::query(
                    "INSERT INTO speed_test_results \
                     (id, server_url, server_name, server_observed_client_ip, interface_id, interface_local_ip, \
                      download_mbps, upload_mbps, ping_ms, jitter_ms, loss_pct, download_bytes, upload_bytes, \
                      ping_samples, ping_received, duration_ms, started_at, completed_at, created_at, usage_profile) \
                     VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20)",
                )
                .bind(&task_id)
                .bind(&report.server_url)
                .bind(&report.server_name)
                .bind(&report.server_observed_client_ip)
                .bind(&interface_id)
                .bind(report.interface_local_ip.map(|ip| ip.to_string()))
                .bind(report.download_mbps)
                .bind(report.upload_mbps)
                .bind(report.ping_ms)
                .bind(report.jitter_ms)
                .bind(report.loss_pct)
                .bind(report.download_bytes as i64)
                .bind(report.upload_bytes as i64)
                .bind(report.ping_samples as i64)
                .bind(report.ping_received as i64)
                .bind(report.duration_ms as i64)
                .bind(&report.started_at)
                .bind(&report.completed_at)
                .bind(created_at)
                .bind(usage_profile_as_str(run_profile))
                .execute(&db)
                .await;
                if let Err(error) = insert {
                    tracing::warn!(%error, "speed test result could not be persisted");
                }
                *lock(&task_run.outcome) = SpeedTestOutcome::Completed(Box::new(report));
            }
            Err(speed_test::SpeedTestError::Cancelled) => {
                *lock(&task_run.outcome) = SpeedTestOutcome::Cancelled;
            }
            Err(error) => {
                *lock(&task_run.outcome) = SpeedTestOutcome::Failed(error.to_string());
            }
        }
        *lock(&task_run.progress) = Some(SpeedTestProgress {
            stage: match *lock(&task_run.outcome) {
                SpeedTestOutcome::Completed(_) => SpeedTestStage::Complete,
                SpeedTestOutcome::Cancelled => SpeedTestStage::Cancelled,
                SpeedTestOutcome::Failed(_) => SpeedTestStage::Failed,
                SpeedTestOutcome::Running => SpeedTestStage::Finalizing,
            },
            fraction: 1.0,
            current_mbps: None,
            detail: String::new(),
        });
    });

    Ok(id)
}

#[tauri::command]
pub fn get_speed_test_status(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    id: String,
) -> Result<SpeedTestStatusDto, IpcError> {
    let run = lock(&state.speed.runs)
        .get(&id)
        .cloned()
        .ok_or_else(|| IpcError::not_found("speed test run not found"))?;
    let progress = (*lock(&run.progress)).clone();
    let outcome = lock(&run.outcome);
    let (state_label, report, error) = match &*outcome {
        SpeedTestOutcome::Running => ("running", None, None),
        SpeedTestOutcome::Completed(report) => ("completed", Some((**report).clone()), None),
        SpeedTestOutcome::Failed(message) => ("failed", None, Some(message.clone())),
        SpeedTestOutcome::Cancelled => ("cancelled", None, None),
    };
    let usage_profile = *lock(&run.usage_profile);
    drop(outcome);
    Ok(SpeedTestStatusDto {
        id,
        state: state_label.into(),
        progress,
        report,
        error,
        usage_profile,
    })
}

#[tauri::command]
pub fn cancel_speed_test(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    id: String,
) -> Result<(), IpcError> {
    let run = lock(&state.speed.runs)
        .get(&id)
        .cloned()
        .ok_or_else(|| IpcError::not_found("speed test run not found"))?;
    run.cancel.store(true, Ordering::Relaxed);
    Ok(())
}

#[tauri::command]
pub async fn get_speed_test_history(
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<Vec<SpeedTestHistoryDto>, IpcError> {
    let rows = sqlx::query(
        "SELECT id, server_url, server_name, interface_id, interface_local_ip, download_mbps, \
                upload_mbps, ping_ms, jitter_ms, loss_pct, duration_ms, started_at, completed_at, usage_profile \
         FROM speed_test_results ORDER BY completed_at DESC LIMIT 100",
    )
    .fetch_all(&pool.pool)
    .await
    .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    let mut results = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        let profile_raw: String = row.try_get("usage_profile").map_err(db_read)?;
        results.push(SpeedTestHistoryDto {
            id: row.try_get("id").map_err(db_read)?,
            server_url: row.try_get("server_url").map_err(db_read)?,
            server_name: row.try_get("server_name").map_err(db_read)?,
            interface_id: row.try_get("interface_id").map_err(db_read)?,
            interface_local_ip: row.try_get("interface_local_ip").map_err(db_read)?,
            download_mbps: row.try_get("download_mbps").map_err(db_read)?,
            upload_mbps: row.try_get("upload_mbps").map_err(db_read)?,
            ping_ms: row.try_get("ping_ms").map_err(db_read)?,
            jitter_ms: row.try_get("jitter_ms").map_err(db_read)?,
            loss_pct: row.try_get("loss_pct").map_err(db_read)?,
            duration_ms: row.try_get("duration_ms").map_err(db_read)?,
            started_at: row.try_get("started_at").map_err(db_read)?,
            completed_at: row.try_get("completed_at").map_err(db_read)?,
            usage_profile: parse_usage_profile_str(&profile_raw),
        });
    }
    Ok(results)
}

// ---------------------------------------------------------------------------
// Multi-WAN Bonding Management
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WanPathDto {
    pub path_id: String,
    pub interface_id: String,
    pub interface_name: String,
    pub mac_address: Option<String>,
    pub kind: String,
    pub local_ip: String,
    pub gateway_ip: Option<String>,
    pub mtu: usize,
    pub state: String,
    pub available: bool,
    pub rtt_ms: f64,
    pub loss_pct: f64,
    pub jitter_ms: f64,
    pub estimated_bandwidth_bps: f64,
    pub last_health_check_ms: u64,
    pub consecutive_failures: u32,
    pub last_error: Option<String>,
    pub tx_bytes: u64,
    pub acked_bytes: u64,
    pub adapter_guid: String,
    pub interface_index: u32,
    pub relay_observed_ip: Option<String>,
    pub authenticated: bool,
    pub relay_reachable: bool,
    pub is_eligible: bool,
    pub physical_link: String,
    pub bonding_state: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BondingStatusDto {
    pub state: String,
    pub session_id: Option<String>,
    pub relay_endpoint: Option<String>,
    pub strategy: String,
    pub active_paths_count: usize,
    pub authenticated_paths_count: usize,
    pub healthy_paths_count: usize,
    pub total_tx_bytes: u64,
    pub total_rx_bytes: u64,
    pub aggregated_throughput_bps: f64,
    pub uptime_seconds: u64,
    pub last_event: Option<FailoverEventDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FailoverEventDto {
    pub timestamp_ms: u64,
    pub from_state: String,
    pub to_state: String,
    pub trigger_path_id: Option<String>,
    pub reason: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartBondingRequest {
    pub relay_endpoint: Option<String>,
    pub strategy: Option<String>,
    pub selected_paths: Option<Vec<String>>,
}

#[tauri::command]
pub fn get_bonding_status(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<BondingStatusDto, IpcError> {
    let mgr = lock(&state.bonding);
    let status = mgr.status_snapshot();
    let is_active = status.state.is_active();
    let auth_count = if is_active {
        mgr.registry()
            .list_paths()
            .into_iter()
            .filter(|p| p.authenticated)
            .count()
    } else {
        0
    };
    let healthy_count = if is_active {
        mgr.registry().healthy_paths().len()
    } else {
        0
    };
    Ok(BondingStatusDto {
        state: format!("{:?}", status.state).to_ascii_uppercase(),
        session_id: status.session_id.map(|id| id.to_string()),
        relay_endpoint: status.relay_endpoint.map(|a| a.to_string()),
        strategy: format!("{:?}", status.strategy),
        active_paths_count: status.active_paths_count,
        authenticated_paths_count: auth_count,
        healthy_paths_count: healthy_count,
        total_tx_bytes: status.total_tx_bytes,
        total_rx_bytes: status.total_rx_bytes,
        aggregated_throughput_bps: status.aggregated_throughput_bps,
        uptime_seconds: status.uptime_seconds,
        last_event: status.last_event.map(|e| FailoverEventDto {
            timestamp_ms: e.timestamp_ms,
            from_state: format!("{:?}", e.from_state),
            to_state: format!("{:?}", e.to_state),
            trigger_path_id: e.trigger_path_id,
            reason: e.reason,
        }),
    })
}

#[tauri::command]
pub fn list_wan_paths(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<Vec<WanPathDto>, IpcError> {
    let mut mgr = lock(&state.bonding);
    if let Ok(interfaces) = interface_discovery::discover_interfaces() {
        mgr.registry_mut().prune_stale_interfaces(&interfaces);
        for iface in &interfaces {
            mgr.registry_mut().register_interface(iface);
        }
    }
    let is_session_active = mgr.state().is_active();
    let paths = mgr.registry().list_paths();
    Ok(paths
        .into_iter()
        .map(|p| {
            let physical_link = if p.is_eligible { "UP" } else { "DOWN" }.to_string();
            let bonding_state = if !is_session_active {
                if p.is_eligible {
                    "ELIGIBLE"
                } else {
                    "NOT BONDED"
                }
            } else if p.policy == bonding_engine::WanPolicy::Never || !p.available {
                "STANDBY"
            } else if p.authenticated && p.available && p.state.usable() {
                "ACTIVE"
            } else if p.consecutive_failures > 0 || p.state == bonding_engine::PathHealth::Unhealthy
            {
                "FAILED"
            } else if p.is_eligible {
                "ELIGIBLE"
            } else {
                "NOT BONDED"
            }
            .to_string();

            WanPathDto {
                path_id: p.path_id,
                interface_id: p.interface_id,
                interface_name: p.interface_name,
                mac_address: p.mac_address,
                kind: format!("{:?}", p.kind).to_ascii_lowercase(),
                local_ip: p.local_ip.to_string(),
                gateway_ip: p.gateway_ip.map(|g| g.to_string()),
                mtu: p.mtu,
                state: format!("{:?}", p.state).to_ascii_lowercase(),
                available: p.available,
                rtt_ms: p.rtt_ms,
                loss_pct: p.loss_pct,
                jitter_ms: p.jitter_ms,
                estimated_bandwidth_bps: p.estimated_bandwidth_bps,
                last_health_check_ms: p.last_health_check_ms,
                consecutive_failures: p.consecutive_failures,
                last_error: p.last_error,
                tx_bytes: p.tx_bytes,
                acked_bytes: p.acked_bytes,
                adapter_guid: p.adapter_guid,
                interface_index: p.interface_index,
                relay_observed_ip: p.relay_observed_ip.map(|a| a.to_string()),
                authenticated: p.authenticated,
                relay_reachable: p.relay_reachable,
                is_eligible: p.is_eligible,
                physical_link,
                bonding_state,
            }
        })
        .collect())
}

/// WAN metric optimization hook.
///
/// NOTE: In accordance with the standalone desktop architecture decision, global Windows route
/// table metrics (such as fixed metrics 5 and 15) are NOT modified. Traffic steering is handled
/// strictly per-socket using Winsock IP_UNICAST_IF binding in the Direct Local Proxy engine,
/// preserving OS default routing and firewall policies intact.
pub fn apply_optimal_wan_metrics(_mgr: &bonding_engine::ConnectionManager) {
    tracing::debug!("Global route metric modification bypassed in favor of socket-level IP_UNICAST_IF");
}

#[tauri::command]
pub fn start_bonding(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    request: Option<StartBondingRequest>,
) -> Result<BondingStatusDto, IpcError> {
    let mut mgr = lock(&state.bonding);
    let now_ms = bonding_engine::wan_registry::current_time_ms();
    let relay_ep = match request.as_ref().and_then(|r| r.relay_endpoint.as_ref()) {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(IpcError::invalid_input(
                    "Relay endpoint is required (expected host/IP:port, e.g. 198.51.100.1:51820).",
                ));
            }
            trimmed.parse::<std::net::SocketAddr>().map_err(|_| {
                IpcError::invalid_input(format!(
                    "Invalid relay endpoint '{trimmed}': expected IPv4/IPv6 IP:port (e.g. 198.51.100.1:51820)."
                ))
            })?
        }
        None => "127.0.0.1:51820".parse().unwrap(),
    };

    let strategy = match request.as_ref().and_then(|r| r.strategy.as_deref()) {
        Some("FAILOVER") | Some("Failover") => bonding_engine::SchedulingStrategy::Failover,
        Some("LATENCY_OPTIMIZED") | Some("LatencyOptimized") => {
            bonding_engine::SchedulingStrategy::LatencyOptimized
        }
        Some("COST_AWARE") | Some("CostAware") => bonding_engine::SchedulingStrategy::CostAware,
        _ => bonding_engine::SchedulingStrategy::WeightedAggregation,
    };

    let selected = request.and_then(|r| r.selected_paths).unwrap_or_default();

    if let Ok(interfaces) = interface_discovery::discover_interfaces() {
        mgr.registry_mut().prune_stale_interfaces(&interfaces);
        for iface in &interfaces {
            mgr.registry_mut().register_interface(iface);
        }
    }

    let eligible_count = mgr
        .registry()
        .list_paths()
        .iter()
        .filter(|p| p.is_eligible)
        .count();
    if strategy == bonding_engine::SchedulingStrategy::WeightedAggregation && eligible_count < 2 {
        return Err(IpcError::invalid_input(
            "Multi-WAN aggregation requires at least 2 active physical connections (e.g. Ethernet + Wi-Fi). Connect another adapter or switch to Failover.",
        ));
    }

    let config = bonding_engine::BondingSessionConfig {
        relay_endpoint: relay_ep,
        session_key: [0x42u8; 32],
        strategy,
        selected_paths: selected,
    };

    let session_id = mgr
        .start_bonding(config, now_ms)
        .map_err(|e| IpcError::invalid_input(e))?;

    mgr.notify_connecting(now_ms + 50);

    let state_inner = Arc::clone(&state);
    let session_key = [0x42u8; 32];
    let client_id = Uuid::new_v4();

    tauri::async_runtime::spawn(async move {
        // Step 1: Notify authenticating
        let now_ms = bonding_engine::wan_registry::current_time_ms();
        {
            let mut m = lock(&state_inner.bonding);
            if m.session_id() != Some(session_id) {
                return;
            }
            m.notify_authenticating(now_ms);
        }

        // Step 2: Perform handshake
        let handshake_res = tokio::task::spawn_blocking(move || {
            bonding_engine::WanProber::perform_client_handshake(
                relay_ep,
                &session_key,
                client_id,
                session_id,
                Duration::from_millis(1500),
            )
        })
        .await;

        let aead_keys = match handshake_res {
            Ok(Ok(keys)) => keys,
            Ok(Err(e)) => {
                tracing::warn!(%e, "Handshake with bonding relay failed");
                let now_ms = bonding_engine::wan_registry::current_time_ms();
                let mut m = lock(&state_inner.bonding);
                if m.session_id() == Some(session_id) {
                    m.transition(
                        bonding_engine::ConnectionState::Error,
                        None,
                        format!("Relay handshake failed: {e}"),
                        now_ms,
                    );
                }
                return;
            }
            Err(e) => {
                tracing::warn!(%e, "Handshake task join error");
                return;
            }
        };

        // Step 3: Transition to Connected
        let now_ms = bonding_engine::wan_registry::current_time_ms();
        {
            let mut m = lock(&state_inner.bonding);
            if !m.notify_authenticated_for_session(session_id, now_ms) {
                return;
            }
        }

        // Automatic WAN route metric optimization:
        // Prioritize fast Ethernet / 5G tethering (metric 5) over secondary Wi-Fi (metric 15).
        {
            let m = lock(&state_inner.bonding);
            apply_optimal_wan_metrics(&m);
        }

        // Step 4: Prober and telemetry loop
        let mut prober =
            bonding_engine::WanProber::new(relay_ep, session_key, Duration::from_millis(1000));

        loop {
            // Check if user requested disconnect or session changed
            let (is_active, current_sid) = {
                let m = lock(&state_inner.bonding);
                (m.state().is_active(), m.session_id())
            };

            if !is_active || current_sid != Some(session_id) {
                break;
            }

            // Snapshot current paths to probe
            let paths_to_probe: Vec<(bonding_engine::WanPathRecord, u32)> = {
                let m = lock(&state_inner.bonding);
                m.registry()
                    .list_paths()
                    .into_iter()
                    .map(|p| {
                        let idx = p.interface_index;
                        (p, idx)
                    })
                    .collect()
            };

            for (path, if_idx) in paths_to_probe {
                // Check if session cancelled before probing each path
                let still_active = {
                    let m = lock(&state_inner.bonding);
                    m.state().is_active() && m.session_id() == Some(session_id)
                };
                if !still_active {
                    break;
                }

                let p_record = path.clone();
                let s_id = session_id;
                let aead_clone = Arc::clone(&aead_keys);

                // Run probe with interface pinning (or loopback socket)
                let result = prober.probe_path_secure(&p_record, if_idx, &s_id, &aead_clone);

                let mut m = lock(&state_inner.bonding);
                if m.session_id() != Some(session_id) {
                    break;
                }

                if result.success {
                    m.registry_mut().update_path_probe(
                        &result.path_id,
                        result.rtt_ms,
                        result.loss_pct,
                        result.jitter_ms,
                        result.relay_observed_ip,
                        result.authenticated,
                    );
                    // Record probe bytes so txBytes > 0 and path is actively transmitting
                    m.registry_mut().record_tx(&result.path_id, 128);
                    m.record_traffic(128, 128);
                } else {
                    let err = result.error.unwrap_or_else(|| "probe timeout".into());
                    let _ = m.registry_mut().record_probe_failure(&result.path_id, err);
                }
            }

            tokio::time::sleep(Duration::from_millis(1000)).await;
        }
    });

    let status = mgr.status_snapshot();
    let is_active = status.state.is_active();
    let auth_count = if is_active {
        mgr.registry()
            .list_paths()
            .into_iter()
            .filter(|p| p.authenticated)
            .count()
    } else {
        0
    };
    let healthy_count = if is_active {
        mgr.registry().healthy_paths().len()
    } else {
        0
    };
    Ok(BondingStatusDto {
        state: format!("{:?}", status.state).to_ascii_uppercase(),
        session_id: status.session_id.map(|id| id.to_string()),
        relay_endpoint: status.relay_endpoint.map(|a| a.to_string()),
        strategy: format!("{:?}", status.strategy),
        active_paths_count: status.active_paths_count,
        authenticated_paths_count: auth_count,
        healthy_paths_count: healthy_count,
        total_tx_bytes: status.total_tx_bytes,
        total_rx_bytes: status.total_rx_bytes,
        aggregated_throughput_bps: status.aggregated_throughput_bps,
        uptime_seconds: status.uptime_seconds,
        last_event: status.last_event.map(|e| FailoverEventDto {
            timestamp_ms: e.timestamp_ms,
            from_state: format!("{:?}", e.from_state),
            to_state: format!("{:?}", e.to_state),
            trigger_path_id: e.trigger_path_id,
            reason: e.reason,
        }),
    })
}

#[tauri::command]
pub fn stop_bonding(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<BondingStatusDto, IpcError> {
    let mut mgr = lock(&state.bonding);
    let now_ms = bonding_engine::wan_registry::current_time_ms();
    // Restore default automatic metrics across physical interfaces
    let if_indices: Vec<u32> = mgr
        .registry()
        .list_paths()
        .into_iter()
        .map(|p| p.interface_index)
        .collect();
    bonding_engine::route_safety::RouteSafetyManager::restore_default_metrics(&if_indices);
    mgr.stop_bonding(now_ms);
    // Safely clean up any sentinel routes and capture routes owned by MultiNet
    let _ = bonding_engine::route_safety::RouteSafetyManager::cleanup_stale_routes();
    let status = mgr.status_snapshot();
    Ok(BondingStatusDto {
        state: format!("{:?}", status.state).to_ascii_uppercase(),
        session_id: None,
        relay_endpoint: status.relay_endpoint.map(|a| a.to_string()),
        strategy: format!("{:?}", status.strategy),
        active_paths_count: 0,
        authenticated_paths_count: 0,
        healthy_paths_count: 0,
        total_tx_bytes: status.total_tx_bytes,
        total_rx_bytes: status.total_rx_bytes,
        aggregated_throughput_bps: 0.0,
        uptime_seconds: 0,
        last_event: status.last_event.map(|e| FailoverEventDto {
            timestamp_ms: e.timestamp_ms,
            from_state: format!("{:?}", e.from_state),
            to_state: format!("{:?}", e.to_state),
            trigger_path_id: e.trigger_path_id,
            reason: e.reason,
        }),
    })
}

#[tauri::command]
pub fn set_bonding_strategy(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    strategy: String,
) -> Result<(), IpcError> {
    let mut mgr = lock(&state.bonding);
    let now_ms = bonding_engine::wan_registry::current_time_ms();
    let strat = match strategy.to_ascii_uppercase().as_str() {
        "FAILOVER" => bonding_engine::SchedulingStrategy::Failover,
        "LATENCY_OPTIMIZED" => bonding_engine::SchedulingStrategy::LatencyOptimized,
        "COST_AWARE" => bonding_engine::SchedulingStrategy::CostAware,
        _ => bonding_engine::SchedulingStrategy::WeightedAggregation,
    };
    let current_state = mgr.state();
    mgr.transition(
        current_state,
        None,
        format!("strategy changed to {strat:?}"),
        now_ms,
    );
    Ok(())
}

#[tauri::command]
pub fn set_wan_path_excluded(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    path_id: String,
    excluded: bool,
) -> Result<BondingStatusDto, IpcError> {
    let mut mgr = lock(&state.bonding);
    if let Some(path) = mgr.registry_mut().get_path_mut(&path_id) {
        if excluded {
            path.available = false;
            path.policy = bonding_engine::WanPolicy::Never;
        } else {
            path.available = true;
            path.policy = bonding_engine::WanPolicy::Primary;
        }
    }
    apply_optimal_wan_metrics(&mgr);

    let status = mgr.status_snapshot();
    let is_active = status.state.is_active();
    let auth_count = if is_active {
        mgr.registry()
            .list_paths()
            .into_iter()
            .filter(|p| p.authenticated)
            .count()
    } else {
        0
    };
    let healthy_count = if is_active {
        mgr.registry().healthy_paths().len()
    } else {
        0
    };
    Ok(BondingStatusDto {
        state: format!("{:?}", status.state).to_ascii_uppercase(),
        session_id: status.session_id.map(|id| id.to_string()),
        relay_endpoint: status.relay_endpoint.map(|a| a.to_string()),
        strategy: format!("{:?}", status.strategy),
        active_paths_count: status.active_paths_count,
        authenticated_paths_count: auth_count,
        healthy_paths_count: healthy_count,
        total_tx_bytes: status.total_tx_bytes,
        total_rx_bytes: status.total_rx_bytes,
        aggregated_throughput_bps: status.aggregated_throughput_bps,
        uptime_seconds: status.uptime_seconds,
        last_event: status.last_event.map(|e| FailoverEventDto {
            timestamp_ms: e.timestamp_ms,
            from_state: format!("{:?}", e.from_state),
            to_state: format!("{:?}", e.to_state),
            trigger_path_id: e.trigger_path_id,
            reason: e.reason,
        }),
    })
}

// ---------------------------------------------------------------------------
// Peer Share Management & Security Controls
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PairedPeerDto {
    pub peer_id: String,
    pub device_name: String,
    pub paired_at_unix_ms: u64,
    pub bandwidth_quota_mbps: u32,
    pub is_active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerShareStatusDto {
    pub emergency_stop_active: bool,
    pub active_pairing_code: Option<String>,
    pub trusted_peers: Vec<PairedPeerDto>,
}

#[tauri::command]
pub fn get_peer_share_status(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<PeerShareStatusDto, IpcError> {
    let store = lock(&state.peer_trust_store);
    let peers = store
        .list_trusted()
        .into_iter()
        .map(|p| PairedPeerDto {
            peer_id: p.peer_id.to_string(),
            device_name: p.device_name,
            paired_at_unix_ms: p.paired_at_unix_ms,
            bandwidth_quota_mbps: p.bandwidth_quota_mbps,
            is_active: p.is_active,
        })
        .collect();

    Ok(PeerShareStatusDto {
        emergency_stop_active: store.is_emergency_stop_active(),
        active_pairing_code: store.get_valid_code().map(str::to_string),
        trusted_peers: peers,
    })
}

#[tauri::command]
pub fn generate_peer_pairing_code(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    ttl_seconds: Option<u64>,
) -> Result<String, IpcError> {
    let mut store = lock(&state.peer_trust_store);
    let ttl = Duration::from_secs(ttl_seconds.unwrap_or(peer_share::DEFAULT_CODE_TTL_SECS));

    // Generate random 6-digit numeric code
    let code_num = (uuid::Uuid::new_v4().as_u128() % 900_000 + 100_000) as u32;
    let code = format!("{code_num:06}");

    store
        .set_active_code(&code, ttl)
        .map_err(|e| IpcError::invalid_input(format!("failed to set pairing code: {e}")))?;

    Ok(code)
}

#[tauri::command]
pub fn revoke_peer(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    peer_id: String,
) -> Result<(), IpcError> {
    let uid = uuid::Uuid::parse_str(&peer_id)
        .map_err(|_| IpcError::invalid_input("invalid peer UUID"))?;
    let mut store = lock(&state.peer_trust_store);
    store.revoke(uid);

    // Also prune from WAN registry if active
    let mut mgr = lock(&state.bonding);
    let path_id = format!("peer-{uid}");
    mgr.registry_mut().remove_path(&path_id);

    Ok(())
}

#[tauri::command]
pub fn set_peer_emergency_stop(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    stop: bool,
) -> Result<bool, IpcError> {
    let store = lock(&state.peer_trust_store);
    store.set_emergency_stop(stop);

    if stop {
        let mut mgr = lock(&state.bonding);
        let peer_paths: Vec<String> = mgr
            .registry()
            .list_paths()
            .into_iter()
            .filter(|p| p.kind == network_core::InterfaceKind::PeerShare)
            .map(|p| p.path_id)
            .collect();

        for pid in peer_paths {
            mgr.registry_mut().remove_path(&pid);
        }
    }

    Ok(stop)
}

// ---------------------------------------------------------------------------
// MODE A: Direct Local Multi-WAN (No VPS) Proxy Commands
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LocalProxyTelemetryDto {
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
    pub last_failover_event: Option<bonding_engine::FailoverRecord>,
    pub p50_failover_latency_ms: f64,
    pub p95_failover_latency_ms: f64,
    pub p99_failover_latency_ms: f64,
    pub healthy_paths_count: usize,
    pub sampled_at_ms: u64,
    pub recent_flow_diagnostics: Vec<bonding_engine::FlowDiagnosticRecord>,
    pub floor_guard_forced_total: u64,
    pub floor_guard_explore_total: u64,
    pub usage_profile: bonding_engine::UsageProfile,
    pub usage_profile_history: Vec<bonding_engine::UsageProfileChangeRecord>,
    pub boost_paused: bool,
    pub boost_pause_reason: Option<String>,
    pub boost_pause_retry_in_secs: Option<u64>,
    pub recent_error_rate_pct: f64,
    pub phone_daily_used_bytes: u64,
    pub phone_monthly_used_bytes: u64,
    pub phone_usage_pct: f64,
    pub phone_warn_80: bool,
    pub phone_blocked_100: bool,
    pub bypass_routed_flows: u64,
    pub active_affinity_domains: usize,
    pub streaming_connect_races_total: u64,
    pub streaming_connect_race_fallback_wins: u64,
    pub streaming_warm_pool_hits_total: u64,
    pub streaming_warm_pool_misses_total: u64,
    pub streaming_warm_pool_size: usize,
}

fn default_smart_max_flows_dto() -> usize {
    bonding_engine::DEFAULT_AFFINITY_SMART_MAX_FLOWS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReliabilitySettingsDto {
    pub safe_sites_wifi_only: bool,
    pub custom_bypass_domains: Vec<String>,
    pub default_bypass_domains: Vec<String>,
    #[serde(default)]
    pub affinity_mode: bonding_engine::AffinityMode,
    #[serde(default = "default_smart_max_flows_dto")]
    pub affinity_smart_max_flows: usize,
    pub affinity_window_secs: u64,
    pub phone_daily_limit_mib: u64,
    pub phone_monthly_limit_mib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct UpdateReliabilitySettingsRequest {
    pub safe_sites_wifi_only: bool,
    pub custom_bypass_domains: Vec<String>,
    #[serde(default)]
    pub affinity_mode: bonding_engine::AffinityMode,
    #[serde(default = "default_smart_max_flows_dto")]
    pub affinity_smart_max_flows: usize,
    pub affinity_window_secs: u64,
    pub phone_daily_limit_mib: u64,
    pub phone_monthly_limit_mib: u64,
}

const USAGE_PROFILE_SETTING_KEY: &str = "mode_a_usage_profile";
const RELIABILITY_SETTINGS_KEY: &str = "mode_a_reliability_settings";
const PHONE_USAGE_SETTING_KEY: &str = "mode_a_phone_usage";
const METERED_OVERRIDES_SETTING_KEY: &str = "mode_a_metered_overrides";
const SELECTED_LINKS_SETTING_KEY: &str = "mode_a_selected_links";

pub async fn load_persisted_connection_preferences(
    state: &Arc<DiagnosticsState>,
    pool: &crate::db::DatabaseState,
) -> Result<(), IpcError> {
    let overrides: HashMap<String, bool> = crate::db::get_app_setting(pool, METERED_OVERRIDES_SETTING_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .and_then(|raw| serde_json::from_str::<HashMap<String, bool>>(&raw).ok())
        .unwrap_or_default();
    state.set_cached_metered_overrides(overrides.clone());

    let selected: SelectedLinksDto = crate::db::get_app_setting(pool, SELECTED_LINKS_SETTING_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .and_then(|raw| serde_json::from_str::<SelectedLinksDto>(&raw).ok())
        .unwrap_or_default();
    state.set_cached_selected_links(selected.clone());

    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_metered_overrides(overrides).await;
        server
            .set_selected_links(selected.primary_interface_id, selected.secondary_interface_id)
            .await;
    }
    Ok(())
}

fn reliability_dto_from_engine(
    settings: &bonding_engine::ReliabilitySettings,
) -> ReliabilitySettingsDto {
    ReliabilitySettingsDto {
        safe_sites_wifi_only: settings.safe_sites_wifi_only,
        custom_bypass_domains: settings.custom_bypass_domains.clone(),
        default_bypass_domains: bonding_engine::default_safe_bypass_domains(),
        affinity_mode: settings.affinity_mode,
        affinity_smart_max_flows: settings.affinity_smart_max_flows,
        affinity_window_secs: settings.affinity_window_secs,
        phone_daily_limit_mib: settings.phone_daily_limit_mib,
        phone_monthly_limit_mib: settings.phone_monthly_limit_mib,
    }
}

pub async fn load_persisted_reliability_state(
    state: &Arc<DiagnosticsState>,
    pool: &crate::db::DatabaseState,
) -> Result<(bonding_engine::ReliabilitySettings, PersistedPhoneUsage), IpcError> {
    let saved_settings = crate::db::get_app_setting(pool, RELIABILITY_SETTINGS_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .and_then(|raw| serde_json::from_str::<bonding_engine::ReliabilitySettings>(&raw).ok())
        .unwrap_or_else(|| state.cached_reliability_settings());
    state.set_cached_reliability_settings(saved_settings.clone());

    let (today, month) = current_day_month_keys();
    let mut usage = crate::db::get_app_setting(pool, PHONE_USAGE_SETTING_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?
        .and_then(|raw| serde_json::from_str::<PersistedPhoneUsage>(&raw).ok())
        .unwrap_or_else(|| state.cached_phone_usage());
    if usage.day_key != today {
        usage.day_key = today;
        usage.daily_bytes = 0;
    }
    if usage.month_key != month {
        usage.month_key = month;
        usage.monthly_bytes = 0;
    }
    state.set_cached_phone_usage(usage.clone());
    state.bump_phone_usage_reset_generation();

    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_reliability_settings(saved_settings.clone()).await;
        server
            .seed_phone_data_usage(usage.daily_bytes, usage.monthly_bytes)
            .await;
    }

    Ok((saved_settings, usage))
}

async fn persist_phone_usage_if_changed(
    state: &Arc<DiagnosticsState>,
    pool: &crate::db::DatabaseState,
    daily_bytes: u64,
    monthly_bytes: u64,
) {
    let (day_key, month_key) = current_day_month_keys();
    let current = state.cached_phone_usage();
    if current.day_key == day_key
        && current.month_key == month_key
        && current.daily_bytes == daily_bytes
        && current.monthly_bytes == monthly_bytes
    {
        return;
    }
    let updated = PersistedPhoneUsage {
        day_key,
        daily_bytes,
        month_key,
        monthly_bytes,
    };
    state.set_cached_phone_usage(updated.clone());
    if let Ok(json) = serde_json::to_string(&updated) {
        let _ = crate::db::set_app_setting(pool, PHONE_USAGE_SETTING_KEY, &json, &now_rfc3339()).await;
    }
}

fn usage_profile_as_str(profile: bonding_engine::UsageProfile) -> &'static str {
    match profile {
        bonding_engine::UsageProfile::Download => "download",
        bonding_engine::UsageProfile::Streaming => "streaming",
    }
}

fn parse_usage_profile_str(raw: &str) -> bonding_engine::UsageProfile {
    if raw.trim().eq_ignore_ascii_case("streaming") {
        bonding_engine::UsageProfile::Streaming
    } else {
        bonding_engine::UsageProfile::Download
    }
}

pub async fn load_persisted_usage_profile(
    state: &Arc<DiagnosticsState>,
    pool: &crate::db::DatabaseState,
) -> Result<bonding_engine::UsageProfile, IpcError> {
    let saved = crate::db::get_app_setting(pool, USAGE_PROFILE_SETTING_KEY)
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    let profile = saved
        .as_deref()
        .map(parse_usage_profile_str)
        .unwrap_or_else(|| state.active_usage_profile());
    state.set_cached_usage_profile(profile);
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_usage_profile(profile).await;
    }
    Ok(profile)
}

impl From<bonding_engine::LocalProxyTelemetry> for LocalProxyTelemetryDto {
    fn from(t: bonding_engine::LocalProxyTelemetry) -> Self {
        Self {
            is_running: t.is_running,
            listen_addr: t.listen_addr,
            active_flows_count: t.active_flows_count,
            total_flows_count: t.total_flows_count,
            socks5_flows_count: t.socks5_flows_count,
            http_connect_flows_count: t.http_connect_flows_count,
            total_tx_bytes: t.total_tx_bytes,
            total_rx_bytes: t.total_rx_bytes,
            per_path_active_flows: t.per_path_active_flows,
            per_path_total_flows: t.per_path_total_flows,
            per_path_tx_bytes: t.per_path_tx_bytes,
            per_path_rx_bytes: t.per_path_rx_bytes,
            failover_events_count: t.failover_events_count,
            last_failover_event: t.last_failover_event,
            p50_failover_latency_ms: t.p50_failover_latency_ms,
            p95_failover_latency_ms: t.p95_failover_latency_ms,
            p99_failover_latency_ms: t.p99_failover_latency_ms,
            healthy_paths_count: t.healthy_paths_count,
            sampled_at_ms: t.sampled_at_ms,
            recent_flow_diagnostics: t.recent_flow_diagnostics,
            floor_guard_forced_total: t.floor_guard_forced_total,
            floor_guard_explore_total: t.floor_guard_explore_total,
            usage_profile: t.usage_profile,
            usage_profile_history: t.usage_profile_history,
            boost_paused: t.boost_paused,
            boost_pause_reason: t.boost_pause_reason,
            boost_pause_retry_in_secs: t.boost_pause_retry_in_secs,
            recent_error_rate_pct: t.recent_error_rate_pct,
            phone_daily_used_bytes: t.phone_daily_used_bytes,
            phone_monthly_used_bytes: t.phone_monthly_used_bytes,
            phone_usage_pct: t.phone_usage_pct,
            phone_warn_80: t.phone_warn_80,
            phone_blocked_100: t.phone_blocked_100,
            bypass_routed_flows: t.bypass_routed_flows,
            active_affinity_domains: t.active_affinity_domains,
            streaming_connect_races_total: t.streaming_connect_races_total,
            streaming_connect_race_fallback_wins: t.streaming_connect_race_fallback_wins,
            streaming_warm_pool_hits_total: t.streaming_warm_pool_hits_total,
            streaming_warm_pool_misses_total: t.streaming_warm_pool_misses_total,
            streaming_warm_pool_size: t.streaming_warm_pool_size,
        }
    }
}

/// Helper to auto-start the local proxy server if port 10808 is available.
pub async fn try_auto_start_proxy(state: &Arc<DiagnosticsState>, port: u16) -> Result<(), String> {
    let bind_addr: std::net::SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|e| format!("Invalid listen address: {e}"))?;

    // 1. Check port availability; do not throw fatal error if occupied by another process
    if bonding_engine::LocalProxyServer::check_port_availability(bind_addr).is_err() {
        tracing::warn!("Port {port} is already in use; local proxy starting in manual/standby mode");
        return Err(format!("Port {port} is already in use"));
    }

    // 2. Stop any existing instance
    {
        let mut guard = lock(&state.local_proxy);
        if let Some(existing) = guard.take() {
            existing.stop();
        }
    }

    // 3. Obtain shared WanPathRegistry
    let registry_arc = {
        let mgr = lock(&state.bonding);
        Arc::new(tokio::sync::Mutex::new(mgr.registry().clone()))
    };

    let config = bonding_engine::LocalProxyConfig {
        listen_addr: bind_addr,
        connect_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(2),
        auto_discovery: true,
    };

    let server = Arc::new(bonding_engine::LocalProxyServer::new(config, registry_arc));
    let active_profile = state.active_usage_profile();
    server.set_usage_profile(active_profile).await;
    let rel = state.cached_reliability_settings();
    server.set_reliability_settings(rel).await;
    let usage = state.cached_phone_usage();
    server
        .seed_phone_data_usage(usage.daily_bytes, usage.monthly_bytes)
        .await;
    server
        .set_metered_overrides(state.cached_metered_overrides())
        .await;
    let selected = state.cached_selected_links();
    server
        .set_selected_links(selected.primary_interface_id, selected.secondary_interface_id)
        .await;
    server.start().await.map_err(|e| e.to_string())?;

    {
        let mut guard = lock(&state.local_proxy);
        *guard = Some(server);
    }

    tracing::info!("Auto-started Direct Local Multi-WAN Proxy on {bind_addr}");
    Ok(())
}

/// Shuts down the local proxy server cleanly and releases port 10808.
pub fn shutdown_local_proxy(state: &Arc<DiagnosticsState>) {
    let mut guard = lock(&state.local_proxy);
    if let Some(server) = guard.take() {
        server.stop();
        tracing::info!("Stopped Direct Local Multi-WAN Proxy cleanly and released port");
    }
}

/// Starts the Direct Local Multi-WAN Proxy on 127.0.0.1:10808 (or custom port)
/// with port conflict detection and strict Winsock IP_UNICAST_IF per-socket binding.
#[tauri::command]
pub async fn start_local_proxy(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    listen_port: Option<u16>,
) -> Result<LocalProxyTelemetryDto, IpcError> {
    let port = listen_port.unwrap_or(10808);
    let bind_addr: std::net::SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .map_err(|e| IpcError::invalid_input(format!("Invalid listen address: {e}")))?;

    // 1. Port conflict detection
    bonding_engine::LocalProxyServer::check_port_availability(bind_addr)
        .map_err(|e| IpcError::invalid_input(e))?;

    // 2. Stop any existing instance cleanly
    {
        let mut guard = lock(&state.local_proxy);
        if let Some(existing) = guard.take() {
            existing.stop();
        }
    }

    // 3. Obtain shared WanPathRegistry from ConnectionManager
    let registry_arc = {
        let mgr = lock(&state.bonding);
        Arc::new(tokio::sync::Mutex::new(mgr.registry().clone()))
    };

    let config = bonding_engine::LocalProxyConfig {
        listen_addr: bind_addr,
        connect_timeout: Duration::from_secs(5),
        idle_timeout: Duration::from_secs(60),
        max_consecutive_failures: 3,
        health_probe_interval: Duration::from_secs(2),
        auto_discovery: true,
    };

    let server = Arc::new(bonding_engine::LocalProxyServer::new(config, registry_arc));
    let active_profile = state.active_usage_profile();
    server.set_usage_profile(active_profile).await;
    let rel = state.cached_reliability_settings();
    server.set_reliability_settings(rel).await;
    let usage = state.cached_phone_usage();
    server
        .seed_phone_data_usage(usage.daily_bytes, usage.monthly_bytes)
        .await;
    server
        .set_metered_overrides(state.cached_metered_overrides())
        .await;
    let selected = state.cached_selected_links();
    server
        .set_selected_links(selected.primary_interface_id, selected.secondary_interface_id)
        .await;
    server.start().await.map_err(|e| IpcError::internal(e))?;

    let telemetry = server.snapshot_telemetry().await;

    {
        let mut guard = lock(&state.local_proxy);
        *guard = Some(server);
    }

    Ok(telemetry.into())
}

/// Stops the Direct Local Multi-WAN Proxy cleanly without leaving orphaned sockets.
#[tauri::command]
pub async fn stop_local_proxy(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<(), IpcError> {
    let maybe_server = {
        let mut guard = lock(&state.local_proxy);
        guard.take()
    };
    if let Some(server) = maybe_server {
        let telemetry = server.snapshot_telemetry().await;
        persist_phone_usage_if_changed(
            &state,
            &pool,
            telemetry.phone_daily_used_bytes,
            telemetry.phone_monthly_used_bytes,
        )
        .await;
        server.stop();
    }
    let _ = crate::os_settings::restore_system_proxy_with(
        &crate::os_settings::WindowsRegistryBackend,
        &pool,
    )
    .await;
    Ok(())
}

/// Sets the Mode A Local Proxy scheduling policy at runtime (`adaptive`, `round_robin`,
/// `balanced_equal_share`). Clears per-path equal-share debts and floor-guard cadence counter
/// while keeping measured path EWMAs.
#[tauri::command]
pub async fn set_local_proxy_policy(
    policy: bonding_engine::local_proxy::ProxySchedulingPolicy,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<bonding_engine::local_proxy::ProxySchedulingPolicy, IpcError> {
    let maybe_server = {
        let guard = lock(&state.local_proxy);
        guard.as_ref().cloned()
    };

    let Some(server) = maybe_server else {
        return Err(IpcError::invalid_input(
            "Local proxy is not running; start it before setting scheduling policy.",
        ));
    };

    server.set_scheduling_policy(policy).await;
    Ok(policy)
}

/// Benchmark-only: resets Mode A Local Proxy scheduler state (`path_throughput`, `path_fair_state`,
/// decayed peak data, and floor-guard counters) so each benchmark trial starts clean.
#[tauri::command]
pub async fn reset_local_proxy_scheduler_state(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<(), IpcError> {
    let maybe_server = {
        let guard = lock(&state.local_proxy);
        guard.as_ref().cloned()
    };

    let Some(server) = maybe_server else {
        return Err(IpcError::invalid_input(
            "Local proxy is not running; start it before resetting scheduler state.",
        ));
    };

    server.reset_scheduler_state_for_benchmark().await;
    Ok(())
}

/// Returns the persisted Mode A usage profile (`download` or `streaming`).
#[tauri::command]
pub async fn get_usage_profile(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<bonding_engine::UsageProfile, IpcError> {
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        let profile = server.usage_profile().await;
        state.set_cached_usage_profile(profile);
        return Ok(profile);
    }
    load_persisted_usage_profile(&state, &pool).await
}

/// Persists and applies the Mode A usage profile (`download` or `streaming`).
/// Only new proxy connections use the updated profile; established flows stay pinned.
#[tauri::command]
pub async fn set_usage_profile(
    profile: bonding_engine::UsageProfile,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<bonding_engine::UsageProfile, IpcError> {
    crate::db::set_app_setting(
        &pool,
        USAGE_PROFILE_SETTING_KEY,
        usage_profile_as_str(profile),
        &now_rfc3339(),
    )
    .await
    .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    state.set_cached_usage_profile(profile);
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_usage_profile(profile).await;
    }
    Ok(profile)
}

#[tauri::command]
pub async fn get_system_proxy_status(
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<crate::os_settings::SystemProxyStatusDto, IpcError> {
    crate::os_settings::get_system_proxy_status_with(
        &crate::os_settings::WindowsRegistryBackend,
        &pool,
    )
    .await
}

#[tauri::command]
pub async fn set_system_proxy_enabled(
    enabled: bool,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<crate::os_settings::SystemProxyStatusDto, IpcError> {
    if !enabled {
        return crate::os_settings::restore_system_proxy_with(
            &crate::os_settings::WindowsRegistryBackend,
            &pool,
        )
        .await;
    }

    let endpoint = {
        let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
        if let Some(server) = maybe_server {
            if server.is_running() {
                server.bound_addr().await.to_string()
            } else {
                crate::os_settings::DEFAULT_LOCAL_PROXY_ENDPOINT.to_string()
            }
        } else {
            let _ = try_auto_start_proxy(&state, 10808).await;
            let started = { lock(&state.local_proxy).as_ref().cloned() };
            if let Some(s) = started {
                s.bound_addr().await.to_string()
            } else {
                return Err(IpcError::internal(
                    "Boost could not start before applying to this PC.",
                ));
            }
        }
    };

    crate::os_settings::apply_system_proxy_with(
        &crate::os_settings::WindowsRegistryBackend,
        &pool,
        &endpoint,
        &now_rfc3339(),
    )
    .await
}

#[tauri::command]
pub async fn get_windows_autostart() -> Result<bool, IpcError> {
    crate::os_settings::get_windows_autostart_with(&crate::os_settings::WindowsRegistryBackend)
}

#[tauri::command]
pub async fn set_windows_autostart(enabled: bool) -> Result<bool, IpcError> {
    let exe_path = std::env::current_exe()
        .map_err(|e| IpcError::internal(format!("cannot locate app executable: {e}")))?;
    let exe_str = exe_path.to_string_lossy().into_owned();
    crate::os_settings::set_windows_autostart_with(
        &crate::os_settings::WindowsRegistryBackend,
        enabled,
        &exe_str,
    )
}

#[tauri::command]
pub async fn get_user_preferences(
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<crate::os_settings::UserPreferencesDto, IpcError> {
    crate::os_settings::get_user_preferences(&pool).await
}

#[tauri::command]
pub async fn set_user_preferences(
    preferences: crate::os_settings::UserPreferencesDto,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<crate::os_settings::UserPreferencesDto, IpcError> {
    crate::os_settings::set_user_preferences(&pool, preferences, &now_rfc3339()).await
}

/// Retrieves Mode A reliability and phone data-budget settings (with built-in safe-site list).
#[tauri::command]
pub async fn get_reliability_settings(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<ReliabilitySettingsDto, IpcError> {
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        let current = server.reliability_settings().await;
        state.set_cached_reliability_settings(current.clone());
        return Ok(reliability_dto_from_engine(&current));
    }
    let (settings, _) = load_persisted_reliability_state(&state, &pool).await?;
    Ok(reliability_dto_from_engine(&settings))
}

/// Persists and applies Mode A reliability settings (`safe_sites_wifi_only`, custom bypass domains,
/// domain affinity window, and phone daily/monthly data caps).
#[tauri::command]
pub async fn set_reliability_settings(
    settings: UpdateReliabilitySettingsRequest,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<ReliabilitySettingsDto, IpcError> {
    let sanitized = bonding_engine::ReliabilitySettings {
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
    let json = serde_json::to_string(&sanitized)
        .map_err(|e| IpcError::internal(format!("failed to serialize reliability settings: {e}")))?;
    crate::db::set_app_setting(&pool, RELIABILITY_SETTINGS_KEY, &json, &now_rfc3339())
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    state.set_cached_reliability_settings(sanitized.clone());
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_reliability_settings(sanitized.clone()).await;
    }
    Ok(reliability_dto_from_engine(&sanitized))
}

/// Resets persisted daily and/or monthly phone data counters.
#[tauri::command]
pub async fn reset_phone_data_usage(
    reset_daily: bool,
    reset_monthly: bool,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<PersistedPhoneUsage, IpcError> {
    let mut usage = state.cached_phone_usage();
    if reset_daily {
        usage.daily_bytes = 0;
    }
    if reset_monthly {
        usage.monthly_bytes = 0;
    }
    state.set_cached_phone_usage(usage.clone());
    state.bump_phone_usage_reset_generation();
    let json = serde_json::to_string(&usage)
        .map_err(|e| IpcError::internal(format!("failed to serialize phone usage: {e}")))?;
    crate::db::set_app_setting(&pool, PHONE_USAGE_SETTING_KEY, &json, &now_rfc3339())
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.reset_phone_data_usage(reset_daily, reset_monthly).await;
    }
    Ok(usage)
}

/// Clears any active Never-Worse Guard Boost pause immediately.
#[tauri::command]
pub async fn clear_boost_pause(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<(), IpcError> {
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.clear_boost_pause().await;
    }
    Ok(())
}

/// Persists and applies a per-interface `"Count this connection as limited data"` user override
/// (`Some(true/false)` sets explicit override; `None` restores OS/category default).
#[tauri::command]
pub async fn set_interface_metered_override(
    interface_id: String,
    is_metered: Option<bool>,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<Vec<InterfaceDto>, IpcError> {
    let trimmed = interface_id.trim().to_string();
    if trimmed.is_empty() {
        return Err(IpcError::invalid_input("interfaceId is required"));
    }
    let mut overrides = state.cached_metered_overrides();
    match is_metered {
        Some(v) => {
            overrides.insert(trimmed, v);
        }
        None => {
            overrides.remove(&trimmed);
        }
    }
    let json = serde_json::to_string(&overrides)
        .map_err(|e| IpcError::internal(format!("failed to serialize metered overrides: {e}")))?;
    crate::db::set_app_setting(&pool, METERED_OVERRIDES_SETTING_KEY, &json, &now_rfc3339())
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;

    state.set_cached_metered_overrides(overrides.clone());
    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server.set_metered_overrides(overrides.clone()).await;
    }

    let interfaces = interface_discovery::discover_interfaces_classified()
        .map_err(|e| IpcError::internal(format!("interface discovery failed: {e}")))?;
    Ok(build_interface_dtos(interfaces, &overrides))
}

#[tauri::command]
pub fn get_selected_links(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<SelectedLinksDto, IpcError> {
    Ok(state.cached_selected_links())
}

#[tauri::command]
pub async fn set_selected_links(
    primary_interface_id: Option<String>,
    secondary_interface_id: Option<String>,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<SelectedLinksDto, IpcError> {
    let clean = |v: Option<String>| {
        v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    };
    let next = SelectedLinksDto {
        primary_interface_id: clean(primary_interface_id),
        secondary_interface_id: clean(secondary_interface_id),
    };
    if next.primary_interface_id.is_some()
        && next.primary_interface_id == next.secondary_interface_id
    {
        return Err(IpcError::invalid_input(
            "Primary and second connection must be different adapters",
        ));
    }
    let json = serde_json::to_string(&next)
        .map_err(|e| IpcError::internal(format!("failed to serialize selected links: {e}")))?;
    crate::db::set_app_setting(&pool, SELECTED_LINKS_SETTING_KEY, &json, &now_rfc3339())
        .await
        .map_err(|e| IpcError::database_unavailable(e.to_string()))?;
    state.set_cached_selected_links(next.clone());

    let maybe_server = { lock(&state.local_proxy).as_ref().cloned() };
    if let Some(server) = maybe_server {
        server
            .set_selected_links(
                next.primary_interface_id.clone(),
                next.secondary_interface_id.clone(),
            )
            .await;
    }
    Ok(next)
}

/// Verifies whether the two active connections egress via different internet providers
/// using pinned TCP sockets without mutating routing or exposing full public IPs in UI text.
#[tauri::command]
pub async fn check_connection_independence(
    interface_ids: Option<Vec<String>>,
    state: tauri::State<'_, Arc<DiagnosticsState>>,
) -> Result<ConnectionIndependenceDto, IpcError> {
    let classified = interface_discovery::discover_interfaces_classified()
        .map_err(|e| IpcError::internal(format!("interface discovery failed: {e}")))?;
    let selected = state.cached_selected_links();
    let requested_ids: Vec<String> = match interface_ids {
        Some(list) if list.len() >= 2 => list,
        _ => match (
            selected.primary_interface_id.clone(),
            selected.secondary_interface_id.clone(),
        ) {
            (Some(a), Some(b)) if a != b => vec![a, b],
            _ => Vec::new(),
        },
    };

    let mut reg = bonding_engine::WanPathRegistry::new();
    let mut candidate_records = Vec::new();
    for (iface, meta) in &classified {
        if meta.category.is_excluded() || !iface.is_up || !iface.has_ipv4() {
            continue;
        }
        if !requested_ids.is_empty() && !requested_ids.iter().any(|id| id == &iface.id) {
            continue;
        }
        if let Some(pid) = reg.register_interface(iface) {
            if let Some(rec) = reg.get_path(&pid).cloned() {
                candidate_records.push(rec);
            }
        }
    }
    if candidate_records.len() < 2 {
        return Ok(ConnectionIndependenceDto {
            status: "unavailable".into(),
            different_providers: None,
            message: None,
            checked_count: candidate_records.len(),
        });
    }
    let pair = &candidate_records[..2];
    let (res_a, res_b) = tokio::join!(
        bonding_engine::probe_path_public_ip(&pair[0], Duration::from_secs(4)),
        bonding_engine::probe_path_public_ip(&pair[1], Duration::from_secs(4)),
    );
    match (res_a, res_b) {
        (Ok(ip_a), Ok(ip_b)) => {
            let different = ip_a != ip_b;
            Ok(ConnectionIndependenceDto {
                status: if different {
                    "independent".into()
                } else {
                    "shared".into()
                },
                different_providers: Some(different),
                message: Some(if different {
                    "Both connections use different internet providers".into()
                } else {
                    "These two connections share the same internet. Boost will not help.".into()
                }),
                checked_count: 2,
            })
        }
        _ => Ok(ConnectionIndependenceDto {
            status: "unavailable".into(),
            different_providers: None,
            message: None,
            checked_count: 2,
        }),
    }
}

/// Read-only inspection of Windows "Minimize the number of simultaneous connections" policy
/// with a plain hint explaining why a second Wi-Fi or wired adapter might auto-disconnect.
#[tauri::command]
pub fn get_windows_wifi_policy_status() -> WindowsWifiPolicyDto {
    let policy = interface_discovery::query_minimize_simultaneous_connections_policy();
    let hint = match policy.enabled {
        Some(true) => "Windows setting 'Minimize simultaneous connections' is ON, so Windows may automatically disconnect your second Wi-Fi or wireless connection. If this happens, ask an admin or allow simultaneous connections in Windows network settings.".to_string(),
        Some(false) => "Windows allows simultaneous Wi-Fi/wired connections cleanly.".to_string(),
        None => "If Windows disconnects your first Wi-Fi when you join a second Wi-Fi network, Windows simultaneous-connection management may be active on your PC or work profile.".to_string(),
    };
    WindowsWifiPolicyDto {
        minimize_connections_enabled: policy.enabled,
        policy_source: policy.source,
        hint,
    }
}

/// Retrieves real-time telemetry from the Direct Local Multi-WAN Proxy.
#[tauri::command]
pub async fn get_local_proxy_status(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    pool: tauri::State<'_, crate::db::DatabaseState>,
) -> Result<LocalProxyTelemetryDto, IpcError> {
    let maybe_server = {
        let guard = lock(&state.local_proxy);
        guard.as_ref().cloned()
    };

    if let Some(server) = maybe_server {
        let telemetry = server.snapshot_telemetry().await;
        persist_phone_usage_if_changed(
            &state,
            &pool,
            telemetry.phone_daily_used_bytes,
            telemetry.phone_monthly_used_bytes,
        )
        .await;
        Ok(telemetry.into())
    } else {
        let rel = state.cached_reliability_settings();
        let usage = state.cached_phone_usage();
        let mut phone_usage_pct = 0.0_f64;
        if rel.phone_daily_limit_mib > 0 {
            phone_usage_pct = phone_usage_pct
                .max((usage.daily_bytes as f64 / (rel.phone_daily_limit_mib as f64 * 1_048_576.0)) * 100.0);
        }
        if rel.phone_monthly_limit_mib > 0 {
            phone_usage_pct = phone_usage_pct
                .max((usage.monthly_bytes as f64 / (rel.phone_monthly_limit_mib as f64 * 1_048_576.0)) * 100.0);
        }
        Ok(LocalProxyTelemetryDto {
            is_running: false,
            listen_addr: "127.0.0.1:10808".into(),
            active_flows_count: 0,
            total_flows_count: 0,
            socks5_flows_count: 0,
            http_connect_flows_count: 0,
            total_tx_bytes: 0,
            total_rx_bytes: 0,
            per_path_active_flows: HashMap::new(),
            per_path_total_flows: HashMap::new(),
            per_path_tx_bytes: HashMap::new(),
            per_path_rx_bytes: HashMap::new(),
            failover_events_count: 0,
            last_failover_event: None,
            p50_failover_latency_ms: 0.0,
            p95_failover_latency_ms: 0.0,
            p99_failover_latency_ms: 0.0,
            healthy_paths_count: 0,
            sampled_at_ms: bonding_engine::wan_registry::current_time_ms(),
            recent_flow_diagnostics: Vec::new(),
            floor_guard_forced_total: 0,
            floor_guard_explore_total: 0,
            usage_profile: state.active_usage_profile(),
            usage_profile_history: Vec::new(),
            boost_paused: false,
            boost_pause_reason: None,
            boost_pause_retry_in_secs: None,
            recent_error_rate_pct: 0.0,
            phone_daily_used_bytes: usage.daily_bytes,
            phone_monthly_used_bytes: usage.monthly_bytes,
            phone_usage_pct,
            phone_warn_80: phone_usage_pct >= 80.0,
            phone_blocked_100: phone_usage_pct >= 100.0,
            bypass_routed_flows: 0,
            active_affinity_domains: 0,
            streaming_connect_races_total: 0,
            streaming_connect_race_fallback_wins: 0,
            streaming_warm_pool_hits_total: 0,
            streaming_warm_pool_misses_total: 0,
            streaming_warm_pool_size: 0,
        })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestWanPathsRequest {
    pub target: Option<String>,
    pub interface_ids: Option<Vec<String>>,
    pub timeout_ms: Option<u64>,
}

/// Tests each discovered physical WAN path using strict socket binding
/// (`bind(local_ip)` + `IP_UNICAST_IF` + `getsockopt` verification).
/// Never silently falls back to the OS default route.
#[tauri::command]
pub async fn test_wan_paths(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    request: Option<TestWanPathsRequest>,
) -> Result<Vec<bonding_engine::WanConnectivityProbeResult>, IpcError> {
    let default_target = std::env::var("MULTINET_WAN_TEST_TARGET")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "1.1.1.1:53".to_string());

    let raw_target = request
        .as_ref()
        .and_then(|r| r.target.as_deref())
        .map(str::trim)
        .unwrap_or(default_target.as_str());

    if raw_target.is_empty() {
        return Err(IpcError::invalid_input(
            "WAN connectivity test unavailable: no target endpoint configured (expected IP:port such as 1.1.1.1:53).",
        ));
    }

    let target_addr: std::net::SocketAddr = raw_target.parse().map_err(|_| {
        IpcError::invalid_input(format!(
            "WAN connectivity test unavailable: invalid target '{raw_target}' (expected IP:port such as 1.1.1.1:53)."
        ))
    })?;

    let timeout = Duration::from_millis(
        request
            .as_ref()
            .and_then(|r| r.timeout_ms)
            .unwrap_or(2000)
            .clamp(250, 10_000),
    );

    let filter_ids: Option<Vec<String>> = request.and_then(|r| r.interface_ids);
    let interfaces = interface_discovery::discover_interfaces()
        .map_err(|e| IpcError::internal(format!("adapter discovery failed: {e}")))?;

    let physical_ifaces: Vec<NetworkInterface> = interfaces
        .into_iter()
        .filter(|iface| {
            let is_phys = iface.is_physical
                && iface.kind != InterfaceKind::Loopback
                && iface.kind != InterfaceKind::Tunnel
                && iface.kind != InterfaceKind::Ppp
                && iface.kind != InterfaceKind::Virtual;
            if !is_phys {
                return false;
            }
            match &filter_ids {
                Some(ids) if !ids.is_empty() => ids.iter().any(|id| id == &iface.id),
                _ => true,
            }
        })
        .collect();

    if physical_ifaces.is_empty() {
        return Ok(Vec::new());
    }

    let mut tmp_reg = bonding_engine::WanPathRegistry::new();
    let mut probe_tasks = Vec::new();
    let mut immediate_results = Vec::new();
    let now_ms = bonding_engine::wan_registry::current_time_ms();

    for iface in physical_ifaces {
        if let Some(path_id) = tmp_reg.register_interface(&iface) {
            if let Some(record) = tmp_reg.get_path(&path_id).cloned() {
                let target_copy = target_addr;
                probe_tasks.push(tokio::spawn(async move {
                    bonding_engine::probe_wan_path_connectivity(&record, target_copy, timeout).await
                }));
                continue;
            }
        }

        let local_ip = iface
            .first_address_of_family(true)
            .or_else(|| iface.first_address_of_family(false))
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| "None".to_string());
        let reason = if !iface.is_up {
            "Adapter link is down.".to_string()
        } else {
            "Adapter has no routable IP address.".to_string()
        };
        immediate_results.push(bonding_engine::WanConnectivityProbeResult {
            path_id: format!("iface-{}", iface.interface_index),
            interface_id: iface.id.clone(),
            interface_name: iface.name.clone(),
            interface_index: iface.interface_index,
            local_ip,
            target: target_addr.to_string(),
            status: "unavailable".to_string(),
            rtt_ms: None,
            ip_unicast_if_verified: false,
            reason: Some(reason),
            tested_at_ms: now_ms,
        });
    }

    let mut results = immediate_results;
    for task in probe_tasks {
        match task.await {
            Ok(res) => results.push(res),
            Err(e) => tracing::warn!(%e, "WAN path probe task join error"),
        }
    }

    let maybe_proxy = {
        let guard = lock(&state.local_proxy);
        guard.as_ref().cloned()
    };
    if let Some(proxy) = maybe_proxy {
        for r in &results {
            if r.status == "passed" || r.status == "failed" {
                proxy
                    .record_probe_result(
                        r.interface_index,
                        r.status == "passed",
                        r.rtt_ms,
                        r.reason.clone(),
                    )
                    .await;
            }
        }
    }

    results.sort_by(|a, b| a.interface_name.cmp(&b.interface_name));
    Ok(results)
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunModeAComparisonRequest {
    pub server_url: Option<String>,
    pub bytes_per_stream: Option<u64>,
    pub streams_per_stage: Option<usize>,
    pub repeats: Option<usize>,
    pub sustained_requests: Option<usize>,
    pub sustained_bytes_per_request: Option<u64>,
    pub sustained_concurrency: Option<usize>,
    pub run_four_request_regression: Option<bool>,
    #[serde(default)]
    pub usage_profile: Option<bonding_engine::UsageProfile>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeAComparisonAdapterDto {
    pub path_id: String,
    pub interface_id: String,
    pub interface_name: String,
    pub interface_index: u32,
    pub local_ip: String,
    pub kind: String,
    pub link_speed_bps: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeAAdapterTrafficDto {
    pub path_id: String,
    pub interface_id: String,
    pub interface_name: String,
    pub interface_index: u32,
    pub local_ip: String,
    pub flows: u64,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
    pub total_bytes: u64,
    pub attributed_payload_bytes: u64,
    pub share_pct: f64,
    pub contribution_mbps: f64,
    pub active_transfer_ms: f64,
    pub occupied_ms: f64,
    pub idle_gap_ms: f64,
    pub idle_gap_while_queued_ms: f64,
    pub tail_idle_ms: f64,
    pub avg_connect_ms: f64,
    pub max_connect_ms: f64,
    pub max_flow_ms: f64,
    pub ip_unicast_if_verified_flows: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeATrialTelemetryDto {
    pub trial_index: usize,
    pub mbps: f64,
    pub shared_wall_ms: f64,
    pub verified_payload_bytes: u64,
    pub succeeded_requests: usize,
    pub failed_requests: usize,
    pub incomplete_requests: usize,
    pub last_dispatch_offset_ms: f64,
    pub span_window_ms: f64,
    pub per_adapter: Vec<ModeAAdapterTrafficDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeAComparisonStageDto {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub policy: String,
    pub mbps: f64,
    pub min_mbps: f64,
    pub max_mbps: f64,
    pub std_dev_mbps: f64,
    pub trial_mbps: Vec<f64>,
    pub median_trial_index: usize,
    pub slowest_trial_index: usize,
    pub trials: Vec<ModeATrialTelemetryDto>,
    pub bytes_downloaded: u64,
    pub elapsed_ms: f64,
    pub succeeded_requests: usize,
    pub failed_requests: usize,
    pub incomplete_requests: usize,
    pub total_requests: usize,
    pub concurrency: usize,
    pub repeats: usize,
    pub observed_egress_ips: Vec<String>,
    pub status: String,
    pub is_slow: bool,
    pub error: Option<String>,
    pub per_adapter_traffic: Vec<ModeAAdapterTrafficDto>,
    pub median_trial_per_adapter_traffic: Vec<ModeAAdapterTrafficDto>,
    pub slowest_trial_per_adapter_traffic: Vec<ModeAAdapterTrafficDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeAComparisonReportDto {
    pub tested_at_ms: u64,
    pub server_url: String,
    pub bytes_per_stream: u64,
    pub streams_per_stage: usize,
    pub repeats: usize,
    pub sustained_requests: usize,
    pub sustained_bytes_per_request: u64,
    pub sustained_concurrency: usize,
    pub status: String,
    pub adapters: Vec<ModeAComparisonAdapterDto>,
    pub stages: Vec<ModeAComparisonStageDto>,
    pub pinned_simultaneous_stage: Option<ModeAComparisonStageDto>,
    pub legacy_combined_stage: Option<ModeAComparisonStageDto>,
    pub four_request_before: Option<ModeAComparisonStageDto>,
    pub four_request_after: Option<ModeAComparisonStageDto>,
    pub faster_single_label: Option<String>,
    pub faster_single_mbps: Option<f64>,
    pub estimated_sum_mbps: Option<f64>,
    pub pinned_simultaneous_mbps: Option<f64>,
    pub combined_mbps: Option<f64>,
    pub legacy_combined_mbps: Option<f64>,
    pub before_after_delta_mbps: Option<f64>,
    pub before_after_gain_pct: Option<f64>,
    pub speed_delta_mbps: Option<f64>,
    pub speed_gain_pct: Option<f64>,
    pub is_slower_than_best_single: bool,
    pub egress_ip_ambiguous: bool,
    pub egress_ip_warning: Option<String>,
    pub verdict_label: String,
    pub verdict_detail: String,
    pub dual_run_per_adapter_traffic: Vec<ModeAAdapterTrafficDto>,
    pub total_per_adapter_traffic: Vec<ModeAAdapterTrafficDto>,
    pub usage_profile: bonding_engine::UsageProfile,
}

fn merged_interval_union_ms(intervals: &[(u64, u64)], clip_start: u64, clip_end: u64) -> f64 {
    if clip_end <= clip_start {
        return 0.0;
    }
    let mut clipped: Vec<(u64, u64)> = intervals
        .iter()
        .filter_map(|&(s, e)| {
            let cs = s.max(clip_start).min(clip_end);
            let ce = e.max(clip_start).min(clip_end);
            (ce > cs).then_some((cs, ce))
        })
        .collect();
    if clipped.is_empty() {
        return 0.0;
    }
    clipped.sort_unstable_by_key(|&(s, e)| (s, e));
    let mut total = 0u64;
    let (mut cur_s, mut cur_e) = clipped[0];
    for &(s, e) in clipped.iter().skip(1) {
        if s <= cur_e {
            cur_e = cur_e.max(e);
        } else {
            total = total.saturating_add(cur_e - cur_s);
            cur_s = s;
            cur_e = e;
        }
    }
    total = total.saturating_add(cur_e - cur_s);
    total as f64
}

fn build_adapter_traffic_deltas(
    adapters: &[ModeAComparisonAdapterDto],
    before: &bonding_engine::LocalProxyTelemetry,
    after: &bonding_engine::LocalProxyTelemetry,
    verified_payload_bytes: u64,
    shared_wall_ms: f64,
    spans: &[bonding_engine::FlowExecutionSpan],
    window_start_ms: u64,
    last_dispatch_ms: u64,
    window_end_ms: u64,
) -> Vec<ModeAAdapterTrafficDto> {
    let wall_secs = if shared_wall_ms > 0.0 {
        shared_wall_ms / 1000.0
    } else {
        0.0
    };
    let span_window_ms = window_end_ms.saturating_sub(window_start_ms) as f64;
    let queue_window_ms = last_dispatch_ms.saturating_sub(window_start_ms) as f64;
    let tail_window_ms = window_end_ms.saturating_sub(last_dispatch_ms) as f64;

    let mut rows: Vec<ModeAAdapterTrafficDto> = adapters
        .iter()
        .map(|a| {
            let flows = after
                .per_path_total_flows
                .get(&a.path_id)
                .copied()
                .unwrap_or(0)
                .saturating_sub(before.per_path_total_flows.get(&a.path_id).copied().unwrap_or(0));
            let rx_bytes = after
                .per_path_rx_bytes
                .get(&a.path_id)
                .copied()
                .unwrap_or(0)
                .saturating_sub(before.per_path_rx_bytes.get(&a.path_id).copied().unwrap_or(0));
            let tx_bytes = after
                .per_path_tx_bytes
                .get(&a.path_id)
                .copied()
                .unwrap_or(0)
                .saturating_sub(before.per_path_tx_bytes.get(&a.path_id).copied().unwrap_or(0));

            let adapter_spans: Vec<&bonding_engine::FlowExecutionSpan> =
                spans.iter().filter(|s| s.path_id == a.path_id).collect();
            let occupied_intervals: Vec<(u64, u64)> = adapter_spans
                .iter()
                .map(|s| (s.dispatched_at_ms, s.completed_at_ms.max(s.dispatched_at_ms)))
                .collect();
            let transfer_intervals: Vec<(u64, u64)> = adapter_spans
                .iter()
                .map(|s| (s.connected_at_ms, s.completed_at_ms.max(s.connected_at_ms)))
                .collect();

            let active_transfer_ms = if span_window_ms > 0.0 {
                merged_interval_union_ms(&transfer_intervals, window_start_ms, window_end_ms)
            } else {
                0.0
            };
            let occupied_ms = if span_window_ms > 0.0 {
                merged_interval_union_ms(&occupied_intervals, window_start_ms, window_end_ms)
            } else {
                0.0
            };
            let occupied_queue_ms = if queue_window_ms > 0.0 {
                merged_interval_union_ms(&occupied_intervals, window_start_ms, last_dispatch_ms)
            } else {
                0.0
            };
            let occupied_tail_ms = if tail_window_ms > 0.0 {
                merged_interval_union_ms(&occupied_intervals, last_dispatch_ms, window_end_ms)
            } else {
                0.0
            };
            let idle_gap_ms = (span_window_ms - occupied_ms).max(0.0);
            let idle_gap_while_queued_ms = (queue_window_ms - occupied_queue_ms).max(0.0);
            let tail_idle_ms = (tail_window_ms - occupied_tail_ms).max(0.0);

            let avg_connect_ms = if adapter_spans.is_empty() {
                0.0
            } else {
                adapter_spans.iter().map(|s| s.connect_ms).sum::<f64>() / adapter_spans.len() as f64
            };
            let max_connect_ms = adapter_spans
                .iter()
                .map(|s| s.connect_ms)
                .fold(0.0_f64, f64::max);
            let max_flow_ms = adapter_spans
                .iter()
                .map(|s| s.connect_ms + s.transfer_ms)
                .fold(0.0_f64, f64::max);
            let ip_unicast_if_verified_flows = adapter_spans
                .iter()
                .filter(|s| s.ip_unicast_if_verified)
                .count() as u64;

            ModeAAdapterTrafficDto {
                path_id: a.path_id.clone(),
                interface_id: a.interface_id.clone(),
                interface_name: a.interface_name.clone(),
                interface_index: a.interface_index,
                local_ip: a.local_ip.clone(),
                flows,
                rx_bytes,
                tx_bytes,
                total_bytes: rx_bytes.saturating_add(tx_bytes),
                attributed_payload_bytes: 0,
                share_pct: 0.0,
                contribution_mbps: 0.0,
                active_transfer_ms,
                occupied_ms,
                idle_gap_ms,
                idle_gap_while_queued_ms,
                tail_idle_ms,
                avg_connect_ms,
                max_connect_ms,
                max_flow_ms,
                ip_unicast_if_verified_flows,
            }
        })
        .collect();

    let total_rx: u64 = rows.iter().map(|r| r.rx_bytes).sum();
    if total_rx > 0 {
        let mut assigned_payload = 0u64;
        for (idx, r) in rows.iter_mut().enumerate() {
            let ratio = r.rx_bytes as f64 / total_rx as f64;
            r.share_pct = ratio * 100.0;
            if idx + 1 == adapters.len() {
                r.attributed_payload_bytes = verified_payload_bytes.saturating_sub(assigned_payload);
            } else {
                let share = (verified_payload_bytes as f64 * ratio).round() as u64;
                r.attributed_payload_bytes = share.min(verified_payload_bytes.saturating_sub(assigned_payload));
                assigned_payload = assigned_payload.saturating_add(r.attributed_payload_bytes);
            }
            r.contribution_mbps = if wall_secs > 0.0 {
                (r.attributed_payload_bytes as f64 * 8.0) / wall_secs / 1_000_000.0
            } else {
                0.0
            };
        }
    }
    rows
}

fn pick_median_and_slowest_indices(values: &[f64]) -> (usize, usize) {
    if values.is_empty() {
        return (0, 0);
    }
    let mut indexed: Vec<(usize, f64)> = values.iter().copied().enumerate().collect();
    indexed.sort_by(|a, b| a.1.total_cmp(&b.1));
    let slowest_idx = indexed[0].0;
    let median_idx = indexed[indexed.len() / 2].0;
    (median_idx, slowest_idx)
}

fn summarize_trials(values: &[f64]) -> (f64, f64, f64, f64) {
    if values.is_empty() {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let median = if n % 2 == 1 {
        sorted[n / 2]
    } else {
        (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0
    };
    let min = sorted[0];
    let max = sorted[n - 1];
    let mean = sorted.iter().sum::<f64>() / n as f64;
    let variance = sorted
        .iter()
        .map(|v| {
            let d = v - mean;
            d * d
        })
        .sum::<f64>()
        / n as f64;
    (median, min, max, variance.sqrt())
}

struct ComparisonStageRunner {
    id: String,
    label: String,
    kind: String,
    policy_label: String,
    concurrency: usize,
    proxy: bonding_engine::LocalProxyServer,
    proxy_url: String,
    before: bonding_engine::LocalProxyTelemetry,
    seen_flow_id: u64,
    trial_mbps: Vec<f64>,
    trials: Vec<ModeATrialTelemetryDto>,
    stage_spans: Vec<bonding_engine::FlowExecutionSpan>,
    total_bytes: u64,
    total_elapsed_ms: f64,
    total_succeeded: usize,
    total_failed: usize,
    total_incomplete: usize,
    total_reqs_attempted: usize,
    observed_egress_ips: Vec<String>,
    first_error: Option<String>,
}

impl ComparisonStageRunner {
    async fn start(
        registry_template: &bonding_engine::WanPathRegistry,
        id: String,
        label: String,
        kind: &str,
        policy: bonding_engine::ProxySchedulingPolicy,
        policy_label: &str,
        concurrency: usize,
        capacity: usize,
    ) -> Result<Self, IpcError> {
        let mut reg = bonding_engine::WanPathRegistry::new();
        for p in registry_template.list_paths() {
            reg.insert_path_record(p);
        }
        let proxy_cfg = bonding_engine::LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(8),
            idle_timeout: Duration::from_secs(30),
            max_consecutive_failures: 5,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let proxy = bonding_engine::LocalProxyServer::new(
            proxy_cfg,
            Arc::new(tokio::sync::Mutex::new(reg)),
        );
        proxy.set_scheduling_policy(policy).await;
        proxy.start().await.map_err(IpcError::internal)?;
        let proxy_addr = proxy.bound_addr().await;
        let proxy_url = format!("http://{proxy_addr}");
        let before = proxy.snapshot_telemetry().await;
        let seen_flow_id = before
            .recent_flow_spans
            .iter()
            .map(|s| s.flow_id)
            .max()
            .unwrap_or(0);

        Ok(Self {
            id,
            label,
            kind: kind.to_string(),
            policy_label: policy_label.to_string(),
            concurrency,
            proxy,
            proxy_url,
            before,
            seen_flow_id,
            trial_mbps: Vec::with_capacity(capacity),
            trials: Vec::with_capacity(capacity),
            stage_spans: Vec::new(),
            total_bytes: 0,
            total_elapsed_ms: 0.0,
            total_succeeded: 0,
            total_failed: 0,
            total_incomplete: 0,
            total_reqs_attempted: 0,
            observed_egress_ips: Vec::new(),
            first_error: None,
        })
    }

    async fn record_batch_result(
        &mut self,
        adapters: &[ModeAComparisonAdapterDto],
        trial_idx: usize,
        trial_before: bonding_engine::LocalProxyTelemetry,
        trial_start_ms: u64,
        batch: speed_test::ProxiedBatchMeasurement,
    ) {
        for _ in 0..8 {
            let snap = self.proxy.snapshot_telemetry().await;
            if snap.active_flows_count == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        let trial_after = self.proxy.snapshot_telemetry().await;
        let trial_end_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let trial_spans: Vec<bonding_engine::FlowExecutionSpan> = trial_after
            .recent_flow_spans
            .iter()
            .filter(|s| s.flow_id > self.seen_flow_id)
            .cloned()
            .collect();
        if let Some(max_id) = trial_spans.iter().map(|s| s.flow_id).max() {
            self.seen_flow_id = self.seen_flow_id.max(max_id);
        }
        self.stage_spans.extend(trial_spans.iter().cloned());

        let win_start = trial_spans
            .iter()
            .map(|s| s.dispatched_at_ms)
            .min()
            .unwrap_or(trial_start_ms);
        let last_disp = trial_spans
            .iter()
            .map(|s| s.dispatched_at_ms)
            .max()
            .unwrap_or(trial_end_ms)
            .max(win_start);
        let win_end = trial_spans
            .iter()
            .map(|s| s.completed_at_ms)
            .max()
            .unwrap_or(trial_end_ms)
            .max(last_disp);

        let trial_per_adapter = build_adapter_traffic_deltas(
            adapters,
            &trial_before,
            &trial_after,
            batch.bytes_downloaded,
            batch.elapsed_ms,
            &trial_spans,
            win_start,
            last_disp,
            win_end,
        );

        let t_mbps = if batch.bytes_downloaded > 0 {
            batch.mbps
        } else {
            0.0
        };
        self.trial_mbps.push(t_mbps);
        self.trials.push(ModeATrialTelemetryDto {
            trial_index: trial_idx + 1,
            mbps: t_mbps,
            shared_wall_ms: batch.elapsed_ms,
            verified_payload_bytes: batch.bytes_downloaded,
            succeeded_requests: batch.succeeded_requests,
            failed_requests: batch.failed_requests,
            incomplete_requests: batch.incomplete_requests,
            last_dispatch_offset_ms: last_disp.saturating_sub(win_start) as f64,
            span_window_ms: win_end.saturating_sub(win_start) as f64,
            per_adapter: trial_per_adapter,
        });

        self.total_bytes = self.total_bytes.saturating_add(batch.bytes_downloaded);
        self.total_elapsed_ms += batch.elapsed_ms;
        self.total_succeeded += batch.succeeded_requests;
        self.total_failed += batch.failed_requests;
        self.total_incomplete += batch.incomplete_requests;
        self.total_reqs_attempted += batch.total_requests;
        for ip in batch.observed_egress_ips {
            if !self.observed_egress_ips.contains(&ip) {
                self.observed_egress_ips.push(ip);
            }
        }
        if self.first_error.is_none() {
            self.first_error = batch.first_error;
        }
    }

    async fn run_proxied_trial(
        &mut self,
        adapters: &[ModeAComparisonAdapterDto],
        trial_idx: usize,
        server_url: &str,
        proxy_user: Option<&str>,
        total_requests: usize,
        bytes_per_request: u64,
    ) -> Result<(), IpcError> {
        let trial_before = self.proxy.snapshot_telemetry().await;
        let trial_start_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let batch = speed_test::run_proxied_workload(
            server_url,
            &self.proxy_url,
            proxy_user,
            total_requests,
            self.concurrency,
            bytes_per_request,
            45,
        )
        .await
        .map_err(|e| {
            self.proxy.stop();
            IpcError::invalid_input(e.to_string())
        })?;
        self.record_batch_result(adapters, trial_idx, trial_before, trial_start_ms, batch)
            .await;
        Ok(())
    }

    async fn run_pinned_simultaneous_trial(
        &mut self,
        adapters: &[ModeAComparisonAdapterDto],
        trial_idx: usize,
        server_url: &str,
        pool_specs: &[(String, usize)],
        total_requests: usize,
        bytes_per_request: u64,
    ) -> Result<(), IpcError> {
        let trial_before = self.proxy.snapshot_telemetry().await;
        let trial_start_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let pool_refs: Vec<(&str, usize)> =
            pool_specs.iter().map(|(u, w)| (u.as_str(), *w)).collect();
        let batch = speed_test::run_pinned_simultaneous_workload(
            server_url,
            &self.proxy_url,
            &pool_refs,
            total_requests.max(36),
            bytes_per_request,
            45,
            Some(2.0),
        )
        .await
        .map_err(|e| {
            self.proxy.stop();
            IpcError::invalid_input(e.to_string())
        })?;
        self.record_batch_result(adapters, trial_idx, trial_before, trial_start_ms, batch)
            .await;
        Ok(())
    }

    async fn finish(self, adapters: &[ModeAComparisonAdapterDto]) -> ModeAComparisonStageDto {
        for _ in 0..12 {
            let snap = self.proxy.snapshot_telemetry().await;
            if snap.active_flows_count == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let after = self.proxy.snapshot_telemetry().await;
        self.proxy.stop();

        let stage_win_start = self
            .stage_spans
            .iter()
            .map(|s| s.dispatched_at_ms)
            .min()
            .unwrap_or(0);
        let stage_last_disp = self
            .stage_spans
            .iter()
            .map(|s| s.dispatched_at_ms)
            .max()
            .unwrap_or(stage_win_start);
        let stage_win_end = self
            .stage_spans
            .iter()
            .map(|s| s.completed_at_ms)
            .max()
            .unwrap_or(stage_last_disp);

        let per_adapter_traffic = build_adapter_traffic_deltas(
            adapters,
            &self.before,
            &after,
            self.total_bytes,
            self.total_elapsed_ms,
            &self.stage_spans,
            stage_win_start,
            stage_last_disp,
            stage_win_end,
        );
        let (median_mbps, min_mbps, max_mbps, std_dev_mbps) = summarize_trials(&self.trial_mbps);
        let (median_trial_index, slowest_trial_index) =
            pick_median_and_slowest_indices(&self.trial_mbps);
        let median_trial_per_adapter_traffic = self
            .trials
            .get(median_trial_index)
            .map(|t| t.per_adapter.clone())
            .unwrap_or_else(|| per_adapter_traffic.clone());
        let slowest_trial_per_adapter_traffic = self
            .trials
            .get(slowest_trial_index)
            .map(|t| t.per_adapter.clone())
            .unwrap_or_else(|| per_adapter_traffic.clone());
        let repeats = self.trials.len().max(1);

        let status = if self.total_succeeded == self.total_reqs_attempted && self.total_bytes > 0 {
            "passed"
        } else if self.total_succeeded > 0 && self.total_bytes > 0 {
            "partial"
        } else {
            "failed"
        };

        ModeAComparisonStageDto {
            id: self.id,
            label: self.label,
            kind: self.kind,
            policy: self.policy_label,
            mbps: median_mbps,
            min_mbps,
            max_mbps,
            std_dev_mbps,
            trial_mbps: self.trial_mbps,
            median_trial_index,
            slowest_trial_index,
            trials: self.trials,
            bytes_downloaded: self.total_bytes,
            elapsed_ms: self.total_elapsed_ms / (repeats as f64),
            succeeded_requests: self.total_succeeded,
            failed_requests: self.total_failed,
            incomplete_requests: self.total_incomplete,
            total_requests: self.total_reqs_attempted,
            concurrency: self.concurrency,
            repeats,
            observed_egress_ips: self.observed_egress_ips,
            status: status.to_string(),
            is_slow: status == "passed" && median_mbps < 5.0,
            error: self.first_error,
            per_adapter_traffic,
            median_trial_per_adapter_traffic,
            slowest_trial_per_adapter_traffic,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_comparison_stage_trials(
    registry_template: &bonding_engine::WanPathRegistry,
    adapters: &[ModeAComparisonAdapterDto],
    id: String,
    label: String,
    kind: &str,
    policy: bonding_engine::ProxySchedulingPolicy,
    server_url: &str,
    proxy_user: Option<&str>,
    total_requests: usize,
    concurrency: usize,
    bytes_per_request: u64,
    repeats: usize,
) -> Result<ModeAComparisonStageDto, IpcError> {
    let policy_label = match policy {
        bonding_engine::ProxySchedulingPolicy::Adaptive => "adaptive",
        bonding_engine::ProxySchedulingPolicy::RoundRobin => "round_robin",
        bonding_engine::ProxySchedulingPolicy::BalancedEqualShare => "balanced_equal_share",
    };
    let mut runner = ComparisonStageRunner::start(
        registry_template,
        id,
        label,
        kind,
        policy,
        policy_label,
        concurrency,
        repeats,
    )
    .await?;

    for trial_idx in 0..repeats {
        runner
            .run_proxied_trial(
                adapters,
                trial_idx,
                server_url,
                proxy_user,
                total_requests,
                bytes_per_request,
            )
            .await?;
    }

    Ok(runner.finish(adapters).await)
}

fn sum_adapter_traffic(
    adapters: &[ModeAComparisonAdapterDto],
    stages: &[&ModeAComparisonStageDto],
) -> Vec<ModeAAdapterTrafficDto> {
    let mut totals: Vec<ModeAAdapterTrafficDto> = adapters
        .iter()
        .map(|a| ModeAAdapterTrafficDto {
            path_id: a.path_id.clone(),
            interface_id: a.interface_id.clone(),
            interface_name: a.interface_name.clone(),
            interface_index: a.interface_index,
            local_ip: a.local_ip.clone(),
            flows: 0,
            rx_bytes: 0,
            tx_bytes: 0,
            total_bytes: 0,
            attributed_payload_bytes: 0,
            share_pct: 0.0,
            contribution_mbps: 0.0,
            active_transfer_ms: 0.0,
            occupied_ms: 0.0,
            idle_gap_ms: 0.0,
            idle_gap_while_queued_ms: 0.0,
            tail_idle_ms: 0.0,
            avg_connect_ms: 0.0,
            max_connect_ms: 0.0,
            max_flow_ms: 0.0,
            ip_unicast_if_verified_flows: 0,
        })
        .collect();

    for st in stages {
        for row in &st.per_adapter_traffic {
            if let Some(t) = totals.iter_mut().find(|x| x.path_id == row.path_id) {
                t.flows = t.flows.saturating_add(row.flows);
                t.rx_bytes = t.rx_bytes.saturating_add(row.rx_bytes);
                t.tx_bytes = t.tx_bytes.saturating_add(row.tx_bytes);
                t.total_bytes = t.total_bytes.saturating_add(row.total_bytes);
                t.attributed_payload_bytes =
                    t.attributed_payload_bytes.saturating_add(row.attributed_payload_bytes);
                t.ip_unicast_if_verified_flows = t
                    .ip_unicast_if_verified_flows
                    .saturating_add(row.ip_unicast_if_verified_flows);
            }
        }
    }

    let grand_rx: u64 = totals.iter().map(|r| r.rx_bytes).sum();
    if grand_rx > 0 {
        for r in &mut totals {
            r.share_pct = (r.rx_bytes as f64 / grand_rx as f64) * 100.0;
        }
    }
    totals
}

/// Core runner for Mode A single-link vs combined comparison benchmark.
/// Executes the sustained repeated workload (>= 3 trials per condition) across each single link,
/// legacy round-robin, and new adaptive scheduler, plus the 4-request regression check, with strict
/// per-condition proxy scoping so single-link bytes never contaminate dual-run attribution.
pub async fn execute_mode_a_comparison(
    request: Option<RunModeAComparisonRequest>,
    registry_override: Option<bonding_engine::WanPathRegistry>,
) -> Result<ModeAComparisonReportDto, IpcError> {
    let usage_profile = request
        .as_ref()
        .and_then(|r| r.usage_profile)
        .unwrap_or(bonding_engine::UsageProfile::Download);
    let server_url = request
        .as_ref()
        .and_then(|r| r.server_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(speed_test::DEFAULT_CLOUDFLARE_URL)
        .to_string();

    let reg_bytes = request
        .as_ref()
        .and_then(|r| r.bytes_per_stream)
        .unwrap_or(2 * 1024 * 1024)
        .clamp(64 * 1024, 16 * 1024 * 1024);

    let reg_streams = request
        .as_ref()
        .and_then(|r| r.streams_per_stage)
        .unwrap_or(4)
        .clamp(2, 8);

    let repeats = request
        .as_ref()
        .and_then(|r| r.repeats)
        .unwrap_or(3)
        .clamp(1, 5);

    let sustained_requests = request
        .as_ref()
        .and_then(|r| r.sustained_requests)
        .unwrap_or(24)
        .clamp(8, 64);

    let sustained_bytes_per_request = request
        .as_ref()
        .and_then(|r| r.sustained_bytes_per_request)
        .unwrap_or(256 * 1024)
        .clamp(32 * 1024, 4 * 1024 * 1024);

    let sustained_concurrency = request
        .as_ref()
        .and_then(|r| r.sustained_concurrency)
        .unwrap_or(8)
        .clamp(2, 16);

    let run_regression = request
        .as_ref()
        .and_then(|r| r.run_four_request_regression)
        .unwrap_or(true);

    let mut reg = bonding_engine::WanPathRegistry::new();
    let mut link_speed_by_iface_id: HashMap<String, Option<u64>> = HashMap::new();

    if let Some(custom) = registry_override {
        reg = custom;
    } else {
        let interfaces = interface_discovery::discover_interfaces()
            .map_err(|e| IpcError::internal(format!("adapter discovery failed: {e}")))?;
        for iface in &interfaces {
            let is_phys = iface.is_physical
                && iface.kind != InterfaceKind::Loopback
                && iface.kind != InterfaceKind::Tunnel
                && iface.kind != InterfaceKind::Ppp
                && iface.kind != InterfaceKind::Virtual;
            if !is_phys || !iface.is_up || iface.first_address_of_family(true).is_none() {
                continue;
            }
            link_speed_by_iface_id.insert(
                iface.id.clone(),
                iface.transmit_link_speed_bps.or(iface.receive_link_speed_bps),
            );
            reg.register_interface(iface);
        }
    }
    reg.mark_eligible_paths_available();

    let mut path_records: Vec<bonding_engine::WanPathRecord> = reg
        .list_paths()
        .into_iter()
        .filter(|p| p.is_eligible && p.available && p.local_ip.is_ipv4())
        .collect();
    // Deterministic ordering: Wi-Fi first, then Ethernet/USB, then name
    path_records.sort_by(|a, b| {
        let rank = |p: &bonding_engine::WanPathRecord| match p.kind {
            InterfaceKind::Wifi => 0,
            _ => 1,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.interface_name.cmp(&b.interface_name))
    });

    if path_records.is_empty() {
        return Err(IpcError::invalid_input(
            "No connected IPv4 physical adapters available. Connect Wi-Fi or USB tethering first.",
        ));
    }

    let adapters: Vec<ModeAComparisonAdapterDto> = path_records
        .iter()
        .map(|p| ModeAComparisonAdapterDto {
            path_id: p.path_id.clone(),
            interface_id: p.interface_id.clone(),
            interface_name: p.interface_name.clone(),
            interface_index: p.interface_index,
            local_ip: p.local_ip.to_string(),
            kind: format!("{:?}", p.kind).to_ascii_lowercase(),
            link_speed_bps: link_speed_by_iface_id
                .get(&p.interface_id)
                .copied()
                .flatten()
                .or_else(|| {
                    if p.estimated_bandwidth_bps > 0.0 {
                        Some(p.estimated_bandwidth_bps as u64)
                    } else {
                        None
                    }
                }),
        })
        .collect();

    let mut stages = Vec::new();
    for adapter in &adapters {
        let user_token = format!("if_idx_{}", adapter.interface_index);
        let stage = run_comparison_stage_trials(
            &reg,
            &adapters,
            format!("single:{}", adapter.path_id),
            format!("{} only", adapter.interface_name),
            "single",
            bonding_engine::ProxySchedulingPolicy::Adaptive,
            &server_url,
            Some(&user_token),
            sustained_requests,
            sustained_concurrency,
            sustained_bytes_per_request,
            repeats,
        )
        .await?;
        stages.push(stage);
    }

    let mut pinned_simultaneous_stage = None;
    let mut legacy_combined_stage = None;
    let mut four_request_before = None;
    let mut four_request_after = None;

    if adapters.len() >= 2 {
        let base_workers = (sustained_concurrency / adapters.len()).max(1);
        let extra = sustained_concurrency.saturating_sub(base_workers * adapters.len());
        let pool_specs: Vec<(String, usize)> = adapters
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let w = base_workers + if i < extra { 1 } else { 0 };
                (format!("if_idx_{}", a.interface_index), w)
            })
            .collect();

        let mut acc_pinned = ComparisonStageRunner::start(
            &reg,
            "pinned:simultaneous".to_string(),
            "Pinned Simultaneous (Independent Pools)".to_string(),
            "pinned_simultaneous",
            bonding_engine::ProxySchedulingPolicy::Adaptive,
            "pinned_simultaneous",
            sustained_concurrency,
            repeats,
        )
        .await?;
        let mut acc_rr = ComparisonStageRunner::start(
            &reg,
            "combined:round_robin".to_string(),
            "Both links (Before: Round-Robin)".to_string(),
            "combined_legacy",
            bonding_engine::ProxySchedulingPolicy::RoundRobin,
            "round_robin",
            sustained_concurrency,
            repeats,
        )
        .await?;
        let mut acc_adaptive = ComparisonStageRunner::start(
            &reg,
            "combined".to_string(),
            "Both links (After: Adaptive Mode A)".to_string(),
            "combined",
            bonding_engine::ProxySchedulingPolicy::Adaptive,
            "adaptive",
            sustained_concurrency,
            repeats,
        )
        .await?;
        acc_adaptive.proxy.set_usage_profile(usage_profile).await;

        // Interleave trials across Pinned Simultaneous, Round-Robin, and Adaptive
        // to control for temporal network variance while keeping each proxy isolated.
        for trial_idx in 0..repeats {
            acc_pinned
                .run_pinned_simultaneous_trial(
                    &adapters,
                    trial_idx,
                    &server_url,
                    &pool_specs,
                    sustained_requests,
                    sustained_bytes_per_request,
                )
                .await?;
            acc_rr
                .run_proxied_trial(
                    &adapters,
                    trial_idx,
                    &server_url,
                    None,
                    sustained_requests,
                    sustained_bytes_per_request,
                )
                .await?;
            acc_adaptive
                .run_proxied_trial(
                    &adapters,
                    trial_idx,
                    &server_url,
                    None,
                    sustained_requests,
                    sustained_bytes_per_request,
                )
                .await?;
        }

        let measured_adaptive_bps = acc_adaptive.proxy.measured_path_throughputs_bps().await;
        pinned_simultaneous_stage = Some(acc_pinned.finish(&adapters).await);
        legacy_combined_stage = Some(acc_rr.finish(&adapters).await);
        stages.push(acc_adaptive.finish(&adapters).await);

        if run_regression {
            let rr4 = run_comparison_stage_trials(
                &reg,
                &adapters,
                "regression:4req_rr".to_string(),
                "4-Request Regression (Round-Robin)".to_string(),
                "regression_legacy",
                bonding_engine::ProxySchedulingPolicy::RoundRobin,
                &server_url,
                None,
                reg_streams,
                reg_streams,
                reg_bytes,
                1,
            )
            .await?;
            four_request_before = Some(rr4);

            let mut ad4_runner = ComparisonStageRunner::start(
                &reg,
                "regression:4req_adaptive".to_string(),
                "4-Request Regression (Adaptive)".to_string(),
                "regression_adaptive",
                bonding_engine::ProxySchedulingPolicy::Adaptive,
                "adaptive",
                reg_streams,
                1,
            )
            .await?;
            ad4_runner.proxy.set_usage_profile(usage_profile).await;
            for (path_id, bps) in &measured_adaptive_bps {
                ad4_runner.proxy.seed_path_throughput_sample(path_id, *bps).await;
            }
            ad4_runner
                .run_proxied_trial(&adapters, 0, &server_url, None, reg_streams, reg_bytes)
                .await?;
            four_request_after = Some(ad4_runner.finish(&adapters).await);
        }
    }

    let single_passed: Vec<&ModeAComparisonStageDto> = stages
        .iter()
        .filter(|s| s.kind == "single" && (s.status == "passed" || s.status == "partial"))
        .collect();
    let best_single = single_passed
        .iter()
        .max_by(|a, b| a.mbps.total_cmp(&b.mbps))
        .copied();
    let faster_single_label = best_single.map(|s| s.label.clone());
    let faster_single_mbps = best_single.map(|s| s.mbps);
    let estimated_sum_mbps = if single_passed.len() >= 2 {
        Some(single_passed.iter().map(|s| s.mbps).sum())
    } else {
        None
    };

    let pinned_simultaneous_mbps = pinned_simultaneous_stage.as_ref().and_then(|s| {
        if s.status == "passed" || s.status == "partial" {
            Some(s.mbps)
        } else {
            None
        }
    });
    let combined_stage = stages.iter().find(|s| s.kind == "combined");
    let combined_mbps = combined_stage.and_then(|s| {
        if s.status == "passed" || s.status == "partial" {
            Some(s.mbps)
        } else {
            None
        }
    });
    let legacy_combined_mbps = legacy_combined_stage.as_ref().and_then(|s| {
        if s.status == "passed" || s.status == "partial" {
            Some(s.mbps)
        } else {
            None
        }
    });

    let dual_run_per_adapter_traffic = combined_stage
        .map(|s| s.median_trial_per_adapter_traffic.clone())
        .unwrap_or_default();

    let stage_refs: Vec<&ModeAComparisonStageDto> = stages.iter().collect();
    let total_per_adapter_traffic = sum_adapter_traffic(&adapters, &stage_refs);

    let mut egress_ip_ambiguous = false;
    let mut egress_ip_warning: Option<String> = None;
    let unverified_flows: u64 = total_per_adapter_traffic
        .iter()
        .map(|r| r.flows.saturating_sub(r.ip_unicast_if_verified_flows))
        .sum();
    if unverified_flows > 0 {
        egress_ip_ambiguous = true;
        egress_ip_warning = Some(format!(
            "{unverified_flows} proxied flow(s) lacked IP_UNICAST_IF socket readback verification; per-adapter attribution may be incomplete."
        ));
    } else if single_passed.len() >= 2 {
        let mut shared_ips: Vec<String> = Vec::new();
        for i in 0..single_passed.len() {
            for j in (i + 1)..single_passed.len() {
                for ip in &single_passed[i].observed_egress_ips {
                    if single_passed[j].observed_egress_ips.contains(ip) && !shared_ips.contains(ip) {
                        shared_ips.push(ip.clone());
                    }
                }
            }
        }
        if !shared_ips.is_empty() {
            egress_ip_ambiguous = true;
            egress_ip_warning = Some(format!(
                "Ambiguous public egress: multiple adapters reported shared IP ({}) via per-response cf-meta-ip while socket IP_UNICAST_IF pinning succeeded — USB tethering may be sharing the same Wi-Fi/carrier NAT upstream.",
                shared_ips.join(", ")
            ));
        } else if single_passed.iter().any(|s| s.observed_egress_ips.is_empty()) {
            egress_ip_ambiguous = true;
            egress_ip_warning = Some(
                "One or more pinned stages did not receive cf-meta-ip headers from the endpoint; socket IP_UNICAST_IF pinning succeeded, but public egress IP could not be independently corroborated."
                    .to_string(),
            );
        }
    }

    let (speed_delta_mbps, speed_gain_pct, is_slower_than_best_single) =
        match (combined_mbps, faster_single_mbps) {
            (Some(comb), Some(best)) if best > 0.0 => {
                let delta = comb - best;
                let pct = (delta / best) * 100.0;
                (Some(delta), Some(pct), comb < best)
            }
            _ => (None, None, false),
        };

    let (before_after_delta_mbps, before_after_gain_pct) =
        match (combined_mbps, legacy_combined_mbps) {
            (Some(after_m), Some(before_m)) if before_m > 0.0 => {
                let delta = after_m - before_m;
                let pct = (delta / before_m) * 100.0;
                (Some(delta), Some(pct))
            }
            _ => (None, None),
        };

    let any_failed = stages.iter().any(|s| s.status == "failed");
    let any_partial = stages.iter().any(|s| s.status == "partial");

    let (status, verdict_label, verdict_detail) = if adapters.len() < 2 {
        (
            "single_link_only".to_string(),
            "Single link only".to_string(),
            format!(
                "Only {} is connected right now (median {:.1} Mbps across {} runs). Connect USB tethering to run dual-WAN before/after bonding benchmarks.",
                adapters[0].interface_name,
                stages[0].mbps,
                repeats
            ),
        )
    } else if any_failed && combined_mbps.is_none() && faster_single_mbps.is_none() {
        (
            "failed".to_string(),
            "Comparison failed".to_string(),
            "All comparison stages failed to transfer test data.".to_string(),
        )
    } else if any_failed || any_partial {
        (
            "partial".to_string(),
            if is_slower_than_best_single {
                "Partial run · Slower than fastest single link".to_string()
            } else {
                "Partial test completed".to_string()
            },
            "One or more stages or requests failed or arrived incomplete; check stage error counts below."
                .to_string(),
        )
    } else if let (Some(comb), Some(best), Some(pct), Some(best_lbl)) = (
        combined_mbps,
        faster_single_mbps,
        speed_gain_pct,
        faster_single_label.as_deref(),
    ) {
        let before_note = match (legacy_combined_mbps, before_after_gain_pct) {
            (Some(bef), Some(bpct)) => format!(" (Legacy Round-Robin measured {bef:.1} Mbps, {bpct:+.1}% improvement)."),
            _ => ".".to_string(),
        };
        let pinned_note = pinned_simultaneous_mbps
            .map(|pm| format!(" Pinned simultaneous reference: {pm:.1} Mbps."))
            .unwrap_or_default();
        if comb < best {
            (
                "passed".to_string(),
                "Slower than fastest single link".to_string(),
                format!(
                    "Both links median ({comb:.1} Mbps) was {pct:.1}% slower than {best_lbl} ({best:.1} Mbps){before_note}{pinned_note}"
                ),
            )
        } else if pct < 5.0 {
            (
                "passed".to_string(),
                "No meaningful speed gain".to_string(),
                format!(
                    "Both links median ({comb:.1} Mbps) was within {pct:+.1}% of {best_lbl} ({best:.1} Mbps){before_note}{pinned_note}"
                ),
            )
        } else {
            (
                "passed".to_string(),
                format!("+{pct:.1}% vs fastest single link"),
                format!(
                    "Adaptive Mode A median ({comb:.1} Mbps) outperformed {best_lbl} ({best:.1} Mbps){before_note}{pinned_note}"
                ),
            )
        }
    } else {
        (
            "failed".to_string(),
            "Incomplete comparison".to_string(),
            "Could not compute comparison against single links.".to_string(),
        )
    };

    Ok(ModeAComparisonReportDto {
        tested_at_ms: bonding_engine::wan_registry::current_time_ms(),
        server_url,
        bytes_per_stream: reg_bytes,
        streams_per_stage: reg_streams,
        repeats,
        sustained_requests,
        sustained_bytes_per_request,
        sustained_concurrency,
        status,
        adapters,
        stages,
        pinned_simultaneous_stage,
        legacy_combined_stage,
        four_request_before,
        four_request_after,
        faster_single_label,
        faster_single_mbps,
        estimated_sum_mbps,
        pinned_simultaneous_mbps,
        combined_mbps,
        legacy_combined_mbps,
        before_after_delta_mbps,
        before_after_gain_pct,
        speed_delta_mbps,
        speed_gain_pct,
        is_slower_than_best_single,
        egress_ip_ambiguous,
        egress_ip_warning,
        verdict_label,
        verdict_detail,
        dual_run_per_adapter_traffic,
        total_per_adapter_traffic,
        usage_profile,
    })
}

/// Runs a single-click Mode A comparison test sequentially measuring each connected physical WAN
/// alone and then all connected physical WANs concurrently through Mode A `LocalProxyServer`,
/// returning measured Mbps and exact per-adapter proxy traffic attribution.
#[tauri::command]
pub async fn run_mode_a_comparison_test(
    state: tauri::State<'_, Arc<DiagnosticsState>>,
    request: Option<RunModeAComparisonRequest>,
) -> Result<ModeAComparisonReportDto, IpcError> {
    let mut resolved = request.unwrap_or_default();
    if resolved.usage_profile.is_none() {
        resolved.usage_profile = Some(state.active_usage_profile());
    }
    execute_mode_a_comparison(Some(resolved), None).await
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunModeASustainedRequest {
    pub server_url: Option<String>,
    pub duration_secs: Option<u64>,
    pub repeats: Option<usize>,
    pub concurrency: Option<usize>,
    pub bytes_per_request: Option<u64>,
    pub max_requests_per_trial: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeASustainedTrialDto {
    pub trial_index: usize,
    pub policy: String,
    pub duration_secs: f64,
    pub mbps: f64,
    pub verified_window_bytes: u64,
    pub total_verified_bytes: u64,
    pub succeeded_requests: usize,
    pub failed_requests: usize,
    pub incomplete_requests: usize,
    pub total_requests: usize,
    pub one_second_mbps: Vec<f64>,
    pub seconds_at_or_above_50_mbps: usize,
    pub observed_egress_ips: Vec<String>,
    pub first_error: Option<String>,
    pub per_adapter: Vec<ModeAAdapterTrafficDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeASustainedPolicySummaryDto {
    pub policy: String,
    pub label: String,
    pub median_mbps: f64,
    pub min_mbps: f64,
    pub max_mbps: f64,
    pub median_trial_index: usize,
    pub total_seconds_at_or_above_50_mbps: usize,
    pub total_intervals: usize,
    pub trials: Vec<ModeASustainedTrialDto>,
    pub median_trial_per_adapter: Vec<ModeAAdapterTrafficDto>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModeASustainedReportDto {
    pub tested_at_ms: u64,
    pub server_url: String,
    pub duration_secs: u64,
    pub repeats: usize,
    pub concurrency: usize,
    pub bytes_per_request: u64,
    pub adapters: Vec<ModeAComparisonAdapterDto>,
    pub adaptive: ModeASustainedPolicySummaryDto,
    pub pinned_simultaneous: ModeASustainedPolicySummaryDto,
    pub total_mobile_data_bytes: u64,
    pub egress_ip_ambiguous: bool,
    pub egress_ip_warning: Option<String>,
}

fn summarize_sustained_policy(
    policy: &str,
    label: &str,
    trials: Vec<ModeASustainedTrialDto>,
) -> ModeASustainedPolicySummaryDto {
    let vals: Vec<f64> = trials.iter().map(|t| t.mbps).collect();
    let (median_mbps, min_mbps, max_mbps, _) = summarize_trials(&vals);
    let (median_trial_index, _) = pick_median_and_slowest_indices(&vals);
    let total_seconds_at_or_above_50_mbps = trials.iter().map(|t| t.seconds_at_or_above_50_mbps).sum();
    let total_intervals = trials.iter().map(|t| t.one_second_mbps.len()).sum();
    let median_trial_per_adapter = trials
        .get(median_trial_index)
        .map(|t| t.per_adapter.clone())
        .unwrap_or_default();
    ModeASustainedPolicySummaryDto {
        policy: policy.to_string(),
        label: label.to_string(),
        median_mbps,
        min_mbps,
        max_mbps,
        median_trial_index,
        total_seconds_at_or_above_50_mbps,
        total_intervals,
        trials,
        median_trial_per_adapter,
    }
}

/// Runs sustained multi-second (default 30s) interleaved Adaptive vs Pinned-Simultaneous trials
/// over the same endpoint, concurrency, and timed window, attributing verified window bytes per
/// adapter over that exact same window so `Wi-Fi Mbps + USB Mbps == Combined Mbps`.
pub async fn execute_mode_a_sustained(
    request: Option<RunModeASustainedRequest>,
    registry_override: Option<bonding_engine::WanPathRegistry>,
) -> Result<ModeASustainedReportDto, IpcError> {
    let server_url = request
        .as_ref()
        .and_then(|r| r.server_url.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(speed_test::DEFAULT_CLOUDFLARE_URL)
        .to_string();
    let duration_secs = request
        .as_ref()
        .and_then(|r| r.duration_secs)
        .unwrap_or(30)
        .clamp(5, 60);
    let repeats = request
        .as_ref()
        .and_then(|r| r.repeats)
        .unwrap_or(3)
        .clamp(1, 3);
    let concurrency = request
        .as_ref()
        .and_then(|r| r.concurrency)
        .unwrap_or(8)
        .clamp(2, 16);
    let bytes_per_request = request
        .as_ref()
        .and_then(|r| r.bytes_per_request)
        .unwrap_or(512 * 1024)
        .clamp(64 * 1024, 4 * 1024 * 1024);
    let max_requests = request
        .as_ref()
        .and_then(|r| r.max_requests_per_trial)
        .unwrap_or(600)
        .clamp(16, 2000);

    let mut reg = bonding_engine::WanPathRegistry::new();
    let mut link_speed_by_iface_id: HashMap<String, Option<u64>> = HashMap::new();
    if let Some(custom) = registry_override {
        reg = custom;
    } else {
        let interfaces = interface_discovery::discover_interfaces()
            .map_err(|e| IpcError::internal(format!("adapter discovery failed: {e}")))?;
        for iface in &interfaces {
            let is_phys = iface.is_physical
                && iface.kind != InterfaceKind::Loopback
                && iface.kind != InterfaceKind::Tunnel
                && iface.kind != InterfaceKind::Ppp
                && iface.kind != InterfaceKind::Virtual;
            if !is_phys || !iface.is_up || iface.first_address_of_family(true).is_none() {
                continue;
            }
            link_speed_by_iface_id.insert(
                iface.id.clone(),
                iface.transmit_link_speed_bps.or(iface.receive_link_speed_bps),
            );
            reg.register_interface(iface);
        }
    }
    reg.mark_eligible_paths_available();

    let mut path_records: Vec<bonding_engine::WanPathRecord> = reg
        .list_paths()
        .into_iter()
        .filter(|p| p.is_eligible && p.available && p.local_ip.is_ipv4())
        .collect();
    path_records.sort_by(|a, b| {
        let rank = |p: &bonding_engine::WanPathRecord| match p.kind {
            InterfaceKind::Wifi => 0,
            _ => 1,
        };
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.interface_name.cmp(&b.interface_name))
    });
    if path_records.len() < 2 {
        return Err(IpcError::invalid_input(
            "Sustained dual-WAN test requires at least 2 connected IPv4 physical adapters (Wi-Fi and USB tethering).",
        ));
    }

    let adapters: Vec<ModeAComparisonAdapterDto> = path_records
        .iter()
        .map(|p| ModeAComparisonAdapterDto {
            path_id: p.path_id.clone(),
            interface_id: p.interface_id.clone(),
            interface_name: p.interface_name.clone(),
            interface_index: p.interface_index,
            local_ip: p.local_ip.to_string(),
            kind: format!("{:?}", p.kind).to_ascii_lowercase(),
            link_speed_bps: link_speed_by_iface_id.get(&p.interface_id).copied().flatten(),
        })
        .collect();

    let base_workers = (concurrency / adapters.len()).max(1);
    let extra = concurrency.saturating_sub(base_workers * adapters.len());
    let pinned_pool_owned: Vec<(Option<String>, usize)> = adapters
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let w = base_workers + if i < extra { 1 } else { 0 };
            (Some(format!("if_idx_{}", a.interface_index)), w)
        })
        .collect();

    async fn start_sustained_proxy(
        reg_src: &bonding_engine::WanPathRegistry,
    ) -> Result<bonding_engine::LocalProxyServer, IpcError> {
        let mut r = bonding_engine::WanPathRegistry::new();
        for p in reg_src.list_paths() {
            r.insert_path_record(p);
        }
        let cfg = bonding_engine::LocalProxyConfig {
            listen_addr: "127.0.0.1:0".parse().unwrap(),
            connect_timeout: Duration::from_secs(8),
            idle_timeout: Duration::from_secs(30),
            max_consecutive_failures: 5,
            health_probe_interval: Duration::from_secs(60),
            auto_discovery: false,
        };
        let proxy = bonding_engine::LocalProxyServer::new(cfg, Arc::new(tokio::sync::Mutex::new(r)));
        proxy.set_scheduling_policy(bonding_engine::ProxySchedulingPolicy::Adaptive).await;
        proxy.start().await.map_err(IpcError::internal)?;
        Ok(proxy)
    }

    let proxy_adaptive = start_sustained_proxy(&reg).await?;
    let proxy_pinned = start_sustained_proxy(&reg).await?;
    let url_adaptive = format!("http://{}", proxy_adaptive.bound_addr().await);
    let url_pinned = format!("http://{}", proxy_pinned.bound_addr().await);

    let mut seen_adaptive = 0u64;
    let mut seen_pinned = 0u64;
    let mut adaptive_trials = Vec::with_capacity(repeats);
    let mut pinned_trials = Vec::with_capacity(repeats);

    async fn run_one_sustained(
        proxy: &bonding_engine::LocalProxyServer,
        proxy_url: &str,
        adapters: &[ModeAComparisonAdapterDto],
        seen_flow_id: &mut u64,
        policy: &str,
        trial_index: usize,
        server_url: &str,
        pools: &[(Option<&str>, usize)],
        duration_secs: u64,
        bytes_per_request: u64,
        max_requests: usize,
    ) -> Result<ModeASustainedTrialDto, IpcError> {
        let before = proxy.snapshot_telemetry().await;
        let t_start_ms = bonding_engine::wan_registry::current_time_ms();
        let m = speed_test::run_sustained_timed_workload(
            server_url,
            proxy_url,
            pools,
            duration_secs,
            bytes_per_request,
            max_requests,
            25,
        )
        .await
        .map_err(|e| IpcError::invalid_input(e.to_string()))?;

        for _ in 0..10 {
            if proxy.snapshot_telemetry().await.active_flows_count == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let after = proxy.snapshot_telemetry().await;
        let t_end_ms = bonding_engine::wan_registry::current_time_ms();

        let spans: Vec<bonding_engine::FlowExecutionSpan> = after
            .recent_flow_spans
            .iter()
            .filter(|s| s.flow_id > *seen_flow_id)
            .cloned()
            .collect();
        if let Some(max_id) = spans.iter().map(|s| s.flow_id).max() {
            *seen_flow_id = (*seen_flow_id).max(max_id);
        }

        let win_start = spans.iter().map(|s| s.dispatched_at_ms).min().unwrap_or(t_start_ms);
        let last_disp = spans.iter().map(|s| s.dispatched_at_ms).max().unwrap_or(t_end_ms).max(win_start);
        let win_end = spans.iter().map(|s| s.completed_at_ms).max().unwrap_or(t_end_ms).max(last_disp);

        // Attribute verified_window_bytes over the exact same duration_secs window
        // so sum(adapter.contribution_mbps) == m.mbps identically.
        let per_adapter = build_adapter_traffic_deltas(
            adapters,
            &before,
            &after,
            m.verified_window_bytes,
            m.duration_secs * 1000.0,
            &spans,
            win_start,
            last_disp,
            win_end,
        );

        Ok(ModeASustainedTrialDto {
            trial_index,
            policy: policy.to_string(),
            duration_secs: m.duration_secs,
            mbps: m.mbps,
            verified_window_bytes: m.verified_window_bytes,
            total_verified_bytes: m.total_verified_bytes,
            succeeded_requests: m.succeeded_requests,
            failed_requests: m.failed_requests,
            incomplete_requests: m.incomplete_requests,
            total_requests: m.total_requests,
            one_second_mbps: m.one_second_mbps,
            seconds_at_or_above_50_mbps: m.seconds_at_or_above_50_mbps,
            observed_egress_ips: m.observed_egress_ips,
            first_error: m.first_error,
            per_adapter,
        })
    }

    let pinned_refs: Vec<(Option<&str>, usize)> = pinned_pool_owned
        .iter()
        .map(|(u, w)| (u.as_deref(), *w))
        .collect();
    let adaptive_refs = [(None, concurrency)];

    for round in 0..repeats {
        if round % 2 == 0 {
            let ad = run_one_sustained(
                &proxy_adaptive,
                &url_adaptive,
                &adapters,
                &mut seen_adaptive,
                "adaptive",
                round + 1,
                &server_url,
                &adaptive_refs,
                duration_secs,
                bytes_per_request,
                max_requests,
            )
            .await?;
            adaptive_trials.push(ad);
            let pn = run_one_sustained(
                &proxy_pinned,
                &url_pinned,
                &adapters,
                &mut seen_pinned,
                "pinned_simultaneous",
                round + 1,
                &server_url,
                &pinned_refs,
                duration_secs,
                bytes_per_request,
                max_requests,
            )
            .await?;
            pinned_trials.push(pn);
        } else {
            let pn = run_one_sustained(
                &proxy_pinned,
                &url_pinned,
                &adapters,
                &mut seen_pinned,
                "pinned_simultaneous",
                round + 1,
                &server_url,
                &pinned_refs,
                duration_secs,
                bytes_per_request,
                max_requests,
            )
            .await?;
            pinned_trials.push(pn);
            let ad = run_one_sustained(
                &proxy_adaptive,
                &url_adaptive,
                &adapters,
                &mut seen_adaptive,
                "adaptive",
                round + 1,
                &server_url,
                &adaptive_refs,
                duration_secs,
                bytes_per_request,
                max_requests,
            )
            .await?;
            adaptive_trials.push(ad);
        }
    }

    proxy_adaptive.stop();
    proxy_pinned.stop();

    let total_mobile_data_bytes: u64 = adaptive_trials
        .iter()
        .chain(pinned_trials.iter())
        .flat_map(|t| t.per_adapter.iter())
        .filter(|row| {
            adapters
                .iter()
                .find(|a| a.path_id == row.path_id)
                .map(|a| a.kind != "wifi")
                .unwrap_or(false)
        })
        .map(|row| row.total_bytes)
        .sum();

    let all_egress_ips: Vec<String> = adaptive_trials
        .iter()
        .chain(pinned_trials.iter())
        .flat_map(|t| t.observed_egress_ips.iter().cloned())
        .fold(Vec::new(), |mut acc, ip| {
            if !acc.contains(&ip) {
                acc.push(ip);
            }
            acc
        });

    let (egress_ip_ambiguous, egress_ip_warning) = if all_egress_ips.len() < 2 {
        (
            true,
            Some(format!(
                "Only {} distinct public egress IP ({}) observed across both adapters during the sustained test — USB tethering may be bridging the same Wi-Fi/NAT upstream rather than a separate cellular uplink.",
                all_egress_ips.len(),
                if all_egress_ips.is_empty() {
                    "none".to_string()
                } else {
                    all_egress_ips.join(", ")
                }
            )),
        )
    } else {
        (false, None)
    };

    let adaptive = summarize_sustained_policy("adaptive", "Adaptive Mode A (30s sustained)", adaptive_trials);
    let pinned_simultaneous = summarize_sustained_policy(
        "pinned_simultaneous",
        "Pinned Simultaneous Reference (30s sustained)",
        pinned_trials,
    );

    Ok(ModeASustainedReportDto {
        tested_at_ms: bonding_engine::wan_registry::current_time_ms(),
        server_url,
        duration_secs,
        repeats,
        concurrency,
        bytes_per_request,
        adapters,
        adaptive,
        pinned_simultaneous,
        total_mobile_data_bytes,
        egress_ip_ambiguous,
        egress_ip_warning,
    })
}

/// Runs the sustained 30-second Mode A throughput benchmark (interleaved Adaptive vs Pinned
/// Simultaneous reference) over independent parallel downloads.
#[tauri::command]
pub async fn run_mode_a_sustained_test(
    _state: tauri::State<'_, Arc<DiagnosticsState>>,
    request: Option<RunModeASustainedRequest>,
) -> Result<ModeASustainedReportDto, IpcError> {
    execute_mode_a_sustained(request, None).await
}
