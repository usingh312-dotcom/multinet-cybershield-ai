//! Client Data Plane Pipeline.
//!
//! Orchestrates the end-to-end bidirectional flow:
//! Wintun IP Packets -> Header Validation -> Flow Classification -> Global Sequencing
//! -> ChaCha20-Poly1305 AEAD Encryption -> Multipath Scheduling -> Interface Sockets
//! -> Network -> Return Packets -> AEAD Decryption -> Reorder Buffer -> Wintun Delivery.
//!
//! Enforces:
//! - Strict monotonic sequence assignment (never reuse an AEAD nonce).
//! - IPv4 / IPv6 packet boundary and header validation.
//! - Multipath scheduling across healthy/degraded paths using Deficit Weighted Round-Robin.
//! - Sliding window reorder buffer to resolve multipath packet jitter and out-of-order delivery.
//! - Bounded queues and backpressure to prevent bufferbloat.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tunnel_protocol::{AeadSessionKeys, AntiReplayFilter, FLAG_DATA};
use uuid::Uuid;

use crate::reorder::{ReorderBuffer, ReorderConfig};
use crate::scheduler::{QosClass, WeightedPacketScheduler};
use crate::wan_registry::WanPathId;
use crate::wintun::{TunError, VirtualTunDevice};

#[derive(Debug, Error)]
pub enum DataPlaneError {
    #[error("TUN interface error: {0}")]
    Tun(#[from] TunError),
    #[error("Cryptographic AEAD error: {0}")]
    Crypto(String),
    #[error("Invalid IP packet header: {0}")]
    InvalidHeader(String),
    #[error("No eligible WAN paths available for scheduling")]
    NoPathsAvailable,
    #[error("Replay or duplicate sequence number {0} detected")]
    ReplayDetected(u64),
    #[error("Reorder buffer full or timeout")]
    BufferExhausted,
    #[error("Socket I/O error: {0}")]
    Io(String),
}

/// 5-tuple IP traffic flow identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FlowKey {
    pub src_ip: IpAddr,
    pub dst_ip: IpAddr,
    pub protocol: u8,
    pub src_port: u16,
    pub dst_port: u16,
}

impl FlowKey {
    /// Computes a stable hash for flow hashing and affinity.
    pub fn flow_hash(&self) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        hasher.finish()
    }
}

/// Validates raw IP packet boundaries and extracts the flow 5-tuple.
pub fn parse_and_validate_ip_packet(packet: &[u8]) -> Result<FlowKey, DataPlaneError> {
    if packet.len() < 20 {
        return Err(DataPlaneError::InvalidHeader(
            "Packet shorter than minimum IPv4 header (20 bytes)".into(),
        ));
    }

    let version = packet[0] >> 4;
    match version {
        4 => {
            let ihl = (packet[0] & 0x0f) as usize * 4;
            if ihl < 20 || ihl > packet.len() {
                return Err(DataPlaneError::InvalidHeader(format!(
                    "Invalid IPv4 IHL {ihl} bytes"
                )));
            }
            let total_len = u16::from_be_bytes([packet[2], packet[3]]) as usize;
            if total_len > packet.len() {
                return Err(DataPlaneError::InvalidHeader(format!(
                    "Truncated IPv4 packet: header reports {total_len} bytes, actual is {}",
                    packet.len()
                )));
            }

            let protocol = packet[9];
            let src_ip = IpAddr::V4(Ipv4Addr::new(
                packet[12], packet[13], packet[14], packet[15],
            ));
            let dst_ip = IpAddr::V4(Ipv4Addr::new(
                packet[16], packet[17], packet[18], packet[19],
            ));

            let mut src_port = 0u16;
            let mut dst_port = 0u16;
            if (protocol == 6 || protocol == 17) && packet.len() >= ihl + 4 {
                src_port = u16::from_be_bytes([packet[ihl], packet[ihl + 1]]);
                dst_port = u16::from_be_bytes([packet[ihl + 2], packet[ihl + 3]]);
            }

            Ok(FlowKey {
                src_ip,
                dst_ip,
                protocol,
                src_port,
                dst_port,
            })
        }
        6 => {
            if packet.len() < 40 {
                return Err(DataPlaneError::InvalidHeader(
                    "Packet shorter than minimum IPv6 header (40 bytes)".into(),
                ));
            }
            let payload_len = u16::from_be_bytes([packet[4], packet[5]]) as usize;
            if 40 + payload_len > packet.len() {
                return Err(DataPlaneError::InvalidHeader(
                    "Truncated IPv6 payload length".into(),
                ));
            }
            let protocol = packet[6]; // Next header
            let src_octets: [u8; 16] = packet[8..24].try_into().unwrap();
            let dst_octets: [u8; 16] = packet[24..40].try_into().unwrap();
            let src_ip = IpAddr::V6(Ipv6Addr::from(src_octets));
            let dst_ip = IpAddr::V6(Ipv6Addr::from(dst_octets));

            let mut src_port = 0u16;
            let mut dst_port = 0u16;
            if (protocol == 6 || protocol == 17) && packet.len() >= 44 {
                src_port = u16::from_be_bytes([packet[40], packet[41]]);
                dst_port = u16::from_be_bytes([packet[42], packet[43]]);
            }

            Ok(FlowKey {
                src_ip,
                dst_ip,
                protocol,
                src_port,
                dst_port,
            })
        }
        other => Err(DataPlaneError::InvalidHeader(format!(
            "Unsupported IP version {other}"
        ))),
    }
}

