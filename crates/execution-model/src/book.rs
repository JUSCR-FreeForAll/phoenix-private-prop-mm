//! Displayed-book state maintained from L2 replay events.

use std::collections::BTreeMap;

use replay_format::{Level, ReplayEvent, Side};

/// Best bid/ask plus full depth maps, rebuilt from `L2Snapshot` and mutated
/// by `L2Delta` events. `Trade` prints do not mutate the book (consistent
/// streams carry the matching deltas).
#[derive(Debug, Clone, Default)]
pub struct BookState {
    bids: BTreeMap<u64, u64>,
    asks: BTreeMap<u64, u64>,
    /// Mid from the last moment both sides were present (integer e6,
    /// floor of the average). Used for funding/markouts when one side of
    /// the book momentarily empties.
    last_mid_e6: Option<u64>,
}

impl BookState {
    /// Best (highest) bid level.
    pub fn best_bid(&self) -> Option<Level> {
        self.bids
            .iter()
            .next_back()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
    }

    /// Best (lowest) ask level.
    pub fn best_ask(&self) -> Option<Level> {
        self.asks
            .iter()
            .next()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
    }

    /// Displayed lots at an exact level (0 if absent).
    pub fn lots_at(&self, side: Side, price_e6: u64) -> u64 {
        let map = match side {
            Side::Bid => &self.bids,
            Side::Ask => &self.asks,
        };
        map.get(&price_e6).copied().unwrap_or(0)
    }

    /// Current mid (floor), if both sides are present.
    pub fn mid_e6(&self) -> Option<u64> {
        match (self.best_bid(), self.best_ask()) {
            (Some(b), Some(a)) => Some(u64::midpoint(b.price_e6, a.price_e6)),
            _ => None,
        }
    }

    /// Mid from the last time both sides were present.
    pub fn last_mid_e6(&self) -> Option<u64> {
        self.mid_e6().or(self.last_mid_e6)
    }

    /// Total displayed ask lots priced at or below `price_e6` (the
    /// marketable flow a bid at that price faces when the book crosses).
    pub fn ask_lots_at_or_below(&self, price_e6: u64) -> u64 {
        self.asks
            .range(..=price_e6)
            .map(|(_, &lots)| lots)
            .sum()
    }

    /// Total displayed bid lots priced at or above `price_e6`.
    pub fn bid_lots_at_or_above(&self, price_e6: u64) -> u64 {
        self.bids
            .range(price_e6..)
            .map(|(_, &lots)| lots)
            .sum()
    }

    /// Bid levels, best (highest price) first.
    pub fn bids(&self) -> impl Iterator<Item = Level> + '_ {
        self.bids
            .iter()
            .rev()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
    }

    /// Ask levels, best (lowest price) first.
    pub fn asks(&self) -> impl Iterator<Item = Level> + '_ {
        self.asks
            .iter()
            .map(|(&price_e6, &lots)| Level { price_e6, lots })
    }

    /// Apply an L2 event; other event kinds are ignored.
    pub(crate) fn apply(&mut self, event: &ReplayEvent) {
        match event {
            ReplayEvent::L2Snapshot { bids, asks } => {
                self.bids = bids
                    .iter()
                    .filter(|l| l.lots > 0)
                    .map(|l| (l.price_e6, l.lots))
                    .collect();
                self.asks = asks
                    .iter()
                    .filter(|l| l.lots > 0)
                    .map(|l| (l.price_e6, l.lots))
                    .collect();
            }
            ReplayEvent::L2Delta {
                side,
                price_e6,
                new_lots,
            } => {
                let map = match side {
                    Side::Bid => &mut self.bids,
                    Side::Ask => &mut self.asks,
                };
                if *new_lots == 0 {
                    map.remove(price_e6);
                } else {
                    map.insert(*price_e6, *new_lots);
                }
            }
            _ => {}
        }
        if let Some(mid) = self.mid_e6() {
            self.last_mid_e6 = Some(mid);
        }
    }
}
