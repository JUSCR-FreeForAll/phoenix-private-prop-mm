//! Pure deterministic v0 inventory-aware maker (PRD §9.4–§9.13).
//!
//! [`decide`] is a total function `(MarketSnapshot, VaultRiskSnapshot,
//! StrategyState, StrategyParams) -> (Decision, StrategyState)`: no clocks,
//! no randomness, no floats, no I/O, checked/saturating integer math only.
//! Re-running it over recorded snapshots reproduces every quote bit-for-bit.
//!
//! # Scale conventions (used everywhere in this crate)
//! - `*_e6`: fixed point with `1_000_000 == 1.0` (weights, multipliers,
//!   normalized quantities such as `q_norm`, toxicity).
//! - Prices: USDC e6 per base unit (`u64`).
//! - Sizes: base lots (`u64`); `lot_notional_divisor` lots = 1.0 base unit.
//! - Notionals: e6 (`u128`/`i128`).
//! - `*_bps`: basis points (1e-4). `*_bps_e2`: hundredths of a basis point,
//!   i.e. `1 bps_e2 == 1e-6` of price — so
//!   `price_delta_e6 = price_e6 * x_bps_e2 / 1_000_000`.
//! - EWMA variance state (`ewma_*_var_e6`): variance of per-decision fair
//!   returns measured in bps², scaled by 1e6. `var_e6 = var_bps² * 1e6`,
//!   hence `isqrt(var_e6) = vol_bps * 1e3` (vol in bps, e3 fixed point).
//! - `funding_rate_e9`: fraction of notional per funding interval, 1e9 = 100%
//!   (`bps_e2 = funding_rate_e9 / 1_000`).
//!
//! # Decision reasons
//! [`Decision::reasons`] is a bitset of `REASON_*` flags explaining which
//! triggers fired; purely diagnostic, never consumed by logic.

#![no_std]

use doppler_types::{MS_PER_SLOT, STATUS_DEGRADED_FOR_TRADING, STATUS_HALTED};
use shared_types::{QuoteMode, StrategyMode};

pub use risk_engine::MarginParams;
/// PRD §9.3 vault risk snapshot — identical to the risk-engine layout.
pub use risk_engine::PositionSnapshot as VaultRiskSnapshot;

/// Fixed-point unit: `1_000_000 == 1.0`.
const ONE_E6: i128 = 1_000_000;
const ONE_E6_U: u128 = 1_000_000;
const BPS: u128 = 10_000;

/// `StrategyState::live_quote_mode` value meaning "nothing resting".
pub const LIVE_QUOTE_NONE: u8 = u8::MAX;

// Reason bitflags (Decision::reasons).
/// Oracle older than `max_oracle_age_slots` or sequence regressed.
pub const REASON_STALE_ORACLE: u32 = 1 << 0;
/// Oracle halted/degraded/zero-price or confidence too wide.
pub const REASON_ORACLE_DEGRADED: u32 = 1 << 1;
/// `epoch_drawdown_bps >= max_epoch_drawdown_bps` — reduce-only.
pub const REASON_DRAWDOWN: u32 = 1 << 2;
/// Margin buffer breached at the current position.
pub const REASON_MARGIN_BUFFER: u32 = 1 << 3;
/// `|inventory| >= hard_inventory_bps_nav` of NAV — reducing side only.
pub const REASON_HARD_INVENTORY: u32 = 1 << 4;
/// `|inventory| >= soft_inventory_bps_nav` of NAV — size asymmetry active.
pub const REASON_SOFT_INVENTORY: u32 = 1 << 5;
/// Upside toxicity beyond cutoff — ask withdrawn.
pub const REASON_TOXICITY_ASK_PULLED: u32 = 1 << 6;
/// Downside toxicity beyond cutoff — bid withdrawn.
pub const REASON_TOXICITY_BID_PULLED: u32 = 1 << 7;
/// Horizon vol above `wide_vol_bps_e2` — Wide mode spreads.
pub const REASON_WIDE_VOL: u32 = 1 << 8;
/// Reprice hysteresis held the previous quotes.
pub const REASON_HYSTERESIS_HOLD: u32 = 1 << 9;
/// NAV is zero — nothing to risk.
pub const REASON_ZERO_NAV: u32 = 1 << 10;
/// A desired price was clamped to / fell outside the deviation band.
pub const REASON_BAND_CLAMPED: u32 = 1 << 11;
/// A side sized to zero lots (capacity, margin, or reduce cap).
pub const REASON_SIZE_EXHAUSTED: u32 = 1 << 12;
/// A price was adjusted (or dropped) to avoid crossing the visible book.
pub const REASON_BOOK_AVOID_CROSS: u32 = 1 << 13;

// ---------------------------------------------------------------------------
// Parameters
// ---------------------------------------------------------------------------

