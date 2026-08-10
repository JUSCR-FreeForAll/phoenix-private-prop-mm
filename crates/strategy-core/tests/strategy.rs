//! PRD test group E (e1..e13) plus property tests for `strategy_core::decide`.
//!
//! Fixture: $150 market ($0.01 tick, 0.001-base lots), $1M NAV vault,
//! research-default parameters. With flat state the half-spread is
//! 650 `bps_e2` (fee 50 + edge 150 + tx 50 + 0.8 * 500 floor vol) ~ $0.0975,
//! and the reprice threshold is max(1 tick, 0.25 * `97_500`) = `24_375` e6.

use shared_types::{QuoteMode, StrategyMode};
use strategy_core::{
    decide, state_hash, Decision, DecisionAction, MarketSnapshot, QuoteIntent, StrategyParams,
    StrategyState, VaultRiskSnapshot, LIVE_QUOTE_NONE, REASON_HARD_INVENTORY,
    REASON_HYSTERESIS_HOLD, REASON_ORACLE_DEGRADED, REASON_SOFT_INVENTORY, REASON_STALE_ORACLE,
    REASON_TOXICITY_ASK_PULLED, REASON_TOXICITY_BID_PULLED,
};

const IDX: u64 = 150_000_000; // $150
const NAV: u128 = 1_000_000_000_000; // $1M
const TICK: u64 = 10_000; // $0.01
const PX_PER_LOT: i128 = 150_000; // notional e6 of one 0.001-base lot at $150

fn params() -> StrategyParams {
    StrategyParams::research_defaults()
}

fn market(index: u64) -> MarketSnapshot {
    MarketSnapshot {
        slot: 1_000,
        now_ts_ms: 10_000_000,
        doppler_sequence: 5,
        doppler_index_e6: index,
        doppler_confidence_e6: 10_000,
        doppler_publish_ts_ms: 9_998_000,
        doppler_status_flags: 0,
        best_bid_e6: index.saturating_sub(2 * TICK),
        best_ask_e6: index.saturating_add(2 * TICK),
        best_bid_lots: 100_000,
        best_ask_lots: 100_000,
        mark_price_e6: index,
        funding_rate_e9: 0,
        recent_signed_flow_lots: 0,
        short_return_bps: 0,
    }
}

fn vault(inventory_notional_e6: i128) -> VaultRiskSnapshot {
    VaultRiskSnapshot {
        inventory_base_lots: (inventory_notional_e6 / PX_PER_LOT) as i64,
        inventory_notional_e6,
        free_collateral_e6: 200_000_000_000, // $200k
        nav_e6: NAV,
        epoch_drawdown_bps: 0,
    }
}

fn intent(d: &Decision) -> QuoteIntent {
    match d.action {
        DecisionAction::Replace(q) => q,
        other => panic!("expected Replace, got {other:?}"),
    }
}

fn notional(price_e6: u64, lots: u64) -> u128 {
    u128::from(price_e6) * u128::from(lots)
}

#[test]
fn e1_flat_inventory_symmetric() {
    let (d, s1) = decide(&market(IDX), &vault(0), &StrategyState::new(), &params()).unwrap();
    let q = intent(&d);
    assert_eq!(q.mode, QuoteMode::BothSides);
    assert_eq!(d.mode, StrategyMode::Normal);
    // Flat inventory: reservation is exactly fair.
    assert_eq!(d.reservation_e6, d.fair_e6);
    // Spread symmetric around the reservation, up to tick rounding.
    let below = d.fair_e6 - q.bid_price_e6;
    let above = q.ask_price_e6 - d.fair_e6;
    assert!(
        below.abs_diff(above) <= 2 * TICK,
        "below={below} above={above}"
    );
    // Sizes symmetric in notional, up to one lot per side.
    let bn = notional(q.bid_price_e6, q.bid_lots);
    let an = notional(q.ask_price_e6, q.ask_lots);
    let tol = u128::from(q.bid_price_e6) + u128::from(q.ask_price_e6);
    assert!(bn.abs_diff(an) <= tol, "bn={bn} an={an}");
    assert_eq!(s1.proposal_sequence, 1);
}

#[test]
fn e2_long_inventory_reservation_below_fair() {
    let (d, _) = decide(
        &market(IDX),
        &vault(100_000_000_000),
        &StrategyState::new(),
        &params(),
    )
    .unwrap();
    assert!(d.reservation_e6 < d.fair_e6);
    assert_eq!(intent(&d).mode, QuoteMode::BothSides);
}

