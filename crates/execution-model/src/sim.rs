//! The simulator: virtual maker orders, three fill models, latency queue,
//! markout resolution. Fill semantics are documented on the crate root and
//! on [`FillModelKind`].

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, VecDeque};

use serde::{Deserialize, Serialize};

use replay_format::{ReplayEvent, ReplayRecord, Side};

use crate::account::VirtualAccount;
use crate::book::BookState;
use crate::report::SimSummary;

/// Which fill model the simulator applies. See the crate-level docs for the
/// precise per-model rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FillModelKind {
    /// Upper bound: prints at our price fill us, book touches fill in full.
    Optimistic,
    /// Queue position tracked from displayed size; flow consumes the queue
    /// first; unexplained size reductions are treated as cancellations
    /// ahead of us.
    QueueAware,
    /// Lower bound: only strict sweeps through our price fill (in full);
    /// favorable touches never fill.
    Adversarial,
}

/// A resting virtual maker order. `lots` is the *remaining* size (fills
/// reduce it; the order is dropped at zero).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimOrder {
    pub id: u64,
    pub side: Side,
    pub price_e6: u64,
    pub lots: u64,
    pub placed_ts_ms: i64,
    pub placed_seq: u64,
    /// Displayed lots assumed ahead of us at our level (model-dependent at
    /// activation; see [`FillModelKind`]).
    pub queue_ahead_lots: u64,
    /// Displayed-size reduction at our level already explained by prints
    /// (queue-aware bookkeeping; prevents double-counting trade + delta).
    pub(crate) expected_reduction_lots: u64,
}

/// One simulated fill, always at the order's limit price.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fill {
    pub order_id: u64,
    pub side: Side,
    pub price_e6: u64,
    pub lots: u64,
    pub ts_ms: i64,
    pub seq: u64,
}

/// Simulator configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimConfig {
    /// Maker fee in hundredths of a basis point (`50` = 0.5 bps = 0.005%).
    /// Negative values are rebates.
    pub maker_fee_bps_e2: i32,
    /// Base lots per one base unit (converts `price_e6 * lots` to USDC e6
    /// notional). Must be non-zero.
    pub lot_notional_divisor: u64,
    /// Starting collateral (USDC e6).
    pub initial_collateral_e6: u64,
    /// Extra lots the adversarial model assumes ahead of us at activation.
    pub adversarial_pad_lots: u64,
    /// Markout horizons in ms (PRD default: 100/500/1000/5000/30000).
    pub markout_horizons_ms: Vec<i64>,
    /// Delay (ms) before `place`/`cancel` take effect. 0 = immediate.
    pub latency_ms: i64,
}

impl Default for SimConfig {
    fn default() -> Self {
        Self {
            maker_fee_bps_e2: 50,
            lot_notional_divisor: 100,
            initial_collateral_e6: 100_000_000_000, // 100k USDC
            adversarial_pad_lots: 100,
            markout_horizons_ms: vec![100, 500, 1_000, 5_000, 30_000],
            latency_ms: 0,
        }
    }
}

/// Errors from order-entry validation.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SimError {
    #[error("zero-lot order rejected")]
    ZeroLots,
    #[error("zero price rejected")]
    ZeroPrice,
    #[error("lot_notional_divisor must be non-zero")]
    ZeroDivisor,
}

#[derive(Debug, Clone)]
enum PendingOp {
    Place {
        id: u64,
        side: Side,
        price_e6: u64,
        lots: u64,
        effective_ts_ms: i64,
    },
    Cancel {
        id: u64,
        effective_ts_ms: i64,
    },
}

impl PendingOp {
    fn effective_ts_ms(&self) -> i64 {
        match self {
            Self::Place {
                effective_ts_ms, ..
            }
            | Self::Cancel {
                effective_ts_ms, ..
            } => *effective_ts_ms,
        }
    }
}

