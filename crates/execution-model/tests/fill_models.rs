//! Exact fill/no-fill behavior of the three models on hand-built streams.

use execution_model::{
    Fill, FillModelKind, Level, ReplayEvent, ReplayRecord, Side, SimConfig, Simulator,
};

const P_BID: u64 = 149_998_000; // resting bid price under test
const P_ASK: u64 = 150_002_000; // resting ask price under test

fn cfg() -> SimConfig {
    SimConfig {
        maker_fee_bps_e2: 0,
        adversarial_pad_lots: 0,
        ..SimConfig::default()
    }
}

fn rec(seq: u64, ts_ms: i64, event: ReplayEvent) -> ReplayRecord {
    ReplayRecord {
        seq,
        ts_ms,
        slot: seq,
        event,
    }
}

fn snapshot(bid_lots: u64, ask_lots: u64) -> ReplayEvent {
    ReplayEvent::L2Snapshot {
        bids: vec![Level {
            price_e6: P_BID,
            lots: bid_lots,
        }],
        asks: vec![Level {
            price_e6: P_ASK,
            lots: ask_lots,
        }],
    }
}

fn delta(side: Side, price_e6: u64, new_lots: u64) -> ReplayEvent {
    ReplayEvent::L2Delta {
        side,
        price_e6,
        new_lots,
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

/// New simulator with the book seeded and a 10-lot bid resting at `P_BID`
/// behind `queue` displayed lots.
fn sim_with_bid(kind: FillModelKind, queue_lots: u64) -> (Simulator, u64) {
    let mut sim = Simulator::new(kind, cfg());
    sim.on_event(&rec(0, 1_000, snapshot(queue_lots, 80)));
    let id = sim.place(Side::Bid, P_BID, 10);
    (sim, id)
}

fn total_lots(fills: &[Fill]) -> u64 {
    fills.iter().map(|f| f.lots).sum()
}

// ---------------------------------------------------------------------------
// Touch prints
// ---------------------------------------------------------------------------

#[test]
fn touch_print_fills_optimistic_up_to_trade_lots() {
    let (mut sim, id) = sim_with_bid(FillModelKind::Optimistic, 50);
    let fills = sim.on_event(&rec(1, 1_100, sell_print(P_BID, 4)));
    assert_eq!(total_lots(&fills), 4);
    assert_eq!(fills[0].order_id, id);
    assert_eq!(fills[0].price_e6, P_BID);
    assert_eq!(fills[0].side, Side::Bid);
    assert_eq!(sim.order(id).unwrap().lots, 6);
    assert_eq!(sim.account().inventory_lots, 4);
}

#[test]
fn touch_print_never_fills_adversarial() {
    let (mut sim, id) = sim_with_bid(FillModelKind::Adversarial, 50);
    // Even a huge print at our exact price never fills adversarially.
    let fills = sim.on_event(&rec(1, 1_100, sell_print(P_BID, 500)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().lots, 10);
}

#[test]
fn queue_aware_consumes_queue_before_us() {
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 50);
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 50);

    // 30 lots print at our price: all eaten by the queue ahead.
    let fills = sim.on_event(&rec(1, 1_100, sell_print(P_BID, 30)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 20);

    // 25 more: 20 finish the queue, 5 are ours.
    let fills = sim.on_event(&rec(2, 1_200, sell_print(P_BID, 25)));
    assert_eq!(total_lots(&fills), 5);
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 0);
    assert_eq!(sim.order(id).unwrap().lots, 5);
}

#[test]
fn queue_aware_placement_snapshots_displayed_lots() {
    let mut sim = Simulator::new(FillModelKind::QueueAware, cfg());
    sim.on_event(&rec(0, 1_000, snapshot(37, 80)));
    let at_level = sim.place(Side::Bid, P_BID, 5);
    let empty_level = sim.place(Side::Bid, P_BID - 1_000, 5);
    assert_eq!(sim.order(at_level).unwrap().queue_ahead_lots, 37);
    // Level absent from the book => queue_ahead 0.
    assert_eq!(sim.order(empty_level).unwrap().queue_ahead_lots, 0);
}

#[test]
fn adversarial_queue_includes_pad() {
    let mut sim = Simulator::new(
        FillModelKind::Adversarial,
        SimConfig {
            adversarial_pad_lots: 25,
            ..cfg()
        },
    );
    sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
    let id = sim.place(Side::Bid, P_BID, 10);
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 75);

    // Queue reductions never help the adversarial order.
    sim.on_event(&rec(1, 1_100, delta(Side::Bid, P_BID, 5)));
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 75);
}

