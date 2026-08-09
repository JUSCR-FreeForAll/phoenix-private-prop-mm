//! Zero-copy read of the Rise orderbook header fields the recorder needs.
//!
//! Offsets per `docs/reference/rise-cpi-notes.md` (`OrderbookHeader`) and
//! `docs/reference/rise-localnet-notes.md`: `market_status u8@8`,
//! `base_lot_decimals i8@9`, `asset_id u32@32`,
//! `tick_size_in_quote_lots_per_base_lot u64@56`, `order_sequence u64@64`,
//! `trade_sequence u64@80`. Full L2 depth lives past the header and is not
//! parsed here (see the honesty notes in [`crate::pipeline`]).

use anyhow::{bail, Result};

/// Minimum account size that covers every field we read.
pub const HEADER_MIN_LEN: usize = 88;

/// The reliably parseable prefix of a Rise orderbook account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OrderbookHeader {
    pub market_status: u8,
    pub base_lot_decimals: i8,
    pub asset_id: u32,
    /// Quote lots per base lot per tick.
    pub tick_size: u64,
    pub order_sequence: u64,
    pub trade_sequence: u64,
}

impl OrderbookHeader {
    /// Parse the fixed-offset header fields from raw account bytes.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < HEADER_MIN_LEN {
            bail!(
                "orderbook account holds {} bytes; need at least {HEADER_MIN_LEN} for the header",
                data.len()
            );
        }
        let u64_at = |offset: usize| {
            u64::from_le_bytes(data[offset..offset + 8].try_into().expect("8-byte slice"))
        };
        Ok(Self {
            market_status: data[8],
            base_lot_decimals: data[9].cast_signed(),
            asset_id: u32::from_le_bytes(data[32..36].try_into().expect("4-byte slice")),
            tick_size: u64_at(56),
            order_sequence: u64_at(64),
            trade_sequence: u64_at(80),
        })
    }

    /// Base lots per whole base unit: `10^base_lot_decimals` (SOL: 2 → 100).
    pub fn lots_per_unit(&self) -> u64 {
        10u64.saturating_pow(u32::try_from(self.base_lot_decimals.max(0)).unwrap_or(0))
    }

    /// Price identity from `docs/reference/rise-localnet-notes.md`:
    /// `price_e6_per_base_unit = ticks * tick_size * lots_per_unit`
    /// (quote decimals 6, quote lot = 1 atom).
    pub fn price_e6_from_ticks(&self, ticks: u64) -> u64 {
        ticks
            .saturating_mul(self.tick_size)
            .saturating_mul(self.lots_per_unit())
    }
}

/// Synthetic orderbook bytes with the documented field offsets (test-only).
#[cfg(test)]
pub(crate) fn synthetic(
    market_status: u8,
    base_lot_decimals: i8,
    asset_id: u32,
    tick_size: u64,
    order_sequence: u64,
    trade_sequence: u64,
) -> Vec<u8> {
    let mut data = vec![0u8; 128];
    data[8] = market_status;
    data[9] = base_lot_decimals as u8;
    data[32..36].copy_from_slice(&asset_id.to_le_bytes());
    data[56..64].copy_from_slice(&tick_size.to_le_bytes());
    data[64..72].copy_from_slice(&order_sequence.to_le_bytes());
    data[80..88].copy_from_slice(&trade_sequence.to_le_bytes());
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_documented_offsets() {
        // SOL market facts from rise-localnet-notes.md: asset_id 2,
        // tick_size 10, base_lot_decimals 2.
        let data = synthetic(131, 2, 2, 10, 1_234, 567);
        let header = OrderbookHeader::parse(&data).expect("parses");
        assert_eq!(
            header,
            OrderbookHeader {
                market_status: 131,
                base_lot_decimals: 2,
                asset_id: 2,
                tick_size: 10,
                order_sequence: 1_234,
                trade_sequence: 567,
            }
        );
    }

    #[test]
    fn price_identity_matches_sol_fixture() {
        // SOL: 150_000 ticks × tick_size 10 × 100 lots/unit = $150 e6.
        let header = OrderbookHeader::parse(&synthetic(0, 2, 2, 10, 0, 0)).unwrap();
        assert_eq!(header.lots_per_unit(), 100);
        assert_eq!(header.price_e6_from_ticks(150_000), 150_000_000);
        assert_eq!(header.price_e6_from_ticks(1), 1_000);
    }

    #[test]
    fn rejects_short_account() {
        assert!(OrderbookHeader::parse(&[0u8; HEADER_MIN_LEN - 1]).is_err());
        assert!(OrderbookHeader::parse(&[]).is_err());
        assert!(OrderbookHeader::parse(&[0u8; HEADER_MIN_LEN]).is_ok());
    }
}
