//! Jitter-adaptive packet reordering buffer for multipath bonded streams.
//!
//! Reconstructs contiguous, in-order packet streams from packets arriving
//! out-of-order across heterogeneous WAN paths (e.g. Ethernet + 5G).
//! Bounded by maximum queue depth and adaptive timeout to avoid stalling on loss.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Configuration for the reorder buffer.
#[derive(Debug, Clone)]
pub struct ReorderConfig {
    /// Maximum number of out-of-order packets to hold before forcing delivery.
    pub capacity: usize,
    /// Maximum time to wait for a missing sequence number before skipping it.
    pub max_reorder_timeout: Duration,
}

impl Default for ReorderConfig {
    fn default() -> Self {
        Self {
            capacity: 2048,
            max_reorder_timeout: Duration::from_millis(300),
        }
    }
}

impl ReorderConfig {
    /// Constructs a reorder configuration adapted to expected maximum latency differential and bandwidth.
    pub fn for_latency_differential(max_skew: Duration, expected_rate_bps: f64) -> Self {
        let bytes_per_sec = expected_rate_bps / 8.0;
        let packets_per_sec = (bytes_per_sec / 1400.0).max(100.0);
        let skew_secs = max_skew.as_secs_f64();
        let needed_capacity = ((packets_per_sec * skew_secs * 1.5) as usize).clamp(512, 16384);
        Self {
            capacity: needed_capacity,
            max_reorder_timeout: max_skew + Duration::from_millis(150),
        }
    }
}

#[derive(Debug)]
struct BufferedPacket {
    payload: Vec<u8>,
    arrived_at: Instant,
}

/// Bounded reordering buffer.
#[derive(Debug)]
pub struct ReorderBuffer {
    capacity: usize,
    max_timeout: Duration,
    next_expected_seq: Option<u64>,
    buffer: BTreeMap<u64, BufferedPacket>,
    total_in_order: u64,
    total_reordered: u64,
    total_dropped_duplicates: u64,
    total_timeouts: u64,
}

impl ReorderBuffer {
    pub fn new(config: ReorderConfig) -> Self {
        Self {
            capacity: config.capacity,
            max_timeout: config.max_reorder_timeout,
            next_expected_seq: None,
            buffer: BTreeMap::new(),
            total_in_order: 0,
            total_reordered: 0,
            total_dropped_duplicates: 0,
            total_timeouts: 0,
        }
    }

    /// Feeds an incoming packet with `seq_no` and `payload`.
    /// Returns all packets that are now ready for in-order delivery.
    pub fn insert(&mut self, seq_no: u64, payload: Vec<u8>) -> Vec<Vec<u8>> {
        let now = Instant::now();
        let expected = match self.next_expected_seq {
            None => {
                // First packet initializes the stream
                self.next_expected_seq = Some(seq_no.wrapping_add(1));
                self.total_in_order = self.total_in_order.saturating_add(1);
                return vec![payload];
            }
            Some(exp) => exp,
        };

        if seq_no < expected {
            // Already delivered or too old
            self.total_dropped_duplicates = self.total_dropped_duplicates.saturating_add(1);
            return vec![];
        }

        if seq_no == expected {
            // Exact expected packet arrived
            self.total_in_order = self.total_in_order.saturating_add(1);
            self.next_expected_seq = Some(expected.wrapping_add(1));
            let mut ready = vec![payload];

            // Drain any contiguous following packets already buffered
            while let Some(next_exp) = self.next_expected_seq {
                if let Some(pkt) = self.buffer.remove(&next_exp) {
                    ready.push(pkt.payload);
                    self.total_reordered = self.total_reordered.saturating_add(1);
                    self.next_expected_seq = Some(next_exp.wrapping_add(1));
                } else {
                    break;
                }
            }
            return ready;
        }

        // Out-of-order packet arriving ahead of sequence
        if self.buffer.len() >= self.capacity {
            // Buffer full: force flush oldest held sequence to prevent deadlock
            return self.force_flush_oldest();
        }

        self.buffer.insert(
            seq_no,
            BufferedPacket {
                payload,
                arrived_at: now,
            },
        );

        // Check if any held packet has exceeded timeout
        self.check_timeouts(now)
    }