/// All strategy tuning, integer-only. See crate docs for scales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrategyParams {
    // Fair value (§9.4): fair = index + w_basis*clamp(basis) + w_micro*clamp(micro-index).
    /// Weight on the (mark - index) basis component, e6.
    pub w_basis_e6: u64,
    /// Weight on the (microprice - index) component, e6.
    pub w_micro_e6: u64,
    /// Basis contribution clamped to ± this many bps of index.
    pub basis_cap_bps: u16,
    /// Microprice contribution clamped to ± this many bps of index.
    pub microprice_cap_bps: u16,

    // Spread build-up (§9.7), all bps_e2 (0.01 bps units) unless noted.
    /// Maker fee compensation.
    pub maker_fee_bps_e2: u32,
    /// Minimum edge demanded per fill.
    pub min_edge_bps_e2: u32,
    /// Transaction / re-quote cost buffer.
    pub tx_buffer_bps_e2: u32,
    /// Multiplier on horizon vol added to the half-spread, e6.
    pub vol_multiplier_e6: u64,
    /// Full-toxicity spread contribution, whole bps (toxicity==1.0 adds this).
    pub max_toxicity_bps: u16,

    // Inventory (§9.6 / §9.8).
    /// Reservation shift at |`q_norm`| == 1, bps of fair (before regime mult).
    pub inventory_skew_at_limit_bps: u16,
    /// Soft inventory limit, bps of NAV (size asymmetry beyond this).
    pub soft_inventory_bps_nav: u16,
    /// Hard inventory limit, bps of NAV (one-sided reduce beyond this);
    /// also the normalizer for `q_norm`.
    pub hard_inventory_bps_nav: u16,
    /// Per-order base size, bps of NAV.
    pub base_order_notional_bps_nav: u16,
    /// Size multiplier slope: increasing side scaled by
    /// `1 - max(±q_norm, 0) * inventory_size_skew_e6`, e6.
    pub inventory_size_skew_e6: u64,

    // Repricing (§9.11).
    /// Hold quotes while |fair move| < max(tick, frac * `half_spread`), e6 frac.
    pub reprice_threshold_frac_e6: u64,
    /// Force a re-quote when resting quotes get older than this many slots.
    pub max_quote_age_slots: u64,

    // Market structure.
    /// Price tick, e6. Bids floor to tick, asks ceil.
    pub tick_size_e6: u64,
    /// Base lots per 1.0 base unit.
    pub lot_notional_divisor: u64,
    /// Self-imposed price band vs the doppler index, bps (mirror of the
    /// vault's `max_quote_deviation_bps` so proposals are never rejected).
    pub max_quote_deviation_bps: u16,

    // Volatility (§9.5). Variance state scale: bps² * 1e6.
    /// Fast EWMA alpha, e6.
    pub ewma_alpha_fast_e6: u64,
    /// Slow EWMA alpha, e6.
    pub ewma_alpha_slow_e6: u64,
    /// Variance floor (regime floor), bps² * 1e6.
    pub regime_floor_var_e6: u64,
    /// Decision steps the resting quote is exposed for; horizon vol =
    /// step vol * sqrt(steps).
    pub quote_horizon_steps: u32,
    /// Cap on the fast/slow variance ratio used to scale inventory skew, e6.
    pub vol_regime_cap_e6: u64,
    /// Horizon vol (`bps_e2`) at or above which Wide mode triggers.
    pub wide_vol_bps_e2: u32,
    /// Half-spread multiplier applied in Wide mode, e6 (>= 1e6).
    pub wide_spread_mult_e6: u64,

    // Toxicity (§9.9): clamp01 of weighted normalized inputs, weights e6.
    /// Weight of top-of-book imbalance.
    pub a_imbalance_e6: u64,
    /// Weight of recent signed taker flow.
    pub a_flow_e6: u64,
    /// Weight of the short-horizon return.
    pub a_short_return_e6: u64,
    /// Weight of the basis shock (mark vs index).
    pub a_basis_e6: u64,
    /// Weight of the persisted markout pressure state.
    pub a_markout_e6: u64,
    /// Signed flow normalizer: |flow| >= this many lots => contribution ±1.
    pub flow_norm_lots: u64,
    /// Short-return normalizer, bps.
    pub short_return_norm_bps: u16,
    /// Basis-shock normalizer, bps.
    pub basis_norm_bps: u16,
    /// Per-decision decay of `markout_pressure_e6`, e6.
    pub markout_decay_e6: u64,
    /// |signed toxicity| at or above this pulls the adverse side, e6.
    pub toxicity_cutoff_e6: u32,

    // Funding inventory penalty (§9.7): applied to the side that would grow
    // the funding-paying inventory, scaled by |q_norm|.
    /// Multiplier on the funding rate, e6.
    pub funding_penalty_mult_e6: u64,
    /// Cap on the funding penalty, `bps_e2`.
    pub funding_penalty_cap_bps_e2: u32,

    // Oracle guard bounds (mirror RiskConfig; doppler-types semantics).
    /// Max oracle age in slots (400 ms each, `doppler_types::MS_PER_SLOT`).
    pub max_oracle_age_slots: u64,
    /// Max confidence/price ratio, bps.
    pub max_oracle_confidence_bps: u16,

    // Risk mirrors used for sizing and mode selection (§9.10 / §9.12).
    /// Venue margin schedule.
    pub margin: MarginParams,
    /// Margin buffer, bps (mirror of `RiskConfig::min_margin_buffer_bps`).
    pub min_margin_buffer_bps: u16,
    /// Drawdown gate, bps (mirror of `RiskConfig::max_epoch_drawdown_bps`).
    pub max_epoch_drawdown_bps: u16,
}

