//! QuoteProposal construction with sequence management.
//!
//! v0 wire convention: `bid_price_ticks` / `ask_price_ticks` carry USDC-e6
//! prices; the program converts to ticks on-chain (exact divisibility
//! required).

use bytemuck::Zeroable;
use shared_types::{QuoteMode, QuoteProposal};
use solana_pubkey::Pubkey;

pub struct ProposalDriver {
    seq: std::sync::atomic::AtomicU64,
}

impl Default for ProposalDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl ProposalDriver {
    pub fn new() -> Self {
        Self {
            seq: std::sync::atomic::AtomicU64::new(0),
        }
    }

    pub fn next_sequence(&self) -> u64 {
        self.seq.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1
    }

    pub fn last_sequence(&self) -> u64 {
        self.seq.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Build a both-sides proposal (prices in e6).
#[allow(clippy::too_many_arguments)]
pub fn proposal(
    market: &Pubkey,
    sequence: u64,
    valid_until_slot: u64,
    bid_price_e6: u64,
    bid_lots: u64,
    ask_price_e6: u64,
    ask_lots: u64,
    oracle_sequence: u64,
    mode: QuoteMode,
) -> QuoteProposal {
    let mut p = QuoteProposal::zeroed();
    p.market = market.to_bytes();
    p.sequence = sequence;
    p.valid_until_slot = valid_until_slot;
    p.bid_price_ticks = bid_price_e6;
    p.bid_base_lots = bid_lots;
    p.ask_price_ticks = ask_price_e6;
    p.ask_base_lots = ask_lots;
    p.oracle_sequence = oracle_sequence;
    p.mode = mode as u8;
    p.state_hash = [0xAB; 32];
    p
}
