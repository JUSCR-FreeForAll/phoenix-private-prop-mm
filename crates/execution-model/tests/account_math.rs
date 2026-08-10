//! Exact fee / average-entry / realized-PnL / funding arithmetic, plus
//! summary + report serialization.

use execution_model::{
    FillModelKind, Level, MarkoutReport, ReplayEvent, ReplayRecord, Side, SimConfig, SimSummary,
    Simulator,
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

fn sell_print(price_e6: u64, lots: u64) -> ReplayEvent {
    ReplayEvent::Trade {
        price_e6,
        lots,
        aggressor: Side::Ask,
    }
}

fn buy_print(price_e6: u64, lots: u64) -> ReplayEvent {
    ReplayEvent::Trade {
        price_e6,
        lots,
        aggressor: Side::Bid,
    }
}

/// Optimistic sim, fee 0.5 bps, divisor 100 (1 lot = 0.01 base units).
fn sim() -> Simulator {
    Simulator::new(
        FillModelKind::Optimistic,
        SimConfig {
            maker_fee_bps_e2: 50,
            lot_notional_divisor: 100,
            initial_collateral_e6: 1_000_000_000, // 1000 USDC
            ..SimConfig::default()
        },
    )
}

/// Fill a resting order of `lots` at `price` by printing at it (optimistic).
fn fill_bid(sim: &mut Simulator, seq: &mut u64, ts: &mut i64, price: u64, lots: u64) {
    sim.place(Side::Bid, price, lots);
    *seq += 1;
    *ts += 100;
    let fills = sim.on_event(&rec(*seq, *ts, sell_print(price, lots)));
    assert_eq!(fills.iter().map(|f| f.lots).sum::<u64>(), lots);
}

fn fill_ask(sim: &mut Simulator, seq: &mut u64, ts: &mut i64, price: u64, lots: u64) {
    sim.place(Side::Ask, price, lots);
    *seq += 1;
    *ts += 100;
    let fills = sim.on_event(&rec(*seq, *ts, buy_print(price, lots)));
    assert_eq!(fills.iter().map(|f| f.lots).sum::<u64>(), lots);
}

#[test]
fn maker_fee_is_half_bp_of_notional() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(149_999_000, 150_001_000)));

    // Buy 10 lots (0.1 base units) at $150: notional 15 USDC = 15_000_000 e6.
    // Fee at 0.5 bps: 15_000_000 * 50 / 1_000_000 = 750.
    fill_bid(&mut s, &mut seq, &mut ts, 150_000_000, 10);
    // (bid at 150_000_000 crosses the displayed 150_001_000 ask? No: our bid
    // is below the ask, this is a plain maker fill via the print.)
    assert_eq!(s.account().fees_paid_e6, 750);
    assert_eq!(s.account().collateral_e6, 1_000_000_000 - 750);
    assert_eq!(s.account().inventory_lots, 10);
    assert_eq!(s.account().avg_entry_e6, 150_000_000);
}

#[test]
fn negative_fee_is_a_rebate() {
    let mut s = Simulator::new(
        FillModelKind::Optimistic,
        SimConfig {
            maker_fee_bps_e2: -50,
            lot_notional_divisor: 100,
            initial_collateral_e6: 1_000_000_000,
            ..SimConfig::default()
        },
    );
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(149_999_000, 150_001_000)));
    fill_bid(&mut s, &mut seq, &mut ts, 150_000_000, 10);
    assert_eq!(s.account().fees_paid_e6, -750);
    assert_eq!(s.account().collateral_e6, 1_000_000_000 + 750);
}

#[test]
fn avg_entry_and_realized_pnl() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(99_000_000, 121_000_000)));

    // Buy 10 @ 100, buy 10 @ 110 -> avg 105, inventory 20.
    fill_bid(&mut s, &mut seq, &mut ts, 100_000_000, 10);
    fill_bid(&mut s, &mut seq, &mut ts, 110_000_000, 10);
    assert_eq!(s.account().inventory_lots, 20);
    assert_eq!(s.account().avg_entry_e6, 105_000_000);

    // Sell 5 @ 120: realized (120 - 105) * 5 lots / 100 = 750_000 e6.
    fill_ask(&mut s, &mut seq, &mut ts, 120_000_000, 5);
    assert_eq!(s.account().realized_pnl_e6, 750_000);
    assert_eq!(s.account().inventory_lots, 15);
    assert_eq!(s.account().avg_entry_e6, 105_000_000, "closes keep avg");

    // Sell 20 @ 100: closes 15 at (100-105) => -750_000, flips short 5
    // with avg reset to the fill price.
    fill_ask(&mut s, &mut seq, &mut ts, 100_000_000, 20);
    assert_eq!(s.account().realized_pnl_e6, 750_000 - 750_000);
    assert_eq!(s.account().inventory_lots, -5);
    assert_eq!(s.account().avg_entry_e6, 100_000_000);

    // Buy 5 @ 90: closes the short, (100 - 90) * 5 / 100 = 500_000.
    fill_bid(&mut s, &mut seq, &mut ts, 90_000_000, 5);
    assert_eq!(s.account().realized_pnl_e6, 500_000);
    assert_eq!(s.account().inventory_lots, 0);
    assert_eq!(s.account().avg_entry_e6, 0, "flat resets avg");

    // Collateral = initial + realized - fees.
    let a = s.account();
    assert_eq!(
        a.collateral_e6,
        1_000_000_000 + a.realized_pnl_e6 - a.fees_paid_e6
    );
}