/// Telemetry metrics for the active data plane pipeline.
#[derive(Debug, Default, Clone)]
pub struct DataPlaneTelemetry {
    pub tx_packets: u64,
    pub tx_bytes: u64,
    pub rx_packets: u64,
    pub rx_bytes: u64,
    pub dropped_packets: u64,
    pub reordered_packets: u64,
    pub auth_failures: u64,
}

/// Client-side data plane pipeline coordinating packet capture, encryption,
/// scheduling, reordering, and delivery.
pub struct ClientDataPlane {
    session_id: Uuid,
    aead: Arc<AeadSessionKeys>,
    tun: Arc<dyn VirtualTunDevice>,
    next_uplink_seq: AtomicU64,
    anti_replay: Mutex<AntiReplayFilter>,
    reorder_buffer: Mutex<ReorderBuffer>,
    scheduler: Mutex<WeightedPacketScheduler>,
    telemetry: Mutex<DataPlaneTelemetry>,
}

impl ClientDataPlane {
    pub fn new(
        session_id: Uuid,
        aead: Arc<AeadSessionKeys>,
        tun: Arc<dyn VirtualTunDevice>,
    ) -> Self {
        Self {
            session_id,
            aead,
            tun,
            next_uplink_seq: AtomicU64::new(1),
            anti_replay: Mutex::new(AntiReplayFilter::new()),
            reorder_buffer: Mutex::new(ReorderBuffer::new(ReorderConfig {
                capacity: 1024,
                max_reorder_timeout: Duration::from_millis(60),
            })),
            scheduler: Mutex::new(WeightedPacketScheduler::new()),
            telemetry: Mutex::new(DataPlaneTelemetry::default()),
        }
    }

    pub fn next_uplink_seq(&self) -> u64 {
        self.next_uplink_seq.fetch_add(1, Ordering::SeqCst)
    }

    pub fn session_id(&self) -> &Uuid {
        &self.session_id
    }

    pub fn telemetry(&self) -> DataPlaneTelemetry {
        self.telemetry.lock().unwrap().clone()
    }

    pub fn scheduler(&self) -> &Mutex<WeightedPacketScheduler> {
        &self.scheduler
    }