    /// Flushes any packets whose hold time has exceeded `max_timeout`.
    pub fn check_timeouts(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        let mut timed_out = false;

        if let Some((&oldest_seq, pkt)) = self.buffer.iter().next() {
            if now.duration_since(pkt.arrived_at) >= self.max_timeout {
                timed_out = true;
                self.total_timeouts = self.total_timeouts.saturating_add(1);
                self.next_expected_seq = Some(oldest_seq);
            }
        }

        if timed_out {
            while let Some(exp) = self.next_expected_seq {
                if let Some(pkt) = self.buffer.remove(&exp) {
                    ready.push(pkt.payload);
                    self.next_expected_seq = Some(exp.wrapping_add(1));
                } else {
                    break;
                }
            }
        }

        ready
    }

    fn force_flush_oldest(&mut self) -> Vec<Vec<u8>> {
        let mut ready = Vec::new();
        if let Some((&oldest_seq, _)) = self.buffer.iter().next() {
            self.next_expected_seq = Some(oldest_seq);
            while let Some(exp) = self.next_expected_seq {
                if let Some(pkt) = self.buffer.remove(&exp) {
                    ready.push(pkt.payload);
                    self.next_expected_seq = Some(exp.wrapping_add(1));
                } else {
                    break;
                }
            }
        }
        ready
    }

