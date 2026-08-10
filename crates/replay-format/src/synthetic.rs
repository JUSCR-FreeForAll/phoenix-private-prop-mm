//! Deterministic synthetic scenario generators (PRD §14.6).
//!
//! Ten seeded "worlds" around a SOL-PERP-like market: index near
//! `150_000_000` e6 ($150), tick `1_000` e6 ($0.001), one generator step per
//! 100 ms. All randomness comes from a `ChaCha20` rng seeded with a caller
//! `u64`, so the same `(scenario, seed, duration, params)` always produces a
//! byte-identical stream on every platform.
//!
//! Structural guarantees, maintained by construction and asserted by tests:
//!
//! * the book never crosses, even mid-step: level updates are emitted as
//!   removals/reductions first, additions/increases second;
//! * trades always print at the current touch (best bid for `aggressor=Ask`,
//!   best ask for `aggressor=Bid`) with `lots <=` the displayed size, and
//!   each print is immediately followed by the `L2Delta` that removes the
//!   consumed liquidity;
//! * `seq` is strictly increasing; `ts_ms`/`slot` are non-decreasing.
//!
//! Trade arrivals are Poisson-ish: three Bernoulli trials per 100 ms step
//! (so 0–3 prints per step), with the per-trial probability set by the
//! scenario's flow intensity.

use std::collections::BTreeMap;
use std::path::Path;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha20Rng;
use serde::{Deserialize, Serialize};

use crate::{Level, Manifest, RecordingWriter, ReplayEvent, ReplayRecord, Result, Side};

/// `MarketStatus.status` value for normal trading.
pub const STATUS_TRADING: u8 = 1;
/// `MarketStatus.status` marker for the withdrawal-shock annotation the
/// harness interprets (scenario 9). The generator additionally thins
/// liquidity after emitting it.
pub const STATUS_WITHDRAWAL_SHOCK: u8 = 2;

/// Timestamp of the first record of every synthetic stream (fixed so streams
/// are deterministic).
pub const BASE_TS_MS: i64 = 1_700_000_000_000;
/// Slot of the first record.
pub const BASE_SLOT: u64 = 250_000_000;
/// Milliseconds per synthetic slot.
pub const MS_PER_SLOT: i64 = 400;

/// Duration used by [`write_scenario_files`].
pub const DEFAULT_DURATION_S: u64 = 60;

/// Generation parameters. [`GenParams::default`] is the SOL-PERP-like market
/// from PRD §14.6.
#[derive(Debug, Clone)]
pub struct GenParams {
    /// Starting index / anchor price (e6). Default `150_000_000` ($150).
    pub initial_index_e6: u64,
    /// Price tick (e6). Default `1_000` ($0.001).
    pub tick_e6: u64,
    /// Generator cadence in ms. Default 100.
    pub step_ms: i64,
    /// Displayed ladder depth per side. Default 5.
    pub depth_levels: u64,
    /// Nominal lots per level before scenario scaling/noise. Default 200.
    pub base_level_lots: u64,
    /// Half-spread from center to touch, in ticks. Default 2.
    pub half_spread_ticks: u64,
    /// Max lots of one print before capping at displayed size. Default 50.
    pub max_trade_lots: u64,
    /// Emit an `Index` observation every N steps. Default 5 (500 ms).
    pub index_every_steps: u64,
    /// Emit a `Funding` event every N steps. Default 100 (10 s).
    pub funding_every_steps: u64,
}

impl Default for GenParams {
    fn default() -> Self {
        Self {
            initial_index_e6: 150_000_000,
            tick_e6: 1_000,
            step_ms: 100,
            depth_levels: 5,
            base_level_lots: 200,
            half_spread_ticks: 2,
            max_trade_lots: 50,
            index_every_steps: 5,
            funding_every_steps: 100,
        }
    }
}

