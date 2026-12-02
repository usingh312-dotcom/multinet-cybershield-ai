//! Connection and Session Manager for MultiNet Bonding Core.
//!
//! Enforces the explicit 10-state connection state machine:
//! DISCONNECTED -> DISCOVERING -> CONNECTING -> AUTHENTICATING -> CONNECTED
//! -> DEGRADED -> FAILING_OVER -> RECOVERING -> STOPPING -> ERROR.
//!
//! Rule: Never report CONNECTED merely because a virtual adapter exists.
//! CONNECTED strictly requires a verified, authenticated session with the relay.

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Instant;
use uuid::Uuid;

use crate::wan_registry::{WanPathId, WanPathRegistry};

/// Explicit connection states for the bonding session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectionState {
    Disconnected,
    Discovering,
    Connecting,
    Authenticating,
    Connected,
    Degraded,
    FailingOver,
    Recovering,
    Stopping,
    Error,
}

impl ConnectionState {
    pub fn is_active(&self) -> bool {
        matches!(
            self,
            ConnectionState::Connected
                | ConnectionState::Degraded
                | ConnectionState::FailingOver
                | ConnectionState::Recovering
        )
    }
}

/// Dynamic scheduling strategies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SchedulingStrategy {
    #[default]
    WeightedAggregation,
    Failover,
    LatencyOptimized,
    CostAware,
}

/// Configuration used to establish a bonding session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BondingSessionConfig {
    /// Remote relay UDP endpoint (e.g. "203.0.113.10:51820").
    pub relay_endpoint: SocketAddr,
    /// 32-byte shared session authentication key.
    pub session_key: [u8; 32],
    /// Configured scheduling strategy.
    pub strategy: SchedulingStrategy,
    /// Optional whitelist of path IDs to include (empty = all eligible).
    pub selected_paths: Vec<WanPathId>,
}

/// A logged failover or state transition event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FailoverEvent {
    pub timestamp_ms: u64,
    pub from_state: ConnectionState,
    pub to_state: ConnectionState,
    pub trigger_path_id: Option<WanPathId>,
    pub reason: String,
}

/// Telemetry snapshot for the active session.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BondingSessionStatus {
    pub state: ConnectionState,
    pub session_id: Option<Uuid>,
    pub relay_endpoint: Option<SocketAddr>,
    pub strategy: SchedulingStrategy,
    pub active_paths_count: usize,
    pub total_tx_bytes: u64,
    pub total_rx_bytes: u64,
    pub aggregated_throughput_bps: f64,
    pub uptime_seconds: u64,
    pub last_event: Option<FailoverEvent>,
}

/// Central manager orchestrating bonding connection lifecycle and safety.
pub struct ConnectionManager {
    state: ConnectionState,
    session_id: Option<Uuid>,
    config: Option<BondingSessionConfig>,
    registry: WanPathRegistry,
    started_at: Option<Instant>,
    events: Vec<FailoverEvent>,
    total_tx: u64,
    total_rx: u64,
    last_rate_calc: Option<(Instant, u64)>,
    current_throughput_bps: f64,
}

impl Default for ConnectionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionManager {
    pub fn new() -> Self {
        Self {
            state: ConnectionState::Disconnected,
            session_id: None,
            config: None,
            registry: WanPathRegistry::new(),
            started_at: None,
            events: Vec::new(),
            total_tx: 0,
            total_rx: 0,
            last_rate_calc: None,
            current_throughput_bps: 0.0,
        }
    }

    pub fn state(&self) -> ConnectionState {
        self.state
    }

    pub fn session_id(&self) -> Option<Uuid> {
        self.session_id
    }

    pub fn registry(&self) -> &WanPathRegistry {
        &self.registry
    }

    pub fn registry_mut(&mut self) -> &mut WanPathRegistry {
        &mut self.registry
    }

    /// Transitions the connection to a new state and logs the event.
    pub fn transition(
        &mut self,
        new_state: ConnectionState,
        trigger_path: Option<WanPathId>,
        reason: String,
        now_ms: u64,
    ) {
        if self.state == new_state {
            return;
        }
        let event = FailoverEvent {
            timestamp_ms: now_ms,
            from_state: self.state,
            to_state: new_state,
            trigger_path_id: trigger_path,
            reason,
        };
        self.events.push(event);
        self.state = new_state;
    }

