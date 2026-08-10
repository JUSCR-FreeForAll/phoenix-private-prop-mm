//! Maker policies for the PRD §14.6 comparison set: three transparent
//! baselines plus the full v0 strategy-core policy, all behind one trait so
//! replay runs are directly comparable.

use shared_types::{QuoteMode, StrategyMode};
use strategy_core::{
    decide, record_markout, state_hash, Decision, DecisionAction, MarketSnapshot, QuoteIntent,
    StrategyParams, StrategyState, VaultRiskSnapshot,
};

pub trait MakerPolicy {
    fn decide(&mut self, market: &MarketSnapshot, risk: &VaultRiskSnapshot) -> Decision;
    /// Signed per-lot markout feedback (positive = favorable), e6.
    fn on_fill(&mut self, _signed_markout_e6: i64) {}
    fn state_hash(&self) -> [u8; 32] {
        [0u8; 32]
    }
    fn name(&self) -> &'static str;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    Symmetric,
    Inventory,
    InventoryVol,
    FullV0,
}

impl PolicyKind {
    pub const ALL: [PolicyKind; 4] = [
        PolicyKind::Symmetric,
        PolicyKind::Inventory,
        PolicyKind::InventoryVol,
        PolicyKind::FullV0,
    ];

    pub fn name(self) -> &'static str {
        match self {
            PolicyKind::Symmetric => "symmetric",
            PolicyKind::Inventory => "inventory",
            PolicyKind::InventoryVol => "inventory_vol",
            PolicyKind::FullV0 => "full_v0",
        }
    }
}

pub fn make_policy(kind: PolicyKind, tick_size_e6: u64, divisor: u64) -> Box<dyn MakerPolicy> {
    match kind {
        PolicyKind::Symmetric => Box::new(Baseline::new(tick_size_e6, divisor, false, false)),
        PolicyKind::Inventory => Box::new(Baseline::new(tick_size_e6, divisor, true, false)),
        PolicyKind::InventoryVol => Box::new(Baseline::new(tick_size_e6, divisor, true, true)),
        PolicyKind::FullV0 => Box::new(FullV0::new(tick_size_e6, divisor)),
    }
}

// ---------------------------------------------------------------------------
// Full v0 (strategy-core)
// ---------------------------------------------------------------------------

pub struct FullV0 {
    pub state: StrategyState,
    pub params: StrategyParams,
}

impl FullV0 {
    pub fn new(tick_size_e6: u64, divisor: u64) -> Self {
        let mut params = StrategyParams::research_defaults();
        params.tick_size_e6 = tick_size_e6;
        params.lot_notional_divisor = divisor;
        Self {
            state: StrategyState::new(),
            params,
        }
    }
}

impl MakerPolicy for FullV0 {
    fn decide(&mut self, market: &MarketSnapshot, risk: &VaultRiskSnapshot) -> Decision {
        match decide(market, risk, &self.state, &self.params) {
            Ok((d, next)) => {
                self.state = next;
                d
            }
            Err(_) => Decision {
                action: DecisionAction::CancelAll,
                mode: StrategyMode::Halted,
                fair_e6: market.doppler_index_e6,
                reservation_e6: market.doppler_index_e6,
                toxicity_e6: 0,
                vol_bps: 0,
                reasons: 0,
            },
        }
    }

    fn on_fill(&mut self, signed_markout_e6: i64) {
        record_markout(&mut self.state, signed_markout_e6);
        // PRD §9.11: "one side fills" is a reprice trigger. The pure decide()
        // cannot observe venue fills, so the adapter invalidates the
        // hysteresis anchor: the next decision re-quotes instead of holding
        // a book position that no longer exists.
        self.state.live_quote_mode = strategy_core::LIVE_QUOTE_NONE;
        self.state.last_quote_slot = 0;
        self.state.last_quote_fair_e6 = 0;
    }

    fn state_hash(&self) -> [u8; 32] {
        state_hash(&self.state)
    }

    fn name(&self) -> &'static str {
        "full_v0"
    }
}

// ---------------------------------------------------------------------------
// Baselines (PRD §14.6): symmetric / inventory / inventory+vol
// ---------------------------------------------------------------------------

/// Transparent fixed-spread maker. `skew`: shift the reservation price by
/// inventory; `vol`: widen with an EWMA of index returns.
pub struct Baseline {
    tick_e6: u64,
    divisor: u64,
    skew: bool,
    vol: bool,
    spread_bps: u64,
    order_notional_bps_nav: u64,
    hard_inventory_bps_nav: u64,
    last_quote_fair_e6: u64,
    has_quotes: bool,
    last_index_e6: u64,
    /// EWMA of squared per-step returns, bps² × 1e6.
    ewma_var: u128,
}

impl Baseline {
    pub fn new(tick_e6: u64, divisor: u64, skew: bool, vol: bool) -> Self {
        Self {
            tick_e6: tick_e6.max(1),
            divisor: divisor.max(1),
            skew,
            vol,
            spread_bps: 2, // ticks, see decide()
            order_notional_bps_nav: 100,
            hard_inventory_bps_nav: 2_500,
            last_quote_fair_e6: 0,
            has_quotes: false,
            last_index_e6: 0,
            ewma_var: 0,
        }
    }