#[test]
fn e3_short_inventory_reservation_above_fair() {
    let (d, _) = decide(
        &market(IDX),
        &vault(-100_000_000_000),
        &StrategyState::new(),
        &params(),
    )
    .unwrap();
    assert!(d.reservation_e6 > d.fair_e6);
    assert_eq!(intent(&d).mode, QuoteMode::BothSides);
}

#[test]
fn e4_soft_limit_size_asymmetry() {
    // Long $160k >= soft cap $150k, below hard cap $250k.
    let (d, _) = decide(
        &market(IDX),
        &vault(160_000_000_000),
        &StrategyState::new(),
        &params(),
    )
    .unwrap();
    let q = intent(&d);
    assert_eq!(q.mode, QuoteMode::BothSides);
    assert_ne!(d.reasons & REASON_SOFT_INVENTORY, 0);
    // Reducing side (ask, sells down the long) must be strictly larger.
    assert!(
        notional(q.ask_price_e6, q.ask_lots) > notional(q.bid_price_e6, q.bid_lots),
        "ask should out-size bid when long past the soft limit"
    );
}

#[test]
fn e5_hard_limit_one_sided_reduce() {
    // Long $260k >= hard cap $250k.
    let v = vault(260_000_000_000);
    let (d, _) = decide(&market(IDX), &v, &StrategyState::new(), &params()).unwrap();
    let q = intent(&d);
    assert_eq!(d.mode, StrategyMode::OneSidedAsk);
    assert_eq!(q.mode, QuoteMode::AskOnly);
    assert_ne!(d.reasons & REASON_HARD_INVENTORY, 0);
    assert_eq!(q.bid_lots, 0);
    assert!(q.ask_lots > 0);
    assert!(q.ask_lots <= v.inventory_base_lots.unsigned_abs());

    // Mirror: short past the hard cap quotes bid only.
    let v = vault(-260_000_000_000);
    let (d, _) = decide(&market(IDX), &v, &StrategyState::new(), &params()).unwrap();
    let q = intent(&d);
    assert_eq!(d.mode, StrategyMode::OneSidedBid);
    assert_eq!(q.mode, QuoteMode::BidOnly);
    assert_eq!(q.ask_lots, 0);
    assert!(q.bid_lots > 0 && q.bid_lots <= v.inventory_base_lots.unsigned_abs());
}

#[test]
fn e6_upside_toxicity_widens_then_removes_ask() {
    let p = params();
    let v = vault(0);
    let (base, _) = decide(&market(IDX), &v, &StrategyState::new(), &p).unwrap();
    let qb = intent(&base);

    // Moderate upside toxicity: buy flow at the normalizer (tox = 0.3).
    let mut mkt = market(IDX);
    mkt.recent_signed_flow_lots = 100_000;
    let (d, _) = decide(&mkt, &v, &StrategyState::new(), &p).unwrap();
    let q = intent(&d);
    assert_eq!(d.fair_e6, base.fair_e6, "flow must not move fair");
    assert!(
        q.ask_price_e6 > qb.ask_price_e6,
        "ask must widen under upside toxicity"
    );
    assert!(q.bid_price_e6 <= qb.bid_price_e6);
    assert!(d.toxicity_e6 > 0);

    // Extreme upside toxicity (imbalance + flow + return + basis = 0.9): ask pulled.
    let mut mkt = market(IDX);
    mkt.recent_signed_flow_lots = 200_000;
    mkt.best_bid_lots = 1_000_000;
    mkt.best_ask_lots = 0; // fully one-sided book: imbalance exactly +1.0
    mkt.short_return_bps = 40;
    mkt.mark_price_e6 = IDX + 600_000; // +40 bps basis shock
    let (d, _) = decide(&mkt, &v, &StrategyState::new(), &p).unwrap();
    let q = intent(&d);
    assert_eq!(d.mode, StrategyMode::OneSidedBid);
    assert_eq!(q.mode, QuoteMode::BidOnly);
    assert_eq!(q.ask_lots, 0);
    assert_ne!(d.reasons & REASON_TOXICITY_ASK_PULLED, 0);
}