/// Venue-neutral execution simulator. Feed it every record of a replay
/// stream via [`Simulator::on_event`]; place/cancel virtual maker orders
/// between events.
pub struct Simulator {
    kind: FillModelKind,
    cfg: SimConfig,
    book: BookState,
    orders: BTreeMap<u64, SimOrder>,
    pending: VecDeque<PendingOp>,
    next_id: u64,
    account: VirtualAccount,
    /// `(due_ts, markout_record_index, sample_index)`, min-heap by due time.
    markout_due: BinaryHeap<Reverse<(i64, usize, usize)>>,
    now_ts_ms: i64,
    now_seq: u64,
    seen_event: bool,
    gross_spread_capture_e6: i128,
    time_in_market_ms: i64,
    max_abs_inventory: u64,
    peak_abs_inventory: u64,
    peak_ts_ms: i64,
    inventory_half_life_ms: Option<i64>,
}

impl Simulator {
    /// Create a simulator. Panics if `cfg.lot_notional_divisor == 0`.
    pub fn new(kind: FillModelKind, cfg: SimConfig) -> Self {
        assert!(
            cfg.lot_notional_divisor != 0,
            "lot_notional_divisor must be non-zero"
        );
        let account = VirtualAccount::new(cfg.initial_collateral_e6);
        Self {
            kind,
            cfg,
            book: BookState::default(),
            orders: BTreeMap::new(),
            pending: VecDeque::new(),
            next_id: 1,
            account,
            markout_due: BinaryHeap::new(),
            now_ts_ms: 0,
            now_seq: 0,
            seen_event: false,
            gross_spread_capture_e6: 0,
            time_in_market_ms: 0,
            max_abs_inventory: 0,
            peak_abs_inventory: 0,
            peak_ts_ms: 0,
            inventory_half_life_ms: None,
        }
    }

    /// The fill model in force.
    pub fn kind(&self) -> FillModelKind {
        self.kind
    }

    /// The active configuration.
    pub fn config(&self) -> &SimConfig {
        &self.cfg
    }

    /// The virtual account.
    pub fn account(&self) -> &VirtualAccount {
        &self.account
    }

    /// The maintained displayed book.
    pub fn book(&self) -> &BookState {
        &self.book
    }

    /// A live (activated, unfilled, uncancelled) order by id.
    pub fn order(&self, id: u64) -> Option<&SimOrder> {
        self.orders.get(&id)
    }

    /// Live orders in id (placement) order.
    pub fn orders(&self) -> impl Iterator<Item = &SimOrder> {
        self.orders.values()
    }

    /// Timestamp of the last processed event.
    pub fn now_ts_ms(&self) -> i64 {
        self.now_ts_ms
    }

    /// Place a virtual maker order. Returns the order id immediately; the
    /// order becomes live after `latency_ms` (immediately when 0). Panics
    /// on zero lots/price — use [`Simulator::try_place`] to handle those.
    pub fn place(&mut self, side: Side, price_e6: u64, lots: u64) -> u64 {
        self.try_place(side, price_e6, lots)
            .expect("invalid order")
    }

    /// Fallible [`Simulator::place`].
    pub fn try_place(&mut self, side: Side, price_e6: u64, lots: u64) -> Result<u64, SimError> {
        if lots == 0 {
            return Err(SimError::ZeroLots);
        }
        if price_e6 == 0 {
            return Err(SimError::ZeroPrice);
        }
        let id = self.next_id;
        self.next_id += 1;
        if self.cfg.latency_ms <= 0 {
            self.activate_order(id, side, price_e6, lots);
        } else {
            self.pending.push_back(PendingOp::Place {
                id,
                side,
                price_e6,
                lots,
                effective_ts_ms: self.now_ts_ms + self.cfg.latency_ms,
            });
        }
        Ok(id)
    }

    /// Cancel an order (live or still latency-pending). Returns `true` if
    /// the id was known. With latency, removal takes effect after
    /// `latency_ms`; until then the order can still be filled.
    pub fn cancel(&mut self, id: u64) -> bool {
        let pending_place = self
            .pending
            .iter()
            .any(|op| matches!(op, PendingOp::Place { id: pid, .. } if *pid == id));
        let known = pending_place || self.orders.contains_key(&id);
        if !known {
            return false;
        }
        if self.cfg.latency_ms <= 0 {
            self.orders.remove(&id);
            self.pending
                .retain(|op| !matches!(op, PendingOp::Place { id: pid, .. } if *pid == id));
        } else {
            self.pending.push_back(PendingOp::Cancel {
                id,
                effective_ts_ms: self.now_ts_ms + self.cfg.latency_ms,
            });
        }
        true
    }

