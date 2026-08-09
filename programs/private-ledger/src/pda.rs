//! PDA seed construction.
//!
//! Privacy invariant: no seed ever contains a depositor's primary wallet.
//! Receipts key off the opaque `receipt_id`, intents off
//! `receipt_id ++ client_ref_id`; the fresh `deposit_identity` browser key is
//! stored *inside* the receipt, never used as a seed.

use pinocchio::pubkey::Pubkey;
use shared_types::{SEED_INTENT, SEED_LEDGER, SEED_RECEIPT};

/// Program ID: `5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ`.
pub const ID: Pubkey =
    five8_const::decode_32_const("5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ");

/// Ledger config PDA seeds: `["ledger"]`.
pub const fn ledger_seeds() -> [&'static [u8]; 1] {
    [SEED_LEDGER]
}

/// Receipt PDA seeds: `["receipt", receipt_id]`.
pub fn receipt_seeds(receipt_id: &[u8; 32]) -> [&[u8]; 2] {
    [SEED_RECEIPT, receipt_id]
}

/// Intent PDA seeds: `["intent", receipt_id, client_ref_id.to_le_bytes()]`.
pub fn intent_seeds<'a>(
    receipt_id: &'a [u8; 32],
    client_ref_id_le: &'a [u8; 8],
) -> [&'a [u8]; 3] {
    [SEED_INTENT, receipt_id, client_ref_id_le]
}
