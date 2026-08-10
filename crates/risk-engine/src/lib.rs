//! Pre-trade risk math for quote replacement (PRD §6.5 items 7–13, §9.10).
//!
//! `no_std`, integer-only, panic-free on adversarial inputs. This crate is
//! linked into the on-chain `prop-vault` pinocchio program, so every function
//! here is a pure deterministic computation over its arguments: no clocks, no
//! randomness, no floats, no I/O.
//!
//! # Units
//! - Prices: USDC e6 per **base unit** (`u64`).
//! - Sizes: **base lots** (`u64`); `lot_notional_divisor` base lots make one
//!   base unit, so `notional_e6 = ceil(price_e6 * lots / lot_notional_divisor)`
//!   (ceiling — order notionals round *against* the proposal).
//! - Inventory: base lots (`i64`), signed inventory notional at mark (`i128`,
//!   e6). Positive = long.
//! - NAV and collateral: e6 (`u128` / `i128`).
//! - Ratios: basis points, `BPS_DENOM == 10_000`.
//!
//! # Margin model
//! The exchange snapshot gives `free_collateral_e6` — collateral not currently
//! locked as initial margin. Margin currently locked is modeled as
//! `locked_now = |inventory_notional_e6| * initial_margin_bps / 10_000`, so
//! total collateral available for margin is `free_collateral_e6 + locked_now`.
//! After a worst-case one-sided fill the requirement is
//! `required_after = |inventory_notional_e6 ± order_notional_e6| *
//! initial_margin_bps / 10_000` and the buffer rule (PRD §6.5 item 11) is
//!
//! ```text
//! required_after * (10_000 + min_margin_buffer_bps) / 10_000
//!     <= free_collateral_e6 + locked_now
//! ```
//!
//! Each quoted side is checked independently under the PRD's conservative
//! assumption that that side fills **fully** while the other does not.

#![no_std]

use doppler_types::check_quote_deviation;
use shared_types::{QuoteMode, RiskConfig};
use vault_math::bps_of;

/// Basis-point denominator, mirrors [`shared_types::BPS_DENOM`] as u128.
const BPS: u128 = 10_000;

// ---------------------------------------------------------------------------
// Inputs
// ---------------------------------------------------------------------------

/// Exchange margin schedule for the quoted market, in bps of notional.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MarginParams {
    /// Initial margin requirement (e.g. 500 = 5% = 20x max leverage).
    pub initial_margin_bps: u16,
    /// Maintenance margin requirement; informational for liquidation-distance
    /// telemetry, not used by the buffer check (which is stricter).
    pub maintenance_margin_bps: u16,
}

/// Snapshot of the vault's position and equity, all e6.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PositionSnapshot {
    /// Signed perp inventory in base lots (positive = long).
    pub inventory_base_lots: i64,
    /// Signed inventory notional at mark, e6 (positive = long).
    pub inventory_notional_e6: i128,
    /// Collateral not locked as margin, e6. May be negative when the venue
    /// reports margin stress.
    pub free_collateral_e6: i128,
    /// Vault NAV, e6 (unsigned; `compose_nav` clamps at zero).
    pub nav_e6: u128,
    /// Drawdown vs epoch opening NAV, bps (see `vault_math::drawdown_bps`).
    pub epoch_drawdown_bps: u16,
}

/// Everything `check_replace_quote_pair` needs, borrowed from the caller.
#[derive(Debug, Clone, Copy)]
pub struct QuoteCheckInputs<'a> {
    pub proposal_bid_price_e6: u64,
    pub proposal_bid_lots: u64,
    pub proposal_ask_price_e6: u64,
    pub proposal_ask_lots: u64,
    /// Which sides the proposal actually posts; unposted sides are ignored.
    pub mode: QuoteMode,
    /// Base lots per 1.0 base unit (converts `lots * price_e6` to e6 notional).
    pub lot_notional_divisor: u64,
    /// Doppler guarded reference price, e6 (already validated by the oracle
    /// guard in `doppler-types`).
    pub reference_price_e6: u64,
    pub position: &'a PositionSnapshot,
    pub risk: &'a RiskConfig,
    pub margin: &'a MarginParams,
}