// ---------------------------------------------------------------------------
// Size reductions and print/delta attribution (queue-aware)
// ---------------------------------------------------------------------------

#[test]
fn pure_size_reduction_reduces_queue() {
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 50);
    // No print: 50 -> 10 is read as 40 lots of cancellations ahead of us.
    sim.on_event(&rec(1, 1_100, delta(Side::Bid, P_BID, 10)));
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 10);

    // 15 lots print: 10 finish the queue, 5 fill us.
    let fills = sim.on_event(&rec(2, 1_200, sell_print(P_BID, 15)));
    assert_eq!(total_lots(&fills), 5);
}

#[test]
fn print_then_delta_is_not_double_counted() {
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 50);

    // Print of 20 at our price consumes 20 of the queue...
    let fills = sim.on_event(&rec(1, 1_100, sell_print(P_BID, 20)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 30);

    // ...and the follow-up delta reflecting that same print must NOT be
    // read as cancellations ahead of us.
    sim.on_event(&rec(2, 1_100, delta(Side::Bid, P_BID, 30)));
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 30);

    // A print of 31 now leaves exactly 1 lot for us — if the delta had been
    // double-counted (queue 10) we would see 21 lots filled.
    let fills = sim.on_event(&rec(3, 1_200, sell_print(P_BID, 31)));
    assert_eq!(total_lots(&fills), 1);
}

#[test]
fn size_increase_joins_behind_us() {
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 50);
    sim.on_event(&rec(1, 1_100, delta(Side::Bid, P_BID, 90)));
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 50);
}

// ---------------------------------------------------------------------------
// Book crossings
// ---------------------------------------------------------------------------

