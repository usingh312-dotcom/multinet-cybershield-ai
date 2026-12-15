//! WAN Path Registry for MultiNet CyberShield AI.
//!
//! Maintains stable path identifiers, physical interface bindings, real-time
//! health metrics, and state transitions across all candidate physical WAN paths.

use network_core::{InterfaceKind, NetworkInterface};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

pub use crate::path_manager::PathHealth;

/// User-selected connection policy for a WAN interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum WanPolicy {
    /// Active primary path; carries traffic according to measured performance.
    Primary,
    /// Active secondary path; aggregates alongside primary paths.
    Secondary,
    /// Standby backup path; activated only when all primary and secondary paths fail.
    Backup,
    /// Never used for bonding traffic under any condition.
    Never,
}

impl Default for WanPolicy {
    fn default() -> Self {
        WanPolicy::Primary
    }
}

/// Stable identifier for a physical WAN path (e.g. "wan-eth-0", "wan-wifi-1").
pub type WanPathId = String;

/// A physical WAN path candidate with complete live telemetry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WanPathRecord {
    /// Stable path identifier.
    pub path_id: WanPathId,
    /// Operating system interface identifier (GUID or adapter name).
    pub interface_id: String,
    /// Human-readable interface friendly name.
    pub interface_name: String,
    /// Physical MAC address when reported by driver.
    pub mac_address: Option<String>,
    /// Interface classification (Ethernet, Wifi, etc.).
    pub kind: InterfaceKind,
    /// Primary local unicast IP bound to this WAN.
    pub local_ip: IpAddr,
    /// Default gateway IP for this interface, if discovered.
    pub gateway_ip: Option<IpAddr>,
    /// Configured MTU for this path.
    pub mtu: usize,
    /// Current health state (Connecting, Authenticated, Healthy, Degraded, Unhealthy, Disconnected).
    pub state: PathHealth,
    /// Whether this path is actively available for traffic scheduling.
    pub available: bool,
    /// Measured round-trip latency in milliseconds.
    pub rtt_ms: f64,
    /// Exponential moving average of packet loss percentage (0.0 - 100.0).
    pub loss_pct: f64,
    /// Measured latency jitter in milliseconds.
    pub jitter_ms: f64,
    /// Estimated transmission capacity / goodput in bits per second.
    pub estimated_bandwidth_bps: f64,
    /// Unix timestamp in milliseconds of the last successful health probe.
    pub last_health_check_ms: u64,
    /// Number of consecutive probe timeouts or transmission failures.
    pub consecutive_failures: u32,
    /// Path-specific error description, if any.
    pub last_error: Option<String>,
    /// Total bytes transmitted over this path.
    pub tx_bytes: u64,
    /// Total bytes acknowledged over this path.
    pub acked_bytes: u64,
    /// Stable platform adapter GUID.
    pub adapter_guid: String,
    /// Platform IPv4 interface index.
    pub interface_index: u32,
    /// Source IP/port as observed remotely by the relay server.
    pub relay_observed_ip: Option<SocketAddr>,
    /// Whether this path has authenticated successfully with the relay.
    pub authenticated: bool,
    /// Whether the remote relay is reachable from this path.
    pub relay_reachable: bool,
    /// Whether this interface meets physical multi-WAN bonding prerequisites.
    pub is_eligible: bool,
    /// User-configured connection policy (Primary, Secondary, Backup, Never).
    #[serde(default)]
    pub policy: WanPolicy,
    /// Whether this connection is marked as metered (e.g. mobile cellular / limited hotspot).
    #[serde(default)]
    pub is_metered: bool,
    /// Optional user-defined data limit in bytes (e.g. 5GB monthly limit).
    #[serde(default)]
    pub data_limit_bytes: Option<u64>,
    /// Cumulative data consumed on this interface under current accounting window.
    #[serde(default)]
    pub data_used_bytes: u64,
    /// Whether the user-configured data limit has been reached, triggering automatic exclusion.
    #[serde(default)]
    pub data_limit_reached: bool,
}

impl WanPathRecord {
    pub fn is_healthy(&self) -> bool {
        self.available && self.state.usable()
    }

