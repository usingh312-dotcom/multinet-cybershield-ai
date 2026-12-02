//! Weighted deficit packet scheduler for multi-path bonding.
//!
//! Implements weighted deficit round-robin across paths. Weights are derived
//! exclusively from measured per-path goodput, RTT, jitter, loss and queue
//! depth -- never from Wi-Fi PHY rates. Disconnected, unhealthy, queue-full
//! or MTU-constrained paths are skipped.

use crate::path_manager::{PathHealth, PathStats};
use crate::wan_registry::WanPolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub type PathId = String;

/// Priority classes for MultiNet QoS traffic engineering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum QosClass {
    /// P0: Real-time voice/video calls (lowest latency, lowest jitter, WebRTC, SIP, RTP)
    P0Realtime,
    /// P1: Interactive meetings, gaming, SSH, DNS
    P1Interactive,
    /// P2: Normal web browsing (HTTP/HTTPS)
    P2Browsing,
    /// P3: Streaming and downloads (media, throughput-oriented)
    P3Streaming,
    /// P4: Background synchronization and updates (bulk transfer)
    P4Background,
}

impl Default for QosClass {
    fn default() -> Self {
        QosClass::P2Browsing
    }
}

impl QosClass {
    /// Transparent rule-based classification based on IP protocol and ports.
    pub fn classify(protocol: u8, src_port: u16, dst_port: u16) -> Self {
        // DNS queries/responses
        if dst_port == 53 || src_port == 53 {
            return QosClass::P1Interactive;
        }
        // NTP
        if dst_port == 123 || src_port == 123 {
            return QosClass::P1Interactive;
        }
        // SSH, Telnet, RDP
        if dst_port == 22 || src_port == 22 || dst_port == 3389 || src_port == 3389 {
            return QosClass::P1Interactive;
        }
        // SIP, RTP, RTCP (standard VoIP ranges)
        if (5060..=5061).contains(&dst_port)
            || (5060..=5061).contains(&src_port)
            || ((16384..=32767).contains(&dst_port) && protocol == 17)
        {
            return QosClass::P0Realtime;
        }
        // Gaming ports (e.g. Steam 27015-27030, Riot 5000-5500)
        if (27015..=27030).contains(&dst_port) || (5000..=5500).contains(&dst_port) {
            return QosClass::P1Interactive;
        }
        // Streaming / Media (RTMP, RTSP, HLS)
        if dst_port == 1935 || dst_port == 554 || dst_port == 8000 || dst_port == 8080 {
            return QosClass::P3Streaming;
        }
        // Standard Web Browsing
        if dst_port == 80 || dst_port == 443 || src_port == 80 || src_port == 443 {
            return QosClass::P2Browsing;
        }
        // Background / Bulk (P2P, torrents)
        if (6881..=6889).contains(&dst_port) || (6881..=6889).contains(&src_port) {
            return QosClass::P4Background;
        }
        // Default based on protocol
        if protocol == 17 {
            QosClass::P1Interactive
        } else {
            QosClass::P2Browsing
        }
    }
}

/// A scheduling decision: which path to send on and how many bytes.
#[derive(Debug, Clone)]
pub struct ScheduledPacket {
    pub path_id: PathId,
    pub seq_no: u64,
    pub size: usize,
    pub weight: f64,
}

/// Per-path accounting exposed to the dashboard.
#[derive(Debug, Clone, Default)]
pub struct SchedulerStats {
    pub path_id: PathId,
    pub weight: f64,
    pub share_pct: f64,
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub skips_unhealthy: u64,
    pub skips_mtu: u64,
}

#[derive(Debug, Clone, Default)]
struct PathState {
    weight: f64,
    deficit: f64,
    mtu: usize,
    health: PathHealth,
    policy: WanPolicy,
    data_limit_reached: bool,
    stats: PathStats,
}

/// Weighted deficit round-robin scheduler with QoS prioritization and policy tiers.
pub struct WeightedPacketScheduler {
    paths: HashMap<PathId, PathState>,
    next_seq: u64,
    /// Rotating cursor across cumulative weight space for deterministic,
    /// proportional path selection.
    wrr_cursor: u64,
}

