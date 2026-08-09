//! Markout ledger correctness on a scripted stream with known mids.

use execution_model::{
    FillModelKind, Level, MarkoutReport, ReplayEvent, ReplayRecord, Side, SimConfig, Simulator,
};

fn rec(seq: u64, ts_ms: i64, event: ReplayEvent) -> ReplayRecord {
    ReplayRecord {
        seq,
        ts_ms,
        slot: seq,
        event,
    }
}

fn book(bid_e6: u64, ask_e6: u64) -> ReplayEvent {
    ReplayEvent::L2Snapshot {
        bids: vec![Level {
            price_e6: bid_e6,
            lots: 1_000,
        }],
        asks: vec![Level {
            price_e6: ask_e6,
            lots: 1_000,
        }],
    }
}

#[test]
fn markouts_sample_mid_at_each_horizon() {
    let cfg = SimConfig {
        maker_fee_bps_e2: 0,
        markout_horizons_ms: vec![100, 500, 1_000],
        ..SimConfig::default()
    };
    let mut sim = Simulator::new(FillModelKind::Optimistic, cfg);

    // t=0: mid 150.000. Rest a 10-lot bid at 149.999 and fill it here.
    sim.on_event(&rec(0, 0, book(149_999_000, 150_001_000)));
    sim.place(Side::Bid, 149_999_000, 10);
    let fills = sim.on_event(&rec(
        1,
        0,
        ReplayEvent::Trade {
            price_e6: 149_999_000,
            lots: 10,
            aggressor: Side::Ask,
        },
    ));
    assert_eq!(fills.len(), 1);

    // t=100: mid moves to 150.010 (h=100 must catch exactly this).
    sim.on_event(&rec(2, 100, book(150_009_000, 150_011_000)));
    // t=300: mid 150.020 (no horizon due; h=500 must NOT see it...
    sim.on_event(&rec(3, 300, book(150_019_000, 150_021_000)));
    // ...because at t=500 the mid is back to 150.005).
    sim.on_event(&rec(4, 500, book(150_004_000, 150_006_000)));
    // h=1000 never arrives: the stream ends at t=600.
    sim.on_event(&rec(5, 600, book(150_004_000, 150_006_000)));

    let mk = &sim.account().markouts[0];
    assert_eq!(mk.mid_at_fill_e6, Some(150_000_000));
    assert_eq!(mk.samples.len(), 3);
    assert_eq!(mk.samples[0].mid_e6, Some(150_010_000)); // h=100
    assert_eq!(mk.samples[1].mid_e6, Some(150_005_000)); // h=500
    assert_eq!(mk.samples[2].mid_e6, None); // h=1000 unresolved

    let report = MarkoutReport::compute(sim.account(), &[100, 500, 1_000]);
    let h100 = &report.horizons[0];
    assert_eq!(h100.fills, 1);
    assert_eq!(h100.resolved_fills, 1);
    assert_eq!(h100.resolved_lots, 10);
    // (150_010_000 - 149_999_000) * +1 * 10 lots = 110_000 e6·lots.
    assert_eq!(h100.total_markout_e6_lots, 110_000);
    assert!((h100.mean_markout_e6_per_lot - 11_000.0).abs() < f64::EPSILON);
    assert_eq!(h100.bid.resolved_lots, 10);
    assert_eq!(h100.ask.resolved_lots, 0);

    let h500 = &report.horizons[1];
    // (150_005_000 - 149_999_000) * 10 = 60_000.
    assert_eq!(h500.total_markout_e6_lots, 60_000);

    let h1000 = &report.horizons[2];
    assert_eq!(h1000.fills, 1);
    assert_eq!(h1000.resolved_fills, 0, "unreached horizon stays out");
    assert_eq!(h1000.total_markout_e6_lots, 0);
    assert!(h1000.mean_markout_e6_per_lot.abs() < f64::EPSILON);
}

#[test]
fn markout_resolves_at_first_event_past_horizon() {
    // The mid recorded for a horizon is the mid at the FIRST event with
    // ts >= fill_ts + horizon, even if that event is late.
    let cfg = SimConfig {
        maker_fee_bps_e2: 0,
        markout_horizons_ms: vec![100],
        ..SimConfig::default()
    };
    let mut sim = Simulator::new(FillModelKind::Optimistic, cfg);
    sim.on_event(&rec(0, 0, book(149_999_000, 150_001_000)));
    sim.place(Side::Bid, 149_999_000, 5);
    sim.on_event(&rec(
        1,
        0,
        ReplayEvent::Trade {
            price_e6: 149_999_000,
            lots: 5,
            aggressor: Side::Ask,
        },
    ));
    // Nothing at t=100; next event only at t=750.
    sim.on_event(&rec(2, 750, book(150_099_000, 150_101_000)));
    assert_eq!(
        sim.account().markouts[0].samples[0].mid_e6,
        Some(150_100_000)
    );
}

#[test]
fn ask_markout_sign_is_mirrored() {
    let cfg = SimConfig {
        maker_fee_bps_e2: 0,
        markout_horizons_ms: vec![100],
        ..SimConfig::default()
    };
    let mut sim = Simulator::new(FillModelKind::Optimistic, cfg);
    sim.on_event(&rec(0, 0, book(149_999_000, 150_001_000)));
    sim.place(Side::Ask, 150_001_000, 10);
    sim.on_event(&rec(
        1,
        0,
        ReplayEvent::Trade {
            price_e6: 150_001_000,
            lots: 10,
            aggressor: Side::Bid,
        },
    ));
    // Mid drops 5 ticks: good for a sell.
    sim.on_event(&rec(2, 100, book(149_994_000, 149_996_000))); // mid 149_995_000
    let report = MarkoutReport::compute(sim.account(), &[100]);
    // (149_995_000 - 150_001_000) * (-1) * 10 = +60_000.
    assert_eq!(report.horizons[0].total_markout_e6_lots, 60_000);
    assert_eq!(report.horizons[0].ask.total_markout_e6_lots, 60_000);
    assert_eq!(report.horizons[0].bid.resolved_fills, 0);
}