#[test]
fn touch_cross_fills_optimistic_fully_but_not_adversarial() {
    // Ask drops to exactly our bid price.
    let (mut sim, id) = sim_with_bid(FillModelKind::Optimistic, 50);
    let fills = sim.on_event(&rec(1, 1_100, delta(Side::Ask, P_BID, 20)));
    assert_eq!(total_lots(&fills), 10);
    assert!(sim.order(id).is_none());

    let (mut sim, id) = sim_with_bid(FillModelKind::Adversarial, 50);
    let fills = sim.on_event(&rec(1, 1_100, delta(Side::Ask, P_BID, 20)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().lots, 10);
}

#[test]
fn touch_cross_queue_aware_uses_displayed_flow() {
    // Queue 50 ahead; a 20-lot ask lands exactly on our price: flow 20 all
    // goes to the queue, we get nothing.
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 50);
    let fills = sim.on_event(&rec(1, 1_100, delta(Side::Ask, P_BID, 20)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 30);

    // Queue 5 ahead; a 20-lot ask lands on our price: 5 to the queue, 15
    // marketable for us => 10 (our full size) fills.
    let (mut sim, id) = sim_with_bid(FillModelKind::QueueAware, 5);
    let fills = sim.on_event(&rec(1, 1_100, delta(Side::Ask, P_BID, 20)));
    assert_eq!(total_lots(&fills), 10);
    assert!(sim.order(id).is_none());
}

#[test]
fn strict_sweep_fills_all_three_models_in_full() {
    for kind in [
        FillModelKind::Optimistic,
        FillModelKind::QueueAware,
        FillModelKind::Adversarial,
    ] {
        let (mut sim, id) = sim_with_bid(kind, 500);
        // Best ask crashes strictly below our bid: stale-quote sweep.
        let fills = sim.on_event(&rec(1, 1_100, delta(Side::Ask, P_BID - 1_000, 40)));
        assert_eq!(total_lots(&fills), 10, "{kind:?} must fill in full");
        assert_eq!(fills[0].price_e6, P_BID, "{kind:?} fills at our limit");
        assert!(sim.order(id).is_none());
    }
}

// ---------------------------------------------------------------------------
// Ask-side mirror
// ---------------------------------------------------------------------------

#[test]
fn ask_side_is_mirrored() {
    let mut opt = Simulator::new(FillModelKind::Optimistic, cfg());
    let mut adv = Simulator::new(FillModelKind::Adversarial, cfg());
    for sim in [&mut opt, &mut adv] {
        sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
        sim.place(Side::Ask, P_ASK, 10);
    }

    // Buy print at our ask price.
    let print = rec(1, 1_100, buy_print(P_ASK, 6));
    assert_eq!(total_lots(&opt.on_event(&print)), 6);
    assert!(adv.on_event(&print).is_empty());

    // Bid jumps strictly above our ask: both fill the remainder in full.
    let sweep = rec(2, 1_200, delta(Side::Bid, P_ASK + 1_000, 30));
    assert_eq!(total_lots(&opt.on_event(&sweep)), 4);
    assert_eq!(total_lots(&adv.on_event(&sweep)), 10);
    assert_eq!(opt.account().inventory_lots, -10);
    assert_eq!(adv.account().inventory_lots, -10);
}

#[test]
fn prints_on_wrong_side_never_fill() {
    // A *buy* print at our bid price is flow on the other side of the book.
    let (mut sim, id) = sim_with_bid(FillModelKind::Optimistic, 50);
    let fills = sim.on_event(&rec(1, 1_100, buy_print(P_ASK, 40)));
    assert!(fills.is_empty());
    assert_eq!(sim.order(id).unwrap().lots, 10);
}

// ---------------------------------------------------------------------------
// Cancels and latency
// ---------------------------------------------------------------------------

#[test]
fn cancel_semantics() {
    let (mut sim, id) = sim_with_bid(FillModelKind::Optimistic, 50);
    assert!(sim.cancel(id));
    assert!(sim.order(id).is_none());
    assert!(!sim.cancel(id), "double cancel must report unknown");
    assert!(!sim.cancel(9_999));

    // Cancelled order never fills.
    let fills = sim.on_event(&rec(1, 1_100, sell_print(P_BID, 40)));
    assert!(fills.is_empty());
}

#[test]
fn cancel_all_clears_everything() {
    let mut sim = Simulator::new(FillModelKind::Optimistic, cfg());
    sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
    sim.place(Side::Bid, P_BID, 10);
    sim.place(Side::Ask, P_ASK, 10);
    assert_eq!(sim.orders().count(), 2);
    sim.cancel_all();
    assert_eq!(sim.orders().count(), 0);
}

#[test]
fn latency_delays_placement() {
    let mut sim = Simulator::new(
        FillModelKind::Optimistic,
        SimConfig {
            latency_ms: 50,
            ..cfg()
        },
    );
    sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
    let id = sim.place(Side::Bid, P_BID, 10); // effective at ts >= 1050

    // Print before the order is live: no fill, order not yet resting.
    let fills = sim.on_event(&rec(1, 1_010, sell_print(P_BID, 40)));
    assert!(fills.is_empty());
    assert!(sim.order(id).is_none());

    // First event past the latency horizon activates it; the print fills.
    let fills = sim.on_event(&rec(2, 1_060, sell_print(P_BID, 40)));
    assert_eq!(total_lots(&fills), 10);
}

#[test]
fn latency_delays_cancel() {
    let mut sim = Simulator::new(
        FillModelKind::Optimistic,
        SimConfig {
            latency_ms: 50,
            ..cfg()
        },
    );
    sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
    let id = sim.place(Side::Bid, P_BID, 10);
    sim.on_event(&rec(1, 1_060, ReplayEvent::MarketStatus { status: 1 })); // activates
    assert!(sim.order(id).is_some());

    // Cancel submitted at t=1060, effective t>=1110: a print at 1080 still
    // fills us, one at 1120 does not.
    assert!(sim.cancel(id));
    let fills = sim.on_event(&rec(2, 1_080, sell_print(P_BID, 4)));
    assert_eq!(total_lots(&fills), 4);
    let fills = sim.on_event(&rec(3, 1_120, sell_print(P_BID, 4)));
    assert!(fills.is_empty());
    assert!(sim.order(id).is_none());
}

#[test]
fn queue_position_snapshotted_at_activation_not_submission() {
    let mut sim = Simulator::new(
        FillModelKind::QueueAware,
        SimConfig {
            latency_ms: 50,
            ..cfg()
        },
    );
    sim.on_event(&rec(0, 1_000, snapshot(50, 80)));
    let id = sim.place(Side::Bid, P_BID, 10);
    // Level grows to 70 before the order lands: we join behind all 70.
    sim.on_event(&rec(1, 1_020, delta(Side::Bid, P_BID, 70)));
    sim.on_event(&rec(2, 1_060, ReplayEvent::MarketStatus { status: 1 }));
    assert_eq!(sim.order(id).unwrap().queue_ahead_lots, 70);
}