    /// True when this path is healthy, allowed by policy, and has not exceeded its data limit.
    pub fn can_schedule(&self) -> bool {
        self.is_healthy() && self.policy != WanPolicy::Never && !self.data_limit_reached
    }

    /// Records transmitted or received data bytes against this path's data limit.
    pub fn record_data_usage(&mut self, bytes: u64) {
        self.data_used_bytes = self.data_used_bytes.saturating_add(bytes);
        if let Some(limit) = self.data_limit_bytes {
            if self.data_used_bytes >= limit {
                self.data_limit_reached = true;
            }
        }
    }

    pub fn last_heartbeat(&self) -> u64 {
        self.last_health_check_ms
    }
}

/// Registry managing all discovered and registered physical WAN paths.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct WanPathRegistry {
    paths: HashMap<WanPathId, WanPathRecord>,
}

impl WanPathRegistry {
    pub fn new() -> Self {
        Self {
            paths: HashMap::new(),
        }
    }

    /// Generates a stable, reproducible path identifier for a physical interface.
    pub fn make_path_id(interface: &NetworkInterface, ip: &IpAddr) -> WanPathId {
        let prefix = match interface.kind {
            InterfaceKind::Ethernet => "wan-eth",
            InterfaceKind::Wifi => "wan-wifi",
            _ => "wan-net",
        };
        // Use MAC or interface index for stable naming
        if let Some(ref mac) = interface.mac_address {
            let clean_mac = mac.replace(':', "").to_ascii_lowercase();
            format!("{prefix}-{clean_mac}")
        } else {
            let ip_str = ip.to_string().replace('.', "-").replace(':', "-");
            format!("{prefix}-{}-{}", interface.interface_index, ip_str)
        }
    }

    /// Registers a physical network interface into the registry.
    /// Virtual, loopback, or down interfaces are safely ignored.
    pub fn register_interface(&mut self, iface: &NetworkInterface) -> Option<WanPathId> {
        let empty = HashMap::new();
        self.register_interface_with_classification(iface, None, &empty)
    }

    /// Registers a physical interface while applying real OS metered flags, classified adapter
    /// category defaults, and per-interface user overrides.
    pub fn register_interface_with_classification(
        &mut self,
        iface: &NetworkInterface,
        os_metered: Option<bool>,
        metered_overrides: &HashMap<String, bool>,
    ) -> Option<WanPathId> {
        let meta = interface_discovery::classify_network_interface(iface, None, os_metered, None);
        self.register_interface_with_metadata(iface, meta.category, os_metered, metered_overrides)
    }

    /// Registers a physical interface using its pre-classified `AdapterCategory` (preserving
    /// NDIS physical medium hints), OS metered cost flag, and per-interface user overrides.
    pub fn register_interface_with_metadata(
        &mut self,
        iface: &NetworkInterface,
        category: network_core::AdapterCategory,
        os_metered: Option<bool>,
        metered_overrides: &HashMap<String, bool>,
    ) -> Option<WanPathId> {
        if !iface.is_eligible_for_bonding() || category.is_excluded() {
            return None;
        }

        // Prefer IPv4 for WAN path binding; fall back to IPv6
        let local_ip = iface
            .first_address_of_family(true)
            .or_else(|| iface.first_address_of_family(false))?;

        let path_id = Self::make_path_id(iface, &local_ip);
        let user_override = metered_overrides.get(&iface.id).copied();
        let resolved_metered =
            interface_discovery::resolve_metered_status(category, os_metered, user_override)
                .is_metered;

        // Prefer IPv4 gateway if available to avoid showing fe80:: link-local gateways
        let gateway_ip = iface
            .gateways
            .iter()
            .find(|g| g.is_ipv4())
            .or_else(|| iface.gateways.first())
            .copied();
        let mtu = iface.mtu.unwrap_or(1500) as usize;

        if let Some(existing) = self.paths.get_mut(&path_id) {
            existing.local_ip = local_ip;
            existing.gateway_ip = gateway_ip;
            existing.mtu = mtu;
            existing.interface_name = iface.name.clone();
            existing.interface_index = iface.interface_index;
            existing.adapter_guid = iface.id.clone();
            existing.mac_address = iface.mac_address.clone();
            existing.kind = iface.kind;
            existing.is_eligible = iface.is_eligible_for_bonding();
            existing.is_metered = resolved_metered;
            if let Some(speed) = iface.transmit_link_speed_bps {
                existing.estimated_bandwidth_bps = speed as f64;
            }
            return Some(path_id);
        }

        let record = WanPathRecord {
            path_id: path_id.clone(),
            interface_id: iface.id.clone(),
            interface_name: iface.name.clone(),
            mac_address: iface.mac_address.clone(),
            kind: iface.kind,
            local_ip,
            gateway_ip,
            mtu,
            state: PathHealth::Disconnected,
            available: false,
            rtt_ms: 0.0,
            loss_pct: 0.0,
            jitter_ms: 0.0,
            estimated_bandwidth_bps: iface.transmit_link_speed_bps.unwrap_or(10_000_000) as f64,
            last_health_check_ms: 0,
            consecutive_failures: 0,
            last_error: None,
            tx_bytes: 0,
            acked_bytes: 0,
            adapter_guid: iface.id.clone(),
            interface_index: iface.interface_index,
            relay_observed_ip: None,
            authenticated: false,
            relay_reachable: false,
            is_eligible: iface.is_eligible_for_bonding(),
            policy: WanPolicy::Primary,
            is_metered: resolved_metered,
            data_limit_bytes: None,
            data_used_bytes: 0,
            data_limit_reached: false,
        };

        self.paths.insert(path_id.clone(), record);
        Some(path_id)
    }