/// First risk rule a proposal violates. Checks run in the declaration order
/// of [`check_replace_quote_pair`]; only the first failure is reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskViolation {
    /// A single order's notional exceeds `max_order_notional_bps_nav` of NAV.
    PerOrderNotional,
    /// `|inventory| + open order notional` exceeds
    /// `max_gross_notional_bps_nav` of NAV.
    GrossNotional,
    /// A one-sided worst-case fill would push `|inventory notional|` past
    /// `max_net_inventory_bps_nav` of NAV.
    NetInventory,
    /// A one-sided worst-case fill would leave less collateral than
    /// `required_margin * (1 + min_margin_buffer_bps)`.
    MarginBuffer,
    /// `epoch_drawdown_bps >= max_epoch_drawdown_bps` — only cancels and
    /// reduce-only actions are allowed.
    Drawdown,
    /// Idle USDC below `min_idle_liquidity_bps_nav` of NAV
    /// (see [`check_idle_liquidity`]; not part of the quote-pair check).
    IdleLiquidity,
    /// Both sides posted with `bid >= ask`.
    CrossedQuote,
    /// A posted side has zero lots.
    ZeroSize,
    /// A posted side's price is zero or outside the
    /// `max_quote_deviation_bps` band around the guarded reference.
    PriceOutOfBand,
    /// Malformed inputs (zero `lot_notional_divisor`, notional overflow).
    InvalidInput,
}

// ---------------------------------------------------------------------------
// Notional / margin helpers
// ---------------------------------------------------------------------------

/// e6 notional of `lots` at `price_e6`, ceiling rounding (conservative for
/// caps). `None` when `divisor == 0` or the multiply overflows.
pub fn order_notional_e6(price_e6: u64, lots: u64, divisor: u64) -> Option<u128> {
    if divisor == 0 {
        return None;
    }
    let raw = u128::from(price_e6).checked_mul(u128::from(lots))?;
    let d = u128::from(divisor);
    // ceil(raw / d) without overflow: raw <= u64::MAX^2 << u128::MAX - d.
    Some(raw / d + u128::from(raw % d != 0))
}

/// Projection of the position after a worst-case full fill of one side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FillProjection {
    /// Signed inventory notional after the fill, e6.
    pub inventory_notional_e6: i128,
    /// `|inventory_notional_e6|` after the fill (single-market position
    /// gross), e6.
    pub position_gross_notional_e6: u128,
    /// `position_gross * initial_margin_bps / 10_000`, e6.
    pub required_margin_e6: u128,
}

/// Projected inventory and margin usage assuming the given side fills fully
/// while the other side does not (the PRD's required conservative model —
/// callers check each posted side independently).
///
/// `None` on arithmetic overflow (adversarial magnitudes).
pub fn worst_case_after_fill(
    inventory_notional_e6: i128,
    side_is_bid: bool,
    order_notional_e6: u128,
    margin: &MarginParams,
) -> Option<FillProjection> {
    let delta = i128::try_from(order_notional_e6).ok()?;
    let after = if side_is_bid {
        inventory_notional_e6.checked_add(delta)?
    } else {
        inventory_notional_e6.checked_sub(delta)?
    };
    let gross = after.unsigned_abs();
    Some(FillProjection {
        inventory_notional_e6: after,
        position_gross_notional_e6: gross,
        required_margin_e6: bps_of(gross, margin.initial_margin_bps),
    })
}

/// Collateral available for margin: `free_collateral + margin locked by the
/// current position` (see crate docs). Negative when the venue is already
/// under-collateralized.
pub fn margin_collateral_e6(position: &PositionSnapshot, margin: &MarginParams) -> i128 {
    let locked_now = bps_of(
        position.inventory_notional_e6.unsigned_abs(),
        margin.initial_margin_bps,
    );
    let locked_now = i128::try_from(locked_now).unwrap_or(i128::MAX);
    position.free_collateral_e6.saturating_add(locked_now)
}

/// Does the margin buffer hold after a worst-case fill of `order_notional_e6`
/// on the given side? `None` on overflow (treat as failure).
pub fn margin_buffer_ok(
    position: &PositionSnapshot,
    margin: &MarginParams,
    min_margin_buffer_bps: u16,
    side_is_bid: bool,
    order_notional_e6: u128,
) -> Option<bool> {
    let proj = worst_case_after_fill(
        position.inventory_notional_e6,
        side_is_bid,
        order_notional_e6,
        margin,
    )?;
    let needed = proj
        .required_margin_e6
        .checked_mul(BPS + u128::from(min_margin_buffer_bps))?
        / BPS;
    let available = margin_collateral_e6(position, margin);
    if available < 0 {
        return Some(proj.required_margin_e6 == 0);
    }
    Some(needed <= available.unsigned_abs())
}

