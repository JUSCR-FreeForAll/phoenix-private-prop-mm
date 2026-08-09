//! Venue-neutral simulated execution against a replay stream
//! (PRD §11.4/§11.5, evaluated over the PRD §14.6/§14.7 worlds).
//!
//! A [`Simulator`] consumes [`replay_format::ReplayRecord`]s, maintains the
//! displayed book, and matches *virtual* maker orders under one of three
//! fill models ([`FillModelKind`]). Fills flow into a [`VirtualAccount`]
//! (fees, funding, realized/unrealized `PnL`, markout ledger); reports are
//! serde-serializable ([`SimSummary`], [`MarkoutReport`]).
//!
//! # Fill semantics (the research core)
//!
//! Orders are virtual: they never change the displayed book and displayed
//! flow is never "used up" by our fills. All fills execute at the order's
//! limit price (maker execution). For a resting **bid** at price `P`
//! (asks are exactly mirrored):
//!
//! * **Optimistic** — upper bound. A `Trade` with `aggressor = Ask` at
//!   `price <= P` fills up to the trade's lots (each resting order absorbs
//!   the print independently). If the displayed book crosses to
//!   `best_ask <= P`, the order fills in full. No queue is modelled
//!   (`queue_ahead_lots = 0`).
//! * **`QueueAware`** — queue position is captured at activation:
//!   `queue_ahead_lots =` displayed lots at `P` (0 if the level is absent).
//!   Sell prints at exactly `P` consume `queue_ahead` FIRST, then fill us
//!   with the remainder. Displayed size *reductions* at `P` that are not
//!   explained by a preceding print reduce `queue_ahead` by
//!   `min(reduction, queue_ahead)` — the standard optimistic-queue
//!   assumption that unexplained reductions are cancellations ahead of us
//!   (the Adversarial model assumes the opposite). Reductions that a print
//!   already accounted for are matched against a per-order
//!   expected-reduction ledger so trade + follow-up delta streams do not
//!   double-count. Size increases join behind us. A print strictly below
//!   `P` zeroes the queue (price-time priority says level `P` went first)
//!   and fills up to the trade's lots. A book cross to `best_ask == P`
//!   treats the displayed ask lots priced `<= P` as marketable flow:
//!   queue first, then us. A *strict* cross (`best_ask < P`) fills in
//!   full — the stream itself proves the level was swept.
//! * **Adversarial** — lower bound / toxicity floor. Fills happen ONLY
//!   when the displayed book moves *through* the price
//!   (`best_ask < P` strictly, i.e. a stale-quote sweep), and then always
//!   for the full remaining size — you are always filled when it is toxic.
//!   Trades at (or even beyond) our price never fill; queue reductions
//!   never help; `queue_ahead_lots` is set to displayed lots plus
//!   `SimConfig::adversarial_pad_lots` at activation and only ever grows.
//!
//! These rules give, by construction, the cumulative dominance
//! `adversarial <= queue_aware <= optimistic` filled lots for identical
//! order flow on the same stream (a proptest asserts it on random streams).
//!
//! Known v0 simplification: if a stream keeps the book *crossed* across
//! several consecutive L2 events, the queue-aware touch-cross rule
//! re-counts the resting marketable flow each event. Consistent recordings
//! (and every synthetic world) never persist a crossed book.
//!
//! # Accounting
//!
//! Perp-margin style: `collateral_e6` moves only by realized `PnL` (average
//! entry method, closes realize `(fill - avg_entry)` per lot), maker fees
//! and funding. Fees: `notional_e6 * maker_fee_bps_e2 / 1_000_000`
//! (`50` ⇒ 0.5 bps = 0.005%), where
//! `notional_e6 = price_e6 * lots / lot_notional_divisor`. Funding events
//! apply their full rate once to the signed inventory notional at the
//! current mid (positive rate: longs pay). Markouts: each fill records the
//! mid at fill and, lazily as later events pass `fill_ts + horizon`, the
//! mid at each configured horizon; markout per lot is
//! `(mid_h - fill_price) * direction` (+1 for bids/buys, −1 for asks).
//!
//! No floating point anywhere in book/fill/PnL state; `f64` appears only
//! in report aggregation ([`MarkoutReport`] means).
//!
//! # Latency
//!
//! `SimConfig::latency_ms` (default 0) delays the *effect* of
//! [`Simulator::place`] / [`Simulator::cancel`]: operations submitted at
//! time `t` activate at the first event with `ts_ms >= t + latency_ms`, in
//! submission order, against the book state as of the preceding event.
//! With `latency_ms == 0` they take effect immediately.

#![forbid(unsafe_code)]

mod account;
mod book;
mod report;
mod sim;

pub use account::{MarkoutRecord, MarkoutSample, VirtualAccount};
pub use book::BookState;
pub use replay_format::{Level, ReplayEvent, ReplayRecord, Side};
pub use report::{MarkoutHorizonStats, MarkoutReport, MarkoutSideStats, SimSummary};
pub use sim::{Fill, FillModelKind, SimConfig, SimError, SimOrder, Simulator};
