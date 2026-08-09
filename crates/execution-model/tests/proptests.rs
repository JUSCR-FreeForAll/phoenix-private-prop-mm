//! Property tests: determinism, and the fill-model dominance invariant
//! `adversarial <= queue_aware <= optimistic` (cumulative filled lots for
//! identical order flow on the same stream).

use proptest::prelude::*;

use execution_model::{
    Fill, FillModelKind, Level, ReplayEvent, ReplayRecord, Side, SimConfig, SimSummary, Simulator,
};

const TICK: u64 = 1_000;
const BASE: u64 = 150_000_000;

/// A scripted step: either a market event or an order-entry action.
#[derive(Debug, Clone)]
enum Action {
    Event(ReplayEvent),
    Place { side: Side, tick: u8, lots: u16 },
    Cancel { nth: u8 },
    CancelAll,
}

fn price(tick: u8) -> u64 {
    BASE + u64::from(tick) * TICK
}

fn arb_side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Bid), Just(Side::Ask)]
}

fn arb_levels() -> impl Strategy<Value = Vec<Level>> {
    proptest::collection::vec(
        (0u8..40, 0u64..300).prop_map(|(t, lots)| Level {
            price_e6: price(t),
            lots,
        }),
        0..5,
    )
}

fn arb_event() -> impl Strategy<Value = ReplayEvent> {
    prop_oneof![
        3 => (arb_side(), 0u8..40, 0u64..300).prop_map(|(side, t, new_lots)| {
            ReplayEvent::L2Delta {
                side,
                price_e6: price(t),
                new_lots,
            }
        }),
        3 => (0u8..40, 1u64..200, arb_side()).prop_map(|(t, lots, aggressor)| {
            ReplayEvent::Trade {
                price_e6: price(t),
                lots,
                aggressor,
            }
        }),
        1 => (arb_levels(), arb_levels()).prop_map(|(bids, asks)| ReplayEvent::L2Snapshot {
            bids,
            asks
        }),
        1 => (-2_000_000i64..2_000_000).prop_map(|rate_e9| ReplayEvent::Funding { rate_e9 }),
    ]
}

fn arb_action() -> impl Strategy<Value = Action> {
    prop_oneof![
        6 => arb_event().prop_map(Action::Event),
        2 => (arb_side(), 0u8..40, 1u16..50).prop_map(|(side, tick, lots)| Action::Place {
            side,
            tick,
            lots
        }),
        1 => (0u8..20).prop_map(|nth| Action::Cancel { nth }),
        1 => Just(Action::CancelAll),
    ]
}

fn arb_script() -> impl Strategy<Value = Vec<Action>> {
    proptest::collection::vec(arb_action(), 1..80)
}

/// Run a script against one simulator; returns (fills, summary).
fn run(kind: FillModelKind, script: &[Action], latency_ms: i64) -> (Vec<Fill>, SimSummary) {
    let cfg = SimConfig {
        maker_fee_bps_e2: 25,
        adversarial_pad_lots: 10,
        latency_ms,
        ..SimConfig::default()
    };
    let mut sim = Simulator::new(kind, cfg);
    let mut fills = Vec::new();
    let mut placed: Vec<u64> = Vec::new();
    let mut seq = 0u64;
    let mut ts = 1_000i64;
    for action in script {
        match action {
            Action::Event(event) => {
                seq += 1;
                ts += 50;
                fills.extend(sim.on_event(&ReplayRecord {
                    seq,
                    ts_ms: ts,
                    slot: seq,
                    event: event.clone(),
                }));
            }
            Action::Place { side, tick, lots } => {
                placed.push(sim.place(*side, price(*tick), u64::from(*lots)));
            }
            Action::Cancel { nth } => {
                if !placed.is_empty() {
                    let id = placed[usize::from(*nth) % placed.len()];
                    sim.cancel(id);
                }
            }
            Action::CancelAll => sim.cancel_all(),
        }
    }
    (fills, sim.summary())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// Same stream + same ops => identical fills and summary, per model.
    #[test]
    fn determinism(script in arb_script(), latency in prop_oneof![Just(0i64), Just(75i64)]) {
        for kind in [
            FillModelKind::Optimistic,
            FillModelKind::QueueAware,
            FillModelKind::Adversarial,
        ] {
            let (fills_a, summary_a) = run(kind, &script, latency);
            let (fills_b, summary_b) = run(kind, &script, latency);
            prop_assert_eq!(&fills_a, &fills_b);
            prop_assert_eq!(&summary_a, &summary_b);
        }
    }

    /// Cumulative fill dominance: adversarial <= queue_aware <= optimistic.
    ///
    /// Holds by construction (see crate docs): per triggering event the
    /// available flow is ordered opt >= qa >= adv, and a strict sweep — the
    /// only adversarial trigger — full-fills every model.
    #[test]
    fn fill_model_dominance(script in arb_script()) {
        let (_, opt) = run(FillModelKind::Optimistic, &script, 0);
        let (_, qa) = run(FillModelKind::QueueAware, &script, 0);
        let (_, adv) = run(FillModelKind::Adversarial, &script, 0);
        prop_assert!(
            adv.filled_lots <= qa.filled_lots,
            "adversarial {} > queue_aware {}",
            adv.filled_lots,
            qa.filled_lots
        );
        prop_assert!(
            qa.filled_lots <= opt.filled_lots,
            "queue_aware {} > optimistic {}",
            qa.filled_lots,
            opt.filled_lots
        );
    }

    /// Fills never invent size: per order, total filled lots <= placed lots.
    #[test]
    fn fills_bounded_by_order_size(script in arb_script()) {
        for kind in [
            FillModelKind::Optimistic,
            FillModelKind::QueueAware,
            FillModelKind::Adversarial,
        ] {
            let (fills, _) = run(kind, &script, 0);
            let mut placed_lots: std::collections::BTreeMap<u64, u64> =
                std::collections::BTreeMap::new();
            let mut sizes: std::collections::BTreeMap<u64, u64> =
                std::collections::BTreeMap::new();
            let mut next = 1u64;
            for action in &script {
                if let Action::Place { lots, .. } = action {
                    sizes.insert(next, u64::from(*lots));
                    next += 1;
                }
            }
            for f in &fills {
                *placed_lots.entry(f.order_id).or_default() += f.lots;
            }
            for (id, filled) in placed_lots {
                prop_assert!(filled <= sizes[&id], "{kind:?}: order {id} overfilled");
            }
        }
    }
}