#[test]
fn e7_downside_toxicity_widens_then_removes_bid() {
    let p = params();
    let v = vault(0);
    let (base, _) = decide(&market(IDX), &v, &StrategyState::new(), &p).unwrap();
    let qb = intent(&base);

    let mut mkt = market(IDX);
    mkt.recent_signed_flow_lots = -100_000;
    let (d, _) = decide(&mkt, &v, &StrategyState::new(), &p).unwrap();
    let q = intent(&d);
    assert_eq!(d.fair_e6, base.fair_e6);
    assert!(
        q.bid_price_e6 < qb.bid_price_e6,
        "bid must widen under downside toxicity"
    );
    assert!(q.ask_price_e6 >= qb.ask_price_e6);

    let mut mkt = market(IDX);
    mkt.recent_signed_flow_lots = -200_000;
    mkt.best_bid_lots = 0; // fully one-sided book: imbalance exactly -1.0
    mkt.best_ask_lots = 1_000_000;
    mkt.short_return_bps = -40;
    mkt.mark_price_e6 = IDX - 600_000;
    let (d, _) = decide(&mkt, &v, &StrategyState::new(), &p).unwrap();
    let q = intent(&d);
    assert_eq!(d.mode, StrategyMode::OneSidedAsk);
    assert_eq!(q.mode, QuoteMode::AskOnly);
    assert_eq!(q.bid_lots, 0);
    assert_ne!(d.reasons & REASON_TOXICITY_BID_PULLED, 0);
}

#[test]
fn e8_prices_tick_aligned() {
    for inv in [0i128, 100_000_000_000, -100_000_000_000, 260_000_000_000] {
        let (d, _) = decide(&market(IDX), &vault(inv), &StrategyState::new(), &params()).unwrap();
        let q = intent(&d);
        if q.mode.wants_bid() {
            assert!(
                q.bid_price_e6.is_multiple_of(TICK),
                "bid {}",
                q.bid_price_e6
            );
        }
        if q.mode.wants_ask() {
            assert!(
                q.ask_price_e6.is_multiple_of(TICK),
                "ask {}",
                q.ask_price_e6
            );
        }
    }
}

#[test]
fn e9_never_crossed_and_post_only_vs_book() {
    // Normal book.
    let m = market(IDX);
    let (d, _) = decide(&m, &vault(0), &StrategyState::new(), &params()).unwrap();
    let q = intent(&d);
    assert!(q.bid_price_e6 < q.ask_price_e6);
    assert!(q.bid_price_e6 < m.best_ask_e6);
    assert!(q.ask_price_e6 > m.best_bid_e6);

    // Book shifted far below the index: our natural bid would cross the ask.
    let mut m = market(IDX);
    m.best_bid_e6 = IDX - 500_000;
    m.best_ask_e6 = IDX - 400_000;
    let (d, _) = decide(&m, &vault(0), &StrategyState::new(), &params()).unwrap();
    let q = intent(&d);
    if q.mode.wants_bid() {
        assert!(
            q.bid_price_e6 < m.best_ask_e6,
            "post-only bid must not cross"
        );
    }
    if q.mode.wants_ask() {
        assert!(
            q.ask_price_e6 > m.best_bid_e6,
            "post-only ask must not cross"
        );
    }
    if q.mode == QuoteMode::BothSides {
        assert!(q.bid_price_e6 < q.ask_price_e6);
    }
}

#[test]
fn e10_small_move_holds_quotes() {
    let p = params();
    let v = vault(0);
    let (_, s1) = decide(&market(IDX), &v, &StrategyState::new(), &p).unwrap();
    // 20_000 e6 move < threshold 24_375; age 5 slots << 150.
    let mut m2 = market(IDX + 20_000);
    m2.slot = 1_005;
    let (d2, s2) = decide(&m2, &v, &s1, &p).unwrap();
    assert_eq!(d2.action, DecisionAction::HoldQuotes);
    assert_ne!(d2.reasons & REASON_HYSTERESIS_HOLD, 0);
    assert_eq!(s2.proposal_sequence, s1.proposal_sequence);
    assert_eq!(s2.last_quote_bid_e6, s1.last_quote_bid_e6);
    assert_eq!(s2.last_quote_ask_e6, s1.last_quote_ask_e6);
    assert_eq!(s2.last_quote_slot, s1.last_quote_slot);
}