    /// Updates `is_metered` across all registered paths belonging to `interface_id`.
    pub fn set_interface_metered(&mut self, interface_id: &str, metered: bool) -> bool {
        let mut updated = false;
        for p in self.paths.values_mut() {
            if p.interface_id == interface_id {
                p.is_metered = metered;
                updated = true;
            }
        }
        updated
    }

    /// Directly inserts or replaces a WAN path record (e.g. for testing or manual configuration).
    pub fn insert_path_record(&mut self, record: WanPathRecord) {
        self.paths.insert(record.path_id.clone(), record);
    }

    /// Prunes paths whose physical interface is no longer present in the discovered interfaces
    /// or whose assigned local IP address is no longer valid.
    pub fn prune_stale_interfaces(&mut self, current_interfaces: &[NetworkInterface]) {
        let valid_ifaces: Vec<&NetworkInterface> = current_interfaces
            .iter()
            .filter(|i| i.is_eligible_for_bonding())
            .collect();
        self.paths.retain(|_, p| {
            if let Some(iface) = valid_ifaces.iter().find(|i| i.id == p.interface_id) {
                iface.addresses.contains(&p.local_ip)
            } else {
                false
            }
        });
    }

    /// Marks all physically eligible paths with valid local IP addresses as available
    /// for local proxy traffic routing (Mode A - Direct Local Multi-WAN).
    pub fn mark_eligible_paths_available(&mut self) {
        for path in self.paths.values_mut() {
            if path.is_eligible && (path.gateway_ip.is_some() || path.local_ip.is_ipv4()) {
                path.available = true;
                if path.state == PathHealth::Disconnected {
                    path.state = PathHealth::Healthy;
                }
            }
        }
    }

