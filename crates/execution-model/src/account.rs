//! Virtual perp-margin account: fees, funding, realized `PnL` (average-entry
//! method) and the markout ledger. Integer arithmetic only.

use serde::{Deserialize, Serialize};

use replay_format::Side;

use crate::sim::{Fill, SimConfig};

/// Notional in USDC e6 for `lots` at `price_e6`
/// (`lots / lot_notional_divisor` base units). Truncating division.
pub(crate) fn notional_e6(price_e6: u64, lots: u64, lot_notional_divisor: u64) -> i128 {
    i128::from(price_e6) * i128::from(lots) / i128::from(lot_notional_divisor)
}

/// One horizon observation for one fill. `mid_e6` stays `None` until the
/// stream passes `due_ts_ms` (and is left `None` if it never does).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkoutSample {
    pub horizon_ms: i64,
    pub due_ts_ms: i64,
    pub mid_e6: Option<u64>,
}

/// Markout ledger entry: one per fill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkoutRecord {
    pub order_id: u64,
    pub side: Side,
    pub price_e6: u64,
    pub lots: u64,
    pub fill_ts_ms: i64,
    /// Mid at the moment of the fill (last-known mid; `None` if the stream
    /// had not yet shown a two-sided book).
    pub mid_at_fill_e6: Option<u64>,
    pub samples: Vec<MarkoutSample>,
}

/// Virtual account driven by fills, funding events and fees.
///
/// Perp-margin accounting: `collateral_e6` starts at
/// `SimConfig::initial_collateral_e6` and moves only by realized `PnL`,
/// fees and funding (position entry does not move cash; the position is
/// carried at `avg_entry_e6`).
///
/// * `avg_entry_e6` — volume-weighted average entry of the open position
///   (rounded to nearest; 0 when flat).
/// * Reducing fills realize `(fill_price - avg_entry)` (long) or
///   `(avg_entry - fill_price)` (short) per lot, scaled to notional by
///   `lot_notional_divisor`, truncating division.
/// * Fills that flip the position sign close the old position at
///   `avg_entry_e6` and open the remainder at the fill price.
/// * Funding: `-(inventory_notional_e6 * rate_e9 / 1e9)` per event
///   (positive rate ⇒ longs pay), evaluated at the current mid.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualAccount {
    pub collateral_e6: i128,
    pub inventory_lots: i64,
    pub avg_entry_e6: u64,
    pub realized_pnl_e6: i128,
    pub fees_paid_e6: i128,
    pub funding_pnl_e6: i128,
    pub fills: Vec<Fill>,
    /// Markout ledger, one entry per fill, in fill order.
    pub markouts: Vec<MarkoutRecord>,
}

impl VirtualAccount {
    pub(crate) fn new(initial_collateral_e6: u64) -> Self {
        Self {
            collateral_e6: i128::from(initial_collateral_e6),
            inventory_lots: 0,
            avg_entry_e6: 0,
            realized_pnl_e6: 0,
            fees_paid_e6: 0,
            funding_pnl_e6: 0,
            fills: Vec::new(),
            markouts: Vec::new(),
        }
    }

    /// Apply one fill: fee, inventory/avg-entry/realized-PnL update, ledger
    /// entries. Returns the index of the new markout record.
    pub(crate) fn apply_fill(
        &mut self,
        fill: &Fill,
        mid_at_fill_e6: Option<u64>,
        cfg: &SimConfig,
    ) -> usize {
        // Maker fee (may be negative = rebate).
        let notional = notional_e6(fill.price_e6, fill.lots, cfg.lot_notional_divisor);
        let fee = notional * i128::from(cfg.maker_fee_bps_e2) / 1_000_000;
        self.fees_paid_e6 += fee;
        self.collateral_e6 -= fee;

        // Inventory / average entry / realized PnL.
        let signed_lots = match fill.side {
            Side::Bid => i64::try_from(fill.lots).expect("fill lots fit i64"),
            Side::Ask => -i64::try_from(fill.lots).expect("fill lots fit i64"),
        };
        let old_inv = self.inventory_lots;
        if old_inv == 0 || (old_inv > 0) == (signed_lots > 0) {
            // Opening or extending: volume-weighted average, round-nearest.
            let old_abs = u128::from(old_inv.unsigned_abs());
            let add = u128::from(fill.lots);
            let total = old_abs + add;
            let num =
                u128::from(self.avg_entry_e6) * old_abs + u128::from(fill.price_e6) * add;
            self.avg_entry_e6 = u64::try_from((num + total / 2) / total)
                .expect("avg entry fits u64");
            self.inventory_lots = old_inv + signed_lots;
        } else {
            // Reducing (and possibly flipping through zero).
            let close_lots = fill.lots.min(old_inv.unsigned_abs());
            let per_lot = if old_inv > 0 {
                i128::from(fill.price_e6) - i128::from(self.avg_entry_e6)
            } else {
                i128::from(self.avg_entry_e6) - i128::from(fill.price_e6)
            };
            let realized =
                per_lot * i128::from(close_lots) / i128::from(cfg.lot_notional_divisor);
            self.realized_pnl_e6 += realized;
            self.collateral_e6 += realized;
            self.inventory_lots = old_inv + signed_lots;
            if self.inventory_lots == 0 {
                self.avg_entry_e6 = 0;
            } else if (self.inventory_lots > 0) != (old_inv > 0) {
                // Flipped through zero: remainder opened at the fill price.
                self.avg_entry_e6 = fill.price_e6;
            }
        }

        self.fills.push(fill.clone());
        self.markouts.push(MarkoutRecord {
            order_id: fill.order_id,
            side: fill.side,
            price_e6: fill.price_e6,
            lots: fill.lots,
            fill_ts_ms: fill.ts_ms,
            mid_at_fill_e6,
            samples: cfg
                .markout_horizons_ms
                .iter()
                .map(|&horizon_ms| MarkoutSample {
                    horizon_ms,
                    due_ts_ms: fill.ts_ms + horizon_ms,
                    mid_e6: None,
                })
                .collect(),
        });
        self.markouts.len() - 1
    }

    /// Apply one funding event at the given mid. Positive rate: longs pay.
    pub(crate) fn apply_funding(&mut self, rate_e9: i64, mid_e6: u64, cfg: &SimConfig) {
        let inv_notional = i128::from(self.inventory_lots) * i128::from(mid_e6)
            / i128::from(cfg.lot_notional_divisor);
        let delta = -(inv_notional * i128::from(rate_e9)) / 1_000_000_000;
        self.funding_pnl_e6 += delta;
        self.collateral_e6 += delta;
    }

    /// Unrealized `PnL` of the open position at `mark_mid_e6` (truncating).
    pub fn unrealized_e6(&self, mark_mid_e6: u64, lot_notional_divisor: u64) -> i128 {
        if self.inventory_lots == 0 {
            return 0;
        }
        (i128::from(mark_mid_e6) - i128::from(self.avg_entry_e6))
            * i128::from(self.inventory_lots)
            / i128::from(lot_notional_divisor)
    }
}