/// The ten PRD §14.6 scenario worlds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Scenario {
    StationarySymmetric,
    UpwardJumpBuyPressure,
    DownwardJumpSellPressure,
    MeanRevertingChop,
    PersistentTrend,
    VolRegimeJump,
    FundingShock,
    LiquidityVacuum,
    WithdrawalShock,
    OracleBookDivergence,
}

impl Scenario {
    /// All scenarios, in PRD order (ids 1–10).
    pub const ALL: [Scenario; 10] = [
        Scenario::StationarySymmetric,
        Scenario::UpwardJumpBuyPressure,
        Scenario::DownwardJumpSellPressure,
        Scenario::MeanRevertingChop,
        Scenario::PersistentTrend,
        Scenario::VolRegimeJump,
        Scenario::FundingShock,
        Scenario::LiquidityVacuum,
        Scenario::WithdrawalShock,
        Scenario::OracleBookDivergence,
    ];

    /// PRD scenario number (1-based).
    pub fn id(self) -> u8 {
        match self {
            Self::StationarySymmetric => 1,
            Self::UpwardJumpBuyPressure => 2,
            Self::DownwardJumpSellPressure => 3,
            Self::MeanRevertingChop => 4,
            Self::PersistentTrend => 5,
            Self::VolRegimeJump => 6,
            Self::FundingShock => 7,
            Self::LiquidityVacuum => 8,
            Self::WithdrawalShock => 9,
            Self::OracleBookDivergence => 10,
        }
    }

    /// Snake-case name used for fixture file names.
    pub fn name(self) -> &'static str {
        match self {
            Self::StationarySymmetric => "stationary_symmetric",
            Self::UpwardJumpBuyPressure => "upward_jump_buy_pressure",
            Self::DownwardJumpSellPressure => "downward_jump_sell_pressure",
            Self::MeanRevertingChop => "mean_reverting_chop",
            Self::PersistentTrend => "persistent_trend",
            Self::VolRegimeJump => "vol_regime_jump",
            Self::FundingShock => "funding_shock",
            Self::LiquidityVacuum => "liquidity_vacuum",
            Self::WithdrawalShock => "withdrawal_shock",
            Self::OracleBookDivergence => "oracle_book_divergence",
        }
    }

    /// One-line description for the manifest.
    pub fn description(self) -> &'static str {
        match self {
            Self::StationarySymmetric => "flat mid, symmetric flow, mild mean reversion",
            Self::UpwardJumpBuyPressure => "+30bps jump at T/2 with persistent buy pressure",
            Self::DownwardJumpSellPressure => "-30bps jump at T/2 with persistent sell pressure",
            Self::MeanRevertingChop => "high-vol chop, strong pull back to the anchor",
            Self::PersistentTrend => "steady upward drift, no jumps",
            Self::VolRegimeJump => "low vol first half, 3x tick vol second half",
            Self::FundingShock => "flat price, funding rate spikes 100x at T/2",
            Self::LiquidityVacuum => "depth collapses to 10% and spread widens mid-run",
            Self::WithdrawalShock => "MarketStatus marker at T/2 then persistently thinner book",
            Self::OracleBookDivergence => "index ramps ~1% away from a stationary book",
        }
    }

    /// Fixed per-scenario seed used by [`write_scenario_files`].
    pub fn default_seed(self) -> u64 {
        0x5EED_0000 + u64::from(self.id())
    }

    /// Generate this scenario. See [`generate`].
    pub fn generate(self, seed: u64, duration_s: u64, params: &GenParams) -> Vec<ReplayRecord> {
        generate(self, seed, duration_s, params)
    }
}

// ---------------------------------------------------------------------------
// Per-step scenario plan (pure function of scenario/step/center — all
// randomness stays inside the engine so plans never disturb the rng stream).
// ---------------------------------------------------------------------------