/// Largest additional order notional (e6) on `side_is_bid` that keeps the
/// margin buffer satisfied under the worst-case one-sided-fill model. Used by
/// `strategy-core` for sizing; `check_replace_quote_pair` re-verifies.
///
/// With `G_max = available * 10_000 / (10_000 + buffer) * 10_000 / imr`, the
/// bid capacity is `G_max - inventory_notional` and the ask capacity is
/// `G_max + inventory_notional`, clamped at zero. `imr == 0` means the venue
/// requires no margin: capacity is unbounded (`u128::MAX`).
pub fn margin_capacity_notional_e6(
    position: &PositionSnapshot,
    margin: &MarginParams,
    min_margin_buffer_bps: u16,
    side_is_bid: bool,
) -> u128 {
    let available = margin_collateral_e6(position, margin);
    if available <= 0 {
        return 0;
    }
    if margin.initial_margin_bps == 0 {
        return u128::MAX;
    }
    let g_max = available.unsigned_abs().saturating_mul(BPS)
        / (BPS + u128::from(min_margin_buffer_bps)).max(1);
    let g_max = g_max.saturating_mul(BPS) / u128::from(margin.initial_margin_bps);
    let g_max = i128::try_from(g_max).unwrap_or(i128::MAX);
    let cap = if side_is_bid {
        g_max.saturating_sub(position.inventory_notional_e6)
    } else {
        g_max.saturating_add(position.inventory_notional_e6)
    };
    if cap <= 0 {
        0
    } else {
        cap.unsigned_abs()
    }
}

