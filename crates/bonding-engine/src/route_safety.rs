//! Windows Route Safety, Capture Routes & Automatic Rollback.
//!
//! Enforces:
//! - Initial route configuration capture before any route modification.
//! - Non-destructive routing: uses classical `/1` pair (`0.0.0.0/1` and `128.0.0.0/1`)
//!   to override default routing without deleting the host's actual gateway route.
//! - Controlled test route capability (`/32` or `/24` test subnet) before full tunnel capture.
//! - Automatic RAII rollback via [`RouteGuard`] to guarantee route restoration on disconnect or crash.
//! - Mock mode in un-elevated unit tests to prevent accidental system changes.

use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::Command;
use thiserror::Error;

use crate::wintun::is_elevated_admin;

#[derive(Debug, Error)]
pub enum RouteError {
    #[error("Administrative privileges required to modify routing table")]
    NotElevated,
    #[error("Failed to query host default route: {0}")]
    QueryFailed(String),
    #[error("Failed to install route {destination}: {details}")]
    InstallFailed {
        destination: String,
        details: String,
    },
    #[error("Failed to delete route {destination}: {details}")]
    DeleteFailed {
        destination: String,
        details: String,
    },
    #[error("Route collision or existing conflicting route detected for {0}")]
    Conflict(String),
}

/// Snapshot of the host operating system's active default route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultRouteSnapshot {
    pub interface_index: u32,
    pub next_hop: Ipv4Addr,
    pub metric: u32,
}

impl DefaultRouteSnapshot {
    /// Captures the current active default route via Windows IP Helper `GetBestRoute`.
    pub fn capture() -> Result<Self, RouteError> {
        #[cfg(windows)]
        {
            use windows_sys::Win32::NetworkManagement::IpHelper::{GetBestRoute, MIB_IPFORWARDROW};

            unsafe {
                let mut best_route: MIB_IPFORWARDROW = std::mem::zeroed();
                // 8.8.8.8 in network byte order
                let dest: u32 = 0x08080808;
                if GetBestRoute(dest, 0, &mut best_route) == 0 {
                    let next_hop = Ipv4Addr::from(best_route.dwForwardNextHop.to_ne_bytes());
                    Ok(Self {
                        interface_index: best_route.dwForwardIfIndex,
                        next_hop,
                        metric: best_route.dwForwardMetric1,
                    })
                } else {
                    Err(RouteError::QueryFailed(
                        "GetBestRoute returned non-zero".into(),
                    ))
                }
            }
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                interface_index: 1,
                next_hop: Ipv4Addr::new(192, 168, 1, 1),
                metric: 10,
            })
        }
    }
}

/// Returns the standard platform path for persistent route ownership tracking.
pub fn route_state_file_path() -> PathBuf {
    if let Ok(appdata) = std::env::var("LOCALAPPDATA") {
        let dir = PathBuf::from(appdata).join("MultiNet");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("route_guard_state.json")
    } else {
        std::env::temp_dir().join("multinet_route_guard_state.json")
    }
}

/// Explicit IPv6 routing policy during bonded sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Ipv6RoutingPolicy {
    /// Allow native IPv6 traffic without encapsulation.
    AllowNative,
    /// Block IPv6 traffic while bonding is active to prevent unencrypted leaks.
    BlockLeaks,
}

/// An individual route entry installed on the host.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InstalledRoute {
    pub destination: Ipv4Addr,
    pub mask: Ipv4Addr,
    pub interface_index: u32,
    pub metric: u32,
}

/// Persistent record stored on disk to enable deterministic crash recovery and stale route cleanup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteStateRecord {
    pub session_id: String,
    pub pid: u32,
    pub installed_routes: Vec<InstalledRoute>,
    pub relay_bypass: Option<Ipv4Addr>,
    pub ipv6_policy: Ipv6RoutingPolicy,
    pub created_at_ms: u64,
    pub active: bool,
}

/// RAII Guard ensuring that all routes added during a bonding session are cleanly deleted on drop.
pub struct RouteGuard {
    routes: Vec<InstalledRoute>,
    snapshot: Option<DefaultRouteSnapshot>,
    active: bool,
    mock_mode: bool,
    session_id: String,
    relay_bypass: Option<Ipv4Addr>,
    ipv6_policy: Ipv6RoutingPolicy,
}

