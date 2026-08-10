//! Shared strategy driver (PRD §11.1–§11.2).
//!
//! Replays a `replay-format` event stream through a maker policy against a
//! simulated execution venue (`execution-model`). The policy only ever sees
//! `MarketSnapshot`/`VaultRiskSnapshot` and acts through the
//! [`venue::ExecutionVenue`] trait, so the exact same policy code runs in the
//! replay engine, the shadow engine, and the strategy runner.
//!
//! There is deliberately no transaction-submission capability anywhere in
//! this crate's dependency tree.

use execution_model::{BookState, Fill, FillModelKind, Side as SimSide, SimConfig, Simulator};
use replay_format::{ReplayEvent, ReplayRecord};
use serde::{Deserialize, Serialize};
use strategy_core::{
    decide, record_markout, state_hash, Decision, DecisionAction, MarketSnapshot, StrategyParams,
    StrategyState, VaultRiskSnapshot,
};
use venue::{ExecutionVenue, OrderId, OrderIntent, Side as VenueSide};

pub mod policy;
pub use policy::{make_policy, MakerPolicy, PolicyKind};

// ---------------------------------------------------------------------------
// Simulated venue adapter
// ---------------------------------------------------------------------------

/// `execution-model` simulator behind the `ExecutionVenue` trait.
pub struct SimVenue {
    sim: Simulator,
    open_bid: Option<OrderId>,
    open_ask: Option<OrderId>,
}

impl SimVenue {
    pub fn new(kind: FillModelKind, cfg: SimConfig) -> Self {
        Self {
            sim: Simulator::new(kind, cfg),
            open_bid: None,
            open_ask: None,
        }
    }

    /// Advance the simulated market; returns any fills of our orders.
    pub fn on_event(&mut self, rec: &ReplayRecord) -> Vec<Fill> {
        let fills = self.sim.on_event(rec);
        for f in &fills {
            let done = self.sim.order(f.order_id).is_none_or(|o| o.lots == 0);
            if done {
                if self.open_bid == Some(OrderId(f.order_id)) {
                    self.open_bid = None;
                }
                if self.open_ask == Some(OrderId(f.order_id)) {
                    self.open_ask = None;
                }
            }
        }
        fills
    }

    pub fn sim(&self) -> &Simulator {
        &self.sim
    }

    pub fn book(&self) -> &BookState {
        self.sim.book()
    }
}

impl ExecutionVenue for SimVenue {
    fn place_post_only(&mut self, order: OrderIntent) -> Result<OrderId, venue::ExecutionError> {
        // Post-only semantics: reject rather than cross (slide=false).
        let opp = match order.side {
            VenueSide::Bid => self.sim.book().best_ask().map(|l| l.price_e6),
            VenueSide::Ask => self.sim.book().best_bid().map(|l| l.price_e6),
        };
        if let Some(p) = opp {
            let crosses = match order.side {
                VenueSide::Bid => order.price_e6 >= p,
                VenueSide::Ask => order.price_e6 <= p,
            };
            if crosses {
                return Err(venue::ExecutionError::WouldCross);
            }
        }
        let side = match order.side {
            VenueSide::Bid => SimSide::Bid,
            VenueSide::Ask => SimSide::Ask,
        };
        let id = OrderId(self.sim.place(side, order.price_e6, order.lots));
        match order.side {
            VenueSide::Bid => self.open_bid = Some(id),
            VenueSide::Ask => self.open_ask = Some(id),
        }
        Ok(id)
    }

    fn cancel(&mut self, order_id: OrderId) -> Result<(), venue::ExecutionError> {
        if self.sim.cancel(order_id.0) {
            if self.open_bid == Some(order_id) {
                self.open_bid = None;
            }
            if self.open_ask == Some(order_id) {
                self.open_ask = None;
            }
            Ok(())
        } else {
            Err(venue::ExecutionError::UnknownOrder)
        }
    }

    fn cancel_all(&mut self) -> Result<(), venue::ExecutionError> {
        self.sim.cancel_all();
        self.open_bid = None;
        self.open_ask = None;
        Ok(())
    }