    pub fn update_path_probe(
        &mut self,
        path_id: &str,
        rtt_ms: f64,
        loss_pct: f64,
        jitter_ms: f64,
        relay_observed_ip: Option<SocketAddr>,
        authenticated: bool,
    ) {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.rtt_ms = rtt_ms;
            p.loss_pct = loss_pct;
            p.jitter_ms = jitter_ms;
            p.relay_observed_ip = relay_observed_ip;
            p.authenticated = authenticated;
            p.relay_reachable = true;
            p.last_health_check_ms = current_time_ms();
            p.consecutive_failures = 0;
            p.last_error = None;
            p.available = true;
            if authenticated {
                if loss_pct > 25.0 || rtt_ms > 350.0 {
                    p.state = PathHealth::Degraded;
                } else {
                    p.state = PathHealth::Healthy;
                }
            } else {
                p.state = PathHealth::Unhealthy;
            }
        }
    }

    pub fn get_path(&self, path_id: &str) -> Option<&WanPathRecord> {
        self.paths.get(path_id)
    }

    pub fn get_path_mut(&mut self, path_id: &str) -> Option<&mut WanPathRecord> {
        self.paths.get_mut(path_id)
    }

    pub fn find_by_interface_index(&self, if_index: u32) -> Option<&WanPathRecord> {
        self.paths.values().find(|p| p.interface_index == if_index)
    }

    pub fn find_by_interface_index_mut(&mut self, if_index: u32) -> Option<&mut WanPathRecord> {
        self.paths.values_mut().find(|p| p.interface_index == if_index)
    }

    pub fn list_paths(&self) -> Vec<WanPathRecord> {
        let mut list: Vec<_> = self.paths.values().cloned().collect();
        list.sort_by(|a, b| a.path_id.cmp(&b.path_id));
        list
    }

    pub fn healthy_paths(&self) -> Vec<WanPathRecord> {
        self.list_paths()
            .into_iter()
            .filter(|p| p.is_healthy())
            .collect()
    }

    /// Returns all paths eligible for traffic scheduling according to health, policy, and data limits.
    pub fn schedulable_paths(&self) -> Vec<WanPathRecord> {
        self.list_paths()
            .into_iter()
            .filter(|p| p.can_schedule())
            .collect()
    }

    /// Sets the user-configured connection policy for a specific WAN path.
    pub fn set_path_policy(&mut self, path_id: &str, policy: WanPolicy) -> bool {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.policy = policy;
            true
        } else {
            false
        }
    }

    /// Sets data limit and metering configuration for a specific WAN path.
    pub fn set_path_data_limit(
        &mut self,
        path_id: &str,
        limit_bytes: Option<u64>,
        metered: bool,
    ) -> bool {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.data_limit_bytes = limit_bytes;
            p.is_metered = metered;
            if let Some(limit) = limit_bytes {
                p.data_limit_reached = p.data_used_bytes >= limit;
            } else {
                p.data_limit_reached = false;
            }
            true
        } else {
            false
        }
    }

    /// Records traffic usage against a path's data limit, automatically excluding it if limit is reached.
    pub fn record_path_traffic(&mut self, path_id: &str, bytes: u64) {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.record_data_usage(bytes);
        }
    }

    /// Records the result of an independent connectivity probe for a path.
    pub fn record_probe_success(
        &mut self,
        path_id: &str,
        rtt_ms: f64,
        now_ms: u64,
    ) -> Result<(), &'static str> {
        let path = self.paths.get_mut(path_id).ok_or("path not found")?;

        let old_rtt = path.rtt_ms;
        let delta_jitter = if old_rtt > 0.0 {
            (rtt_ms - old_rtt).abs()
        } else {
            0.0
        };

        // Exponential moving average: 80% old, 20% new
        path.rtt_ms = if old_rtt > 0.0 {
            old_rtt * 0.8 + rtt_ms * 0.2
        } else {
            rtt_ms
        };

        path.jitter_ms = if path.jitter_ms > 0.0 {
            path.jitter_ms * 0.8 + delta_jitter * 0.2
        } else {
            delta_jitter
        };

        // Loss decays toward 0% on successful probes
        path.loss_pct *= 0.8;
        path.consecutive_failures = 0;
        path.last_health_check_ms = now_ms;
        path.last_error = None;
        path.available = true;

        // Health state transition based on real measured telemetry
        path.state = if path.loss_pct > 20.0 || path.rtt_ms > 350.0 {
            PathHealth::Unhealthy
        } else if path.loss_pct > 5.0 || path.rtt_ms > 120.0 {
            PathHealth::Degraded
        } else {
            PathHealth::Connected
        };

        Ok(())
    }

    /// Records a probe failure or timeout on a path.
    pub fn record_probe_failure(
        &mut self,
        path_id: &str,
        error: String,
    ) -> Result<(), &'static str> {
        let path = self.paths.get_mut(path_id).ok_or("path not found")?;

        path.consecutive_failures = path.consecutive_failures.saturating_add(1);
        path.last_error = Some(error);

        // Exponential loss increase on failure
        path.loss_pct = (path.loss_pct * 0.8 + 20.0).min(100.0);

        if path.consecutive_failures >= 3 {
            path.state = PathHealth::Disconnected;
            path.available = false;
        } else if path.consecutive_failures >= 2 {
            path.state = PathHealth::Unhealthy;
        } else {
            path.state = PathHealth::Degraded;
        }

        Ok(())
    }

    /// Records transmission bytes on a path.
    pub fn record_tx(&mut self, path_id: &str, bytes: usize) {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.tx_bytes = p.tx_bytes.saturating_add(bytes as u64);
        }
    }

    /// Records acknowledged bytes and updates estimated bandwidth.
    pub fn record_ack(&mut self, path_id: &str, bytes: usize, goodput_bps: f64) {
        if let Some(p) = self.paths.get_mut(path_id) {
            p.acked_bytes = p.acked_bytes.saturating_add(bytes as u64);
            if goodput_bps > 0.0 {
                p.estimated_bandwidth_bps = goodput_bps;
            }
        }
    }

    pub fn remove_path(&mut self, path_id: &str) -> bool {
        self.paths.remove(path_id).is_some()
    }
}

