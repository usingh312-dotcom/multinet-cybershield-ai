use bonding_engine::{PathStats, QosClass, WanPolicy, WeightedPacketScheduler};
use criterion::{black_box, criterion_group, criterion_main, Criterion};

fn bench_schedule_with_qos(c: &mut Criterion) {
    let mut sched = WeightedPacketScheduler::new();

    // 4 heterogeneous WAN paths
    sched.add_path("eth0".into(), 1500);
    sched.add_path("wifi0".into(), 1500);
    sched.add_path("lte0".into(), 1500);
    sched.add_path("starlink".into(), 1500);

    sched.set_path_policy("eth0", WanPolicy::Primary);
    sched.set_path_policy("wifi0", WanPolicy::Primary);
    sched.set_path_policy("lte0", WanPolicy::Secondary);
    sched.set_path_policy("starlink", WanPolicy::Backup);

    sched.update_metrics(&PathStats {
        path_id: "eth0".into(),
        goodput_bps: 1_000_000_000.0, // 1 Gbps
        loss_pct: 0.0,
        rtt_ms: 3.5,
        jitter_ms: 0.2,
        mtu: 1500,
        queue_depth: 10,
        queue_capacity: 1000,
        health: bonding_engine::PathHealth::Healthy,
        ..Default::default()
    });
    sched.update_metrics(&PathStats {
        path_id: "wifi0".into(),
        goodput_bps: 300_000_000.0, // 300 Mbps
        loss_pct: 0.2,
        rtt_ms: 12.0,
        jitter_ms: 2.5,
        mtu: 1500,
        queue_depth: 30,
        queue_capacity: 1000,
        health: bonding_engine::PathHealth::Healthy,
        ..Default::default()
    });
    sched.update_metrics(&PathStats {
        path_id: "lte0".into(),
        goodput_bps: 80_000_000.0, // 80 Mbps
        loss_pct: 0.8,
        rtt_ms: 35.0,
        jitter_ms: 8.0,
        mtu: 1500,
        queue_depth: 50,
        queue_capacity: 1000,
        health: bonding_engine::PathHealth::Healthy,
        ..Default::default()
    });
    sched.update_metrics(&PathStats {
        path_id: "starlink".into(),
        goodput_bps: 150_000_000.0, // 150 Mbps
        loss_pct: 0.5,
        rtt_ms: 60.0,
        jitter_ms: 15.0,
        mtu: 1500,
        queue_depth: 20,
        queue_capacity: 1000,
        health: bonding_engine::PathHealth::Healthy,
        ..Default::default()
    });

    c.bench_function("schedule_with_qos_p0_realtime", |b| {
        b.iter(|| sched.schedule_with_qos(black_box(160), black_box(QosClass::P0Realtime)))
    });

    c.bench_function("schedule_with_qos_p2_browsing", |b| {
        b.iter(|| sched.schedule_with_qos(black_box(1420), black_box(QosClass::P2Browsing)))
    });

    c.bench_function("schedule_with_qos_p4_bulk", |b| {
        b.iter(|| sched.schedule_with_qos(black_box(1420), black_box(QosClass::P4Background)))
    });
}

criterion_group!(benches, bench_schedule_with_qos);
criterion_main!(benches);