    /// Cancel every live and pending order.
    pub fn cancel_all(&mut self) {
        let ids: Vec<u64> = self
            .orders
            .keys()
            .copied()
            .chain(self.pending.iter().filter_map(|op| match op {
                PendingOp::Place { id, .. } => Some(*id),
                PendingOp::Cancel { .. } => None,
            }))
            .collect();
        for id in ids {
            self.cancel(id);
        }
    }

    /// Advance the simulator by one replay record; returns fills triggered
    /// by this event.
    pub fn on_event(&mut self, rec: &ReplayRecord) -> Vec<Fill> {
        let mut fills = Vec::new();

        // Time-in-market: accrue the gap since the previous event if we had
        // at least one live quote across it.
        if self.seen_event && !self.orders.is_empty() && rec.ts_ms > self.now_ts_ms {
            self.time_in_market_ms += rec.ts_ms - self.now_ts_ms;
        }
        self.seen_event = true;
        self.now_ts_ms = rec.ts_ms;
        self.now_seq = rec.seq;

        // Latency queue: ops whose delay has elapsed take effect now,
        // in submission order, against the pre-event book.
        self.activate_due_ops();

        match &rec.event {
            ReplayEvent::L2Snapshot { .. } | ReplayEvent::L2Delta { .. } => {
                self.queue_accounting_pre_apply(&rec.event);
                self.book.apply(&rec.event);
                self.process_cross(&mut fills);
            }
            ReplayEvent::Trade {
                price_e6,
                lots,
                aggressor,
            } => {
                self.process_trade(*price_e6, *lots, *aggressor, &mut fills);
            }
            ReplayEvent::Funding { rate_e9 } => {
                if let Some(mid) = self.book.last_mid_e6() {
                    self.account.apply_funding(*rate_e9, mid, &self.cfg);
                }
            }
            ReplayEvent::Index { .. } | ReplayEvent::MarketStatus { .. } => {}
        }

        self.resolve_due_markouts();
        fills
    }

    /// Snapshot of the run's headline numbers (serde-serializable).
    pub fn summary(&self) -> SimSummary {
        let filled_lots: u64 = self.account.fills.iter().map(|f| f.lots).sum();
        let unrealized_e6 = self
            .book
            .last_mid_e6()
            .map_or(0, |mid| {
                self.account.unrealized_e6(mid, self.cfg.lot_notional_divisor)
            });
        SimSummary {
            fills: self.account.fills.len() as u64,
            filled_lots,
            gross_spread_capture_e6: self.gross_spread_capture_e6,
            fees_e6: self.account.fees_paid_e6,
            funding_e6: self.account.funding_pnl_e6,
            realized_e6: self.account.realized_pnl_e6,
            unrealized_e6,
            ending_inventory: self.account.inventory_lots,
            max_abs_inventory: self.max_abs_inventory,
            inventory_half_life_ms: self.inventory_half_life_ms,
            time_in_market_ms: self.time_in_market_ms,
        }
    }

    // -- internals ---------------------------------------------------------

    fn activate_due_ops(&mut self) {
        while let Some(front) = self.pending.front() {
            if front.effective_ts_ms() > self.now_ts_ms {
                break;
            }
            match self.pending.pop_front().expect("front exists") {
                PendingOp::Place {
                    id,
                    side,
                    price_e6,
                    lots,
                    ..
                } => self.activate_order(id, side, price_e6, lots),
                PendingOp::Cancel { id, .. } => {
                    self.orders.remove(&id);
                }
            }
        }
    }

    /// Queue position captured at activation, per model.
    fn activate_order(&mut self, id: u64, side: Side, price_e6: u64, lots: u64) {
        let displayed = self.book.lots_at(side, price_e6);
        let queue_ahead_lots = match self.kind {
            FillModelKind::Optimistic => 0,
            FillModelKind::QueueAware => displayed,
            FillModelKind::Adversarial => displayed + self.cfg.adversarial_pad_lots,
        };
        self.orders.insert(
            id,
            SimOrder {
                id,
                side,
                price_e6,
                lots,
                placed_ts_ms: self.now_ts_ms,
                placed_seq: self.now_seq,
                queue_ahead_lots,
                expected_reduction_lots: 0,
            },
        );
    }

