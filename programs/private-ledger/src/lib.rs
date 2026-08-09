//! `private-ledger` — PER-compatible private receipt state machine (PRD §7).
//!
//! On Surfpool this runs as a normal Solana program. In production the same
//! bytecode lives inside a MagicBlock Private Ephemeral Rollup; nothing here
//! depends on PER-specific behavior (plain system CPIs + Clock/Rent sysvars
//! only), so the two environments execute identically.
//!
//! Privacy invariants:
//! - PDA seeds never contain a primary wallet: receipts key off the opaque
//!   `receipt_id`, intents off `receipt_id ++ client_ref_id`.
//! - `deposit_identity` is a fresh browser-generated key recorded in receipt
//!   data, never in seeds.
//! - No instruction logs receipt ids or identities — the dispatcher logs only
//!   a static instruction tag; failures surface as status-coded errors
//!   (`error::LedgerError`).
//!
//! State-transition rules live in [`transition`] as pure functions so the
//! full (status, instruction) matrix is host-testable without a runtime.

#![no_std]

pub mod error;
pub mod pda;
pub mod transition;

mod processor;

use pinocchio::{
    account_info::AccountInfo, default_allocator, log::sol_log, nostd_panic_handler,
    program_entrypoint, program_error::ProgramError, pubkey::Pubkey, ProgramResult,
};
use shared_types::PrivateLedgerInstruction;

pub use pda::ID;

program_entrypoint!(process_instruction);
default_allocator!();
nostd_panic_handler!();

/// Read a POD argument struct from raw instruction data (tag already
/// stripped). Copies via an unaligned read — instruction data past the tag
/// byte has no alignment guarantee. Trailing bytes are ignored for forward
/// compatibility.
#[inline]
pub fn read_args<T: bytemuck::Pod>(data: &[u8]) -> Result<T, ProgramError> {
    let len = core::mem::size_of::<T>();
    if data.len() < len {
        return Err(error::LedgerError::InvalidInstructionData.into());
    }
    Ok(bytemuck::pod_read_unaligned(&data[..len]))
}

pub fn process_instruction(
    _program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    let (tag, args) = instruction_data
        .split_first()
        .ok_or(error::LedgerError::InvalidInstructionData)?;
    let ix = PrivateLedgerInstruction::from_u8(*tag)
        .ok_or(error::LedgerError::InvalidInstructionData)?;

    // Privacy: log the static tag only — never ids, keys, or amounts.
    match ix {
        PrivateLedgerInstruction::InitLedger => {
            sol_log("pl:0 init_ledger");
            processor::init_ledger(accounts)
        }
        PrivateLedgerInstruction::CreateDepositIntent => {
            sol_log("pl:1 create_deposit_intent");
            processor::create_deposit_intent(accounts, args)
        }
        PrivateLedgerInstruction::RecordPaymentSubmitted => {
            sol_log("pl:2 record_payment_submitted");
            processor::record_payment_submitted(accounts)
        }
        PrivateLedgerInstruction::ConfirmPayment => {
            sol_log("pl:3 confirm_payment");
            processor::confirm_payment(accounts, args)
        }
        PrivateLedgerInstruction::ActivateShares => {
            sol_log("pl:4 activate_shares");
            processor::activate_shares(accounts, args)
        }
        PrivateLedgerInstruction::RequestWithdrawal => {
            sol_log("pl:5 request_withdrawal");
            processor::request_withdrawal(accounts, args)
        }
        PrivateLedgerInstruction::MarkWithdrawalIncluded => {
            sol_log("pl:6 mark_withdrawal_included");
            processor::mark_withdrawal_included(accounts, args)
        }
        PrivateLedgerInstruction::MarkPayoutFunded => {
            sol_log("pl:7 mark_payout_funded");
            processor::mark_payout_funded(accounts)
        }
        PrivateLedgerInstruction::MarkPaid => {
            sol_log("pl:8 mark_paid");
            processor::mark_paid(accounts, args)
        }
        PrivateLedgerInstruction::ExpireIntent => {
            sol_log("pl:9 expire_intent");
            processor::expire_intent(accounts)
        }
        PrivateLedgerInstruction::SetAuditor => {
            sol_log("pl:10 set_auditor");
            processor::set_auditor(accounts, args)
        }
    }
}