#[test]
fn avg_entry_rounds_to_nearest() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(99_000_000, 111_000_000)));
    // 1 lot @ 100 + 2 lots @ 110 -> exact avg 106.666_666,67 → rounds up.
    fill_bid(&mut s, &mut seq, &mut ts, 100_000_000, 1);
    fill_bid(&mut s, &mut seq, &mut ts, 110_000_000, 2);
    assert_eq!(s.account().avg_entry_e6, 106_666_667);
}

#[test]
fn funding_longs_pay_positive_rate() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    // Mid is exactly 150.
    s.on_event(&rec(seq, ts, book(149_000_000, 151_000_000)));
    fill_bid(&mut s, &mut seq, &mut ts, 150_000_000, 100); // 1 base unit long

    // rate 0.1% (1_000_000 e9) on 150 USDC notional => longs pay 150_000 e6.
    seq += 1;
    ts += 100;
    s.on_event(&rec(seq, ts, ReplayEvent::Funding { rate_e9: 1_000_000 }));
    assert_eq!(s.account().funding_pnl_e6, -150_000);

    // Negative rate: longs receive.
    seq += 1;
    ts += 100;
    s.on_event(&rec(
        seq,
        ts,
        ReplayEvent::Funding {
            rate_e9: -1_000_000,
        },
    ));
    assert_eq!(s.account().funding_pnl_e6, 0);

    // Short inventory pays negative rate.
    fill_ask(&mut s, &mut seq, &mut ts, 150_000_000, 200); // flip to -100
    seq += 1;
    ts += 100;
    s.on_event(&rec(
        seq,
        ts,
        ReplayEvent::Funding {
            rate_e9: -1_000_000,
        },
    ));
    assert_eq!(s.account().funding_pnl_e6, -150_000);
}

#[test]
fn summary_fields_and_serde_roundtrip() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(149_999_000, 150_001_000))); // mid 150
    fill_bid(&mut s, &mut seq, &mut ts, 149_999_000, 10);

    let summary = s.summary();
    assert_eq!(summary.fills, 1);
    assert_eq!(summary.filled_lots, 10);
    assert_eq!(summary.ending_inventory, 10);
    assert_eq!(summary.max_abs_inventory, 10);
    // Bought 1000 e6 under mid on 0.1 base units => 100 e6 captured.
    assert_eq!(summary.gross_spread_capture_e6, 100);
    // Unrealized: (150_000_000 - 149_999_000) * 10 / 100 = 100 e6.
    assert_eq!(summary.unrealized_e6, 100);

    let json = serde_json::to_string(&summary).unwrap();
    let back: SimSummary = serde_json::from_str(&json).unwrap();
    assert_eq!(summary, back);

    let report = MarkoutReport::compute(s.account(), &s.config().markout_horizons_ms.clone());
    let json = serde_json::to_string(&report).unwrap();
    let _back: MarkoutReport = serde_json::from_str(&json).unwrap();
}

#[test]
fn half_life_and_time_in_market() {
    let mut s = sim();
    let (mut seq, mut ts) = (0u64, 1_000i64);
    s.on_event(&rec(seq, ts, book(99_000_000, 101_000_000)));

    // Build to peak 20 at ts x, then halve it 300ms later.
    fill_bid(&mut s, &mut seq, &mut ts, 100_000_000, 20);
    let peak_ts = ts;
    ts += 200;
    fill_ask(&mut s, &mut seq, &mut ts, 100_500_000, 10); // |inv| 10 = half
    let half_ts = ts;
    assert_eq!(s.summary().inventory_half_life_ms, Some(half_ts - peak_ts));
    assert!(s.summary().time_in_market_ms > 0);
}