    /// Queue-aware bookkeeping for L2 events, evaluated against the book
    /// *before* the event is applied.
    ///
    /// Deltas: a displayed-size reduction at an order's level is first
    /// matched against that order's expected-reduction ledger (reductions a
    /// print already explained); any remainder is treated as cancellations
    /// ahead of us and reduces `queue_ahead_lots`. Increases join behind.
    ///
    /// Snapshots: queue positions can only be trusted up to the newly
    /// displayed size (`queue_ahead = min(queue_ahead, displayed)`); the
    /// expected-reduction ledger resets.
    fn queue_accounting_pre_apply(&mut self, event: &ReplayEvent) {
        if self.kind != FillModelKind::QueueAware {
            return;
        }
        match event {
            ReplayEvent::L2Delta {
                side,
                price_e6,
                new_lots,
            } => {
                let old = self.book.lots_at(*side, *price_e6);
                if *new_lots >= old {
                    return;
                }
                let reduction = old - *new_lots;
                for order in self
                    .orders
                    .values_mut()
                    .filter(|o| o.side == *side && o.price_e6 == *price_e6)
                {
                    let explained = reduction.min(order.expected_reduction_lots);
                    order.expected_reduction_lots -= explained;
                    let cancels = reduction - explained;
                    order.queue_ahead_lots -= cancels.min(order.queue_ahead_lots);
                }
            }
            ReplayEvent::L2Snapshot { bids, asks } => {
                for order in self.orders.values_mut() {
                    let levels = match order.side {
                        Side::Bid => bids,
                        Side::Ask => asks,
                    };
                    let displayed = levels
                        .iter()
                        .find(|l| l.price_e6 == order.price_e6)
                        .map_or(0, |l| l.lots);
                    order.queue_ahead_lots = order.queue_ahead_lots.min(displayed);
                    order.expected_reduction_lots = 0;
                }
            }
            _ => {}
        }
    }

    /// Match a print against resting orders. See crate docs for the rules.
    fn process_trade(&mut self, price_e6: u64, lots: u64, aggressor: Side, out: &mut Vec<Fill>) {
        if lots == 0 {
            return;
        }
        let ids: Vec<u64> = self.orders.keys().copied().collect();
        for id in ids {
            let Some(order) = self.orders.get(&id) else {
                continue;
            };
            // Sell flow can fill bids; buy flow can fill asks.
            let (through, at_price) = match (order.side, aggressor) {
                (Side::Bid, Side::Ask) => (price_e6 < order.price_e6, price_e6 == order.price_e6),
                (Side::Ask, Side::Bid) => (price_e6 > order.price_e6, price_e6 == order.price_e6),
                _ => (false, false),
            };
            if !through && !at_price {
                continue;
            }
            let remaining = order.lots;
            let fill_lots = match self.kind {
                FillModelKind::Optimistic => lots.min(remaining),
                FillModelKind::QueueAware => {
                    if through {
                        // Price-time priority: a print strictly through our
                        // price means our whole level traded first.
                        let order = self.orders.get_mut(&id).expect("order exists");
                        order.queue_ahead_lots = 0;
                        lots.min(remaining)
                    } else {
                        // Print at our price: queue first, then us. The
                        // displayed book will shrink by (up to) the print's
                        // lots when the follow-up delta arrives — remember
                        // it so the delta is not read as cancellations.
                        let displayed = self.book.lots_at(order.side, order.price_e6);
                        let order = self.orders.get_mut(&id).expect("order exists");
                        order.expected_reduction_lots = order
                            .expected_reduction_lots
                            .saturating_add(lots.min(displayed));
                        let queue_consumed = lots.min(order.queue_ahead_lots);
                        order.queue_ahead_lots -= queue_consumed;
                        (lots - queue_consumed).min(remaining)
                    }
                }
                // Prints never fill adversarially — only book sweeps do.
                FillModelKind::Adversarial => 0,
            };
            if fill_lots > 0 {
                self.execute_fill(id, fill_lots, out);
            }
        }
    }