/// PRD §6.5 idle-liquidity floor: idle USDC held outside the venue must stay
/// at or above `min_idle_liquidity_bps_nav` of NAV. Enforced on fund moves,
/// not on quote replacement.
pub fn check_idle_liquidity(
    idle_usdc_e6: u128,
    nav_e6: u128,
    min_idle_liquidity_bps_nav: u16,
) -> Result<(), RiskViolation> {
    if idle_usdc_e6 < bps_of(nav_e6, min_idle_liquidity_bps_nav) {
        return Err(RiskViolation::IdleLiquidity);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// The quote-pair gate
// ---------------------------------------------------------------------------

/// Run every risk-math check from PRD §6.5 items 7–13 against a proposed
/// quote pair. Returns the first violation.
///
/// Check order: input validity → drawdown gate → zero size → crossing →
/// price band → per-order notional → gross notional → net inventory (both
/// one-sided fill cases) → margin buffer (both one-sided fill cases).
///
/// `QuoteMode::CancelOnly` always passes: cancels are risk-reducing and must
/// stay available under any risk state (PRD §8.4).
pub fn check_replace_quote_pair(i: &QuoteCheckInputs) -> Result<(), RiskViolation> {
    let wants_bid = i.mode.wants_bid();
    let wants_ask = i.mode.wants_ask();
    if !wants_bid && !wants_ask {
        return Ok(());
    }
    if i.lot_notional_divisor == 0 {
        return Err(RiskViolation::InvalidInput);
    }

    // Item 13: drawdown gate — must hold epoch_drawdown < max to add risk.
    if i.position.epoch_drawdown_bps >= i.risk.max_epoch_drawdown_bps {
        return Err(RiskViolation::Drawdown);
    }

    // Item 7: well-formed sides.
    if wants_bid && i.proposal_bid_lots == 0 {
        return Err(RiskViolation::ZeroSize);
    }
    if wants_ask && i.proposal_ask_lots == 0 {
        return Err(RiskViolation::ZeroSize);
    }
    if wants_bid && i.proposal_bid_price_e6 == 0 {
        return Err(RiskViolation::PriceOutOfBand);
    }
    if wants_ask && i.proposal_ask_price_e6 == 0 {
        return Err(RiskViolation::PriceOutOfBand);
    }
    if wants_bid && wants_ask && i.proposal_bid_price_e6 >= i.proposal_ask_price_e6 {
        return Err(RiskViolation::CrossedQuote);
    }

    // Item 8: deviation band vs the guarded reference.
    if wants_bid
        && check_quote_deviation(
            i.proposal_bid_price_e6,
            i.reference_price_e6,
            i.risk.max_quote_deviation_bps,
        )
        .is_err()
    {
        return Err(RiskViolation::PriceOutOfBand);
    }
    if wants_ask
        && check_quote_deviation(
            i.proposal_ask_price_e6,
            i.reference_price_e6,
            i.risk.max_quote_deviation_bps,
        )
        .is_err()
    {
        return Err(RiskViolation::PriceOutOfBand);
    }

    let bid_notional = if wants_bid {
        order_notional_e6(
            i.proposal_bid_price_e6,
            i.proposal_bid_lots,
            i.lot_notional_divisor,
        )
        .ok_or(RiskViolation::InvalidInput)?
    } else {
        0
    };
    let ask_notional = if wants_ask {
        order_notional_e6(
            i.proposal_ask_price_e6,
            i.proposal_ask_lots,
            i.lot_notional_divisor,
        )
        .ok_or(RiskViolation::InvalidInput)?
    } else {
        0
    };

    // Item 9: per-order notional cap.
    let per_order_cap = bps_of(i.position.nav_e6, i.risk.max_order_notional_bps_nav);
    if wants_bid && bid_notional > per_order_cap {
        return Err(RiskViolation::PerOrderNotional);
    }
    if wants_ask && ask_notional > per_order_cap {
        return Err(RiskViolation::PerOrderNotional);
    }

    // Item 10: projected gross = |position| + all open order notional.
    let gross_cap = bps_of(i.position.nav_e6, i.risk.max_gross_notional_bps_nav);
    let gross = i
        .position
        .inventory_notional_e6
        .unsigned_abs()
        .checked_add(bid_notional)
        .and_then(|g| g.checked_add(ask_notional))
        .ok_or(RiskViolation::InvalidInput)?;
    if gross > gross_cap {
        return Err(RiskViolation::GrossNotional);
    }

    // Item 11: net inventory after each one-sided worst-case fill.
    let net_cap = bps_of(i.position.nav_e6, i.risk.max_net_inventory_bps_nav);
    for (wanted, is_bid, notional) in [
        (wants_bid, true, bid_notional),
        (wants_ask, false, ask_notional),
    ] {
        if !wanted {
            continue;
        }
        let proj =
            worst_case_after_fill(i.position.inventory_notional_e6, is_bid, notional, i.margin)
                .ok_or(RiskViolation::InvalidInput)?;
        if proj.inventory_notional_e6.unsigned_abs() > net_cap {
            return Err(RiskViolation::NetInventory);
        }
        // Item 12: margin buffer after the same worst-case fill.
        match margin_buffer_ok(
            i.position,
            i.margin,
            i.risk.min_margin_buffer_bps,
            is_bid,
            notional,
        ) {
            Some(true) => {}
            _ => return Err(RiskViolation::MarginBuffer),
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    // Fixture: $1M NAV vault quoting a $150 market, lot = 0.001 base.
    const NAV: u128 = 1_000_000_000_000; // $1M e6
    const PX: u64 = 150_000_000; // $150 e6
    const DIV: u64 = 1_000;

    fn margin() -> MarginParams {
        MarginParams {
            initial_margin_bps: 500,
            maintenance_margin_bps: 300,
        }
    }

    fn flat_position() -> PositionSnapshot {
        PositionSnapshot {
            inventory_base_lots: 0,
            inventory_notional_e6: 0,
            free_collateral_e6: 200_000_000_000, // $200k
            nav_e6: NAV,
            epoch_drawdown_bps: 0,
        }
    }

    fn inputs<'a>(
        position: &'a PositionSnapshot,
        risk: &'a RiskConfig,
        margin: &'a MarginParams,
    ) -> QuoteCheckInputs<'a> {
        QuoteCheckInputs {
            proposal_bid_price_e6: PX - 150_000, // 10 bps below
            proposal_bid_lots: 50_000,           // 50 base * $150 = $7.5k
            proposal_ask_price_e6: PX + 150_000,
            proposal_ask_lots: 50_000,
            mode: QuoteMode::BothSides,
            lot_notional_divisor: DIV,
            reference_price_e6: PX,
            position,
            risk,
            margin,
        }
    }

    #[test]
    fn well_formed_pair_passes() {
        let p = flat_position();
        let r = RiskConfig::research_defaults();
        let m = margin();
        assert_eq!(check_replace_quote_pair(&inputs(&p, &r, &m)), Ok(()));
    }

    #[test]
    fn cancel_only_always_passes() {
        let mut p = flat_position();
        p.epoch_drawdown_bps = 9_999; // even under drawdown
        let r = RiskConfig::research_defaults();
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        i.mode = QuoteMode::CancelOnly;
        i.proposal_bid_lots = 0;
        assert_eq!(check_replace_quote_pair(&i), Ok(()));
    }

    #[test]
    fn per_order_notional_violation() {
        let p = flat_position();
        let r = RiskConfig::research_defaults();
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        // cap = 100 bps of $1M = $10k; 70 base * $150 = $10.5k
        i.proposal_bid_lots = 70_000;
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::PerOrderNotional)
        );
    }

    #[test]
    fn gross_notional_violation() {
        let mut p = flat_position();
        // gross cap = 100% NAV = $1M; position already $995k gross.
        p.inventory_notional_e6 = 995_000_000_000;
        p.free_collateral_e6 = 900_000_000_000;
        let mut r = RiskConfig::research_defaults();
        r.max_net_inventory_bps_nav = 10_000; // isolate the gross check
        let m = margin();
        let i = inputs(&p, &r, &m);
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::GrossNotional)
        );
    }

    #[test]
    fn net_inventory_violation() {
        let mut p = flat_position();
        // net cap = 2500 bps of $1M = $250k; long $245k, bid adds $7.5k.
        p.inventory_notional_e6 = 245_000_000_000;
        let r = RiskConfig::research_defaults();
        let m = margin();
        let i = inputs(&p, &r, &m);
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::NetInventory)
        );
    }

    #[test]
    fn margin_buffer_violation() {
        let mut p = flat_position();
        // Bid fill => $7.5k gross => $375 margin * 1.2 buffer = $450 needed.
        p.free_collateral_e6 = 400_000_000; // $400
        let r = RiskConfig::research_defaults();
        let m = margin();
        let i = inputs(&p, &r, &m);
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::MarginBuffer)
        );
    }

    #[test]
    fn drawdown_violation() {
        let mut p = flat_position();
        p.epoch_drawdown_bps = 500; // == max_epoch_drawdown_bps
        let r = RiskConfig::research_defaults();
        let m = margin();
        assert_eq!(
            check_replace_quote_pair(&inputs(&p, &r, &m)),
            Err(RiskViolation::Drawdown)
        );
    }

    #[test]
    fn idle_liquidity_violation() {
        // 1000 bps of $1M = $100k floor.
        assert_eq!(
            check_idle_liquidity(99_999_999_999, NAV, 1_000),
            Err(RiskViolation::IdleLiquidity)
        );
        assert_eq!(check_idle_liquidity(100_000_000_000, NAV, 1_000), Ok(()));
    }

    #[test]
    fn crossed_quote_violation() {
        let p = flat_position();
        let r = RiskConfig::research_defaults();
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        i.proposal_bid_price_e6 = i.proposal_ask_price_e6;
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::CrossedQuote)
        );
        // One-sided proposals cannot cross.
        i.mode = QuoteMode::BidOnly;
        assert_eq!(check_replace_quote_pair(&i), Ok(()));
    }

    #[test]
    fn zero_size_violation() {
        let p = flat_position();
        let r = RiskConfig::research_defaults();
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        i.proposal_ask_lots = 0;
        assert_eq!(check_replace_quote_pair(&i), Err(RiskViolation::ZeroSize));
        // ...but only on a posted side.
        i.mode = QuoteMode::BidOnly;
        assert_eq!(check_replace_quote_pair(&i), Ok(()));
    }

    #[test]
    fn price_out_of_band_violation() {
        let p = flat_position();
        let r = RiskConfig::research_defaults(); // 100 bps band
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        i.proposal_bid_price_e6 = PX - PX / 50; // 200 bps below
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::PriceOutOfBand)
        );
        let mut i = inputs(&p, &r, &m);
        i.proposal_ask_price_e6 = PX + PX / 50;
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::PriceOutOfBand)
        );
        let mut i = inputs(&p, &r, &m);
        i.mode = QuoteMode::BidOnly;
        i.proposal_bid_price_e6 = 0;
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::PriceOutOfBand)
        );
    }

    #[test]
    fn invalid_input_violation() {
        let p = flat_position();
        let r = RiskConfig::research_defaults();
        let m = margin();
        let mut i = inputs(&p, &r, &m);
        i.lot_notional_divisor = 0;
        assert_eq!(
            check_replace_quote_pair(&i),
            Err(RiskViolation::InvalidInput)
        );
    }

    #[test]
    fn worst_case_projection_math() {
        let m = margin();
        let proj = worst_case_after_fill(-5_000_000_000, true, 7_500_000_000, &m).unwrap();
        assert_eq!(proj.inventory_notional_e6, 2_500_000_000);
        assert_eq!(proj.position_gross_notional_e6, 2_500_000_000);
        assert_eq!(proj.required_margin_e6, 125_000_000); // 5%
        let proj = worst_case_after_fill(-5_000_000_000, false, 7_500_000_000, &m).unwrap();
        assert_eq!(proj.inventory_notional_e6, -12_500_000_000);
    }

    #[test]
    fn margin_capacity_matches_buffer_check() {
        let p = flat_position();
        let m = margin();
        for side_is_bid in [true, false] {
            let cap = margin_capacity_notional_e6(&p, &m, 2_000, side_is_bid);
            assert!(margin_buffer_ok(&p, &m, 2_000, side_is_bid, cap).unwrap());
            // One more dollar of notional must fail.
            assert!(!margin_buffer_ok(&p, &m, 2_000, side_is_bid, cap + 1_000_000).unwrap());
        }
    }

    // -----------------------------------------------------------------------
    // Property tests
    // -----------------------------------------------------------------------

    fn arb_position() -> impl Strategy<Value = PositionSnapshot> {
        (
            -1_000_000_000_000i128..=1_000_000_000_000i128,
            -100_000_000_000i128..=500_000_000_000i128,
            0u128..=10_000_000_000_000u128,
            0u16..=1_000,
        )
            .prop_map(|(inv, free, nav, dd)| PositionSnapshot {
                inventory_base_lots: (inv / i128::from(PX / DIV)) as i64,
                inventory_notional_e6: inv,
                free_collateral_e6: free,
                nav_e6: nav,
                epoch_drawdown_bps: dd,
            })
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(2048))]

        /// Any proposal that passes leaves projected |inventory notional|
        /// within the net cap under BOTH one-sided worst-case fills.
        #[test]
        fn pass_implies_projected_net_within_cap(
            position in arb_position(),
            bid_px in 1u64..=1_000_000_000,
            spread in 1u64..=10_000_000,
            bid_lots in 1u64..=200_000,
            ask_lots in 1u64..=200_000,
        ) {
            let r = RiskConfig::research_defaults();
            let m = margin();
            let i = QuoteCheckInputs {
                proposal_bid_price_e6: bid_px,
                proposal_bid_lots: bid_lots,
                proposal_ask_price_e6: bid_px.saturating_add(spread),
                proposal_ask_lots: ask_lots,
                mode: QuoteMode::BothSides,
                lot_notional_divisor: DIV,
                reference_price_e6: bid_px.saturating_add(spread / 2),
                position: &position,
                risk: &r,
                margin: &m,
            };
            if check_replace_quote_pair(&i).is_ok() {
                let cap = bps_of(position.nav_e6, r.max_net_inventory_bps_nav);
                for (is_bid, px, lots) in
                    [(true, i.proposal_bid_price_e6, bid_lots), (false, i.proposal_ask_price_e6, ask_lots)]
                {
                    let n = order_notional_e6(px, lots, DIV).unwrap();
                    let proj = worst_case_after_fill(position.inventory_notional_e6, is_bid, n, &m).unwrap();
                    prop_assert!(proj.inventory_notional_e6.unsigned_abs() <= cap);
                    prop_assert!(n <= bps_of(position.nav_e6, r.max_order_notional_bps_nav));
                }
            }
        }

        /// Shrinking sizes (keeping them nonzero) never turns a pass into a fail.
        #[test]
        fn shrinking_sizes_is_monotone(
            position in arb_position(),
            bid_lots in 1u64..=200_000,
            ask_lots in 1u64..=200_000,
            shrink_bid in 1u64..=100,
            shrink_ask in 1u64..=100,
        ) {
            let r = RiskConfig::research_defaults();
            let m = margin();
            let mut i = QuoteCheckInputs {
                proposal_bid_price_e6: PX - 150_000,
                proposal_bid_lots: bid_lots,
                proposal_ask_price_e6: PX + 150_000,
                proposal_ask_lots: ask_lots,
                mode: QuoteMode::BothSides,
                lot_notional_divisor: DIV,
                reference_price_e6: PX,
                position: &position,
                risk: &r,
                margin: &m,
            };
            if check_replace_quote_pair(&i).is_ok() {
                i.proposal_bid_lots = (bid_lots * shrink_bid / 100).max(1);
                i.proposal_ask_lots = (ask_lots * shrink_ask / 100).max(1);
                prop_assert_eq!(check_replace_quote_pair(&i), Ok(()));
            }
        }

        /// Widening the deviation band is monotone: a passing proposal still
        /// passes with any wider band.
        #[test]
        fn wider_band_is_monotone(
            position in arb_position(),
            bid_off_bps in 0u64..=300,
            ask_off_bps in 0u64..=300,
            lots in 1u64..=100_000,
            band in 1u16..=500,
            widen in 0u16..=5_000,
        ) {
            let mut r = RiskConfig::research_defaults();
            r.max_quote_deviation_bps = band;
            let m = margin();
            let i = QuoteCheckInputs {
                proposal_bid_price_e6: PX - PX / 10_000 * bid_off_bps - 1,
                proposal_bid_lots: lots,
                proposal_ask_price_e6: PX + PX / 10_000 * ask_off_bps + 1,
                proposal_ask_lots: lots,
                mode: QuoteMode::BothSides,
                lot_notional_divisor: DIV,
                reference_price_e6: PX,
                position: &position,
                risk: &r,
                margin: &m,
            };
            if check_replace_quote_pair(&i).is_ok() {
                let mut r2 = r;
                r2.max_quote_deviation_bps = band.saturating_add(widen);
                let mut i2 = i;
                i2.risk = &r2;
                prop_assert_eq!(check_replace_quote_pair(&i2), Ok(()));
            }
        }

        /// Crossed quotes (both sides posted, bid >= ask) are always rejected.
        #[test]
        fn crossed_quotes_always_rejected(
            position in arb_position(),
            ask_px in 1u64..=1_000_000_000,
            cross in 0u64..=1_000_000,
            bid_lots in 1u64..=200_000,
            ask_lots in 1u64..=200_000,
        ) {
            let r = RiskConfig::research_defaults();
            let m = margin();
            let i = QuoteCheckInputs {
                proposal_bid_price_e6: ask_px.saturating_add(cross),
                proposal_bid_lots: bid_lots,
                proposal_ask_price_e6: ask_px,
                proposal_ask_lots: ask_lots,
                mode: QuoteMode::BothSides,
                lot_notional_divisor: DIV,
                reference_price_e6: ask_px,
                position: &position,
                risk: &r,
                margin: &m,
            };
            prop_assert!(check_replace_quote_pair(&i).is_err());
        }

        /// The gate never panics on arbitrary inputs.
        #[test]
        fn never_panics(
            position in arb_position(),
            bid_px in proptest::num::u64::ANY,
            ask_px in proptest::num::u64::ANY,
            bid_lots in proptest::num::u64::ANY,
            ask_lots in proptest::num::u64::ANY,
            div in proptest::num::u64::ANY,
            reference in proptest::num::u64::ANY,
            mode in 0u8..=3,
        ) {
            let r = RiskConfig::research_defaults();
            let m = margin();
            let i = QuoteCheckInputs {
                proposal_bid_price_e6: bid_px,
                proposal_bid_lots: bid_lots,
                proposal_ask_price_e6: ask_px,
                proposal_ask_lots: ask_lots,
                mode: QuoteMode::from_u8(mode).unwrap(),
                lot_notional_divisor: div,
                reference_price_e6: reference,
                position: &position,
                risk: &r,
                margin: &m,
            };
            let _ = check_replace_quote_pair(&i);
        }
    }
}