impl StrategyParams {
    /// Conservative research defaults (PRD §9.10) for a ~$150 market with
    /// $0.01 ticks and 0.001-base lots.
    pub fn research_defaults() -> Self {
        Self {
            w_basis_e6: 500_000,
            w_micro_e6: 250_000,
            basis_cap_bps: 20,
            microprice_cap_bps: 10,
            maker_fee_bps_e2: 50,
            min_edge_bps_e2: 150,
            tx_buffer_bps_e2: 50,
            vol_multiplier_e6: 800_000,
            max_toxicity_bps: 8,
            inventory_skew_at_limit_bps: 20,
            soft_inventory_bps_nav: 1_500,
            hard_inventory_bps_nav: 2_500,
            base_order_notional_bps_nav: 100,
            inventory_size_skew_e6: 700_000,
            reprice_threshold_frac_e6: 250_000,
            max_quote_age_slots: 150,
            tick_size_e6: 10_000,
            lot_notional_divisor: 1_000,
            max_quote_deviation_bps: 100,
            ewma_alpha_fast_e6: 200_000,
            ewma_alpha_slow_e6: 20_000,
            regime_floor_var_e6: 1_000_000,
            quote_horizon_steps: 25,
            vol_regime_cap_e6: 3_000_000,
            wide_vol_bps_e2: 2_000,
            wide_spread_mult_e6: 2_000_000,
            a_imbalance_e6: 300_000,
            a_flow_e6: 300_000,
            a_short_return_e6: 200_000,
            a_basis_e6: 100_000,
            a_markout_e6: 100_000,
            flow_norm_lots: 100_000,
            short_return_norm_bps: 20,
            basis_norm_bps: 20,
            markout_decay_e6: 800_000,
            toxicity_cutoff_e6: 900_000,
            funding_penalty_mult_e6: 1_000_000,
            funding_penalty_cap_bps_e2: 200,
            max_oracle_age_slots: 25,
            max_oracle_confidence_bps: 50,
            margin: MarginParams {
                initial_margin_bps: 500,
                maintenance_margin_bps: 300,
            },
            min_margin_buffer_bps: 2_000,
            max_epoch_drawdown_bps: 500,
        }
    }

    /// Structural sanity; [`decide`] rejects invalid params with
    /// [`StrategyError::InvalidParams`].
    pub fn validate(&self) -> bool {
        let e6 = 1_000_000u64;
        self.tick_size_e6 > 0
            && self.lot_notional_divisor > 0
            && self.max_quote_deviation_bps > 0
            && self.w_basis_e6 <= e6
            && self.w_micro_e6 <= e6
            && self.hard_inventory_bps_nav > 0
            && self.hard_inventory_bps_nav >= self.soft_inventory_bps_nav
            && u64::from(self.hard_inventory_bps_nav) <= 10_000
            && u64::from(self.base_order_notional_bps_nav) <= 10_000
            && self.inventory_size_skew_e6 <= e6
            && self.reprice_threshold_frac_e6 <= e6
            && self.ewma_alpha_fast_e6 <= e6
            && self.ewma_alpha_slow_e6 <= e6
            && self.quote_horizon_steps >= 1
            && self.wide_spread_mult_e6 >= e6
            && self.markout_decay_e6 <= e6
            && self.toxicity_cutoff_e6 >= 1
            && self.max_oracle_age_slots > 0
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// Private strategy state carried between decisions. Plain integers only
/// (fixed layout, trivially serializable); see crate docs for scales.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StrategyState {
    /// Fast EWMA of squared fair returns, bps² * 1e6.
    pub ewma_fast_var_e6: u64,
    /// Slow EWMA of squared fair returns, bps² * 1e6.
    pub ewma_slow_var_e6: u64,
    /// Fair value at the previous decision, e6 (0 = never computed).
    pub last_fair_e6: u64,
    /// Doppler index at the previous decision, e6.
    pub last_index_e6: u64,
    /// Fair value at the last `Replace`, e6 (hysteresis anchor).
    pub last_quote_fair_e6: u64,
    /// Last posted bid price, e6 (0 = side not posted).
    pub last_quote_bid_e6: u64,
    /// Last posted ask price, e6 (0 = side not posted).
    pub last_quote_ask_e6: u64,
    /// Slot of the last `Replace`.
    pub last_quote_slot: u64,
    /// Highest doppler sequence observed.
    pub last_oracle_sequence: u64,
    /// Monotone proposal sequence; increments only on `Replace`.
    pub proposal_sequence: u64,
    /// Signed markout pressure carried into toxicity, e6 in [-1e6, 1e6].
    /// Fed by the fill monitor via [`record_markout`], decays every decision.
    pub markout_pressure_e6: i64,
    /// Strategy mode after the previous decision.
    pub mode: StrategyMode,
    /// `QuoteMode as u8` of the resting quotes, [`LIVE_QUOTE_NONE`] if none.
    pub live_quote_mode: u8,
}

impl StrategyState {
    pub fn new() -> Self {
        Self {
            ewma_fast_var_e6: 0,
            ewma_slow_var_e6: 0,
            last_fair_e6: 0,
            last_index_e6: 0,
            last_quote_fair_e6: 0,
            last_quote_bid_e6: 0,
            last_quote_ask_e6: 0,
            last_quote_slot: 0,
            last_oracle_sequence: 0,
            proposal_sequence: 0,
            markout_pressure_e6: 0,
            mode: StrategyMode::Normal,
            live_quote_mode: LIVE_QUOTE_NONE,
        }
    }
}

impl Default for StrategyState {
    fn default() -> Self {
        Self::new()
    }
}

/// Fold an observed fill markout into the toxicity state: negative markout
/// (we were adversely selected) pushes pressure toward the direction the
/// market moved. `signed_markout_e6` is clamped to ±1e6.
pub fn record_markout(state: &mut StrategyState, signed_markout_e6: i64) {
    let sum = i128::from(state.markout_pressure_e6) + i128::from(signed_markout_e6);
    state.markout_pressure_e6 = clamp_pm_one_e6(sum);
}

// ---------------------------------------------------------------------------
// Inputs and outputs
// ---------------------------------------------------------------------------

/// Everything the strategy may look at for one decision (PRD §9.3). The
/// oracle validity fields carry the doppler-types guard inputs so staleness
/// is judged deterministically from the snapshot, never from a clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarketSnapshot {
    pub slot: u64,
    /// Snapshot capture time, unix ms (input data, not a clock read).
    pub now_ts_ms: i64,
    pub doppler_sequence: u64,
    /// Robust index price, e6.
    pub doppler_index_e6: u64,
    /// Absolute confidence interval, e6.
    pub doppler_confidence_e6: u64,
    /// Publisher timestamp, unix ms.
    pub doppler_publish_ts_ms: i64,
    /// `doppler_types::STATUS_*` bits.
    pub doppler_status_flags: u8,
    pub best_bid_e6: u64,
    pub best_ask_e6: u64,
    pub best_bid_lots: u64,
    pub best_ask_lots: u64,
    pub mark_price_e6: u64,
    /// Funding per interval, 1e9 = 100% of notional; positive = longs pay.
    pub funding_rate_e9: i64,
    /// Net taker flow over the recent window, base lots (buys positive).
    pub recent_signed_flow_lots: i64,
    /// Short-horizon index return, bps.
    pub short_return_bps: i32,
}

