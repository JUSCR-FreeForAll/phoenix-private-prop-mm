//! The execution-venue boundary (PRD §11.1).
//!
//! `strategy-core` is pure; everything that touches an order book goes through
//! this narrow trait. v0 ships three adapters, implemented in the service
//! crates that own their dependencies:
//!
//! - `ReplayPhoenix`  — historical events + simulated fills (replay-engine)
//! - `SurfpoolPhoenix`— real CPI against a local surfnet (integration tests)
//! - `ShadowPhoenix`  — live-shaped data + simulated fills (shadow-engine)
//!
//! `LivePhoenix` is intentionally absent from this workspace. Funded
//! execution requires writing a new adapter in a different repository; there
//! is no feature flag or environment variable that enables it here. The
//! shadow build proves this structurally (see shadow-engine's
//! `no_transaction_path` test).

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Bid,
    Ask,
}

/// A post-only maker order intent, venue-neutral units (USDC e6 / base lots).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderIntent {
    pub side: Side,
    pub price_e6: u64,
    pub lots: u64,
    /// Slot/step after which the venue may drop the order.
    pub valid_until: u64,
    /// Order must only reduce net inventory (emergency exits).
    pub reduce_only: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OrderId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionAccountSnapshot {
    pub collateral_e6: i128,
    pub inventory_lots: i64,
    pub open_bid: Option<OrderId>,
    pub open_ask: Option<OrderId>,
    pub realized_pnl_e6: i128,
    pub fees_paid_e6: i128,
}

#[derive(Debug, thiserror::Error)]
pub enum ExecutionError {
    #[error("order rejected: {0}")]
    Rejected(&'static str),
    #[error("venue unavailable: {0}")]
    Unavailable(String),
    #[error("unknown order")]
    UnknownOrder,
    #[error("post-only would cross")]
    WouldCross,
}

pub trait ExecutionVenue {
    fn place_post_only(&mut self, order: OrderIntent) -> Result<OrderId, ExecutionError>;
    fn cancel(&mut self, order_id: OrderId) -> Result<(), ExecutionError>;
    fn cancel_all(&mut self) -> Result<(), ExecutionError>;
    fn account(&self) -> Result<ExecutionAccountSnapshot, ExecutionError>;
}