pub fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use network_core::OperationalStatus;

    fn mock_iface(
        id: &str,
        name: &str,
        kind: InterfaceKind,
        is_physical: bool,
        ip: IpAddr,
    ) -> NetworkInterface {
        NetworkInterface {
            id: id.into(),
            name: name.into(),
            description: "Adapter".into(),
            kind,
            if_type: 6,
            is_up: true,
            operational_status: OperationalStatus::Up,
            interface_index: 10,
            ipv6_interface_index: 10,
            addresses: vec![ip],
            gateways: vec!["192.168.1.1".parse().unwrap()],
            mac_address: Some("00:11:22:33:44:55".into()),
            mtu: Some(1500),
            transmit_link_speed_bps: Some(1_000_000_000),
            receive_link_speed_bps: Some(1_000_000_000),
            is_physical,
            ipv4_metric: Some(25),
            is_default_route: false,
        }
    }

    #[test]
    fn register_physical_adapter_succeeds() {
        let mut reg = WanPathRegistry::new();
        let iface = mock_iface(
            "guid-1",
            "Ethernet 1",
            InterfaceKind::Ethernet,
            true,
            "192.168.1.50".parse().unwrap(),
        );
        let pid = reg
            .register_interface(&iface)
            .expect("physical iface must register");
        assert!(pid.contains("wan-eth"));

        let p = reg.get_path(&pid).unwrap();
        assert_eq!(p.interface_name, "Ethernet 1");
        assert_eq!(p.state, PathHealth::Disconnected);
        assert!(!p.available);
    }

    #[test]
    fn virtual_adapter_rejected_from_registry() {
        let mut reg = WanPathRegistry::new();
        let virt = mock_iface(
            "guid-v",
            "vEthernet",
            InterfaceKind::Ethernet,
            false,
            "10.0.0.2".parse().unwrap(),
        );
        assert!(reg.register_interface(&virt).is_none());
    }

    #[test]
    fn probe_success_transitions_health_and_calculates_rtt() {
        let mut reg = WanPathRegistry::new();
        let iface = mock_iface(
            "guid-1",
            "Wi-Fi",
            InterfaceKind::Wifi,
            true,
            "192.168.2.100".parse().unwrap(),
        );
        let pid = reg.register_interface(&iface).unwrap();

        reg.record_probe_success(&pid, 24.5, 1000).unwrap();
        let p = reg.get_path(&pid).unwrap();
        assert_eq!(p.state, PathHealth::Connected);
        assert!(p.available);
        assert!((p.rtt_ms - 24.5).abs() < 0.01);
    }

    #[test]
    fn consecutive_failures_disconnect_path() {
        let mut reg = WanPathRegistry::new();
        let iface = mock_iface(
            "guid-1",
            "Ethernet",
            InterfaceKind::Ethernet,
            true,
            "192.168.1.50".parse().unwrap(),
        );
        let pid = reg.register_interface(&iface).unwrap();

        reg.record_probe_success(&pid, 10.0, 1000).unwrap();
        assert!(reg.get_path(&pid).unwrap().is_healthy());

        reg.record_probe_failure(&pid, "timeout 1".into()).unwrap();
        assert_eq!(reg.get_path(&pid).unwrap().state, PathHealth::Degraded);

        reg.record_probe_failure(&pid, "timeout 2".into()).unwrap();
        assert_eq!(reg.get_path(&pid).unwrap().state, PathHealth::Unhealthy);

        reg.record_probe_failure(&pid, "timeout 3".into()).unwrap();
        let p = reg.get_path(&pid).unwrap();
        assert_eq!(p.state, PathHealth::Disconnected);
        assert!(!p.available);
    }

    #[test]
    fn prune_stale_interfaces_removes_unplugged_adapters() {
        let mut reg = WanPathRegistry::new();
        let iface1 = mock_iface(
            "guid-eth",
            "Ethernet 2",
            InterfaceKind::Ethernet,
            true,
            "10.47.194.54".parse().unwrap(),
        );
        let iface2 = mock_iface(
            "guid-wifi",
            "Wi-Fi",
            InterfaceKind::Wifi,
            true,
            "192.168.1.3".parse().unwrap(),
        );

        let pid1 = reg.register_interface(&iface1).unwrap();
        let pid2 = reg.register_interface(&iface2).unwrap();
        assert_eq!(reg.list_paths().len(), 2);

        // Simulate Wi-Fi adapter disconnected (only iface1 remains)
        reg.prune_stale_interfaces(&[iface1]);
        assert_eq!(reg.list_paths().len(), 1);
        assert!(reg.get_path(&pid1).is_some());
        assert!(reg.get_path(&pid2).is_none());
    }

    #[test]
    fn re_registration_updates_ip_and_link_speed() {
        let mut reg = WanPathRegistry::new();
        let mut iface = mock_iface(
            "guid-eth",
            "Ethernet 2",
            InterfaceKind::Ethernet,
            true,
            "10.47.194.54".parse().unwrap(),
        );
        iface.transmit_link_speed_bps = Some(100_000_000);
        let pid = reg.register_interface(&iface).unwrap();

        // Update IP and link speed
        iface.addresses = vec!["10.47.194.99".parse().unwrap()];
        iface.transmit_link_speed_bps = Some(426_000_000);
        let pid_re = reg.register_interface(&iface).unwrap();

        assert_eq!(pid, pid_re);
        let record = reg.get_path(&pid).unwrap();
        assert_eq!(record.local_ip, "10.47.194.99".parse::<IpAddr>().unwrap());
        assert_eq!(record.estimated_bandwidth_bps, 426_000_000.0);
    }

    #[test]
    fn connection_policy_and_data_limits_in_registry() {
        let mut reg = WanPathRegistry::new();
        let mut iface = mock_iface(
            "guid-cell",
            "Cellular 1",
            InterfaceKind::Ethernet,
            true,
            "10.0.0.5".parse().unwrap(),
        );
        iface.description = "Mobile Cellular LTE USB Modem".into();
        let pid = reg.register_interface(&iface).unwrap();

        // Cellular interface is automatically marked metered
        let p = reg.get_path(&pid).unwrap();
        assert!(p.is_metered);
        assert_eq!(p.policy, WanPolicy::Primary);

        // Change policy to Backup
        assert!(reg.set_path_policy(&pid, WanPolicy::Backup));
        assert_eq!(reg.get_path(&pid).unwrap().policy, WanPolicy::Backup);

        // Set a 10 MB data limit
        let ten_mb = 10 * 1024 * 1024;
        assert!(reg.set_path_data_limit(&pid, Some(ten_mb), true));

        // Simulate health probe success so path becomes healthy
        reg.update_path_probe(&pid, 20.0, 0.0, 1.0, None, true);
        assert!(reg.get_path(&pid).unwrap().can_schedule());

        // Transmit 9 MB - limit not yet reached
        reg.record_path_traffic(&pid, 9 * 1024 * 1024);
        let p = reg.get_path(&pid).unwrap();
        assert!(!p.data_limit_reached);
        assert!(p.can_schedule());

        // Transmit another 2 MB - total 11 MB > 10 MB limit
        reg.record_path_traffic(&pid, 2 * 1024 * 1024);
        let p = reg.get_path(&pid).unwrap();
        assert!(p.data_limit_reached);
        // Path is automatically excluded from scheduling!
        assert!(!p.can_schedule());
        assert_eq!(reg.schedulable_paths().len(), 0);
    }
}