/// What to do with the resting quotes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionAction {
    /// Keep resting quotes untouched (hysteresis).
    HoldQuotes,
    /// Cancel-and-replace with this intent.
    Replace(QuoteIntent),
    /// Cancel everything resting, post nothing.
    CancelAll,
    /// Nothing resting and nothing worth posting.
    NoQuote,
}

/// A concrete two-sided (or one-sided) quote. Unposted sides are zeroed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuoteIntent {
    pub mode: QuoteMode,
    pub bid_price_e6: u64,
    pub bid_lots: u64,
    pub ask_price_e6: u64,
    pub ask_lots: u64,
}

/// Decision plus telemetry. `reasons` is a `REASON_*` bitset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub action: DecisionAction,
    pub mode: StrategyMode,
    pub fair_e6: u64,
    pub reservation_e6: u64,
    /// |signed toxicity|, e6 in [0, 1e6].
    pub toxicity_e6: u32,
    /// Horizon volatility, whole bps (rounded).
    pub vol_bps: u32,
    pub reasons: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyError {
    /// `StrategyParams::validate` failed.
    InvalidParams,
}

// ---------------------------------------------------------------------------
// Small integer helpers (saturating, total)
// ---------------------------------------------------------------------------

#[inline]
fn clamp_pm_one_e6(v: i128) -> i64 {
    v.clamp(-ONE_E6, ONE_E6) as i64
}

#[inline]
fn bps_u128(base: u128, bps: u16) -> u128 {
    base.saturating_mul(u128::from(bps)) / BPS
}

/// `prev + alpha * (sample - prev)` in e6 fixed point, saturating.
#[inline]
fn ewma_update(prev_e6: u64, sample_e6: u64, alpha_e6: u64) -> u64 {
    let a = u128::from(alpha_e6.min(1_000_000));
    let v = a
        .saturating_mul(u128::from(sample_e6))
        .saturating_add((ONE_E6_U - a).saturating_mul(u128::from(prev_e6)))
        / ONE_E6_U;
    u64::try_from(v).unwrap_or(u64::MAX)
}

/// Largest tick multiple <= p (0 if p < tick).
#[inline]
fn floor_tick(p: u128, tick: u64) -> u64 {
    let t = u128::from(tick.max(1));
    let p = p.min(u128::from(u64::MAX));
    u64::try_from(p / t * t).unwrap_or(0)
}

/// Smallest tick multiple >= p, clamped to the largest representable one.
#[inline]
fn ceil_tick(p: u128, tick: u64) -> u64 {
    let t = u128::from(tick.max(1));
    let max_aligned = u128::from(u64::MAX) / t * t;
    let r = p.div_ceil(t).saturating_mul(t);
    u64::try_from(r.min(max_aligned)).unwrap_or(u64::MAX)
}

// ---------------------------------------------------------------------------
// decide()
// ---------------------------------------------------------------------------

struct SideQuote {
    price_e6: u64,
    lots: u64,
}

/// Cancel whatever is resting; `NoQuote` when nothing is.
fn wind_down(st: &mut StrategyState) -> DecisionAction {
    if st.live_quote_mode == LIVE_QUOTE_NONE {
        DecisionAction::NoQuote
    } else {
        st.live_quote_mode = LIVE_QUOTE_NONE;
        st.last_quote_bid_e6 = 0;
        st.last_quote_ask_e6 = 0;
        DecisionAction::CancelAll
    }
}