#[test]
fn e11_material_move_replaces() {
    let p = params();
    let v = vault(0);
    let (d1, s1) = decide(&market(IDX), &v, &StrategyState::new(), &p).unwrap();
    let q1 = intent(&d1);
    // 60_000 e6 (4 bps) > threshold 24_375 and small enough to stay Normal.
    let mut m2 = market(IDX + 60_000);
    m2.slot = 1_005;
    let (d2, s2) = decide(&m2, &v, &s1, &p).unwrap();
    let q2 = intent(&d2);
    assert_eq!(s2.proposal_sequence, s1.proposal_sequence + 1);
    assert!(q2.bid_price_e6 > q1.bid_price_e6);
    assert!(q2.ask_price_e6 > q1.ask_price_e6);

    // A stale resting quote must also re-quote, even with zero fair move.
    let mut m3 = market(IDX);
    m3.slot = 1_000 + p.max_quote_age_slots + 1;
    let (d3, s3) = decide(&m3, &v, &s1, &p).unwrap();
    assert!(matches!(d3.action, DecisionAction::Replace(_)));
    assert_eq!(s3.proposal_sequence, s1.proposal_sequence + 1);
}

#[test]
fn e12_stale_or_degraded_oracle_cancels() {
    let p = params();
    let v = vault(0);
    let (_, s1) = decide(&market(IDX), &v, &StrategyState::new(), &p).unwrap();
    assert_ne!(s1.live_quote_mode, LIVE_QUOTE_NONE);

    // Publish timestamp 20s old: max age is 25 slots * 400ms = 10s.
    let mut m2 = market(IDX);
    m2.doppler_publish_ts_ms = m2.now_ts_ms - 20_000;
    let (d2, s2) = decide(&m2, &v, &s1, &p).unwrap();
    assert_eq!(d2.action, DecisionAction::CancelAll);
    assert_eq!(d2.mode, StrategyMode::Halted);
    assert_ne!(d2.reasons & REASON_STALE_ORACLE, 0);
    assert_eq!(s2.live_quote_mode, LIVE_QUOTE_NONE);
    assert_eq!(
        s2.proposal_sequence, s1.proposal_sequence,
        "no risk increase while stale"
    );

    // Degraded-for-trading flag.
    let mut m3 = market(IDX);
    m3.doppler_status_flags = doppler_types::STATUS_DEGRADED_FOR_TRADING;
    let (d3, _) = decide(&m3, &v, &s1, &p).unwrap();
    assert_eq!(d3.action, DecisionAction::CancelAll);
    assert_eq!(d3.mode, StrategyMode::Halted);
    assert_ne!(d3.reasons & REASON_ORACLE_DEGRADED, 0);

    // Once flat (nothing resting), a bad oracle yields NoQuote, never a post.
    let (d4, _) = decide(&m2, &v, &s2, &p).unwrap();
    assert_eq!(d4.action, DecisionAction::NoQuote);
}