    fn account(&self) -> Result<venue::ExecutionAccountSnapshot, venue::ExecutionError> {
        let a = self.sim.account();
        Ok(venue::ExecutionAccountSnapshot {
            collateral_e6: a.collateral_e6,
            inventory_lots: a.inventory_lots,
            open_bid: self.open_bid,
            open_ask: self.open_ask,
            realized_pnl_e6: a.realized_pnl_e6,
            fees_paid_e6: a.fees_paid_e6,
        })
    }
}

// ---------------------------------------------------------------------------
// Market snapshot construction from the event stream
// ---------------------------------------------------------------------------

/// Folds raw events into strategy inputs. Everything is derived from the
/// stream (no clocks, no randomness), so replays are exactly reproducible.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotState {
    pub doppler_sequence: u64,
    pub index_e6: u64,
    pub confidence_e6: u64,
    pub index_ts_ms: i64,
    pub status_flags: u8,
    pub funding_rate_e9: i64,
    /// Decaying signed taker flow (lots, buys positive).
    pub flow_lots: i64,
    /// Ring of recent index prices for the short-horizon return.
    index_ring: Vec<u64>,
    ring_pos: usize,
}

const RING: usize = 20;

impl Default for SnapshotState {
    fn default() -> Self {
        Self {
            doppler_sequence: 0,
            index_e6: 0,
            confidence_e6: 0,
            index_ts_ms: 0,
            status_flags: 0,
            funding_rate_e9: 0,
            flow_lots: 0,
            index_ring: vec![0; RING],
            ring_pos: 0,
        }
    }
}

impl SnapshotState {
    pub fn absorb(&mut self, rec: &ReplayRecord) {
        match &rec.event {
            ReplayEvent::Index {
                price_e6,
                confidence_e6,
                status_flags,
                ..
            } => {
                self.doppler_sequence += 1;
                self.index_e6 = *price_e6;
                self.confidence_e6 = *confidence_e6;
                self.status_flags = *status_flags;
                self.index_ts_ms = rec.ts_ms;
                self.index_ring[self.ring_pos] = *price_e6;
                self.ring_pos = (self.ring_pos + 1) % RING;
            }
            ReplayEvent::Trade {
                lots, aggressor, ..
            } => {
                let signed = match aggressor {
                    replay_format::Side::Bid => i64::try_from(*lots).unwrap_or(i64::MAX),
                    replay_format::Side::Ask => -i64::try_from(*lots).unwrap_or(i64::MAX),
                };
                self.flow_lots = self.flow_lots.saturating_add(signed);
            }
            ReplayEvent::Funding { rate_e9 } => self.funding_rate_e9 = *rate_e9,
            _ => {}
        }
        // Per-record decay keeps "recent flow" recent (~16-record half-life).
        self.flow_lots -= self.flow_lots / 16;
    }

    pub fn short_return_bps(&self) -> i32 {
        let oldest = self.index_ring[self.ring_pos];
        if oldest == 0 || self.index_e6 == 0 {
            return 0;
        }
        let diff = i128::from(self.index_e6) - i128::from(oldest);
        i32::try_from(diff * 10_000 / i128::from(oldest)).unwrap_or(0)
    }

    pub fn snapshot(&self, rec: &ReplayRecord, book: &BookState, mark_e6: u64) -> MarketSnapshot {
        let bb = book.best_bid();
        let ba = book.best_ask();
        MarketSnapshot {
            slot: rec.slot,
            now_ts_ms: rec.ts_ms,
            doppler_sequence: self.doppler_sequence,
            doppler_index_e6: self.index_e6,
            doppler_confidence_e6: self.confidence_e6,
            doppler_publish_ts_ms: self.index_ts_ms,
            doppler_status_flags: self.status_flags,
            best_bid_e6: bb.map_or(0, |l| l.price_e6),
            best_ask_e6: ba.map_or(0, |l| l.price_e6),
            best_bid_lots: bb.map_or(0, |l| l.lots),
            best_ask_lots: ba.map_or(0, |l| l.lots),
            mark_price_e6: mark_e6,
            funding_rate_e9: self.funding_rate_e9,
            recent_signed_flow_lots: self.flow_lots,
            short_return_bps: self.short_return_bps(),
        }
    }
}