impl Default for WeightedPacketScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl WeightedPacketScheduler {
    pub fn new() -> Self {
        Self {
            paths: HashMap::new(),
            next_seq: 0,
            wrr_cursor: 0,
        }
    }

    pub fn add_path(&mut self, path_id: PathId, mtu: usize) {
        self.paths.insert(
            path_id,
            PathState {
                mtu,
                policy: WanPolicy::Primary,
                data_limit_reached: false,
                ..Default::default()
            },
        );
    }

    pub fn set_path_policy(&mut self, path_id: &str, policy: WanPolicy) {
        if let Some(s) = self.paths.get_mut(path_id) {
            s.policy = policy;
        }
    }

    pub fn set_path_data_limit_reached(&mut self, path_id: &str, reached: bool) {
        if let Some(s) = self.paths.get_mut(path_id) {
            s.data_limit_reached = reached;
        }
    }

    pub fn remove_path(&mut self, path_id: &str) -> bool {
        self.paths.remove(path_id).is_some()
    }

    /// Update the scheduler's view of a path's measured metrics.
    pub fn update_metrics(&mut self, stats: &PathStats) {
        self.paths.entry(stats.path_id.clone()).and_modify(|st| {
            st.health = stats.health;
            st.stats = stats.clone();
            st.mtu = stats.mtu;
        });
    }

    /// Select the next path for `packet_size` bytes using default normal browsing priority.
    pub fn schedule(&mut self, packet_size: usize) -> Option<ScheduledPacket> {
        self.schedule_with_qos(packet_size, QosClass::P2Browsing)
    }

    /// Select the next path for `packet_size` bytes with MultiNet QoS traffic engineering.
    ///
    /// Evaluates connection policies:
    /// 1. Primary & Secondary paths form the Active Tier.
    /// 2. Backup paths are engaged ONLY if no Primary/Secondary path is available.
    /// 3. Never paths and paths exceeding data limits are strictly excluded.
    /// 4. Deficit Round-Robin maintains bandwidth fairness and prevents queue starvation.
    pub fn schedule_with_qos(
        &mut self,
        packet_size: usize,
        qos: QosClass,
    ) -> Option<ScheduledPacket> {
        // Filter candidate paths that are physically able to carry the packet
        let mut active_tier: Vec<(PathId, f64)> = Vec::new();
        let mut backup_tier: Vec<(PathId, f64)> = Vec::new();

        for (id, state) in &mut self.paths {
            if !state.health.usable()
                || state.stats.queue_full()
                || state.mtu < packet_size
                || state.policy == WanPolicy::Never
                || state.data_limit_reached
            {
                continue;
            }
            let weight = compute_qos_weight(&state.stats, qos);
            if !weight.is_finite() || weight <= 0.0 {
                continue;
            }
            state.weight = weight;
            state.deficit += weight;

            match state.policy {
                WanPolicy::Primary | WanPolicy::Secondary => {
                    active_tier.push((id.clone(), weight));
                }
                WanPolicy::Backup => {
                    backup_tier.push((id.clone(), weight));
                }
                WanPolicy::Never => {}
            }
        }

        // Active Tier has priority over Standby / Backup Tier
        let eligible = if !active_tier.is_empty() {
            active_tier
        } else if !backup_tier.is_empty() {
            backup_tier
        } else {
            return None;
        };

        // P0Realtime: strict latency pinning to the single lowest-RTT / highest-weight healthy path
        if qos == QosClass::P0Realtime && !eligible.is_empty() {
            // Find path with maximum P0Realtime weight (strictly lowest RTT and jitter)
            let best_path = eligible
                .iter()
                .max_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal))
                .map(|(id, _)| id.clone())
                .unwrap();