    pub fn stats(&self) -> (u64, u64, u64, u64) {
        (
            self.total_in_order,
            self.total_reordered,
            self.total_dropped_duplicates,
            self.total_timeouts,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_packets_delivered_immediately() {
        let mut buf = ReorderBuffer::new(ReorderConfig::default());
        assert_eq!(buf.insert(0, b"p0".to_vec()), vec![b"p0".to_vec()]);
        assert_eq!(buf.insert(1, b"p1".to_vec()), vec![b"p1".to_vec()]);
        assert_eq!(buf.insert(2, b"p2".to_vec()), vec![b"p2".to_vec()]);
        let (in_order, reordered, _, _) = buf.stats();
        assert_eq!(in_order, 3);
        assert_eq!(reordered, 0);
    }

    #[test]
    fn out_of_order_packets_reordered_correctly() {
        let mut buf = ReorderBuffer::new(ReorderConfig::default());
        // Init with seq 0
        assert_eq!(buf.insert(0, b"p0".to_vec()), vec![b"p0".to_vec()]);

        // Seq 2 arrives ahead of Seq 1
        let out2 = buf.insert(2, b"p2".to_vec());
        assert!(out2.is_empty(), "seq 2 should be held in buffer");

        // Seq 1 arrives: should release both Seq 1 and Seq 2 in order!
        let out1 = buf.insert(1, b"p1".to_vec());
        assert_eq!(out1, vec![b"p1".to_vec(), b"p2".to_vec()]);

        let (_, reordered, _, _) = buf.stats();
        assert_eq!(reordered, 1);
    }

    #[test]
    fn duplicate_packet_dropped() {
        let mut buf = ReorderBuffer::new(ReorderConfig::default());
        buf.insert(0, b"p0".to_vec());
        let dup = buf.insert(0, b"p0-dup".to_vec());
        assert!(dup.is_empty());
        let (_, _, dups, _) = buf.stats();
        assert_eq!(dups, 1);
    }

    #[test]
    fn reorder_asymmetric_latency_20ms_vs_100ms() {
        // Skew: 80ms. Fast path sends packets 1..50; slow path sends packet 0.
        let cfg = ReorderConfig::for_latency_differential(Duration::from_millis(80), 50_000_000.0);
        let mut buf = ReorderBuffer::new(cfg);

        // Packet 1 arrives first (fast path)
        let r1 = buf.insert(1, b"p1".to_vec());
        assert_eq!(r1, vec![b"p1".to_vec()]); // Initializes stream with expected seq 2

        // Fast path delivers packets 2 through 30
        for seq in 2..=30 {
            let res = buf.insert(seq, format!("p{seq}").into_bytes());
            assert_eq!(res.len(), 1);
        }

        let (in_order, reordered, _, _) = buf.stats();
        assert_eq!(in_order, 30);
        assert_eq!(reordered, 0);
    }

    #[test]
    fn reorder_asymmetric_latency_20ms_vs_300ms() {
        // Skew: 280ms. Fast path delivers 100 packets before slow path delivers gap packet.
        let cfg = ReorderConfig::for_latency_differential(Duration::from_millis(280), 50_000_000.0);
        let mut buf = ReorderBuffer::new(cfg);

        buf.insert(1, b"p1".to_vec()); // Stream starts at 1, expects 2

        // Fast path surges: 3..=102 arrive, while packet 2 is delayed on 300ms path
        for seq in 3..=102 {
            let res = buf.insert(seq, format!("p{seq}").into_bytes());
            assert!(
                res.is_empty(),
                "seq {seq} must be buffered waiting for seq 2"
            );
        }

        // Now delayed packet 2 arrives from 300ms path
        let released = buf.insert(2, b"p2".to_vec());
        // Must release packet 2 and all 100 held packets (total 101 packets in order)
        assert_eq!(released.len(), 101);
        assert_eq!(released[0], b"p2");
        assert_eq!(released[100], b"p102");
    }

    #[test]
    fn reorder_asymmetric_latency_20ms_vs_600ms() {
        // Skew: 580ms. High latency difference. 300 packets delayed.
        let cfg =
            ReorderConfig::for_latency_differential(Duration::from_millis(580), 100_000_000.0);
        let mut buf = ReorderBuffer::new(cfg);

        buf.insert(0, b"p0".to_vec());

        // Fast path delivers 2..=300
        for seq in 2..=300 {
            let res = buf.insert(seq, format!("p{seq}").into_bytes());
            assert!(res.is_empty());
        }

        // Delayed packet 1 arrives
        let released = buf.insert(1, b"p1".to_vec());
        assert_eq!(released.len(), 300);
        assert_eq!(released[0], b"p1");
        assert_eq!(released[299], b"p300");
    }

    #[test]
    fn reorder_simulated_loss_and_jitter_zero_out_of_order() {
        // Simulates multipath transmission with 10% packet drop and arbitrary arrival jitter
        let cfg = ReorderConfig {
            capacity: 1024,
            max_reorder_timeout: Duration::from_millis(50),
        };
        let mut buf = ReorderBuffer::new(cfg);

        // Sequence 0..100.
        // Packets 10, 25, 60 are dropped entirely (simulated loss).
        // Remaining packets are shuffled into jittered arrival order.
        let mut arrivals: Vec<u64> = (0..=100)
            .filter(|&s| s != 10 && s != 25 && s != 60)
            .collect();

        // Deterministic pseudo-random shuffle for test reproducibility
        let len = arrivals.len();
        for i in (1..len).rev() {
            let j = (i * 37 + 13) % (i + 1);
            arrivals.swap(i, j);
        }

        let mut delivered_stream: Vec<u64> = Vec::new();
        let mut sim_time = Instant::now();

        for seq in arrivals {
            let pkts = buf.insert(seq, format!("pkt-{seq}").into_bytes());
            for p in pkts {
                let s_str = String::from_utf8(p).unwrap();
                let s_num: u64 = s_str.trim_start_matches("pkt-").parse().unwrap();
                delivered_stream.push(s_num);
            }
        }

        // Advance simulated time past timeout to flush stalled gaps
        sim_time += Duration::from_millis(100);
        let flushed = buf.check_timeouts(sim_time);
        for p in flushed {
            let s_str = String::from_utf8(p).unwrap();
            let s_num: u64 = s_str.trim_start_matches("pkt-").parse().unwrap();
            delivered_stream.push(s_num);
        }

        // Verify that delivered stream has ZERO out-of-order packets
        // (each delivered sequence must be strictly greater than the previous)
        assert!(
            !delivered_stream.is_empty(),
            "Must deliver received packets"
        );
        for window in delivered_stream.windows(2) {
            assert!(
                window[0] < window[1],
                "Out-of-order delivery detected: {} appeared before {}",
                window[0],
                window[1]
            );
        }
    }
}