    /// After an L2 event: fill orders the displayed book has crossed.
    fn process_cross(&mut self, out: &mut Vec<Fill>) {
        let ids: Vec<u64> = self.orders.keys().copied().collect();
        for id in ids {
            let Some(order) = self.orders.get(&id) else {
                continue;
            };
            let opposite_best = match order.side {
                Side::Bid => self.book.best_ask(),
                Side::Ask => self.book.best_bid(),
            };
            let Some(best) = opposite_best else {
                continue;
            };
            let strict = match order.side {
                Side::Bid => best.price_e6 < order.price_e6,
                Side::Ask => best.price_e6 > order.price_e6,
            };
            let touch = best.price_e6 == order.price_e6;
            if !strict && !touch {
                continue;
            }
            let remaining = order.lots;
            let fill_lots = if strict {
                // Stale-quote sweep: every model fills in full.
                if self.kind == FillModelKind::QueueAware {
                    let order = self.orders.get_mut(&id).expect("order exists");
                    order.queue_ahead_lots = 0;
                }
                remaining
            } else {
                match self.kind {
                    FillModelKind::Optimistic => remaining,
                    FillModelKind::QueueAware => {
                        // Touch-cross: displayed opposite lots priced at (or
                        // beyond) our level are marketable flow — queue
                        // first, then us.
                        let flow = match order.side {
                            Side::Bid => self.book.ask_lots_at_or_below(order.price_e6),
                            Side::Ask => self.book.bid_lots_at_or_above(order.price_e6),
                        };
                        let order = self.orders.get_mut(&id).expect("order exists");
                        let queue_consumed = flow.min(order.queue_ahead_lots);
                        order.queue_ahead_lots -= queue_consumed;
                        (flow - queue_consumed).min(remaining)
                    }
                    // Ambiguous favorable touches never fill adversarially.
                    FillModelKind::Adversarial => 0,
                }
            };
            if fill_lots > 0 {
                self.execute_fill(id, fill_lots, out);
            }
        }
    }

    fn execute_fill(&mut self, id: u64, fill_lots: u64, out: &mut Vec<Fill>) {
        let (side, price_e6) = {
            let order = &self.orders[&id];
            (order.side, order.price_e6)
        };
        let fill = Fill {
            order_id: id,
            side,
            price_e6,
            lots: fill_lots,
            ts_ms: self.now_ts_ms,
            seq: self.now_seq,
        };

        // Edge captured vs mid at fill (integer; part of the summary).
        let mid = self.book.last_mid_e6();
        if let Some(m) = mid {
            let per_lot = match side {
                Side::Bid => i128::from(m) - i128::from(price_e6),
                Side::Ask => i128::from(price_e6) - i128::from(m),
            };
            self.gross_spread_capture_e6 +=
                per_lot * i128::from(fill_lots) / i128::from(self.cfg.lot_notional_divisor);
        }

        let markout_idx = self.account.apply_fill(&fill, mid, &self.cfg);
        for (sample_idx, &horizon) in self.cfg.markout_horizons_ms.iter().enumerate() {
            self.markout_due
                .push(Reverse((fill.ts_ms + horizon, markout_idx, sample_idx)));
        }

        // Inventory trackers.
        let abs = self.account.inventory_lots.unsigned_abs();
        self.max_abs_inventory = self.max_abs_inventory.max(abs);
        if abs > self.peak_abs_inventory {
            self.peak_abs_inventory = abs;
            self.peak_ts_ms = self.now_ts_ms;
        } else if self.inventory_half_life_ms.is_none()
            && self.peak_abs_inventory > 0
            && abs <= self.peak_abs_inventory / 2
        {
            self.inventory_half_life_ms = Some(self.now_ts_ms - self.peak_ts_ms);
        }

        let order = self.orders.get_mut(&id).expect("order exists");
        order.lots -= fill_lots;
        if order.lots == 0 {
            self.orders.remove(&id);
        }
        out.push(fill);
    }

    /// Lazily resolve markout samples whose horizon the stream has passed,
    /// using the current (last-known) mid. Samples stay `None` until a mid
    /// exists.
    fn resolve_due_markouts(&mut self) {
        let Some(mid) = self.book.last_mid_e6() else {
            return;
        };
        while let Some(&Reverse((due_ts, rec_idx, sample_idx))) = self.markout_due.peek() {
            if due_ts > self.now_ts_ms {
                break;
            }
            self.markout_due.pop();
            let sample = &mut self.account.markouts[rec_idx].samples[sample_idx];
            if sample.mid_e6.is_none() {
                sample.mid_e6 = Some(mid);
            }
        }
    }
}