#[test]
fn e13_sequence_increments_on_replace_only() {
    let p = params();
    let v = vault(0);
    let s0 = StrategyState::new();
    assert_eq!(s0.proposal_sequence, 0);

    let (d1, s1) = decide(&market(IDX), &v, &s0, &p).unwrap();
    assert!(matches!(d1.action, DecisionAction::Replace(_)));
    assert_eq!(s1.proposal_sequence, 1);

    let mut hold = market(IDX + 20_000);
    hold.slot = 1_002;
    let (d2, s2) = decide(&hold, &v, &s1, &p).unwrap();
    assert_eq!(d2.action, DecisionAction::HoldQuotes);
    assert_eq!(s2.proposal_sequence, 1);

    let mut mv = market(IDX + 60_000);
    mv.slot = 1_004;
    let (d3, s3) = decide(&mv, &v, &s2, &p).unwrap();
    assert!(matches!(d3.action, DecisionAction::Replace(_)));
    assert_eq!(s3.proposal_sequence, 2);

    let mut stale = market(IDX);
    stale.doppler_publish_ts_ms = stale.now_ts_ms - 60_000;
    let (d4, s4) = decide(&stale, &v, &s3, &p).unwrap();
    assert_eq!(d4.action, DecisionAction::CancelAll);
    assert_eq!(s4.proposal_sequence, 2);
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

use proptest::prelude::*;

prop_compose! {
    fn arb_market()(
        index in 10_000_000u64..=1_000_000_000u64,
        conf in 0u64..=50_000u64,
        age_ms in 0i64..=9_000i64,
        bid_off in 1u64..=5_000_000u64,
        ask_off in 1u64..=5_000_000u64,
        bid_lots in 0u64..=1_000_000u64,
        ask_lots in 0u64..=1_000_000u64,
        mark_off in -5_000_000i64..=5_000_000i64,
        funding in -10_000_000i64..=10_000_000i64,
        flow in -1_000_000i64..=1_000_000i64,
        ret in -10_000i32..=10_000i32,
        slot in 0u64..=1_000_000u64,
    ) -> MarketSnapshot {
        MarketSnapshot {
            slot,
            now_ts_ms: 1_000_000_000,
            doppler_sequence: 100,
            doppler_index_e6: index,
            doppler_confidence_e6: conf,
            doppler_publish_ts_ms: 1_000_000_000 - age_ms,
            doppler_status_flags: 0,
            best_bid_e6: index.saturating_sub(bid_off),
            best_ask_e6: index.saturating_add(ask_off),
            best_bid_lots: bid_lots,
            best_ask_lots: ask_lots,
            mark_price_e6: index.saturating_add_signed(mark_off),
            funding_rate_e9: funding,
            recent_signed_flow_lots: flow,
            short_return_bps: ret,
        }
    }
}

prop_compose! {
    fn arb_vault()(
        inv in -500_000_000_000i128..=500_000_000_000i128,
        free in 0i128..=1_000_000_000_000i128,
        nav in 1_000_000_000u128..=10_000_000_000_000u128,
        dd in 0u16..=1_000u16,
    ) -> VaultRiskSnapshot {
        VaultRiskSnapshot {
            inventory_base_lots: (inv / PX_PER_LOT) as i64,
            inventory_notional_e6: inv,
            free_collateral_e6: free,
            nav_e6: nav,
            epoch_drawdown_bps: dd,
        }
    }
}

prop_compose! {
    fn arb_state()(
        fast in 0u64..=10_000_000_000u64,
        slow in 0u64..=10_000_000_000u64,
        last_fair in 0u64..=1_000_000_000u64,
        last_quote_fair in 0u64..=1_000_000_000u64,
        last_bid in 0u64..=1_000_000_000u64,
        last_ask in 0u64..=1_000_000_000u64,
        last_slot in 0u64..=1_000_000u64,
        oracle_seq in 0u64..=200u64,
        prop_seq in 0u64..=1_000u64,
        markout in -1_000_000i64..=1_000_000i64,
        mode in 0u8..=5u8,
        live in prop_oneof![Just(strategy_core::LIVE_QUOTE_NONE), 0u8..=2u8],
    ) -> StrategyState {
        StrategyState {
            ewma_fast_var_e6: fast,
            ewma_slow_var_e6: slow,
            last_fair_e6: last_fair,
            last_index_e6: last_fair,
            last_quote_fair_e6: last_quote_fair,
            last_quote_bid_e6: last_bid,
            last_quote_ask_e6: last_ask,
            last_quote_slot: last_slot,
            last_oracle_sequence: oracle_seq,
            proposal_sequence: prop_seq,
            markout_pressure_e6: markout,
            mode: StrategyMode::from_u8(mode).unwrap(),
            live_quote_mode: live,
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    /// (a) Every Replace is uncrossed, tick-aligned, and inside the
    /// max_quote_deviation band around the doppler index.
    #[test]
    fn prop_replace_stays_in_band(m in arb_market(), v in arb_vault(), st in arb_state()) {
        let p = StrategyParams::research_defaults();
        let (d, _) = decide(&m, &v, &st, &p).unwrap();
        if let DecisionAction::Replace(q) = d.action {
            if q.mode == QuoteMode::BothSides {
                prop_assert!(q.bid_price_e6 < q.ask_price_e6);
            }
            let idx = u128::from(m.doppler_index_e6);
            for (want, px, lots) in [
                (q.mode.wants_bid(), q.bid_price_e6, q.bid_lots),
                (q.mode.wants_ask(), q.ask_price_e6, q.ask_lots),
            ] {
                if want {
                    prop_assert!(px > 0 && lots > 0);
                    prop_assert!(px.is_multiple_of(p.tick_size_e6));
                    let dev = u128::from(px.abs_diff(m.doppler_index_e6)) * 10_000;
                    prop_assert!(dev <= idx * u128::from(p.max_quote_deviation_bps));
                }
            }
        }
    }

    /// (b) decide() is a pure function: identical inputs, identical outputs.
    #[test]
    fn prop_decide_deterministic(m in arb_market(), v in arb_vault(), st in arb_state()) {
        let p = StrategyParams::research_defaults();
        let a = decide(&m, &v, &st, &p).unwrap();
        let b = decide(&m, &v, &st, &p).unwrap();
        prop_assert_eq!(a.0, b.0);
        prop_assert_eq!(a.1, b.1);
        prop_assert_eq!(state_hash(&a.1), state_hash(&b.1));
    }

    /// (c) Inventory at/past the hard cap never produces an order that could
    /// increase |inventory|: only the reducing side posts, at most |inventory|.
    #[test]
    fn prop_beyond_hard_cap_only_reduces(
        m in arb_market(),
        st in arb_state(),
        long in any::<bool>(),
        extra in 0u128..=250_000_000_000u128,
        dd in 0u16..=1_000u16,
    ) {
        let hard = 250_000_000_000i128; // 2500 bps of $1M NAV
        let magnitude = hard + i128::try_from(extra).unwrap();
        let inv = if long { magnitude } else { -magnitude };
        let v = VaultRiskSnapshot {
            inventory_base_lots: (inv / PX_PER_LOT) as i64,
            inventory_notional_e6: inv,
            free_collateral_e6: 200_000_000_000,
            nav_e6: NAV,
            epoch_drawdown_bps: dd,
        };
        let p = StrategyParams::research_defaults();
        let (d, _) = decide(&m, &v, &st, &p).unwrap();
        if let DecisionAction::Replace(q) = d.action {
            if long {
                prop_assert_eq!(q.bid_lots, 0, "long past cap must not bid");
                prop_assert!(q.ask_lots <= v.inventory_base_lots.unsigned_abs());
            } else {
                prop_assert_eq!(q.ask_lots, 0, "short past cap must not ask");
                prop_assert!(q.bid_lots <= v.inventory_base_lots.unsigned_abs());
            }
        }
    }

    /// (d) state_hash is stable for identical state and sensitive to
    /// material field changes.
    #[test]
    fn prop_state_hash_stable_and_sensitive(st in arb_state()) {
        prop_assert_eq!(state_hash(&st), state_hash(&st));
        let mut seq = st;
        seq.proposal_sequence = st.proposal_sequence.wrapping_add(1);
        prop_assert_ne!(state_hash(&st), state_hash(&seq));
        let mut fair = st;
        fair.last_fair_e6 = st.last_fair_e6.wrapping_add(1);
        prop_assert_ne!(state_hash(&st), state_hash(&fair));
        let mut live = st;
        live.live_quote_mode = u8::from(st.live_quote_mode == 0);
        prop_assert_ne!(state_hash(&st), state_hash(&live));
    }

    /// decide() is total: adversarial snapshots never panic.
    #[test]
    fn prop_decide_never_panics(
        words in any::<[u64; 9]>(),
        now_ts in any::<i64>(),
        publish_ts in any::<i64>(),
        funding in any::<i64>(),
        flow in any::<i64>(),
        ret in any::<i32>(),
        flags in any::<u8>(),
        inv in any::<i128>(),
        lots in any::<i64>(),
        free in any::<i128>(),
        nav in any::<u128>(),
        dd in any::<u16>(),
        st in arb_state(),
    ) {
        let m = MarketSnapshot {
            slot: words[0],
            now_ts_ms: now_ts,
            doppler_sequence: words[1],
            doppler_index_e6: words[2],
            doppler_confidence_e6: words[3],
            doppler_publish_ts_ms: publish_ts,
            doppler_status_flags: flags,
            best_bid_e6: words[4],
            best_ask_e6: words[5],
            best_bid_lots: words[6],
            best_ask_lots: words[7],
            mark_price_e6: words[8],
            funding_rate_e9: funding,
            recent_signed_flow_lots: flow,
            short_return_bps: ret,
        };
        let v = VaultRiskSnapshot {
            inventory_base_lots: lots,
            inventory_notional_e6: inv,
            free_collateral_e6: free,
            nav_e6: nav,
            epoch_drawdown_bps: dd,
        };
        let _ = decide(&m, &v, &st, &StrategyParams::research_defaults());
    }
}
