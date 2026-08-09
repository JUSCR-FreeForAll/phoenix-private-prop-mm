//! prop-vault: the asset/risk boundary of the private prop market-making
//! vault on Phoenix Perps (PRD §6).
//!
//! Custody model:
//! - `vault_authority` PDA owns all funds (USDC vault, intermediate ATAs, the
//!   Phoenix trader account) and is the only key that can move collateral.
//! - `execution_authority` PDA is delegated as the Phoenix position authority
//!   and can only place/cancel orders — Phoenix rejects collateral movement
//!   from a delegated position authority (verified in rise-cpi-notes.md).
//!
//! On SBF this links the platform-tools `std` shim (the phoenix-rise-ix CPI
//! dependency is a std crate), so the program uses `program_entrypoint!` with
//! the default bump allocator and panic hook — the same shape as the pinned
//! rise-public reference programs.

pub mod error;
pub mod instructions;
pub mod phoenix;
pub mod state;

use pinocchio::account_info::AccountInfo;
use pinocchio::pubkey::Pubkey;
use pinocchio::{default_allocator, default_panic_handler, program_entrypoint, ProgramResult};
use shared_types::PropVaultInstruction;

use crate::error::PropVaultError;

/// Program id: `CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3`.
pub const ID: Pubkey =
    five8_const::decode_32_const("CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3");

program_entrypoint!(process_instruction);
default_allocator!();
default_panic_handler!();

#[inline(always)]
pub fn process_instruction(
    program_id: &Pubkey,
    accounts: &[AccountInfo],
    instruction_data: &[u8],
) -> ProgramResult {
    if program_id != &ID {
        return Err(PropVaultError::InvalidInstruction.into());
    }
    let [tag, args @ ..] = instruction_data else {
        return Err(PropVaultError::InvalidInstruction.into());
    };
    let instruction =
        PropVaultInstruction::from_u8(*tag).ok_or(PropVaultError::InvalidInstruction)?;

    use PropVaultInstruction as I;
    match instruction {
        I::InitializeVault => instructions::admin::initialize_vault(accounts, args),
        I::SetStrategySigner | I::SetSettlementSigner | I::RotateGuardian => {
            instructions::admin::set_key(accounts, args, *tag)
        }
        I::SetRiskConfig => instructions::admin::set_risk_config(accounts, args),
        I::Pause => instructions::admin::pause(accounts),
        I::Resume => instructions::admin::resume(accounts),
        I::BeginEmergencyUnwind => instructions::admin::begin_emergency_unwind(accounts),
        I::OpenEpoch => instructions::epoch::open_epoch(accounts, args),
        I::CreateDepositBatch => instructions::epoch::create_deposit_batch(accounts, args),
        I::SettleDepositBatch => instructions::epoch::settle_deposit_batch(accounts, args),
        I::CreateWithdrawalBatch => instructions::epoch::create_withdrawal_batch(accounts, args),
        I::SettleWithdrawalBatch => instructions::epoch::settle_withdrawal_batch(accounts, args),
        I::SyncNav => instructions::epoch::sync_nav(accounts, args),
        I::CloseEpoch => instructions::epoch::close_epoch(accounts),
        I::RegisterPhoenixTrader => {
            instructions::phoenix_capital::register_phoenix_trader(accounts)
        }
        I::SetPhoenixPositionAuthority => {
            instructions::phoenix_capital::set_phoenix_position_authority(accounts)
        }
        I::DepositToPhoenix => instructions::phoenix_capital::deposit_to_phoenix(accounts, args),
        I::WithdrawFromPhoenix => {
            instructions::phoenix_capital::withdraw_from_phoenix(accounts, args)
        }
        I::ReplaceQuotePair => instructions::quoting::replace_quote_pair(accounts, args),
        I::CancelAll => instructions::quoting::cancel_all(accounts),
        I::PlaceReduceOnlyOrder => instructions::quoting::place_reduce_only(accounts, args),
        I::AcknowledgeFillState => instructions::quoting::acknowledge_fill_state(accounts),
    }
}