    fn vol_bps(&self) -> u64 {
        // sqrt(var_e6 / 1e6) in bps.
        isqrt(self.ewma_var / 1_000_000)
    }
}

fn isqrt(v: u128) -> u64 {
    if v == 0 {
        return 0;
    }
    let mut x = v;
    let mut y = x.div_ceil(2);
    while y < x {
        x = y;
        y = u128::midpoint(x, v / x);
    }
    u64::try_from(x).unwrap_or(u64::MAX)
}

impl MakerPolicy for Baseline {
    fn decide(&mut self, market: &MarketSnapshot, risk: &VaultRiskSnapshot) -> Decision {
        let fair = market.doppler_index_e6;
        if self.vol && self.last_index_e6 > 0 && fair > 0 {
            let ret_bps = (i128::from(fair) - i128::from(self.last_index_e6)) * 10_000
                / i128::from(self.last_index_e6);
            let sq = u128::try_from(ret_bps * ret_bps).unwrap_or(0) * 1_000_000;
            // alpha = 1/16
            self.ewma_var = self.ewma_var - self.ewma_var / 16 + sq / 16;
        }
        self.last_index_e6 = fair;

        let hold = Decision {
            action: DecisionAction::HoldQuotes,
            mode: StrategyMode::Normal,
            fair_e6: fair,
            reservation_e6: fair,
            toxicity_e6: 0,
            vol_bps: u32::try_from(self.vol_bps()).unwrap_or(0),
            reasons: 0,
        };
        if fair == 0 || risk.nav_e6 == 0 {
            return hold;
        }
        // Reprice hysteresis: one tick.
        if self.has_quotes && fair.abs_diff(self.last_quote_fair_e6) < self.tick_e6 {
            return hold;
        }

        // Reservation shift by inventory (linear to the hard cap, 20 bps max).
        let mut reservation = i128::from(fair);
        if self.skew {
            let cap = i128::try_from(risk.nav_e6).unwrap_or(i128::MAX)
                * i128::from(self.hard_inventory_bps_nav)
                / 10_000;
            if cap > 0 {
                let q_e6 = (risk.inventory_notional_e6.clamp(-cap, cap) * 1_000_000) / cap;
                reservation -= i128::from(fair) * q_e6 * 20 / 10_000 / 1_000_000;
            }
        }
        let reservation = u64::try_from(reservation.max(1)).unwrap_or(fair);

        // Competitive fixed half-spread: 2 ticks (+ vol widening in ticks),
        // sized to the synthetic book (~5 ticks deep) so baselines actually
        // rest at fillable prices.
        let mut half_ticks: u128 = u128::from(self.spread_bps);
        if self.vol {
            half_ticks += u128::from(self.vol_bps());
        }
        let half = half_ticks * u128::from(self.tick_e6);
        let bid =
            (u128::from(reservation) - half) / u128::from(self.tick_e6) * u128::from(self.tick_e6);
        let ask = (u128::from(reservation) + half).div_ceil(u128::from(self.tick_e6))
            * u128::from(self.tick_e6);
        let (bid, ask) = (
            u64::try_from(bid).unwrap_or(0),
            u64::try_from(ask).unwrap_or(u64::MAX),
        );
        if bid == 0 || bid >= ask {
            return hold;
        }

        let order_notional = risk.nav_e6 * u128::from(self.order_notional_bps_nav) / 10_000;
        let lots = u64::try_from(order_notional * u128::from(self.divisor) / u128::from(fair))
            .unwrap_or(0);
        if lots == 0 {
            return hold;
        }
        // Hard inventory cap: stop quoting the increasing side at the limit.
        let cap = i128::try_from(risk.nav_e6).unwrap_or(i128::MAX)
            * i128::from(self.hard_inventory_bps_nav)
            / 10_000;
        let mode = if risk.inventory_notional_e6 >= cap {
            QuoteMode::AskOnly
        } else if risk.inventory_notional_e6 <= -cap {
            QuoteMode::BidOnly
        } else {
            QuoteMode::BothSides
        };

        self.last_quote_fair_e6 = fair;
        self.has_quotes = true;
        Decision {
            action: DecisionAction::Replace(QuoteIntent {
                mode,
                bid_price_e6: bid,
                bid_lots: lots,
                ask_price_e6: ask,
                ask_lots: lots,
            }),
            mode: StrategyMode::Normal,
            fair_e6: fair,
            reservation_e6: reservation,
            toxicity_e6: 0,
            vol_bps: u32::try_from(self.vol_bps()).unwrap_or(0),
            reasons: 0,
        }
    }

    fn name(&self) -> &'static str {
        match (self.skew, self.vol) {
            (false, _) => "symmetric",
            (true, false) => "inventory",
            (true, true) => "inventory_vol",
        }
    }
}
