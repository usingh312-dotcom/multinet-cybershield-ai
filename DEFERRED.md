# Deferred Features (Post NM-08.W1 / Post 1 Jan)

The following capabilities are explicitly out of scope for the **NM-08.W1 (Mode A Lock & Stable Release)** milestone and are deferred until after Mode A is fully qualified and shipped as `v0.9.0`:

1. **Mode B True Packet-Level Bonding**
   - Per-packet striping across multiple WAN paths so a single TCP connection can exceed single-link throughput.
2. **Managed VPS / Cloud Bonding Relay**
   - Production relay deployment, horizontal scaling, session authentication hardening, and multi-region egress routing.
3. **WireGuard / Encrypted Multi-Path Tunnel Transport**
   - Replacing or encapsulating raw UDP/relay tunnel frames with WireGuard-grade transport encryption.
4. **Packet Reordering & Adaptive Jitter Buffer Tuning**
   - Production-scale out-of-order reassembly across asymmetric cellular + fiber RTT paths.
5. **Seamless In-Flight TCP Failover**
   - Keeping an established TCP stream alive across a physical adapter drop (in Mode A, established TCP flows are pinned per socket via `IP_UNICAST_IF` and break if their interface drops; only new connections fail over to surviving links).