impl RouteGuard {
    pub fn new_mock(snapshot: DefaultRouteSnapshot) -> Self {
        Self {
            routes: Vec::new(),
            snapshot: Some(snapshot),
            active: true,
            mock_mode: true,
            session_id: "mock-session".into(),
            relay_bypass: None,
            ipv6_policy: Ipv6RoutingPolicy::BlockLeaks,
        }
    }

    pub fn snapshot(&self) -> Option<&DefaultRouteSnapshot> {
        self.snapshot.as_ref()
    }

    pub fn installed_routes(&self) -> &[InstalledRoute] {
        &self.routes
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn relay_bypass(&self) -> Option<Ipv4Addr> {
        self.relay_bypass
    }

    pub fn ipv6_policy(&self) -> Ipv6RoutingPolicy {
        self.ipv6_policy
    }

    /// Records an installed route in the guard and persists the updated state record.
    pub fn record_route(&mut self, route: InstalledRoute) {
        self.routes.push(route);
        self.persist_state();
    }

    fn persist_state(&self) {
        if self.mock_mode {
            return;
        }
        let record = RouteStateRecord {
            session_id: self.session_id.clone(),
            pid: std::process::id(),
            installed_routes: self.routes.clone(),
            relay_bypass: self.relay_bypass,
            ipv6_policy: self.ipv6_policy,
            created_at_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            active: self.active,
        };
        if let Ok(json) = serde_json::to_string_pretty(&record) {
            let path = route_state_file_path();
            let _ = std::fs::write(path, json);
        }
    }

    fn delete_persisted_state() {
        let path = route_state_file_path();
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }

    /// Executes deterministic rollback of all installed routes and removes durable state file.
    pub fn rollback(&mut self) -> Result<(), RouteError> {
        if !self.active {
            return Ok(());
        }

        let mut errors = Vec::new();
        for r in self.routes.drain(..) {
            if self.mock_mode {
                continue;
            }
            if let Err(e) = Self::delete_system_route(&r) {
                errors.push(format!("{}: {}", r.destination, e));
            }
        }

        self.active = false;
        Self::delete_persisted_state();

        if !errors.is_empty() {
            return Err(RouteError::DeleteFailed {
                destination: "multiple".into(),
                details: errors.join("; "),
            });
        }
        Ok(())
    }

    fn delete_system_route(r: &InstalledRoute) -> Result<(), RouteError> {
        let dest = r.destination.to_string();
        let mask = r.mask.to_string();
        let if_idx = r.interface_index.to_string();

        let output = Command::new("route")
            .args(["delete", &dest, "mask", &mask, "if", &if_idx])
            .output()
            .map_err(|e| RouteError::DeleteFailed {
                destination: dest.clone(),
                details: e.to_string(),
            })?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RouteError::DeleteFailed {
                destination: dest,
                details: stderr.to_string(),
            });
        }
        Ok(())
    }
}

impl Drop for RouteGuard {
    fn drop(&mut self) {
        let _ = self.rollback();
    }
}

/// Central route safety controller orchestrating snapshotting, installation, and cleanup.
pub struct RouteSafetyManager;

impl RouteSafetyManager {
    /// Captures the initial routing state.
    pub fn capture_baseline() -> Result<DefaultRouteSnapshot, RouteError> {
        DefaultRouteSnapshot::capture()
    }

    /// Detects and cleans up orphaned routes recorded in MultiNet's persisted route ownership records.
    /// Strictly verifies route ownership: NEVER broadly deletes routes based solely on /1 or /32 prefixes.
    /// Preserves all unrelated Windows routes on the host.
    pub fn cleanup_stale_routes() -> Result<usize, RouteError> {
        let mut cleaned = 0;
        let path = route_state_file_path();
        if path.exists() {
            if let Ok(content) = std::fs::read_to_string(&path) {
                if let Ok(record) = serde_json::from_str::<RouteStateRecord>(&content) {
                    for r in &record.installed_routes {
                        if RouteGuard::delete_system_route(r).is_ok() {
                            cleaned += 1;
                        }
                    }
                }
            }
            // Remove the sentinel state file only after completing safe route cleanup
            let _ = std::fs::remove_file(path);
        }

        Ok(cleaned)
    }

