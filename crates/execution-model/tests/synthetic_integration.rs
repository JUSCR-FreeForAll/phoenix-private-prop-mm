//! End-to-end: run all three fill models over the synthetic PRD §14.6
//! worlds with a naive top-of-book joiner, and check the §14.7 expectations
//! that are structural (dominance, determinism, accounting identities).

use execution_model::{FillModelKind, ReplayEvent, Side, SimConfig, SimSummary, Simulator};
use replay_format::synthetic::{generate, GenParams, Scenario};

/// Join the touch on both sides once per book change, requoting when the
/// touch moves. Strategy-agnostic scaffolding — just enough flow to fill.
fn run_joiner(kind: FillModelKind, scenario: Scenario) -> SimSummary {
    let params = GenParams::default();
    let records = generate(scenario, scenario.default_seed(), 30, &params);
    let cfg = SimConfig {
        maker_fee_bps_e2: 25,
        adversarial_pad_lots: 50,
        ..SimConfig::default()
    };
    let mut sim = Simulator::new(kind, cfg);
    let mut quoted: Option<(u64, u64)> = None; // (bid price, ask price)
    for rec in &records {
        sim.on_event(rec);
        if !matches!(
            rec.event,
            ReplayEvent::L2Snapshot { .. } | ReplayEvent::L2Delta { .. }
        ) {
            continue;
        }
        let (Some(bb), Some(ba)) = (sim.book().best_bid(), sim.book().best_ask()) else {
            continue;
        };
        let want = (bb.price_e6, ba.price_e6);
        if quoted != Some(want) {
            sim.cancel_all();
            sim.place(Side::Bid, want.0, 10);
            sim.place(Side::Ask, want.1, 10);
            quoted = Some(want);
        }
    }
    sim.summary()
}

#[test]
fn joiner_over_all_worlds_obeys_dominance_and_accounting() {
    for scenario in Scenario::ALL {
        let opt = run_joiner(FillModelKind::Optimistic, scenario);
        let qa = run_joiner(FillModelKind::QueueAware, scenario);
        let adv = run_joiner(FillModelKind::Adversarial, scenario);

        assert!(
            adv.filled_lots <= qa.filled_lots && qa.filled_lots <= opt.filled_lots,
            "{}: dominance violated (adv {} qa {} opt {})",
            scenario.name(),
            adv.filled_lots,
            qa.filled_lots,
            opt.filled_lots
        );
        assert!(
            opt.filled_lots > 0,
            "{}: optimistic joiner never filled",
            scenario.name()
        );

        for (kind, s) in [("opt", &opt), ("qa", &qa), ("adv", &adv)] {
            assert!(
                s.ending_inventory.unsigned_abs() <= s.max_abs_inventory,
                "{} {kind}: inventory tracker inconsistent",
                scenario.name()
            );
            // Fees are proportional to volume: zero volume => zero fees.
            if s.filled_lots == 0 {
                assert_eq!(s.fees_e6, 0, "{} {kind}", scenario.name());
                assert_eq!(s.realized_e6, 0, "{} {kind}", scenario.name());
            } else {
                assert!(s.fees_e6 > 0, "{} {kind}: missing fees", scenario.name());
            }
        }

        // Deterministic end to end: same world, same ops, same summary.
        let opt2 = run_joiner(FillModelKind::Optimistic, scenario);
        assert_eq!(opt, opt2, "{}: non-deterministic", scenario.name());
    }
}