    /// Ingests a single packet from the TUN device, validates it, encrypts it,
    /// and formats an encrypted wire frame ready for network transmission.
    pub fn process_outbound_tun_packet(&self) -> Result<(WanPathId, Vec<u8>), DataPlaneError> {
        let packet = self.tun.read_packet()?;
        let flow = parse_and_validate_ip_packet(&packet)?;
        let qos = QosClass::classify(flow.protocol, flow.src_port, flow.dst_port);

        // Allocate monotonic sequence number: guarantees strict nonce uniqueness
        let seq_no = self.next_uplink_seq.fetch_add(1, Ordering::SeqCst);

        // AEAD Encrypt with Kc2r
        let wire = self
            .aead
            .seal_frame_c2r(seq_no, FLAG_DATA, &self.session_id, &packet)
            .map_err(|e| DataPlaneError::Crypto(e.to_string()))?;

        // Schedule packet to eligible path based on QoS class and path policies
        let assigned_path = {
            let mut sched = self.scheduler.lock().unwrap();
            sched
                .schedule_with_qos(packet.len(), qos)
                .ok_or(DataPlaneError::NoPathsAvailable)?
        };

        {
            let mut tel = self.telemetry.lock().unwrap();
            tel.tx_packets = tel.tx_packets.saturating_add(1);
            tel.tx_bytes = tel.tx_bytes.saturating_add(wire.len() as u64);
        }

        Ok((assigned_path.path_id, wire))
    }

    /// Processes an incoming encrypted wire frame from the relay, verifies AEAD tag,
    /// checks anti-replay, reorders packets, and delivers in-order IP packets into Wintun.
    pub fn process_inbound_wire_frame(&self, wire: &[u8]) -> Result<usize, DataPlaneError> {
        // Decrypt with Kr2c
        let (meta, plaintext) = match self.aead.open_frame_r2c(wire) {
            Ok(res) => res,
            Err(e) => {
                let mut tel = self.telemetry.lock().unwrap();
                tel.auth_failures = tel.auth_failures.saturating_add(1);
                tel.dropped_packets = tel.dropped_packets.saturating_add(1);
                return Err(DataPlaneError::Crypto(format!("AEAD open failed: {e}")));
            }
        };

        if meta.flags & FLAG_DATA == 0 {
            return Ok(0); // Ignore non-data frames in data plane
        }

        // Anti-replay check
        {
            let mut filter = self.anti_replay.lock().unwrap();
            if !filter.check_and_update(meta.seq_no) {
                let mut tel = self.telemetry.lock().unwrap();
                tel.dropped_packets = tel.dropped_packets.saturating_add(1);
                return Err(DataPlaneError::ReplayDetected(meta.seq_no));
            }
        }

        // Reorder buffer ingestion
        let ready_packets = {
            let mut buffer = self.reorder_buffer.lock().unwrap();
            buffer.insert(meta.seq_no, plaintext)
        };

        let delivered_count = ready_packets.len();
        for packet in ready_packets {
            let _ = self.tun.write_packet(&packet);
        }

        {
            let mut tel = self.telemetry.lock().unwrap();
            tel.rx_packets = tel.rx_packets.saturating_add(1);
            tel.rx_bytes = tel.rx_bytes.saturating_add(wire.len() as u64);
            if delivered_count > 1 {
                tel.reordered_packets = tel
                    .reordered_packets
                    .saturating_add((delivered_count - 1) as u64);
            }
        }

        Ok(delivered_count)
    }