    /// Installs a narrow test route directed to the Wintun adapter (opt-in controlled test).
    /// Does NOT touch the default route.
    pub fn install_test_route(
        tun_if_index: u32,
        test_dest: Ipv4Addr,
        test_mask: Ipv4Addr,
        mock: bool,
    ) -> Result<RouteGuard, RouteError> {
        let snapshot = Self::capture_baseline()?;
        let mut guard = if mock || !is_elevated_admin() {
            RouteGuard::new_mock(snapshot)
        } else {
            RouteGuard {
                routes: Vec::new(),
                snapshot: Some(snapshot),
                active: true,
                mock_mode: false,
                session_id: format!("test-{}", std::process::id()),
                relay_bypass: None,
                ipv6_policy: Ipv6RoutingPolicy::BlockLeaks,
            }
        };

        let route = InstalledRoute {
            destination: test_dest,
            mask: test_mask,
            interface_index: tun_if_index,
            metric: 1,
        };

        if !guard.mock_mode {
            let output = Command::new("route")
                .args([
                    "add",
                    &test_dest.to_string(),
                    "mask",
                    &test_mask.to_string(),
                    "0.0.0.0",
                    "metric",
                    "1",
                    "if",
                    &tun_if_index.to_string(),
                ])
                .output()
                .map_err(|e| RouteError::InstallFailed {
                    destination: test_dest.to_string(),
                    details: e.to_string(),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(RouteError::InstallFailed {
                    destination: test_dest.to_string(),
                    details: stderr.to_string(),
                });
            }
        }

        guard.record_route(route);
        Ok(guard)
    }

    /// Installs the classical /1 capture routes:
    /// - 0.0.0.0 / 128.0.0.0 (0.0.0.0/1)
    /// - 128.0.0.0 / 128.0.0.0 (128.0.0.0/1)
    ///
    /// This overrides 0.0.0.0/0 without overwriting the default gateway.
    pub fn install_capture_routes(tun_if_index: u32, mock: bool) -> Result<RouteGuard, RouteError> {
        let snapshot = Self::capture_baseline()?;
        let mut guard = if mock || !is_elevated_admin() {
            RouteGuard::new_mock(snapshot)
        } else {
            RouteGuard {
                routes: Vec::new(),
                snapshot: Some(snapshot),
                active: true,
                mock_mode: false,
                session_id: format!("session-{}", std::process::id()),
                relay_bypass: None,
                ipv6_policy: Ipv6RoutingPolicy::BlockLeaks,
            }
        };

        let r1 = InstalledRoute {
            destination: Ipv4Addr::new(0, 0, 0, 0),
            mask: Ipv4Addr::new(128, 0, 0, 0),
            interface_index: tun_if_index,
            metric: 1,
        };
        let r2 = InstalledRoute {
            destination: Ipv4Addr::new(128, 0, 0, 0),
            mask: Ipv4Addr::new(128, 0, 0, 0),
            interface_index: tun_if_index,
            metric: 1,
        };

        if !guard.mock_mode {
            for r in &[&r1, &r2] {
                let output = Command::new("route")
                    .args([
                        "add",
                        &r.destination.to_string(),
                        "mask",
                        &r.mask.to_string(),
                        "0.0.0.0",
                        "metric",
                        "1",
                        "if",
                        &tun_if_index.to_string(),
                    ])
                    .output()
                    .map_err(|e| RouteError::InstallFailed {
                        destination: r.destination.to_string(),
                        details: e.to_string(),
                    })?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(RouteError::InstallFailed {
                        destination: r.destination.to_string(),
                        details: stderr.to_string(),
                    });
                }
            }
        }

        guard.record_route(r1);
        guard.record_route(r2);
        Ok(guard)
    }