    /// Initiates the bonding connection sequence.
    pub fn start_bonding(
        &mut self,
        config: BondingSessionConfig,
        now_ms: u64,
    ) -> Result<Uuid, String> {
        if self.state.is_active() {
            return Err("bonding session already running".into());
        }

        let session_id = Uuid::new_v4();
        self.session_id = Some(session_id);
        self.config = Some(config);
        self.started_at = Some(Instant::now());

        self.transition(
            ConnectionState::Discovering,
            None,
            "starting WAN path discovery".into(),
            now_ms,
        );

        Ok(session_id)
    }

    /// Signals that paths have been discovered and UDP sockets are connecting.
    pub fn notify_connecting(&mut self, now_ms: u64) {
        if self.state == ConnectionState::Discovering && self.session_id.is_some() {
            self.transition(
                ConnectionState::Connecting,
                None,
                "connecting to relay endpoint".into(),
                now_ms,
            );
        }
    }

    /// Signals that UDP packets have reached relay and HMAC authentication is underway.
    pub fn notify_authenticating(&mut self, now_ms: u64) {
        if self.state == ConnectionState::Connecting && self.session_id.is_some() {
            self.transition(
                ConnectionState::Authenticating,
                None,
                "authenticating session token with relay".into(),
                now_ms,
            );
        }
    }

    /// Signals that authentication succeeded and at least one path is verified.
    pub fn notify_authenticated(&mut self, now_ms: u64) {
        if self.state == ConnectionState::Authenticating && self.session_id.is_some() {
            self.transition(
                ConnectionState::Connected,
                None,
                "session authenticated; tunnel established".into(),
                now_ms,
            );
        }
    }

    /// Signals that authentication succeeded for a specific expected session.
    /// Rejects late or stale asynchronous connection callbacks if the session was cancelled/stopped.
    pub fn notify_authenticated_for_session(
        &mut self,
        expected_session_id: Uuid,
        now_ms: u64,
    ) -> bool {
        if self.state == ConnectionState::Authenticating
            && self.session_id == Some(expected_session_id)
        {
            self.transition(
                ConnectionState::Connected,
                None,
                "session authenticated; tunnel established".into(),
                now_ms,
            );
            true
        } else {
            false
        }
    }

    /// Gracefully tears down the bonding session and routes.
    pub fn stop_bonding(&mut self, now_ms: u64) {
        if self.state == ConnectionState::Disconnected {
            return;
        }

        self.transition(
            ConnectionState::Stopping,
            None,
            "user requested disconnect; tearing down routes".into(),
            now_ms,
        );

        self.session_id = None;
        self.config = None;
        self.started_at = None;
        self.current_throughput_bps = 0.0;

        self.transition(
            ConnectionState::Disconnected,
            None,
            "bonding stopped; pristine routes restored".into(),
            now_ms,
        );
    }

    /// Updates byte counters and recalculates rolling throughput.
    pub fn record_traffic(&mut self, tx: usize, rx: usize) {
        self.total_tx = self.total_tx.saturating_add(tx as u64);
        self.total_rx = self.total_rx.saturating_add(rx as u64);

        let now = Instant::now();
        if let Some((prev_time, prev_bytes)) = self.last_rate_calc {
            let elapsed = now.duration_since(prev_time).as_secs_f64();
            if elapsed >= 0.5 {
                let current_total = self.total_tx + self.total_rx;
                let delta_bytes = current_total.saturating_sub(prev_bytes);
                self.current_throughput_bps = (delta_bytes as f64 * 8.0) / elapsed;
                self.last_rate_calc = Some((now, current_total));
            }
        } else {
            self.last_rate_calc = Some((now, self.total_tx + self.total_rx));
        }
    }

    /// Directly overrides the rolling throughput with an authoritative live sample (e.g. from GetIfTable2).
    pub fn set_current_throughput_bps(&mut self, bps: f64) {
        self.current_throughput_bps = bps;
    }

    /// Produces an authoritative status snapshot.
    pub fn status_snapshot(&self) -> BondingSessionStatus {
        let is_active = self.state.is_active();
        let uptime = if is_active {
            self.started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0)
        } else {
            0
        };
        let throughput = if is_active {
            self.current_throughput_bps
        } else {
            0.0
        };
        let active_paths = if is_active {
            self.registry.healthy_paths().len()
        } else {
            0
        };