/// Risk snapshot from the simulated account (perp-margin view).
pub fn risk_snapshot(
    sim: &Simulator,
    mid_e6: u64,
    divisor: u64,
    imr_bps: u16,
    epoch_high_nav_e6: &mut u128,
) -> VaultRiskSnapshot {
    let a = sim.account();
    let inv = a.inventory_lots;
    let notional = i128::from(inv) * i128::from(mid_e6) / i128::from(divisor.max(1));
    let unrealized = if a.avg_entry_e6 > 0 && inv != 0 {
        (i128::from(mid_e6) - i128::from(a.avg_entry_e6)) * i128::from(inv)
            / i128::from(divisor.max(1))
    } else {
        0
    };
    let equity = a.collateral_e6 + unrealized;
    let required = notional.unsigned_abs() * u128::from(imr_bps) / 10_000;
    let free = equity - i128::try_from(required).unwrap_or(i128::MAX);
    let nav = if equity > 0 { equity.unsigned_abs() } else { 0 };
    if nav > *epoch_high_nav_e6 {
        *epoch_high_nav_e6 = nav;
    }
    let drawdown = vault_drawdown_bps(*epoch_high_nav_e6, nav);
    VaultRiskSnapshot {
        inventory_base_lots: inv,
        inventory_notional_e6: notional,
        free_collateral_e6: free,
        nav_e6: nav,
        epoch_drawdown_bps: drawdown,
    }
}

fn vault_drawdown_bps(open: u128, cur: u128) -> u16 {
    if cur >= open || open == 0 {
        return 0;
    }
    u16::try_from((open - cur).saturating_mul(10_000) / open).unwrap_or(u16::MAX)
}

// ---------------------------------------------------------------------------
// Decision log records (the shadow-engine wire format)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum DriverEvent {
    WouldPlace {
        seq: u64,
        ts_ms: i64,
        side: String,
        price_e6: u64,
        lots: u64,
        state_hash_hex: String,
    },
    WouldCancel {
        seq: u64,
        ts_ms: i64,
    },
    SimulatedFill {
        seq: u64,
        ts_ms: i64,
        side: String,
        price_e6: u64,
        lots: u64,
    },
    ModeChange {
        seq: u64,
        ts_ms: i64,
        mode: String,
        reasons: u32,
    },
    SkippedWouldCross {
        seq: u64,
        ts_ms: i64,
        side: String,
        price_e6: u64,
    },
}

// ---------------------------------------------------------------------------
// The driver
// ---------------------------------------------------------------------------

pub struct Driver {
    pub venue: SimVenue,
    pub policy: Box<dyn MakerPolicy>,
    pub snap: SnapshotState,
    pub imr_bps: u16,
    pub divisor: u64,
    epoch_high_nav_e6: u128,
    last_mode: shared_types::StrategyMode,
    pub events: Vec<DriverEvent>,
    pub decisions: u64,
    pub replaces: u64,
    pub holds: u64,
    pub cancels: u64,
    pub skipped_cross: u64,
}

impl Driver {
    pub fn new(kind: FillModelKind, cfg: SimConfig, policy: Box<dyn MakerPolicy>) -> Self {
        let divisor = cfg.lot_notional_divisor;
        Self {
            venue: SimVenue::new(kind, cfg),
            policy,
            snap: SnapshotState::default(),
            imr_bps: 2_000,
            divisor,
            epoch_high_nav_e6: 0,
            last_mode: shared_types::StrategyMode::Normal,
            events: Vec::new(),
            decisions: 0,
            replaces: 0,
            holds: 0,
            cancels: 0,
            skipped_cross: 0,
        }
    }