/// One deterministic decision step (PRD §9.4–§9.13). Never panics; malformed
/// market data degrades to `CancelAll`/`NoQuote` rather than erroring.
pub fn decide(
    market: &MarketSnapshot,
    risk: &VaultRiskSnapshot,
    state: &StrategyState,
    params: &StrategyParams,
) -> Result<(Decision, StrategyState), StrategyError> {
    if !params.validate() {
        return Err(StrategyError::InvalidParams);
    }
    let mut st = *state;
    let mut reasons: u32 = 0;

    // --- 1. Oracle guard (doppler-types semantics; §8.4 / §9.12) -----------
    let mut oracle_bad: u32 = 0;
    if market.doppler_index_e6 == 0 {
        oracle_bad |= REASON_ORACLE_DEGRADED;
    }
    if market.doppler_status_flags & (STATUS_HALTED | STATUS_DEGRADED_FOR_TRADING) != 0 {
        oracle_bad |= REASON_ORACLE_DEGRADED;
    }
    if u128::from(market.doppler_confidence_e6).saturating_mul(BPS)
        > u128::from(market.doppler_index_e6)
            .saturating_mul(u128::from(params.max_oracle_confidence_bps))
    {
        oracle_bad |= REASON_ORACLE_DEGRADED;
    }
    let max_age_ms =
        i64::try_from(params.max_oracle_age_slots.saturating_mul(MS_PER_SLOT)).unwrap_or(i64::MAX);
    if market
        .now_ts_ms
        .saturating_sub(market.doppler_publish_ts_ms)
        > max_age_ms
    {
        oracle_bad |= REASON_STALE_ORACLE;
    }
    if market.doppler_sequence < st.last_oracle_sequence {
        oracle_bad |= REASON_STALE_ORACLE;
    }
    if oracle_bad != 0 {
        // Do not learn from a bad oracle; cancel and go Halted. Risk-reducing
        // exits run through the reduce-only path, not through quoting.
        st.mode = StrategyMode::Halted;
        let action = wind_down(&mut st);
        let d = Decision {
            action,
            mode: StrategyMode::Halted,
            fair_e6: st.last_fair_e6,
            reservation_e6: st.last_fair_e6,
            toxicity_e6: 0,
            vol_bps: 0,
            reasons: oracle_bad,
        };
        return Ok((d, st));
    }
    st.last_oracle_sequence = market.doppler_sequence;

    // --- 2. Fair value (§9.4): index + clamped basis + clamped microprice --
    let index_u = market.doppler_index_e6;
    let index = i128::from(index_u);
    let mut fair_i = index;
    let mut basis_bps: i128 = 0;
    if market.mark_price_e6 > 0 {
        let raw_basis = i128::from(market.mark_price_e6).saturating_sub(index);
        basis_bps = raw_basis.saturating_mul(10_000) / index.max(1);
        let cap = index.saturating_mul(i128::from(params.basis_cap_bps)) / 10_000;
        let clamped = raw_basis.clamp(-cap, cap);
        fair_i =
            fair_i.saturating_add(clamped.saturating_mul(i128::from(params.w_basis_e6)) / ONE_E6);
    }
    let book_ok =
        market.best_bid_e6 > 0 && market.best_ask_e6 > 0 && market.best_bid_e6 < market.best_ask_e6;
    let total_best_lots = u128::from(market.best_bid_lots) + u128::from(market.best_ask_lots);
    if book_ok && market.best_bid_lots > 0 && market.best_ask_lots > 0 {
        let micro = u128::from(market.best_bid_e6)
            .saturating_mul(u128::from(market.best_ask_lots))
            .saturating_add(
                u128::from(market.best_ask_e6).saturating_mul(u128::from(market.best_bid_lots)),
            )
            / total_best_lots;
        let cap = index.saturating_mul(i128::from(params.microprice_cap_bps)) / 10_000;
        let delta = i128::try_from(micro)
            .unwrap_or(i128::MAX)
            .saturating_sub(index);
        let clamped = delta.clamp(-cap, cap);
        fair_i =
            fair_i.saturating_add(clamped.saturating_mul(i128::from(params.w_micro_e6)) / ONE_E6);
    }
    let fair = u64::try_from(fair_i.clamp(1, i128::from(u64::MAX))).unwrap_or(1);

    // --- 3. EWMA variance of fair returns (§9.5) ---------------------------
    if st.last_fair_e6 > 0 {
        let r_bps = (i128::from(fair).saturating_sub(i128::from(st.last_fair_e6)))
            .saturating_mul(10_000)
            / i128::from(st.last_fair_e6);
        let r_bps = r_bps.clamp(-100_000, 100_000).unsigned_abs();
        let r2_e6 = r_bps.saturating_mul(r_bps).saturating_mul(ONE_E6_U);
        let r2_e6 = u64::try_from(r2_e6).unwrap_or(u64::MAX);
        st.ewma_fast_var_e6 = ewma_update(st.ewma_fast_var_e6, r2_e6, params.ewma_alpha_fast_e6);
        st.ewma_slow_var_e6 = ewma_update(st.ewma_slow_var_e6, r2_e6, params.ewma_alpha_slow_e6);
    }
    st.last_fair_e6 = fair;
    st.last_index_e6 = index_u;

    // --- 4. Horizon vol and regime multiplier ------------------------------
    let var_eff_e6 = st.ewma_fast_var_e6.max(params.regime_floor_var_e6);
    // isqrt(var_e6) = vol_bps * 1e3; scale by sqrt(horizon steps).
    let vol_step_bps_e3 = u128::from(var_eff_e6).isqrt();
    let sqrt_steps_e3 = (u128::from(params.quote_horizon_steps) * ONE_E6_U).isqrt();
    let vol_horizon_bps_e2 =
        u32::try_from(vol_step_bps_e3.saturating_mul(sqrt_steps_e3) / 10_000).unwrap_or(u32::MAX);
    let vol_bps = vol_horizon_bps_e2.saturating_add(50) / 100;
    let regime_mult_e6: u64 = if st.ewma_slow_var_e6 == 0 {
        1_000_000
    } else {
        let ratio = u128::from(st.ewma_fast_var_e6).saturating_mul(ONE_E6_U)
            / u128::from(st.ewma_slow_var_e6);
        u64::try_from(ratio.clamp(
            ONE_E6_U,
            u128::from(params.vol_regime_cap_e6.max(1_000_000)),
        ))
        .unwrap_or(1_000_000)
    };

    // --- 5. Inventory normalization -----------------------------------------
    let nav = risk.nav_e6;
    if nav == 0 {
        reasons |= REASON_ZERO_NAV;
        st.mode = StrategyMode::Halted;
        let action = wind_down(&mut st);
        let d = Decision {
            action,
            mode: StrategyMode::Halted,
            fair_e6: fair,
            reservation_e6: fair,
            toxicity_e6: 0,
            vol_bps,
            reasons,
        };
        return Ok((d, st));
    }
    let hard_cap = bps_u128(nav, params.hard_inventory_bps_nav).max(1);
    let soft_cap = bps_u128(nav, params.soft_inventory_bps_nav);
    let inv = risk.inventory_notional_e6;
    let q_norm_e6 =
        clamp_pm_one_e6(inv.saturating_mul(ONE_E6) / i128::try_from(hard_cap).unwrap_or(i128::MAX));
    if soft_cap > 0 && inv.unsigned_abs() >= soft_cap {
        reasons |= REASON_SOFT_INVENTORY;
    }

    // --- 6. Directional toxicity (§9.9), signed e6 in [-1e6, 1e6] ----------
    let imbalance_e6: i128 = if book_ok && total_best_lots > 0 {
        (i128::from(market.best_bid_lots) - i128::from(market.best_ask_lots)).saturating_mul(ONE_E6)
            / i128::try_from(total_best_lots).unwrap_or(i128::MAX)
    } else {
        0
    };
    let flow_e6 = i128::from(clamp_pm_one_e6(
        i128::from(market.recent_signed_flow_lots).saturating_mul(ONE_E6)
            / i128::from(params.flow_norm_lots.max(1)),
    ));
    let ret_e6 = i128::from(clamp_pm_one_e6(
        i128::from(market.short_return_bps).saturating_mul(ONE_E6)
            / i128::from(params.short_return_norm_bps.max(1)),
    ));
    let basis_tox_e6 = i128::from(clamp_pm_one_e6(
        basis_bps.saturating_mul(ONE_E6) / i128::from(params.basis_norm_bps.max(1)),
    ));
    let markout_e6 = i128::from(clamp_pm_one_e6(i128::from(st.markout_pressure_e6)));
    let tox_signed_e6 = clamp_pm_one_e6(
        imbalance_e6.saturating_mul(i128::from(params.a_imbalance_e6)) / ONE_E6
            + flow_e6.saturating_mul(i128::from(params.a_flow_e6)) / ONE_E6
            + ret_e6.saturating_mul(i128::from(params.a_short_return_e6)) / ONE_E6
            + basis_tox_e6.saturating_mul(i128::from(params.a_basis_e6)) / ONE_E6
            + markout_e6.saturating_mul(i128::from(params.a_markout_e6)) / ONE_E6,
    );
    st.markout_pressure_e6 = clamp_pm_one_e6(
        i128::from(st.markout_pressure_e6).saturating_mul(i128::from(params.markout_decay_e6))
            / ONE_E6,
    );
    let tox_e6 = u32::try_from(tox_signed_e6.unsigned_abs().min(1_000_000)).unwrap_or(1_000_000);

    // --- 7. Reservation shift (§9.6) ----------------------------------------
    let skew_at_limit_px = i128::try_from(bps_u128(
        u128::from(fair),
        params.inventory_skew_at_limit_bps,
    ))
    .unwrap_or(i128::MAX);
    let shift = i128::from(q_norm_e6).saturating_mul(skew_at_limit_px) / ONE_E6;
    let shift = shift.saturating_mul(i128::from(regime_mult_e6)) / ONE_E6;
    let reservation = u64::try_from(
        i128::from(fair)
            .saturating_sub(shift)
            .clamp(1, i128::from(u64::MAX)),
    )
    .unwrap_or(1);

    // --- 8. Mode machine (§9.12 / §9.13) ------------------------------------
    let available = risk_engine::margin_collateral_e6(risk, &params.margin);
    let needed_now = bps_u128(inv.unsigned_abs(), params.margin.initial_margin_bps)
        .saturating_mul(BPS + u128::from(params.min_margin_buffer_bps))
        / BPS;
    let margin_stressed = available < 0 || needed_now > available.unsigned_abs();
    let cutoff = i64::from(params.toxicity_cutoff_e6);

    let (mode, mut want_bid, mut want_ask, reduce_capped) =
        if risk.epoch_drawdown_bps >= params.max_epoch_drawdown_bps {
            reasons |= REASON_DRAWDOWN;
            (StrategyMode::ReduceOnly, inv < 0, inv > 0, true)
        } else if inv.unsigned_abs() >= hard_cap {
            reasons |= REASON_HARD_INVENTORY;
            if inv > 0 {
                (StrategyMode::OneSidedAsk, false, true, true)
            } else {
                (StrategyMode::OneSidedBid, true, false, true)
            }
        } else if margin_stressed {
            reasons |= REASON_MARGIN_BUFFER;
            (StrategyMode::Wide, inv < 0, inv > 0, true)
        } else if tox_signed_e6 >= cutoff {
            reasons |= REASON_TOXICITY_ASK_PULLED;
            (StrategyMode::OneSidedBid, true, false, false)
        } else if tox_signed_e6 <= -cutoff {
            reasons |= REASON_TOXICITY_BID_PULLED;
            (StrategyMode::OneSidedAsk, false, true, false)
        } else if vol_horizon_bps_e2 >= params.wide_vol_bps_e2 {
            reasons |= REASON_WIDE_VOL;
            (StrategyMode::Wide, true, true, false)
        } else {
            (StrategyMode::Normal, true, true, false)
        };

    // --- 9. Half-spreads (§9.7), bps_e2 --------------------------------------
    let tox_bps_e2 = u64::from(tox_e6)
        .saturating_mul(u64::from(params.max_toxicity_bps))
        .saturating_mul(100)
        / 1_000_000;
    let base_half_e2 = u64::from(params.maker_fee_bps_e2)
        .saturating_add(u64::from(params.min_edge_bps_e2))
        .saturating_add(u64::from(params.tx_buffer_bps_e2))
        .saturating_add(
            params
                .vol_multiplier_e6
                .saturating_mul(u64::from(vol_horizon_bps_e2))
                / 1_000_000,
        )
        .saturating_add(tox_bps_e2 / 2);
    let mut half_bid_e2 = base_half_e2;
    let mut half_ask_e2 = base_half_e2;
    // Directional toxicity widens the adverse side.
    if tox_signed_e6 > 0 {
        half_ask_e2 = half_ask_e2.saturating_add(tox_bps_e2);
    } else if tox_signed_e6 < 0 {
        half_bid_e2 = half_bid_e2.saturating_add(tox_bps_e2);
    }
    // Funding penalty on the side that grows the funding-paying inventory.
    let funding_bps_e2 = (market.funding_rate_e9.unsigned_abs() / 1_000)
        .saturating_mul(params.funding_penalty_mult_e6)
        / 1_000_000;
    let funding_bps_e2 = funding_bps_e2
        .min(u64::from(params.funding_penalty_cap_bps_e2))
        .saturating_mul(q_norm_e6.unsigned_abs())
        / 1_000_000;
    if inv > 0 && market.funding_rate_e9 > 0 {
        half_bid_e2 = half_bid_e2.saturating_add(funding_bps_e2);
    } else if inv < 0 && market.funding_rate_e9 < 0 {
        half_ask_e2 = half_ask_e2.saturating_add(funding_bps_e2);
    }
    if mode == StrategyMode::Wide {
        half_bid_e2 = u64::try_from(
            u128::from(half_bid_e2).saturating_mul(u128::from(params.wide_spread_mult_e6))
                / ONE_E6_U,
        )
        .unwrap_or(u64::MAX);
        half_ask_e2 = u64::try_from(
            u128::from(half_ask_e2).saturating_mul(u128::from(params.wide_spread_mult_e6))
                / ONE_E6_U,
        )
        .unwrap_or(u64::MAX);
    }
    let half_bid_px = u128::from(reservation).saturating_mul(u128::from(half_bid_e2)) / ONE_E6_U;
    let half_ask_px = u128::from(reservation).saturating_mul(u128::from(half_ask_e2)) / ONE_E6_U;

    // --- 10. Prices: tick align, band clamp, book no-cross, bid < ask -------
    let tick = params.tick_size_e6;
    let dev = bps_u128(u128::from(index_u), params.max_quote_deviation_bps);
    let band_lo = ceil_tick(u128::from(index_u).saturating_sub(dev).max(1), tick);
    let band_hi = floor_tick(u128::from(index_u).saturating_add(dev), tick);
    if band_lo == 0 || band_lo > band_hi {
        reasons |= REASON_BAND_CLAMPED;
        let action = wind_down(&mut st);
        st.mode = mode;
        let d = Decision {
            action,
            mode,
            fair_e6: fair,
            reservation_e6: reservation,
            toxicity_e6: tox_e6,
            vol_bps,
            reasons,
        };
        return Ok((d, st));
    }

    let mut bid_px = floor_tick(
        u128::try_from(
            i128::from(reservation)
                .saturating_sub(i128::try_from(half_bid_px).unwrap_or(i128::MAX)),
        )
        .unwrap_or(0),
        tick,
    );
    let mut ask_px = ceil_tick(u128::from(reservation).saturating_add(half_ask_px), tick);

    if want_bid {
        if bid_px > band_hi {
            // Too aggressive for the band; clamp toward safety.
            bid_px = band_hi;
            reasons |= REASON_BAND_CLAMPED;
        }
        if market.best_ask_e6 > 0 {
            let cap = floor_tick(u128::from(market.best_ask_e6).saturating_sub(1), tick);
            if bid_px > cap {
                bid_px = cap;
                reasons |= REASON_BOOK_AVOID_CROSS;
            }
        }
        if bid_px < band_lo {
            // The safe bid we want does not fit the band: stand down the side.
            want_bid = false;
            reasons |= REASON_BAND_CLAMPED;
        }
    }
    if want_ask {
        if ask_px < band_lo {
            ask_px = band_lo;
            reasons |= REASON_BAND_CLAMPED;
        }
        if market.best_bid_e6 > 0 {
            let floor = ceil_tick(u128::from(market.best_bid_e6).saturating_add(1), tick);
            if ask_px < floor {
                ask_px = floor;
                reasons |= REASON_BOOK_AVOID_CROSS;
            }
        }
        if ask_px > band_hi {
            want_ask = false;
            reasons |= REASON_BAND_CLAMPED;
        }
    }
    if want_bid && want_ask && bid_px >= ask_px {
        let lowered = ask_px.saturating_sub(tick);
        if lowered >= band_lo && lowered < ask_px {
            bid_px = lowered;
        } else {
            want_bid = false;
        }
        reasons |= REASON_BOOK_AVOID_CROSS;
    }

    // --- 11. Sizing (§9.8) ---------------------------------------------------
    let base_notional = bps_u128(nav, params.base_order_notional_bps_nav);
    let q_pos = u128::try_from(i128::from(q_norm_e6).max(0)).unwrap_or(0);
    let q_neg = u128::try_from(i128::from(-q_norm_e6).max(0)).unwrap_or(0);
    let bid_mult_e6 = ONE_E6_U
        .saturating_sub(q_pos.saturating_mul(u128::from(params.inventory_size_skew_e6)) / ONE_E6_U);
    let ask_mult_e6 = ONE_E6_U
        .saturating_sub(q_neg.saturating_mul(u128::from(params.inventory_size_skew_e6)) / ONE_E6_U);
    let hard_cap_i = i128::try_from(hard_cap).unwrap_or(i128::MAX);

    let size_side = |is_bid: bool, price: u64| -> u64 {
        if price == 0 {
            return 0;
        }
        let mult = if is_bid { bid_mult_e6 } else { ask_mult_e6 };
        let mut notional = base_notional.saturating_mul(mult) / ONE_E6_U;
        if reduce_capped {
            // Never grow or flip: at most the current exposure.
            notional = notional.min(inv.unsigned_abs());
        } else {
            let room = if is_bid {
                hard_cap_i.saturating_sub(inv)
            } else {
                hard_cap_i.saturating_add(inv)
            };
            notional = notional.min(room.max(0).unsigned_abs());
            notional = notional.min(risk_engine::margin_capacity_notional_e6(
                risk,
                &params.margin,
                params.min_margin_buffer_bps,
                is_bid,
            ));
        }
        let lots =
            notional.saturating_mul(u128::from(params.lot_notional_divisor)) / u128::from(price);
        let mut lots = u64::try_from(lots).unwrap_or(u64::MAX);
        if reduce_capped {
            lots = lots.min(risk.inventory_base_lots.unsigned_abs());
        }
        lots
    };

    let bid = if want_bid {
        let lots = size_side(true, bid_px);
        if lots == 0 {
            reasons |= REASON_SIZE_EXHAUSTED;
            None
        } else {
            Some(SideQuote {
                price_e6: bid_px,
                lots,
            })
        }
    } else {
        None
    };
    let ask = if want_ask {
        let lots = size_side(false, ask_px);
        if lots == 0 {
            reasons |= REASON_SIZE_EXHAUSTED;
            None
        } else {
            Some(SideQuote {
                price_e6: ask_px,
                lots,
            })
        }
    } else {
        None
    };

    // Defensive final validation: every posted side tick-aligned, in band,
    // positive size; bid < ask when both post. Any breach stands the quote
    // down instead of emitting it.
    let valid_side = |s: &SideQuote| -> bool {
        s.lots > 0
            && s.price_e6 >= band_lo
            && s.price_e6 <= band_hi
            && s.price_e6.is_multiple_of(tick)
    };
    let bid = bid.filter(valid_side);
    let ask = ask.filter(valid_side);
    let (bid, ask) = match (bid, ask) {
        (Some(b), Some(a)) if b.price_e6 >= a.price_e6 => {
            reasons |= REASON_BAND_CLAMPED;
            (None, Some(a))
        }
        other => other,
    };

    let quote_mode = match (&bid, &ask) {
        (Some(_), Some(_)) => Some(QuoteMode::BothSides),
        (Some(_), None) => Some(QuoteMode::BidOnly),
        (None, Some(_)) => Some(QuoteMode::AskOnly),
        (None, None) => None,
    };
    let Some(quote_mode) = quote_mode else {
        let action = wind_down(&mut st);
        st.mode = mode;
        let d = Decision {
            action,
            mode,
            fair_e6: fair,
            reservation_e6: reservation,
            toxicity_e6: tox_e6,
            vol_bps,
            reasons,
        };
        return Ok((d, st));
    };

    // --- 12. Reprice hysteresis (§9.11) --------------------------------------
    let age = market.slot.saturating_sub(state.last_quote_slot);
    let half_avg_px = u128::midpoint(half_bid_px, half_ask_px);
    let threshold = u128::from(tick)
        .max(half_avg_px.saturating_mul(u128::from(params.reprice_threshold_frac_e6)) / ONE_E6_U);
    if state.live_quote_mode == quote_mode as u8
        && state.mode == mode
        && age <= params.max_quote_age_slots
        && u128::from(fair.abs_diff(state.last_quote_fair_e6)) < threshold
    {
        reasons |= REASON_HYSTERESIS_HOLD;
        st.mode = mode;
        let d = Decision {
            action: DecisionAction::HoldQuotes,
            mode,
            fair_e6: fair,
            reservation_e6: reservation,
            toxicity_e6: tox_e6,
            vol_bps,
            reasons,
        };
        return Ok((d, st));
    }

    // --- 13. Emit Replace -----------------------------------------------------
    let intent = QuoteIntent {
        mode: quote_mode,
        bid_price_e6: bid.as_ref().map_or(0, |s| s.price_e6),
        bid_lots: bid.as_ref().map_or(0, |s| s.lots),
        ask_price_e6: ask.as_ref().map_or(0, |s| s.price_e6),
        ask_lots: ask.as_ref().map_or(0, |s| s.lots),
    };
    st.proposal_sequence = st.proposal_sequence.saturating_add(1);
    st.last_quote_bid_e6 = intent.bid_price_e6;
    st.last_quote_ask_e6 = intent.ask_price_e6;
    st.last_quote_slot = market.slot;
    st.last_quote_fair_e6 = fair;
    st.live_quote_mode = quote_mode as u8;
    st.mode = mode;
    let d = Decision {
        action: DecisionAction::Replace(intent),
        mode,
        fair_e6: fair,
        reservation_e6: reservation,
        toxicity_e6: tox_e6,
        vol_bps,
        reasons,
    };
    Ok((d, st))
}

// ---------------------------------------------------------------------------
// State hash
// ---------------------------------------------------------------------------

/// Deterministic sha256 over the state's fields in declaration order (little
/// endian). Carried in `QuoteProposal::state_hash` as an audit trail.
pub fn state_hash(state: &StrategyState) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(state.ewma_fast_var_e6.to_le_bytes());
    h.update(state.ewma_slow_var_e6.to_le_bytes());
    h.update(state.last_fair_e6.to_le_bytes());
    h.update(state.last_index_e6.to_le_bytes());
    h.update(state.last_quote_fair_e6.to_le_bytes());
    h.update(state.last_quote_bid_e6.to_le_bytes());
    h.update(state.last_quote_ask_e6.to_le_bytes());
    h.update(state.last_quote_slot.to_le_bytes());
    h.update(state.last_oracle_sequence.to_le_bytes());
    h.update(state.proposal_sequence.to_le_bytes());
    h.update(state.markout_pressure_e6.to_le_bytes());
    h.update([state.mode as u8, state.live_quote_mode]);
    h.finalize().into()
}