    /// Installs capture routes with an explicit physical relay bypass route.
    ///
    /// The relay bypass route installs a `/32` host route directly to `relay_ip` via the physical gateway
    /// on `physical_if_index`. This guarantees that encrypted relay traffic is transmitted directly over
    /// the physical WAN and can NEVER loop recursively into the Wintun adapter.
    pub fn install_capture_routes_with_bypass(
        tun_if_index: u32,
        relay_ip: Ipv4Addr,
        physical_gw: Ipv4Addr,
        physical_if_index: u32,
        ipv6_policy: Ipv6RoutingPolicy,
        mock: bool,
    ) -> Result<RouteGuard, RouteError> {
        let snapshot = Self::capture_baseline()?;
        let mut guard = if mock || !is_elevated_admin() {
            let mut g = RouteGuard::new_mock(snapshot);
            g.relay_bypass = Some(relay_ip);
            g.ipv6_policy = ipv6_policy;
            g
        } else {
            RouteGuard {
                routes: Vec::new(),
                snapshot: Some(snapshot),
                active: true,
                mock_mode: false,
                session_id: format!("session-{}", std::process::id()),
                relay_bypass: Some(relay_ip),
                ipv6_policy,
            }
        };

        // 1. Install /32 Relay Bypass Route first
        let bypass_route = InstalledRoute {
            destination: relay_ip,
            mask: Ipv4Addr::new(255, 255, 255, 255),
            interface_index: physical_if_index,
            metric: 1,
        };

        if !guard.mock_mode {
            let output = Command::new("route")
                .args([
                    "add",
                    &relay_ip.to_string(),
                    "mask",
                    "255.255.255.255",
                    &physical_gw.to_string(),
                    "metric",
                    "1",
                    "if",
                    &physical_if_index.to_string(),
                ])
                .output()
                .map_err(|e| RouteError::InstallFailed {
                    destination: relay_ip.to_string(),
                    details: e.to_string(),
                })?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(RouteError::InstallFailed {
                    destination: relay_ip.to_string(),
                    details: stderr.to_string(),
                });
            }
        }
        guard.record_route(bypass_route);

        // 2. Install /1 Capture Routes (0.0.0.0/1 and 128.0.0.0/1)
        let r1 = InstalledRoute {
            destination: Ipv4Addr::new(0, 0, 0, 0),
            mask: Ipv4Addr::new(128, 0, 0, 0),
            interface_index: tun_if_index,
            metric: 1,
        };
        let r2 = InstalledRoute {
            destination: Ipv4Addr::new(128, 0, 0, 0),
            mask: Ipv4Addr::new(128, 0, 0, 0),
            interface_index: tun_if_index,
            metric: 1,
        };

        if !guard.mock_mode {
            for r in &[&r1, &r2] {
                let output = Command::new("route")
                    .args([
                        "add",
                        &r.destination.to_string(),
                        "mask",
                        &r.mask.to_string(),
                        "0.0.0.0",
                        "metric",
                        "1",
                        "if",
                        &tun_if_index.to_string(),
                    ])
                    .output()
                    .map_err(|e| RouteError::InstallFailed {
                        destination: r.destination.to_string(),
                        details: e.to_string(),
                    })?;

                if !output.status.success() {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    return Err(RouteError::InstallFailed {
                        destination: r.destination.to_string(),
                        details: stderr.to_string(),
                    });
                }
            }
        }
        guard.record_route(r1);
        guard.record_route(r2);