    /// Process one record: advance the market, feed fills back, decide, act.
    pub fn on_record(&mut self, rec: &ReplayRecord) {
        let fills = self.venue.on_event(rec);
        let mid = self
            .venue
            .book()
            .mid_e6()
            .unwrap_or(self.snap.index_e6.max(1));
        for f in &fills {
            // Immediate signed edge vs mid, e6 per unit (positive = favorable).
            let raw = match f.side {
                SimSide::Bid => i128::from(mid) - i128::from(f.price_e6),
                SimSide::Ask => i128::from(f.price_e6) - i128::from(mid),
            };
            let signed = i64::try_from(raw).unwrap_or(if raw > 0 { i64::MAX } else { i64::MIN });
            self.policy.on_fill(signed);
            self.events.push(DriverEvent::SimulatedFill {
                seq: rec.seq,
                ts_ms: rec.ts_ms,
                side: format!("{:?}", f.side),
                price_e6: f.price_e6,
                lots: f.lots,
            });
        }
        self.snap.absorb(rec);
        if self.snap.index_e6 == 0 {
            return; // nothing to quote against yet
        }
        let market = self.snap.snapshot(rec, self.venue.book(), mid);
        let risk = risk_snapshot(
            self.venue.sim(),
            mid,
            self.divisor,
            self.imr_bps,
            &mut self.epoch_high_nav_e6,
        );
        let decision = self.policy.decide(&market, &risk);
        self.decisions += 1;
        if decision.mode != self.last_mode {
            self.events.push(DriverEvent::ModeChange {
                seq: rec.seq,
                ts_ms: rec.ts_ms,
                mode: format!("{:?}", decision.mode),
                reasons: decision.reasons,
            });
            self.last_mode = decision.mode;
        }
        match decision.action {
            DecisionAction::HoldQuotes | DecisionAction::NoQuote => self.holds += 1,
            DecisionAction::CancelAll => {
                self.cancels += 1;
                self.events.push(DriverEvent::WouldCancel {
                    seq: rec.seq,
                    ts_ms: rec.ts_ms,
                });
                let _ = self.venue.cancel_all();
            }
            DecisionAction::Replace(q) => {
                self.replaces += 1;
                self.events.push(DriverEvent::WouldCancel {
                    seq: rec.seq,
                    ts_ms: rec.ts_ms,
                });
                let _ = self.venue.cancel_all();
                let hash = hex_of(self.policy.state_hash());
                for (side, price, lots) in [
                    (VenueSide::Bid, q.bid_price_e6, q.bid_lots),
                    (VenueSide::Ask, q.ask_price_e6, q.ask_lots),
                ] {
                    let wanted = match side {
                        VenueSide::Bid => q.mode.wants_bid(),
                        VenueSide::Ask => q.mode.wants_ask(),
                    };
                    if !wanted || lots == 0 {
                        continue;
                    }
                    let intent = OrderIntent {
                        side,
                        price_e6: price,
                        lots,
                        valid_until: rec.slot + 150,
                        reduce_only: false,
                    };
                    match self.venue.place_post_only(intent) {
                        Ok(_) => self.events.push(DriverEvent::WouldPlace {
                            seq: rec.seq,
                            ts_ms: rec.ts_ms,
                            side: format!("{side:?}"),
                            price_e6: price,
                            lots,
                            state_hash_hex: hash.clone(),
                        }),
                        Err(venue::ExecutionError::WouldCross) => {
                            self.skipped_cross += 1;
                            self.events.push(DriverEvent::SkippedWouldCross {
                                seq: rec.seq,
                                ts_ms: rec.ts_ms,
                                side: format!("{side:?}"),
                                price_e6: price,
                            });
                        }
                        Err(_) => {}
                    }
                }
            }
        }
    }

    pub fn summary(&self) -> execution_model::SimSummary {
        self.venue.sim().summary()
    }
}

fn hex_of(h: [u8; 32]) -> String {
    let mut s = String::with_capacity(64);
    for b in h {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

// Re-exports used by the services.
pub use execution_model::{MarkoutReport, SimSummary};
pub use shared_types::StrategyMode;
pub use strategy_core::StrategyParams as FullParams;

/// Convenience: the v0 full policy with scenario-appropriate market wiring.
pub fn full_v0_params(tick_size_e6: u64, divisor: u64) -> StrategyParams {
    let mut p = StrategyParams::research_defaults();
    p.tick_size_e6 = tick_size_e6;
    p.lot_notional_divisor = divisor;
    p
}

#[allow(dead_code)]
fn _assert_traits(
    d: &Decision,
    s: &StrategyState,
    p: &StrategyParams,
    m: &MarketSnapshot,
    r: &VaultRiskSnapshot,
) {
    // Compile-time confirmation the strategy-core API stays reachable.
    let _ = (d, s, p, m, r);
    let _ = decide;
    let _ = record_markout;
    let _ = state_hash;
}