struct StepPlan {
    /// Probability (bps) that the center moves this step.
    vol_bps: u64,
    /// Max magnitude of a center move, in ticks (>= 1).
    max_move_ticks: u64,
    /// Probability (bps) an occurring move is upward.
    up_bias_bps: u64,
    /// Probability (bps) a print's aggressor is the bid (buyer).
    buy_bias_bps: u64,
    /// Per-trial arrival probability (bps); three trials per step.
    trade_intensity_bps: u64,
    /// Ladder size scale (bps of `base_level_lots`).
    liq_scale_bps: u64,
    /// Extra ticks added to the half-spread.
    extra_spread_ticks: u64,
    /// Ladder depth for this step.
    depth_levels: u64,
    /// One-shot center jump (ticks) applied before the diffusive move.
    jump_ticks: Option<i64>,
    /// Funding rate for `Funding` events emitted this step.
    funding_rate_e9: i64,
    /// Offset added to the index price (e6) relative to the book center.
    index_offset_e6: i64,
    /// One-shot `MarketStatus` marker emitted this step.
    status_marker: Option<u8>,
}

#[allow(clippy::cast_possible_wrap)]
fn plan_for(
    scenario: Scenario,
    step: u64,
    total_steps: u64,
    center_ticks: i64,
    anchor_ticks: i64,
    params: &GenParams,
) -> StepPlan {
    let mut p = StepPlan {
        vol_bps: 3_000,
        max_move_ticks: 1,
        up_bias_bps: 5_000,
        buy_bias_bps: 5_000,
        trade_intensity_bps: 4_000,
        liq_scale_bps: 10_000,
        extra_spread_ticks: 0,
        depth_levels: params.depth_levels,
        jump_ticks: None,
        funding_rate_e9: 50_000, // 0.005% per funding event
        index_offset_e6: 0,
        status_marker: None,
    };
    let half = total_steps / 2;
    let revert = |gain_bps_per_tick: i64| -> u64 {
        let delta = center_ticks - anchor_ticks;
        (5_000 - delta * gain_bps_per_tick).clamp(1_500, 8_500) as u64
    };
    match scenario {
        Scenario::StationarySymmetric => {
            p.up_bias_bps = revert(50);
        }
        Scenario::UpwardJumpBuyPressure => {
            p.buy_bias_bps = 6_500;
            p.up_bias_bps = 5_300;
            if step == half {
                p.jump_ticks = Some(300);
            }
        }
        Scenario::DownwardJumpSellPressure => {
            p.buy_bias_bps = 3_500;
            p.up_bias_bps = 4_700;
            if step == half {
                p.jump_ticks = Some(-300);
            }
        }
        Scenario::MeanRevertingChop => {
            p.vol_bps = 6_500;
            p.max_move_ticks = 2;
            p.up_bias_bps = revert(150);
            p.trade_intensity_bps = 5_500;
        }
        Scenario::PersistentTrend => {
            p.vol_bps = 5_000;
            p.up_bias_bps = 6_200;
        }
        Scenario::VolRegimeJump => {
            if step < half {
                p.vol_bps = 1_200;
            } else {
                p.vol_bps = 8_000;
                p.max_move_ticks = 3;
            }
            p.up_bias_bps = revert(30);
        }
        Scenario::FundingShock => {
            p.up_bias_bps = revert(50);
            p.funding_rate_e9 = if step >= half { 5_000_000 } else { 50_000 };
        }
        Scenario::LiquidityVacuum => {
            p.up_bias_bps = revert(50);
            let window_end = half + total_steps / 6;
            if step >= half && step < window_end {
                p.liq_scale_bps = 1_000;
                p.extra_spread_ticks = 5;
                p.depth_levels = params.depth_levels.min(2);
            }
        }
        Scenario::WithdrawalShock => {
            p.up_bias_bps = revert(50);
            if step == half {
                p.status_marker = Some(STATUS_WITHDRAWAL_SHOCK);
            }
            if step >= half {
                p.liq_scale_bps = 4_000;
                p.extra_spread_ticks = 2;
            }
        }
        Scenario::OracleBookDivergence => {
            p.up_bias_bps = revert(150);
            if step >= half && total_steps > 0 {
                // Ramp the index ~1% of the anchor away from the book over
                // the second half.
                let full = (anchor_ticks * params.tick_e6 as i64) / 100;
                let num = (step - half) as i64;
                let den = (total_steps - half).max(1) as i64;
                p.index_offset_e6 = full * num / den;
            }
        }
    }
    p
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

struct Engine {
    rng: ChaCha20Rng,
    params: GenParams,
    out: Vec<ReplayRecord>,
    seq: u64,
    ts_ms: i64,
    bids: BTreeMap<u64, u64>,
    asks: BTreeMap<u64, u64>,
    center_ticks: i64,
}

impl Engine {
    #[allow(clippy::cast_possible_wrap)]
    fn new(seed: u64, params: GenParams) -> Self {
        let center_ticks = (params.initial_index_e6 / params.tick_e6) as i64;
        Self {
            rng: ChaCha20Rng::seed_from_u64(seed),
            params,
            out: Vec::new(),
            seq: 0,
            ts_ms: BASE_TS_MS,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            center_ticks,
        }
    }

    fn push(&mut self, event: ReplayEvent) {
        let slot = BASE_SLOT + ((self.ts_ms - BASE_TS_MS) / MS_PER_SLOT) as u64;
        self.out.push(ReplayRecord {
            seq: self.seq,
            ts_ms: self.ts_ms,
            slot,
            event,
        });
        self.seq += 1;
    }

    fn bps_hit(&mut self, bps: u64) -> bool {
        u64::from(self.rng.gen_range(0..10_000u32)) < bps
    }

    fn level_lots(&mut self, liq_scale_bps: u64) -> u64 {
        let base = (self.params.base_level_lots * liq_scale_bps / 10_000).max(1);
        let noise = self.rng.gen_range(0..=base / 4);
        base + noise
    }

    /// Target ladder for this step. Bids descend from
    /// `center - half_spread`, asks ascend from `center + half_spread`.
    #[allow(clippy::cast_possible_wrap)]
    fn ladder(&mut self, plan: &StepPlan) -> (BTreeMap<u64, u64>, BTreeMap<u64, u64>) {
        let spread = (self.params.half_spread_ticks + plan.extra_spread_ticks) as i64;
        let best_bid_tick = self.center_ticks - spread;
        let best_ask_tick = self.center_ticks + spread;
        let mut bids = BTreeMap::new();
        let mut asks = BTreeMap::new();
        for i in 0..plan.depth_levels {
            let bid_price = (best_bid_tick - i as i64) as u64 * self.params.tick_e6;
            let lots = self.level_lots(plan.liq_scale_bps);
            bids.insert(bid_price, lots);
            let ask_price = (best_ask_tick + i as i64) as u64 * self.params.tick_e6;
            let lots = self.level_lots(plan.liq_scale_bps);
            asks.insert(ask_price, lots);
        }
        (bids, asks)
    }

    fn set_level(&mut self, side: Side, price_e6: u64, new_lots: u64) {
        let map = match side {
            Side::Bid => &mut self.bids,
            Side::Ask => &mut self.asks,
        };
        if new_lots == 0 {
            map.remove(&price_e6);
        } else {
            map.insert(price_e6, new_lots);
        }
        self.push(ReplayEvent::L2Delta {
            side,
            price_e6,
            new_lots,
        });
    }

    /// Diff the live book against the target ladder and emit deltas.
    ///
    /// Removals and reductions go first, additions and increases second, so
    /// a replayer applying deltas one at a time never observes a crossed
    /// book even when the center jumped across the old touch.
    fn refresh(&mut self, target_bids: &BTreeMap<u64, u64>, target_asks: &BTreeMap<u64, u64>) {
        let mut shrink: Vec<(Side, u64, u64)> = Vec::new();
        let mut grow: Vec<(Side, u64, u64)> = Vec::new();
        for (side, current, target) in [
            (Side::Bid, &self.bids, target_bids),
            (Side::Ask, &self.asks, target_asks),
        ] {
            for (&price, &lots) in current {
                match target.get(&price) {
                    None => shrink.push((side, price, 0)),
                    Some(&t) if t < lots => shrink.push((side, price, t)),
                    Some(&t) if t > lots => grow.push((side, price, t)),
                    Some(_) => {}
                }
            }
            for (&price, &lots) in target {
                if !current.contains_key(&price) {
                    grow.push((side, price, lots));
                }
            }
        }
        for (side, price, lots) in shrink.into_iter().chain(grow) {
            self.set_level(side, price, lots);
        }
    }

    /// Poisson-ish arrivals: 0–3 prints per step.
    fn emit_trades(&mut self, plan: &StepPlan) {
        let arrivals = (0..3u8)
            .filter(|_| self.bps_hit(plan.trade_intensity_bps))
            .count();
        for _ in 0..arrivals {
            let buyer_aggresses = self.bps_hit(plan.buy_bias_bps);
            let touch = if buyer_aggresses {
                self.asks.iter().next().map(|(&p, &l)| (p, l))
            } else {
                self.bids.iter().next_back().map(|(&p, &l)| (p, l))
            };
            let Some((price, displayed)) = touch else {
                continue; // side momentarily empty (deep vacuum); refresh restores it
            };
            let want = 1 + self.rng.gen_range(0..self.params.max_trade_lots.max(1));
            let lots = want.min(displayed);
            let (aggressor, passive_side) = if buyer_aggresses {
                (Side::Bid, Side::Ask)
            } else {
                (Side::Ask, Side::Bid)
            };
            self.push(ReplayEvent::Trade {
                price_e6: price,
                lots,
                aggressor,
            });
            self.set_level(passive_side, price, displayed - lots);
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn move_center(&mut self, plan: &StepPlan) {
        if let Some(jump) = plan.jump_ticks {
            self.center_ticks += jump;
        }
        if self.bps_hit(plan.vol_bps) {
            let magnitude = 1 + self.rng.gen_range(0..plan.max_move_ticks.max(1)) as i64;
            let up = self.bps_hit(plan.up_bias_bps);
            self.center_ticks += if up { magnitude } else { -magnitude };
        }
    }

    #[allow(clippy::cast_possible_wrap)]
    fn emit_index(&mut self, plan: &StepPlan) {
        let noise_ticks = i64::from(self.rng.gen_range(0..5u32)) - 2;
        let px =
            (self.center_ticks + noise_ticks) * self.params.tick_e6 as i64 + plan.index_offset_e6;
        let confidence = 10_000 + u64::from(self.rng.gen_range(0..10_000u32));
        self.push(ReplayEvent::Index {
            price_e6: px.max(1) as u64,
            confidence_e6: confidence,
            source_count: 3,
            status_flags: 0,
        });
    }

    fn snapshot_event(&self) -> ReplayEvent {
        let bids = self
            .bids
            .iter()
            .rev()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
            .collect();
        let asks = self
            .asks
            .iter()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
            .collect();
        ReplayEvent::L2Snapshot { bids, asks }
    }
}

/// Generate one scenario world as a record stream.
///
/// The stream starts with `MarketStatus(TRADING)`, an `Index` observation
/// and a full `L2Snapshot`, then advances in `params.step_ms` steps for
/// `duration_s` seconds. Same inputs → byte-identical output.
pub fn generate(
    scenario: Scenario,
    seed: u64,
    duration_s: u64,
    params: &GenParams,
) -> Vec<ReplayRecord> {
    let mut e = Engine::new(seed, params.clone());
    let anchor_ticks = e.center_ticks;
    let total_steps = (duration_s * 1_000) / params.step_ms.max(1) as u64;

    e.push(ReplayEvent::MarketStatus {
        status: STATUS_TRADING,
    });
    e.push(ReplayEvent::Index {
        price_e6: params.initial_index_e6,
        confidence_e6: 10_000,
        source_count: 3,
        status_flags: 0,
    });
    let plan0 = plan_for(
        scenario,
        0,
        total_steps,
        e.center_ticks,
        anchor_ticks,
        params,
    );
    let (bids, asks) = e.ladder(&plan0);
    e.bids = bids;
    e.asks = asks;
    let snap = e.snapshot_event();
    e.push(snap);

    for step in 0..total_steps {
        e.ts_ms += params.step_ms;
        let plan = plan_for(
            scenario,
            step,
            total_steps,
            e.center_ticks,
            anchor_ticks,
            params,
        );
        if let Some(status) = plan.status_marker {
            e.push(ReplayEvent::MarketStatus { status });
        }
        e.emit_trades(&plan);
        e.move_center(&plan);
        let (target_bids, target_asks) = e.ladder(&plan);
        e.refresh(&target_bids, &target_asks);
        if params.index_every_steps > 0 && step % params.index_every_steps == 0 {
            e.emit_index(&plan);
        }
        if params.funding_every_steps > 0 && step > 0 && step % params.funding_every_steps == 0 {
            e.push(ReplayEvent::Funding {
                rate_e9: plan.funding_rate_e9,
            });
        }
    }
    e.out
}

/// Convenience wrappers, one per PRD §14.6 world.
macro_rules! scenario_fn {
    ($(#[$doc:meta])* $name:ident, $variant:ident) => {
        $(#[$doc])*
        pub fn $name(seed: u64, duration_s: u64, params: &GenParams) -> Vec<ReplayRecord> {
            generate(Scenario::$variant, seed, duration_s, params)
        }
    };
}

scenario_fn!(
    /// Scenario 1: flat mid, symmetric flow.
    stationary_symmetric,
    StationarySymmetric
);
scenario_fn!(
    /// Scenario 2: upward jump at T/2 with buy pressure.
    upward_jump_buy_pressure,
    UpwardJumpBuyPressure
);
scenario_fn!(
    /// Scenario 3: downward jump at T/2 with sell pressure.
    downward_jump_sell_pressure,
    DownwardJumpSellPressure
);
scenario_fn!(
    /// Scenario 4: high-vol mean-reverting chop.
    mean_reverting_chop,
    MeanRevertingChop
);
scenario_fn!(
    /// Scenario 5: persistent upward trend.
    persistent_trend,
    PersistentTrend
);
scenario_fn!(
    /// Scenario 6: volatility regime jump at T/2.
    vol_regime_jump,
    VolRegimeJump
);
scenario_fn!(
    /// Scenario 7: funding-rate shock at T/2.
    funding_shock,
    FundingShock
);
scenario_fn!(
    /// Scenario 8: liquidity vacuum window mid-run.
    liquidity_vacuum,
    LiquidityVacuum
);
scenario_fn!(
    /// Scenario 9: withdrawal-shock marker plus thinner book.
    withdrawal_shock,
    WithdrawalShock
);
scenario_fn!(
    /// Scenario 10: oracle/index diverging from the book.
    oracle_book_divergence,
    OracleBookDivergence
);

/// Emit all ten scenarios into `dir` as `NN_<name>.jsonl` +
/// `NN_<name>.manifest.json`, using each scenario's
/// [`Scenario::default_seed`], [`DEFAULT_DURATION_S`] and default params.
/// Used to build `fixtures/synthetic/`.
pub fn write_scenario_files(dir: impl AsRef<Path>) -> Result<Vec<Manifest>> {
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    let params = GenParams::default();
    let mut manifests = Vec::with_capacity(Scenario::ALL.len());
    for scenario in Scenario::ALL {
        let records = generate(
            scenario,
            scenario.default_seed(),
            DEFAULT_DURATION_S,
            &params,
        );
        let name = format!("{:02}_{}", scenario.id(), scenario.name());
        let mut writer = RecordingWriter::create(
            dir,
            &name,
            scenario.description(),
            "replay-format::synthetic",
        )?;
        for rec in &records {
            writer.append(rec)?;
        }
        manifests.push(writer.finalize()?);
    }
    Ok(manifests)
}