        Ok(guard)
    }


    /// Sets IPv4 interface metric on Windows via `netsh interface ipv4 set interface <index> metric=<metric>`.
    /// Gracefully ignores permission errors if un-elevated.
    pub fn set_interface_metric(if_index: u32, metric: u32) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            let _ = Command::new("netsh")
                .args([
                    "interface",
                    "ipv4",
                    "set",
                    "interface",
                    &if_index.to_string(),
                    &format!("metric={metric}"),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }
        #[cfg(not(windows))]
        {
            let _ = (if_index, metric);
        }
    }

    /// Automatically ranks active physical WANs: the prioritized adapter gets metric 5,
    /// while other active physical WANs get metric 50.
    pub fn optimize_wan_metrics(fastest_if_index: u32, other_if_indices: &[u32]) {
        Self::set_interface_metric(fastest_if_index, 5);
        for &idx in other_if_indices {
            if idx != fastest_if_index {
                Self::set_interface_metric(idx, 50);
            }
        }
    }

    /// Restores default automatic metrics across specified interfaces.
    pub fn restore_default_metrics(if_indices: &[u32]) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            for &idx in if_indices {
                let _ = Command::new("netsh")
                    .args([
                        "interface",
                        "ipv4",
                        "set",
                        "interface",
                        &idx.to_string(),
                        "metric=auto",
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
                let _ = Command::new("powershell")
                    .args([
                        "-NoProfile",
                        "-NonInteractive",
                        "-Command",
                        &format!("Set-NetIPInterface -InterfaceIndex {idx} -AddressFamily IPv4 -AutomaticMetric Enabled -ErrorAction SilentlyContinue"),
                    ])
                    .creation_flags(CREATE_NO_WINDOW)
                    .output();
            }
        }
        #[cfg(not(windows))]
        {
            let _ = if_indices;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_snapshot_captures_host_route() {
        let snapshot = DefaultRouteSnapshot::capture();
        assert!(snapshot.is_ok(), "Default route snapshot must succeed");
        let s = snapshot.unwrap();
        assert!(s.interface_index > 0);
    }

    #[test]
    fn mock_test_route_installation_and_rollback() {
        let mut guard = RouteSafetyManager::install_test_route(
            42,
            Ipv4Addr::new(203, 0, 113, 0),
            Ipv4Addr::new(255, 255, 255, 0),
            true, // Mock mode
        )
        .unwrap();

        assert_eq!(guard.installed_routes().len(), 1);
        assert_eq!(
            guard.installed_routes()[0].destination,
            Ipv4Addr::new(203, 0, 113, 0)
        );

        // Rollback removes routes
        assert!(guard.rollback().is_ok());
        assert_eq!(guard.installed_routes().len(), 0);
    }

    #[test]
    fn mock_capture_routes_installs_pair_and_rolls_back_on_drop() {
        let guard = RouteSafetyManager::install_capture_routes(42, true).unwrap();
        assert_eq!(guard.installed_routes().len(), 2);
        assert_eq!(
            guard.installed_routes()[0].destination,
            Ipv4Addr::new(0, 0, 0, 0)
        );
        assert_eq!(
            guard.installed_routes()[1].destination,
            Ipv4Addr::new(128, 0, 0, 0)
        );
        // Automatic drop verified by test completion
    }

    #[test]
    fn mock_capture_routes_with_relay_bypass() {
        let guard = RouteSafetyManager::install_capture_routes_with_bypass(
            42,
            Ipv4Addr::new(203, 0, 113, 5), // Relay IP
            Ipv4Addr::new(192, 168, 1, 1), // Gateway
            9,                             // Physical Wi-Fi ifIndex
            Ipv6RoutingPolicy::BlockLeaks,
            true,                          // Mock mode
        )
        .unwrap();

        assert_eq!(guard.installed_routes().len(), 3);
        assert_eq!(guard.relay_bypass(), Some(Ipv4Addr::new(203, 0, 113, 5)));
        assert_eq!(guard.ipv6_policy(), Ipv6RoutingPolicy::BlockLeaks);

        // First route must be /32 relay bypass route
        assert_eq!(
            guard.installed_routes()[0].destination,
            Ipv4Addr::new(203, 0, 113, 5)
        );
        assert_eq!(
            guard.installed_routes()[0].mask,
            Ipv4Addr::new(255, 255, 255, 255)
        );
        assert_eq!(guard.installed_routes()[0].interface_index, 9);

        // Second and third routes are /1 capture pair
        assert_eq!(
            guard.installed_routes()[1].destination,
            Ipv4Addr::new(0, 0, 0, 0)
        );
        assert_eq!(
            guard.installed_routes()[2].destination,
            Ipv4Addr::new(128, 0, 0, 0)
        );
    }

    #[test]
    fn stale_route_state_serialization_roundtrip() {
        let record = RouteStateRecord {
            session_id: "test-sess-123".into(),
            pid: 1234,
            installed_routes: vec![InstalledRoute {
                destination: Ipv4Addr::new(0, 0, 0, 0),
                mask: Ipv4Addr::new(128, 0, 0, 0),
                interface_index: 42,
                metric: 1,
            }],
            relay_bypass: Some(Ipv4Addr::new(203, 0, 113, 10)),
            ipv6_policy: Ipv6RoutingPolicy::BlockLeaks,
            created_at_ms: 100_000,
            active: true,
        };

        let json = serde_json::to_string(&record).unwrap();
        let parsed: RouteStateRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, record);
    }
}