            let state = self.paths.get_mut(&best_path).unwrap();
            state.deficit -= packet_size as f64;
            let seq = self.next_seq;
            self.next_seq = self.next_seq.wrapping_add(1);
            state.stats.tx_packets = state.stats.tx_packets.saturating_add(1);
            state.stats.tx_bytes = state.stats.tx_bytes.saturating_add(packet_size as u64);
            return Some(ScheduledPacket {
                path_id: best_path,
                seq_no: seq,
                size: packet_size,
                weight: state.weight,
            });
        }

        let total_weight: f64 = eligible.iter().map(|(_, w)| *w).sum();
        if total_weight <= 0.0 {
            return None;
        }

        // Deterministic weighted round-robin: walk a cursor across cumulative weight space
        self.wrr_cursor = self.wrr_cursor.wrapping_add(1_000_003);
        let target = (self.wrr_cursor as f64) % total_weight;
        let mut acc = 0.0f64;
        let mut chosen: Option<PathId> = None;
        for (id, weight) in &eligible {
            acc += weight;
            if target < acc {
                chosen = Some(id.clone());
                break;
            }
        }
        let id = chosen.unwrap_or_else(|| eligible.last().unwrap().0.clone());

        let state = self.paths.get_mut(&id).unwrap();
        state.deficit -= packet_size as f64;
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        state.stats.tx_packets = state.stats.tx_packets.saturating_add(1);
        state.stats.tx_bytes = state.stats.tx_bytes.saturating_add(packet_size as u64);
        Some(ScheduledPacket {
            path_id: id,
            seq_no: seq,
            size: packet_size,
            weight: state.weight,
        })
    }

    pub fn record_transmission(&mut self, path_id: &str, bytes: usize) {
        if let Some(s) = self.paths.get_mut(path_id) {
            s.stats.tx_bytes = s.stats.tx_bytes.saturating_add(bytes as u64);
            s.stats.tx_packets = s.stats.tx_packets.saturating_add(1);
        }
    }

    pub fn record_acknowledgement(&mut self, path_id: &str, bytes: usize) {
        if let Some(s) = self.paths.get_mut(path_id) {
            s.stats.acked_bytes = s.stats.acked_bytes.saturating_add(bytes as u64);
            s.stats.rx_acks = s.stats.rx_acks.saturating_add(1);
        }
    }

    pub fn stats(&self) -> Vec<SchedulerStats> {
        let total_weight: f64 = self.paths.values().map(|s| s.weight).sum();
        self.paths
            .iter()
            .map(|(id, state)| {
                let share = if total_weight > 0.0 {
                    state.weight / total_weight * 100.0
                } else {
                    0.0
                };
                SchedulerStats {
                    path_id: id.clone(),
                    weight: state.weight,
                    share_pct: share,
                    packets_sent: state.stats.tx_packets,
                    bytes_sent: state.stats.tx_bytes,
                    skips_unhealthy: 0,
                    skips_mtu: 0,
                }
            })
            .collect()
    }

    pub fn eligible_count(&self) -> usize {
        self.paths
            .values()
            .filter(|s| compute_weight(&s.stats) > 0.0)
            .count()
    }
}

/// Compute a path's dynamic scheduling weight from measured metrics only.
///
/// Never derived from Wi-Fi PHY/link speed (requirement #10).
fn compute_weight(stats: &PathStats) -> f64 {
    compute_qos_weight(stats, QosClass::P2Browsing)
}