    /// Flushes any packets held by reorder buffer whose timeout has expired.
    pub fn flush_reorder_timeout(&self) -> usize {
        let ready = {
            let mut buffer = self.reorder_buffer.lock().unwrap();
            buffer.check_timeouts(Instant::now())
        };
        let count = ready.len();
        for packet in ready {
            let _ = self.tun.write_packet(&packet);
        }
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wintun::MockTunDevice;

    fn sample_ipv4_packet() -> Vec<u8> {
        let mut pkt = vec![0u8; 40];
        pkt[0] = 0x45; // Version 4, IHL 5 (20 bytes)
        pkt[2] = 0x00;
        pkt[3] = 40; // Total length = 40
        pkt[9] = 6; // TCP
                    // Src IP: 192.168.1.10
        pkt[12] = 192;
        pkt[13] = 168;
        pkt[14] = 1;
        pkt[15] = 10;
        // Dst IP: 93.184.216.34
        pkt[16] = 93;
        pkt[17] = 184;
        pkt[18] = 216;
        pkt[19] = 34;
        // Src Port: 54321 (0xd431)
        pkt[20] = 0xd4;
        pkt[21] = 0x31;
        // Dst Port: 443 (0x01bb)
        pkt[22] = 0x01;
        pkt[23] = 0xbb;
        pkt
    }

    #[test]
    fn parse_valid_ipv4_packet() {
        let pkt = sample_ipv4_packet();
        let flow = parse_and_validate_ip_packet(&pkt).unwrap();
        assert_eq!(flow.protocol, 6);
        assert_eq!(flow.src_port, 54321);
        assert_eq!(flow.dst_port, 443);
        assert_eq!(flow.src_ip, "192.168.1.10".parse::<IpAddr>().unwrap());
        assert_eq!(flow.dst_ip, "93.184.216.34".parse::<IpAddr>().unwrap());
        assert!(flow.flow_hash() > 0);
    }

    #[test]
    fn parse_truncated_packet_fails() {
        let mut pkt = sample_ipv4_packet();
        pkt.truncate(15);
        assert!(matches!(
            parse_and_validate_ip_packet(&pkt),
            Err(DataPlaneError::InvalidHeader(_))
        ));
    }

    #[test]
    fn data_plane_pipeline_roundtrip() {
        let key = [0x77u8; 32];
        let salt = [0x88u8; 32];
        let aead = Arc::new(AeadSessionKeys::derive(&key, &salt).unwrap());
        let session_id = Uuid::new_v4();
        let mock_tun = Arc::new(MockTunDevice::new("mock-tun", 10));
        let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();

        let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));

        // Add a path to the scheduler and configure healthy metrics
        {
            let mut sched = client.scheduler().lock().unwrap();
            sched.add_path("wan-fiber".into(), 1500);
            sched.update_metrics(&crate::path_manager::PathStats {
                path_id: "wan-fiber".into(),
                health: crate::path_manager::PathHealth::Healthy,
                mtu: 1500,
                goodput_bps: 100_000_000.0,
                rtt_ms: 10.0,
                queue_capacity: 100,
                ..Default::default()
            });
        }

        // Inject packet into TUN
        let original_pkt = sample_ipv4_packet();
        mock_tun.inject_host_packet(original_pkt.clone());

        // Process outbound TUN packet
        let (path_id, wire) = client.process_outbound_tun_packet().unwrap();
        assert_eq!(path_id, "wan-fiber");
        assert!(wire.len() > original_pkt.len());

        // Inbound: simulate relay reflecting packet back via downlink Kr2c
        let downlink_wire = aead
            .seal_frame_r2c(1, FLAG_DATA, &session_id, &original_pkt)
            .unwrap();

        let delivered = client.process_inbound_wire_frame(&downlink_wire).unwrap();
        assert_eq!(delivered, 1);
        assert_eq!(mock_tun.pop_delivered_packet().unwrap(), original_pkt);

        let tel = client.telemetry();
        assert_eq!(tel.tx_packets, 1);
        assert_eq!(tel.rx_packets, 1);
    }

    #[test]
    fn tampered_inbound_packet_rejected() {
        let key = [0x77u8; 32];
        let salt = [0x88u8; 32];
        let aead = Arc::new(AeadSessionKeys::derive(&key, &salt).unwrap());
        let session_id = Uuid::new_v4();
        let mock_tun = Arc::new(MockTunDevice::new("mock-tun", 10));
        let tun: Arc<dyn VirtualTunDevice> = mock_tun.clone();

        let client = ClientDataPlane::new(session_id, Arc::clone(&aead), Arc::clone(&tun));

        let pkt = sample_ipv4_packet();
        let mut wire = aead
            .seal_frame_r2c(1, FLAG_DATA, &session_id, &pkt)
            .unwrap();

        // Corrupt ciphertext
        let len = wire.len();
        wire[len - 1] ^= 0x55;

        assert!(matches!(
            client.process_inbound_wire_frame(&wire),
            Err(DataPlaneError::Crypto(_))
        ));
        assert_eq!(client.telemetry().auth_failures, 1);
    }
}
