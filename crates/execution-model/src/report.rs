//! Serde-serializable run reports. This is the only place floating point is
//! allowed (aggregation means); all state math is integer.

use serde::{Deserialize, Serialize};

use replay_format::Side;

use crate::account::VirtualAccount;

/// Markout aggregation for one side at one horizon.
///
/// Units: `total_markout_e6_lots` is `Σ (mid_h − fill_price) · dir · lots`
/// — price-e6 times lots. Divide by `lot_notional_divisor` to convert to
/// USDC e6 notional. `dir` is +1 for bid (buy) fills, −1 for ask (sell)
/// fills, so positive markout means the market moved *with* the fill.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarkoutSideStats {
    pub resolved_fills: u64,
    pub resolved_lots: u64,
    pub total_markout_e6_lots: i128,
    /// Mean markout per filled lot (e6 price units).
    pub mean_markout_e6_per_lot: f64,
}

impl MarkoutSideStats {
    fn add(&mut self, per_lot_e6: i128, lots: u64) {
        self.resolved_fills += 1;
        self.resolved_lots += lots;
        self.total_markout_e6_lots += per_lot_e6 * i128::from(lots);
    }

    fn finish(&mut self) {
        if self.resolved_lots > 0 {
            self.mean_markout_e6_per_lot =
                self.total_markout_e6_lots as f64 / self.resolved_lots as f64;
        }
    }
}

/// Markout aggregation for one horizon (both sides plus per-side splits).
/// Fills whose horizon the stream never reached (no mid seen at/after
/// `fill_ts + horizon`) count toward `fills`/`filled_lots` but are excluded
/// from totals and means.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarkoutHorizonStats {
    pub horizon_ms: i64,
    /// All fills carrying this horizon in their ledger entry.
    pub fills: u64,
    pub filled_lots: u64,
    pub resolved_fills: u64,
    pub resolved_lots: u64,
    pub total_markout_e6_lots: i128,
    pub mean_markout_e6_per_lot: f64,
    pub bid: MarkoutSideStats,
    pub ask: MarkoutSideStats,
}

/// Per-horizon markout report computed from the account's markout ledger.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MarkoutReport {
    pub horizons: Vec<MarkoutHorizonStats>,
}

impl MarkoutReport {
    /// Aggregate the ledger over the given horizons. Horizons not present
    /// in a fill's ledger entry simply contribute nothing for that fill.
    pub fn compute(account: &VirtualAccount, horizons_ms: &[i64]) -> Self {
        let mut out = Vec::with_capacity(horizons_ms.len());
        for &horizon_ms in horizons_ms {
            let mut stats = MarkoutHorizonStats {
                horizon_ms,
                ..MarkoutHorizonStats::default()
            };
            for record in &account.markouts {
                let Some(sample) = record
                    .samples
                    .iter()
                    .find(|s| s.horizon_ms == horizon_ms)
                else {
                    continue;
                };
                stats.fills += 1;
                stats.filled_lots += record.lots;
                let Some(mid_h) = sample.mid_e6 else {
                    continue; // horizon never reached — excluded from means
                };
                let dir: i128 = match record.side {
                    Side::Bid => 1,
                    Side::Ask => -1,
                };
                let per_lot = (i128::from(mid_h) - i128::from(record.price_e6)) * dir;
                stats.resolved_fills += 1;
                stats.resolved_lots += record.lots;
                stats.total_markout_e6_lots += per_lot * i128::from(record.lots);
                match record.side {
                    Side::Bid => stats.bid.add(per_lot, record.lots),
                    Side::Ask => stats.ask.add(per_lot, record.lots),
                }
            }
            if stats.resolved_lots > 0 {
                stats.mean_markout_e6_per_lot =
                    stats.total_markout_e6_lots as f64 / stats.resolved_lots as f64;
            }
            stats.bid.finish();
            stats.ask.finish();
            out.push(stats);
        }
        Self { horizons: out }
    }
}

/// Headline numbers for one simulated run. All-integer (safe to compare
/// exactly; the determinism proptest relies on `Eq`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimSummary {
    pub fills: u64,
    pub filled_lots: u64,
    /// `Σ (mid_at_fill − price) · dir · lots / divisor` — edge captured at
    /// fill time vs mid, USDC e6.
    pub gross_spread_capture_e6: i128,
    pub fees_e6: i128,
    pub funding_e6: i128,
    pub realized_e6: i128,
    /// Open-position `PnL` marked at the last known mid.
    pub unrealized_e6: i128,
    pub ending_inventory: i64,
    pub max_abs_inventory: u64,
    /// Rough decay estimate: ms from the |inventory| peak to the first
    /// moment |inventory| ≤ half the peak. `None` if never halved.
    pub inventory_half_life_ms: Option<i64>,
    /// Total ms with at least one live resting quote.
    pub time_in_market_ms: i64,
}