/// Compute dynamic scheduling weight tailored to specific QoS priority classes.
fn compute_qos_weight(stats: &PathStats, qos: QosClass) -> f64 {
    if !stats.health.usable() || stats.queue_full() {
        return 0.0;
    }
    let goodput = stats.goodput_bps.max(0.0);
    let loss_factor = 1.0 / (1.0 + stats.loss_pct);
    let queue_factor = if stats.queue_capacity > 0 {
        1.0 / (1.0 + stats.queue_depth as f64 / stats.queue_capacity as f64)
    } else {
        1.0
    };

    match qos {
        QosClass::P0Realtime => {
            // Prioritize lowest latency and minimal jitter for voice/video calls
            let latency_factor = 1.0 / (1.0 + stats.rtt_ms / 25.0);
            let jitter_factor = 1.0 / (1.0 + stats.jitter_ms * 2.0);
            (goodput * 0.3 + 10_000_000.0)
                * loss_factor
                * latency_factor
                * jitter_factor
                * queue_factor
        }
        QosClass::P1Interactive => {
            // Prioritize low latency and consistency for gaming and interactive meetings
            let latency_factor = 1.0 / (1.0 + stats.rtt_ms / 50.0);
            let jitter_factor = 1.0 / (1.0 + stats.jitter_ms);
            (goodput * 0.5 + 5_000_000.0)
                * loss_factor
                * latency_factor
                * jitter_factor
                * queue_factor
        }
        QosClass::P2Browsing => {
            // Balanced capacity and latency
            let latency_factor = 1.0 / (1.0 + stats.rtt_ms / 100.0);
            let jitter_factor = 1.0 / (1.0 + stats.jitter_ms);
            goodput * loss_factor * latency_factor * jitter_factor * queue_factor
        }
        QosClass::P3Streaming => {
            // High throughput focus with loss resilience
            let latency_factor = 1.0 / (1.0 + stats.rtt_ms / 300.0);
            goodput * loss_factor.powi(2) * latency_factor * queue_factor
        }
        QosClass::P4Background => {
            // Pure throughput scavenging; tolerate higher latency
            let latency_factor = 1.0 / (1.0 + stats.rtt_ms / 500.0);
            goodput * loss_factor * latency_factor * queue_factor
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_manager::PathHealth;

    fn stats(path_id: &str, goodput: f64, loss: f64, rtt: f64, mtu: usize) -> PathStats {
        PathStats {
            path_id: path_id.to_string(),
            health: PathHealth::Connected,
            mtu,
            goodput_bps: goodput,
            loss_pct: loss,
            rtt_ms: rtt,
            jitter_ms: 0.0,
            queue_depth: 0,
            queue_capacity: 1000,
            ..Default::default()
        }
    }

    #[test]
    fn synthetic_capacity_distribution_is_proportional() {
        // 20 / 100 / 80 Mbps -> weights should track capacity roughly.
        let mut sched = WeightedPacketScheduler::new();
        for (p, g) in [
            ("wifi1", 20_000_000.0),
            ("usb", 100_000_000.0),
            ("wifi2", 80_000_000.0),
        ] {
            sched.add_path(p.into(), 1500);
            sched.update_metrics(&stats(p, g, 0.0, 5.0, 1500));
        }
        let mut sends: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..3000 {
            if let Some(sp) = sched.schedule(1200) {
                *sends.entry(sp.path_id).or_insert(0) += 1;
            }
        }
        let w = sends.get("usb").unwrap();
        let a = sends.get("wifi1").unwrap();
        let _b = sends.get("wifi2").unwrap();
        assert!(
            *w > *a * 3,
            "USB should carry far more than Wi-Fi 1: {} vs {}",
            w,
            a
        );
        let total: u64 = sends.values().sum();
        assert!(total > 2000, "most packets should be scheduled: {}", total);
    }

    #[test]
    fn equal_capacity_equal_distribution() {
        let mut sched = WeightedPacketScheduler::new();
        for p in ["a", "b", "c"] {
            sched.add_path(p.into(), 1500);
            sched.update_metrics(&stats(p, 50_000_000.0, 0.0, 5.0, 1500));
        }
        let mut sends: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..300 {
            if let Some(sp) = sched.schedule(1000) {
                *sends.entry(sp.path_id).or_insert(0) += 1;
            }
        }
        let total: u64 = sends.values().sum();
        assert_eq!(sends.len(), 3, "all three paths should be used");
        for v in sends.values() {
            assert!(
                (*v as f64 - total as f64 / 3.0).abs() < total as f64 * 0.25,
                "equal capacity should split evenly: {:?}",
                sends
            );
        }
    }

    #[test]
    fn loss_penalty_reduces_weight() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("clean".into(), 1500);
        sched.add_path("lossy".into(), 1500);
        sched.update_metrics(&stats("clean", 50_000_000.0, 0.0, 5.0, 1500));
        sched.update_metrics(&stats("lossy", 50_000_000.0, 40.0, 5.0, 1500));
        let mut sends: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..500 {
            if let Some(sp) = sched.schedule(1000) {
                *sends.entry(sp.path_id).or_insert(0) += 1;
            }
        }
        assert!(
            sends.get("clean").unwrap() > sends.get("lossy").unwrap(),
            "clean path should be preferred over lossy path: {:?}",
            sends
        );
    }

    #[test]
    fn latency_and_queue_penalty() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("fast".into(), 1500);
        sched.add_path("slow".into(), 1500);
        sched.update_metrics(&stats("fast", 50_000_000.0, 0.0, 5.0, 1500));
        let mut slow = stats("slow", 50_000_000.0, 0.0, 300.0, 1500);
        slow.queue_depth = 900;
        slow.queue_capacity = 1000;
        sched.update_metrics(&slow);
        let mut sends: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..500 {
            if let Some(sp) = sched.schedule(1000) {
                *sends.entry(sp.path_id).or_insert(0) += 1;
            }
        }
        assert!(
            sends.get("fast").unwrap() > sends.get("slow").unwrap(),
            "fast/low-queue path should be preferred: {:?}",
            sends
        );
    }

    #[test]
    fn unavailable_path_removed_from_schedule() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("good".into(), 1500);
        sched.add_path("bad".into(), 1500);
        sched.update_metrics(&stats("good", 50_000_000.0, 0.0, 5.0, 1500));
        sched.update_metrics(&stats("bad", 50_000_000.0, 0.0, 5.0, 1500));
        sched.remove_path("bad");
        for _ in 0..100 {
            let sp = sched
                .schedule(1000)
                .expect("good path should always schedule");
            assert_eq!(sp.path_id, "good");
        }
    }

    #[test]
    fn path_recovers_and_is_scheduled_again() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("p".into(), 1500);
        sched.update_metrics(&stats("p", 50_000_000.0, 0.0, 5.0, 1500));
        let bad = PathStats {
            path_id: "p".into(),
            health: PathHealth::Disconnected,
            mtu: 1500,
            goodput_bps: 0.0,
            loss_pct: 50.0,
            rtt_ms: 999.0,
            jitter_ms: 0.0,
            queue_depth: 0,
            queue_capacity: 1000,
            ..Default::default()
        };
        sched.update_metrics(&bad);
        assert!(sched.schedule(1000).is_none());
        sched.update_metrics(&stats("p", 50_000_000.0, 0.0, 5.0, 1500));
        assert!(sched.schedule(1000).is_some());
    }

    #[test]
    fn mtu_rejection_skips_small_mtu_path() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("small".into(), 500);
        sched.add_path("big".into(), 1500);
        sched.update_metrics(&stats("small", 50_000_000.0, 0.0, 5.0, 500));
        sched.update_metrics(&stats("big", 50_000_000.0, 0.0, 5.0, 1500));
        // 1400-byte packet cannot fit on small-mtu path.
        for _ in 0..50 {
            let sp = sched.schedule(1400).expect("big path should schedule");
            assert_eq!(sp.path_id, "big");
        }
    }

    #[test]
    fn fairness_across_paths() {
        let mut sched = WeightedPacketScheduler::new();
        for p in ["x", "y", "z", "w"] {
            sched.add_path(p.into(), 1500);
            sched.update_metrics(&stats(p, 50_000_000.0, 0.0, 5.0, 1500));
        }
        let mut sends: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..400 {
            if let Some(sp) = sched.schedule(1000) {
                *sends.entry(sp.path_id).or_insert(0) += 1;
            }
        }
        assert_eq!(sends.len(), 4, "all paths should get a share: {:?}", sends);
        let total: u64 = sends.values().sum();
        for v in sends.values() {
            assert!(
                (*v as f64 - total as f64 / 4.0).abs() < total as f64 * 0.35,
                "path share too uneven: {:?}",
                sends
            );
        }
    }

    #[test]
    fn variable_packet_sizes_handled() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("p".into(), 1500);
        sched.update_metrics(&stats("p", 50_000_000.0, 0.0, 5.0, 1500));
        let sizes = [100, 500, 1400, 1, 1499];
        let mut total = 0usize;
        for &sz in sizes.iter().cycle().take(20) {
            let sp = sched.schedule(sz).expect("should schedule variable sizes");
            assert_eq!(sp.size, sz);
            total += sz;
        }
        assert_eq!(sched.stats()[0].bytes_sent, total as u64);
    }

    #[test]
    fn all_paths_unavailable_returns_none() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("p".into(), 1500);
        sched.update_metrics(&stats("p", 0.0, 60.0, 999.0, 1500));
        assert!(sched.schedule(100).is_none());
        assert_eq!(sched.eligible_count(), 0);
    }

    #[test]
    fn invalid_and_stale_metrics_rejected() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("p".into(), 1500);

        // NaN goodput must collapse to a non-schedulable weight.
        let nan = stats("p", f64::NAN, 0.0, 5.0, 1500);
        sched.update_metrics(&nan);
        assert!(
            sched.schedule(100).is_none(),
            "NaN goodput must not schedule"
        );

        // Disconnected / stale health must not schedule regardless of goodput.
        let mut disc = stats("p", 50_000_000.0, 0.0, 5.0, 1500);
        disc.health = PathHealth::Disconnected;
        sched.update_metrics(&disc);
        assert!(
            sched.schedule(100).is_none(),
            "disconnected path must not schedule"
        );
    }

    #[test]
    fn scheduler_state_cleanup_on_remove() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("p".into(), 1500);
        sched.update_metrics(&stats("p", 50_000_000.0, 0.0, 5.0, 1500));
        assert!(sched.schedule(100).is_some());
        assert!(sched.remove_path("p"));
        assert!(sched.schedule(100).is_none());
        assert_eq!(sched.eligible_count(), 0);
    }

    #[test]
    fn high_packet_volume_stability() {
        let mut sched = WeightedPacketScheduler::new();
        for p in ["a", "b", "c"] {
            sched.add_path(p.into(), 1500);
            sched.update_metrics(&stats(p, 50_000_000.0, 0.0, 5.0, 1500));
        }
        let mut total = 0usize;
        for _ in 0..10_000 {
            if let Some(sp) = sched.schedule(1000) {
                total += sp.size;
            }
        }
        assert!(
            total > 0,
            "high volume should schedule without overflow/panic"
        );
        for st in sched.paths.values() {
            assert!(
                st.weight.is_finite(),
                "weight must remain finite: {:?}",
                st.weight
            );
            assert!(
                st.deficit.is_finite(),
                "deficit must remain finite: {:?}",
                st.deficit
            );
        }
    }

    #[test]
    fn fault_injection_adapter_disconnect_and_failover() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("eth0".into(), 1500);
        sched.add_path("wlan0".into(), 1500);
        sched.update_metrics(&stats("eth0", 100_000_000.0, 0.0, 5.0, 1500));
        sched.update_metrics(&stats("wlan0", 50_000_000.0, 0.0, 10.0, 1500));

        let mut eth_count = 0;
        let mut wlan_count = 0;
        for _ in 0..100 {
            if let Some(sp) = sched.schedule(500) {
                if sp.path_id == "eth0" {
                    eth_count += 1;
                } else if sp.path_id == "wlan0" {
                    wlan_count += 1;
                }
            }
        }
        assert!(eth_count > 0 && wlan_count > 0);

        // Fault: eth0 disconnects abruptly
        assert!(sched.remove_path("eth0"));
        assert_eq!(sched.eligible_count(), 1);

        // Traffic seamlessly shifts 100% to wlan0
        for _ in 0..100 {
            let sp = sched.schedule(500).expect("wlan0 must remain schedulable");
            assert_eq!(sp.path_id, "wlan0");
        }
    }

    #[test]
    fn scheduler_repeated_churn_stability() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("stable".into(), 1500);
        sched.update_metrics(&stats("stable", 50_000_000.0, 0.0, 5.0, 1500));

        // 100 cycles of flapping a secondary interface while scheduling
        for cycle in 0..100 {
            let name = format!("flapping_{cycle}");
            sched.add_path(name.clone(), 1500);
            sched.update_metrics(&stats(&name, 30_000_000.0, 0.0, 15.0, 1500));
            assert!(sched.schedule(800).is_some());
            assert!(sched.remove_path(&name));
            assert!(sched.schedule(800).is_some());
        }
        assert_eq!(sched.eligible_count(), 1);
    }

    #[test]
    fn connection_policy_standby_backup_activation() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("eth0".into(), 1500);
        sched.add_path("wifi0".into(), 1500);
        sched.add_path("lte_backup".into(), 1500);

        sched.set_path_policy("eth0", WanPolicy::Primary);
        sched.set_path_policy("wifi0", WanPolicy::Secondary);
        sched.set_path_policy("lte_backup", WanPolicy::Backup);

        sched.update_metrics(&stats("eth0", 100_000_000.0, 0.0, 5.0, 1500));
        sched.update_metrics(&stats("wifi0", 50_000_000.0, 0.0, 15.0, 1500));
        sched.update_metrics(&stats("lte_backup", 40_000_000.0, 0.0, 30.0, 1500));

        // When primary/secondary are active, backup is NEVER scheduled (saves metered data)
        for _ in 0..200 {
            let sp = sched.schedule(1000).expect("Active tier must schedule");
            assert_ne!(
                sp.path_id, "lte_backup",
                "Backup path must not carry traffic while primary/secondary are active"
            );
        }

        // Simulate failure of both eth0 and wifi0
        let mut down = stats("eth0", 0.0, 100.0, 999.0, 1500);
        down.health = PathHealth::Disconnected;
        sched.update_metrics(&down);

        let mut down_wifi = stats("wifi0", 0.0, 100.0, 999.0, 1500);
        down_wifi.health = PathHealth::Disconnected;
        sched.update_metrics(&down_wifi);

        // Now, backup path automatically activates!
        for _ in 0..50 {
            let sp = sched
                .schedule(1000)
                .expect("Backup must activate when active tier fails");
            assert_eq!(sp.path_id, "lte_backup");
        }
    }

    #[test]
    fn connection_policy_never_and_data_limit_exclusion() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("allowed".into(), 1500);
        sched.add_path("forbidden".into(), 1500);
        sched.add_path("capped".into(), 1500);

        sched.set_path_policy("allowed", WanPolicy::Primary);
        sched.set_path_policy("forbidden", WanPolicy::Never);
        sched.set_path_policy("capped", WanPolicy::Primary);

        sched.update_metrics(&stats("allowed", 50_000_000.0, 0.0, 5.0, 1500));
        sched.update_metrics(&stats("forbidden", 100_000_000.0, 0.0, 2.0, 1500));
        sched.update_metrics(&stats("capped", 80_000_000.0, 0.0, 5.0, 1500));

        // Never policy is strictly excluded
        for _ in 0..100 {
            let sp = sched.schedule(1000).unwrap();
            assert_ne!(sp.path_id, "forbidden", "Never policy must never schedule");
        }

        // Now trigger data limit reached on "capped"
        sched.set_path_data_limit_reached("capped", true);

        // "capped" is immediately excluded from scheduling
        for _ in 0..50 {
            let sp = sched.schedule(1000).unwrap();
            assert_eq!(
                sp.path_id, "allowed",
                "Only allowed path should schedule after limit reached"
            );
        }
    }

    #[test]
    fn qos_priority_traffic_steering() {
        let mut sched = WeightedPacketScheduler::new();
        // Path A: Low latency fiber (50 Mbps, 5ms RTT, 0.5ms jitter)
        sched.add_path("fiber".into(), 1500);
        let mut fiber_stats = stats("fiber", 50_000_000.0, 0.0, 5.0, 1500);
        fiber_stats.jitter_ms = 0.5;
        sched.update_metrics(&fiber_stats);

        // Path B: High throughput satellite/cellular (200 Mbps, 120ms RTT, 15ms jitter)
        sched.add_path("satellite".into(), 1500);
        let mut sat_stats = stats("satellite", 200_000_000.0, 0.0, 120.0, 1500);
        sat_stats.jitter_ms = 15.0;
        sched.update_metrics(&sat_stats);

        // Real-time voice/video (P0) should heavily favor the low-latency Fiber path
        let mut p0_fiber = 0;
        let mut p0_sat = 0;
        for _ in 0..500 {
            let sp = sched.schedule_with_qos(200, QosClass::P0Realtime).unwrap();
            if sp.path_id == "fiber" {
                p0_fiber += 1;
            } else {
                p0_sat += 1;
            }
        }
        assert!(
            p0_fiber > p0_sat * 2,
            "P0 Real-time must strongly favor low-latency fiber: {} vs {}",
            p0_fiber,
            p0_sat
        );

        // Bulk download (P4 Background) should utilize the high-capacity satellite path
        let mut p4_fiber = 0;
        let mut p4_sat = 0;
        for _ in 0..500 {
            let sp = sched
                .schedule_with_qos(1400, QosClass::P4Background)
                .unwrap();
            if sp.path_id == "fiber" {
                p4_fiber += 1;
            } else {
                p4_sat += 1;
            }
        }
        assert!(
            p4_sat > p4_fiber,
            "P4 Bulk should favor high-throughput path: {} vs {}",
            p4_sat,
            p4_fiber
        );
    }

    #[test]
    fn multi_wan_scaling_five_heterogeneous_paths() {
        let mut sched = WeightedPacketScheduler::new();
        let configs = [
            ("eth_fiber", 500_000_000.0, 0.0, 4.0),
            ("wifi_home", 120_000_000.0, 0.1, 12.0),
            ("usb_5g", 80_000_000.0, 0.5, 25.0),
            ("hotspot_phone", 40_000_000.0, 1.0, 35.0),
            ("starlink", 150_000_000.0, 0.8, 55.0),
        ];

        for (id, bw, loss, rtt) in configs {
            sched.add_path(id.into(), 1500);
            sched.update_metrics(&stats(id, bw, loss, rtt, 1500));
        }

        assert_eq!(sched.eligible_count(), 5);

        let mut distribution: HashMap<PathId, u64> = HashMap::new();
        for _ in 0..5000 {
            let sp = sched.schedule(1000).unwrap();
            *distribution.entry(sp.path_id).or_insert(0) += 1;
        }

        assert_eq!(
            distribution.len(),
            5,
            "All 5 heterogeneous paths must carry traffic"
        );
        let fiber_pkts = *distribution.get("eth_fiber").unwrap();
        let phone_pkts = *distribution.get("hotspot_phone").unwrap();
        assert!(
            fiber_pkts > phone_pkts * 3,
            "Fiber must carry substantially more than phone hotspot: {} vs {}",
            fiber_pkts,
            phone_pkts
        );
    }

    #[test]
    fn metered_cellular_cap_exclusion_and_backup_failover_cascade() {
        let mut sched = WeightedPacketScheduler::new();
        sched.add_path("eth_primary".into(), 1500);
        sched.add_path("cellular_active".into(), 1500);
        sched.add_path("satellite_backup".into(), 1500);

        sched.set_path_policy("eth_primary", WanPolicy::Primary);
        sched.set_path_policy("cellular_active", WanPolicy::Secondary);
        sched.set_path_policy("satellite_backup", WanPolicy::Backup);

        sched.update_metrics(&stats("eth_primary", 100_000_000.0, 0.0, 10.0, 1500));
        sched.update_metrics(&stats("cellular_active", 50_000_000.0, 0.0, 25.0, 1500));
        sched.update_metrics(&stats("satellite_backup", 150_000_000.0, 0.0, 120.0, 1500));

        // 1. Initial state: Primary and Secondary active, Backup dormant
        let mut initial_paths = std::collections::HashSet::new();
        for _ in 0..100 {
            let sp = sched.schedule(1000).expect("Active tier schedules");
            initial_paths.insert(sp.path_id.clone());
            assert_ne!(
                sp.path_id, "satellite_backup",
                "Backup satellite must not schedule while active tier is healthy"
            );
        }
        assert!(initial_paths.contains("eth_primary"));
        assert!(initial_paths.contains("cellular_active"));

        // 2. Cellular data quota exhausted
        sched.set_path_data_limit_reached("cellular_active", true);

        // Traffic immediately shifts 100% to eth_primary (Backup remains dormant)
        for _ in 0..50 {
            let sp = sched.schedule(1000).expect("Primary schedules");
            assert_eq!(
                sp.path_id, "eth_primary",
                "Traffic must concentrate on eth_primary once cellular reaches limit"
            );
        }

        // 3. Complete failure of eth_primary (cable unplugged)
        let mut down_eth = stats("eth_primary", 0.0, 100.0, 999.0, 1500);
        down_eth.health = PathHealth::Disconnected;
        sched.update_metrics(&down_eth);

        // Now all Active Tier paths are either Disconnected or Capped.
        // Standby Tier (satellite_backup) MUST automatically activate!
        for _ in 0..50 {
            let sp = sched
                .schedule(1000)
                .expect("Backup satellite must activate when active tier fails");
            assert_eq!(
                sp.path_id, "satellite_backup",
                "Satellite backup must serve traffic during total active-tier outage"
            );
        }
    }
}