        BondingSessionStatus {
            state: self.state,
            session_id: if is_active { self.session_id } else { None },
            relay_endpoint: self.config.as_ref().map(|c| c.relay_endpoint),
            strategy: self.config.as_ref().map(|c| c.strategy).unwrap_or_default(),
            active_paths_count: active_paths,
            total_tx_bytes: self.total_tx,
            total_rx_bytes: self.total_rx,
            aggregated_throughput_bps: throughput,
            uptime_seconds: uptime,
            last_event: self.events.last().cloned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_transitions_follow_strict_order() {
        let mut mgr = ConnectionManager::new();
        assert_eq!(mgr.state(), ConnectionState::Disconnected);

        let cfg = BondingSessionConfig {
            relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
            session_key: [0x55u8; 32],
            strategy: SchedulingStrategy::WeightedAggregation,
            selected_paths: vec![],
        };

        mgr.start_bonding(cfg, 100).unwrap();
        assert_eq!(mgr.state(), ConnectionState::Discovering);

        mgr.notify_connecting(150);
        assert_eq!(mgr.state(), ConnectionState::Connecting);

        mgr.notify_authenticating(200);
        assert_eq!(mgr.state(), ConnectionState::Authenticating);

        mgr.notify_authenticated(250);
        assert_eq!(mgr.state(), ConnectionState::Connected);
        assert!(mgr.state().is_active());

        mgr.stop_bonding(300);
        assert_eq!(mgr.state(), ConnectionState::Disconnected);
    }

    #[test]
    fn cannot_start_already_active_session() {
        let mut mgr = ConnectionManager::new();
        let cfg = BondingSessionConfig {
            relay_endpoint: "127.0.0.1:51820".parse().unwrap(),
            session_key: [0x55u8; 32],
            strategy: SchedulingStrategy::Failover,
            selected_paths: vec![],
        };
        mgr.start_bonding(cfg.clone(), 100).unwrap();
        mgr.notify_connecting(150);
        mgr.notify_authenticating(200);
        mgr.notify_authenticated(250);

        assert!(mgr.start_bonding(cfg, 300).is_err());
    }

    #[test]
    fn disconnected_tunnel_snapshot_has_zero_metrics() {
        let mgr = ConnectionManager::new();
        assert_eq!(mgr.state(), ConnectionState::Disconnected);
        let snap = mgr.status_snapshot();
        assert_eq!(snap.active_paths_count, 0);
        assert_eq!(snap.aggregated_throughput_bps, 0.0);
        assert_eq!(snap.uptime_seconds, 0);
        assert!(snap.session_id.is_none());
    }

    #[test]
    fn physically_up_adapter_with_no_bonding_session() {
        use network_core::{InterfaceKind, NetworkInterface, OperationalStatus};

        let mut mgr = ConnectionManager::new();
        let iface = NetworkInterface {
            id: "{11111111-2222-3333-4444-555555555555}".into(),
            name: "Ethernet 2".into(),
            description: "Remote NDIS".into(),
            kind: InterfaceKind::Ethernet,
            if_type: 6,
            is_up: true,
            operational_status: OperationalStatus::Up,
            interface_index: 43,
            ipv6_interface_index: 43,
            addresses: vec!["10.47.194.54".parse().unwrap()],
            gateways: vec!["10.47.194.126".parse().unwrap()],
            mac_address: Some("F6:7F:43:7A:FE:06".into()),
            mtu: Some(1500),
            transmit_link_speed_bps: Some(426_000_000),
            receive_link_speed_bps: Some(426_000_000),
            is_physical: true,
            ipv4_metric: Some(25),
            is_default_route: true,
        };
        mgr.registry_mut().register_interface(&iface);

        // Tunnel is disconnected
        assert_eq!(mgr.state(), ConnectionState::Disconnected);
        let snap = mgr.status_snapshot();
        assert_eq!(
            snap.active_paths_count, 0,
            "No active paths when disconnected"
        );
        assert_eq!(snap.aggregated_throughput_bps, 0.0);
        assert_eq!(snap.uptime_seconds, 0);

        // Adapter is eligible in registry
        let paths = mgr.registry().list_paths();
        assert_eq!(paths.len(), 1);
        assert!(paths[0].is_eligible);
        assert_eq!(
            paths[0].state,
            crate::wan_registry::PathHealth::Disconnected
        );
    }
}
