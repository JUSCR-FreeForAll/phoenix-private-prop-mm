//! Account loading, verification and creation helpers.
//!
//! All account layouts live in `shared-types` (the frozen cross-boundary
//! contract). This module only knows how to read/write them safely:
//! - reads go through `bytemuck::try_pod_read_unaligned` (alignment-safe),
//! - writes copy `bytemuck::bytes_of` into the account buffer,
//! - every program-owned PDA is re-derived before it is trusted.

use bytemuck::Pod;
use pinocchio::account_info::AccountInfo;
use pinocchio::instruction::{AccountMeta, Instruction, Seed, Signer};
use pinocchio::program_error::ProgramError;
use pinocchio::pubkey::{create_program_address, find_program_address, Pubkey};
use pinocchio::sysvars::rent::Rent;
use pinocchio::sysvars::Sysvar;
use shared_types::{
    AccountKind, EpochState, SettlementBatch, VaultConfig, SEED_BATCH, SEED_CONFIG, SEED_EPOCH,
    SEED_EXECUTION_AUTHORITY, SEED_VAULT_AUTHORITY,
};

use crate::error::PropVaultError;

/// SPL Token program (classic). Token-2022 is intentionally not supported.
pub const SPL_TOKEN_PROGRAM_ID: Pubkey =
    five8_const::decode_32_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
/// System program (all zeros).
pub const SYSTEM_PROGRAM_ID: Pubkey = [0u8; 32];

// ---------------------------------------------------------------------------
// Byte readers (pure, host-testable)
// ---------------------------------------------------------------------------

pub fn read_u16_le(data: &[u8], offset: usize) -> Result<u16, PropVaultError> {
    let s = data
        .get(offset..offset + 2)
        .ok_or(PropVaultError::InvalidAccountData)?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

pub fn read_u32_le(data: &[u8], offset: usize) -> Result<u32, PropVaultError> {
    let s = data
        .get(offset..offset + 4)
        .ok_or(PropVaultError::InvalidAccountData)?;
    let mut b = [0u8; 4];
    b.copy_from_slice(s);
    Ok(u32::from_le_bytes(b))
}

pub fn read_u64_le(data: &[u8], offset: usize) -> Result<u64, PropVaultError> {
    let s = data
        .get(offset..offset + 8)
        .ok_or(PropVaultError::InvalidAccountData)?;
    let mut b = [0u8; 8];
    b.copy_from_slice(s);
    Ok(u64::from_le_bytes(b))
}

pub fn read_i64_le(data: &[u8], offset: usize) -> Result<i64, PropVaultError> {
    Ok(read_u64_le(data, offset)? as i64)
}

pub fn read_pubkey_at(data: &[u8], offset: usize) -> Result<Pubkey, PropVaultError> {
    let s = data
        .get(offset..offset + 32)
        .ok_or(PropVaultError::InvalidAccountData)?;
    let mut b = [0u8; 32];
    b.copy_from_slice(s);
    Ok(b)
}

// ---------------------------------------------------------------------------
// Generic POD load/store
// ---------------------------------------------------------------------------

/// Alignment-safe read of a whole-account POD value.
pub fn read_pod<T: Pod + Copy>(account: &AccountInfo) -> Result<T, ProgramError> {
    let data = account.try_borrow_data()?;
    if data.len() != core::mem::size_of::<T>() {
        return Err(PropVaultError::InvalidAccountData.into());
    }
    bytemuck::try_pod_read_unaligned(&data).map_err(|_| PropVaultError::InvalidAccountData.into())
}

/// Copy a POD value into a whole-account buffer.
pub fn write_pod<T: Pod>(account: &AccountInfo, value: &T) -> Result<(), ProgramError> {
    let mut data = account.try_borrow_mut_data()?;
    if data.len() != core::mem::size_of::<T>() {
        return Err(PropVaultError::InvalidAccountData.into());
    }
    data.copy_from_slice(bytemuck::bytes_of(value));
    Ok(())
}

/// Strict instruction-arg parse: `data` must be exactly `size_of::<T>()`.
pub fn parse_args<T: Pod + Copy>(data: &[u8]) -> Result<T, ProgramError> {
    if data.len() != core::mem::size_of::<T>() {
        return Err(PropVaultError::InvalidArgs.into());
    }
    bytemuck::try_pod_read_unaligned(data).map_err(|_| PropVaultError::InvalidArgs.into())
}

// ---------------------------------------------------------------------------
// Signer / key requirements
// ---------------------------------------------------------------------------

pub fn require_signer(account: &AccountInfo, err: PropVaultError) -> Result<(), ProgramError> {
    if !account.is_signer() {
        return Err(err.into());
    }
    Ok(())
}

pub fn require_key(
    account: &AccountInfo,
    expected: &Pubkey,
    err: PropVaultError,
) -> Result<(), ProgramError> {
    if account.key() != expected {
        return Err(err.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// VaultConfig
// ---------------------------------------------------------------------------

/// Load and fully verify the vault config account: program-owned, correct
/// length/kind, and the account key matches the `["config", bump]` PDA.
pub fn load_config(account: &AccountInfo) -> Result<VaultConfig, ProgramError> {
    if !account.is_owned_by(&crate::ID) {
        return Err(PropVaultError::InvalidOwner.into());
    }
    let cfg: VaultConfig = read_pod(account)?;
    if cfg.kind != AccountKind::VaultConfig as u8 || cfg.version != VaultConfig::VERSION {
        return Err(PropVaultError::InvalidAccountData.into());
    }
    let expected = create_program_address(&[SEED_CONFIG, &[cfg.config_bump]], &crate::ID)
        .map_err(|_| ProgramError::from(PropVaultError::InvalidPda))?;
    if &expected != account.key() {
        return Err(PropVaultError::InvalidPda.into());
    }
    Ok(cfg)
}

/// Verify `account` is the vault authority PDA for `config_key` (stored bump).
pub fn verify_vault_authority(
    account: &AccountInfo,
    config_key: &Pubkey,
    bump: u8,
) -> Result<(), ProgramError> {
    let expected = create_program_address(
        &[SEED_VAULT_AUTHORITY, config_key.as_ref(), &[bump]],
        &crate::ID,
    )
    .map_err(|_| ProgramError::from(PropVaultError::InvalidPda))?;
    if &expected != account.key() {
        return Err(PropVaultError::InvalidPda.into());
    }
    Ok(())
}

/// Verify `account` is the execution authority PDA for `config_key`.
pub fn verify_execution_authority(
    account: &AccountInfo,
    config_key: &Pubkey,
    bump: u8,
) -> Result<(), ProgramError> {
    let expected = create_program_address(
        &[SEED_EXECUTION_AUTHORITY, config_key.as_ref(), &[bump]],
        &crate::ID,
    )
    .map_err(|_| ProgramError::from(PropVaultError::InvalidPda))?;
    if &expected != account.key() {
        return Err(PropVaultError::InvalidPda.into());
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// EpochState / SettlementBatch
// ---------------------------------------------------------------------------

/// Re-derive the epoch PDA and load the account (must already exist).
pub fn load_epoch(
    account: &AccountInfo,
    config_key: &Pubkey,
    epoch: u64,
) -> Result<EpochState, ProgramError> {
    if !account.is_owned_by(&crate::ID) {
        return Err(PropVaultError::InvalidOwner.into());
    }
    let epoch_le = epoch.to_le_bytes();
    let (expected, _) =
        find_program_address(&[SEED_EPOCH, config_key.as_ref(), &epoch_le], &crate::ID);
    if &expected != account.key() {
        return Err(PropVaultError::InvalidPda.into());
    }
    let state: EpochState = read_pod(account)?;
    if state.kind != AccountKind::EpochState as u8 || state.epoch != epoch {
        return Err(PropVaultError::InvalidAccountData.into());
    }
    Ok(state)
}

/// Re-derive the batch PDA and load the account (must already exist).
pub fn load_batch(
    account: &AccountInfo,
    config_key: &Pubkey,
    epoch: u64,
    batch_id: u64,
    kind: u8,
) -> Result<SettlementBatch, ProgramError> {
    if !account.is_owned_by(&crate::ID) {
        return Err(PropVaultError::InvalidOwner.into());
    }
    let epoch_le = epoch.to_le_bytes();
    let batch_le = batch_id.to_le_bytes();
    let (expected, _) = find_program_address(
        &[
            SEED_BATCH,
            config_key.as_ref(),
            &epoch_le,
            &batch_le,
            &[kind],
        ],
        &crate::ID,
    );
    if &expected != account.key() {
        return Err(PropVaultError::InvalidPda.into());
    }
    let batch: SettlementBatch = read_pod(account)?;
    if batch.kind != AccountKind::SettlementBatch as u8
        || batch.batch_kind != kind
        || batch.epoch != epoch
        || batch.batch_id != batch_id
    {
        return Err(PropVaultError::BatchMismatch.into());
    }
    Ok(batch)
}

// ---------------------------------------------------------------------------
// SPL token account view
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenAccountView {
    pub mint: Pubkey,
    pub owner: Pubkey,
    pub amount: u64,
    pub state: u8,
}

/// Parse the classic SPL token-account layout: mint@0, owner@32, amount@64,
/// state@108 (1 = initialized). Pure for host tests.
pub fn parse_token_account(data: &[u8]) -> Result<TokenAccountView, PropVaultError> {
    if data.len() < 165 {
        return Err(PropVaultError::InvalidTokenAccount);
    }
    let view = TokenAccountView {
        mint: read_pubkey_at(data, 0)?,
        owner: read_pubkey_at(data, 32)?,
        amount: read_u64_le(data, 64)?,
        state: *data.get(108).ok_or(PropVaultError::InvalidTokenAccount)?,
    };
    if view.state != 1 {
        return Err(PropVaultError::InvalidTokenAccount);
    }
    Ok(view)
}

/// Read an initialized SPL token account owned by the SPL Token program.
pub fn read_token_account(account: &AccountInfo) -> Result<TokenAccountView, ProgramError> {
    if !account.is_owned_by(&SPL_TOKEN_PROGRAM_ID) {
        return Err(PropVaultError::InvalidTokenAccount.into());
    }
    let data = account.try_borrow_data()?;
    parse_token_account(&data).map_err(ProgramError::from)
}

// ---------------------------------------------------------------------------
// PDA account creation via system-program CPI
// ---------------------------------------------------------------------------

fn invoke_system<'a>(
    system_program: &AccountInfo,
    accounts: &[&AccountInfo],
    metas: &[AccountMeta<'a>],
    data: &[u8],
    signers: &[Signer],
) -> Result<(), ProgramError> {
    if system_program.key() != &SYSTEM_PROGRAM_ID {
        return Err(PropVaultError::InvalidSystemProgram.into());
    }
    let instruction = Instruction {
        program_id: &SYSTEM_PROGRAM_ID,
        accounts: metas,
        data,
    };
    pinocchio::cpi::slice_invoke_signed(&instruction, accounts, signers)
}

/// Create a rent-exempt account at a PDA owned by this program.
///
/// Robust to lamport-prefunding griefing: if the target already holds
/// lamports, falls back to transfer + allocate + assign.
pub fn create_pda_account(
    payer: &AccountInfo,
    new_account: &AccountInfo,
    system_program: &AccountInfo,
    space: usize,
    pda_seeds: &[Seed],
) -> Result<(), ProgramError> {
    if !new_account.data_is_empty() || !new_account.is_owned_by(&SYSTEM_PROGRAM_ID) {
        return Err(PropVaultError::AlreadyInitialized.into());
    }
    let rent = Rent::get()?;
    let required = rent.minimum_balance(space);
    let signer = [Signer::from(pda_seeds)];

    if new_account.lamports() == 0 {
        // CreateAccount { lamports, space, owner }
        let mut data = [0u8; 52];
        data[0..4].copy_from_slice(&0u32.to_le_bytes());
        data[4..12].copy_from_slice(&required.to_le_bytes());
        data[12..20].copy_from_slice(&(space as u64).to_le_bytes());
        data[20..52].copy_from_slice(crate::ID.as_ref());
        let metas = [
            AccountMeta::new(payer.key(), true, true),
            AccountMeta::new(new_account.key(), true, true),
        ];
        invoke_system(
            system_program,
            &[payer, new_account],
            &metas,
            &data,
            &signer,
        )?;
    } else {
        // Top-up (payer signature passes through), then Allocate + Assign
        // signed by the PDA seeds.
        let shortfall = required.saturating_sub(new_account.lamports());
        if shortfall > 0 {
            let mut data = [0u8; 12];
            data[0..4].copy_from_slice(&2u32.to_le_bytes());
            data[4..12].copy_from_slice(&shortfall.to_le_bytes());
            let metas = [
                AccountMeta::new(payer.key(), true, true),
                AccountMeta::new(new_account.key(), true, false),
            ];
            invoke_system(system_program, &[payer, new_account], &metas, &data, &[])?;
        }
        // Allocate { space }
        let mut data = [0u8; 12];
        data[0..4].copy_from_slice(&8u32.to_le_bytes());
        data[4..12].copy_from_slice(&(space as u64).to_le_bytes());
        let metas = [AccountMeta::new(new_account.key(), true, true)];
        invoke_system(system_program, &[new_account], &metas, &data, &signer)?;
        // Assign { owner }
        let mut data = [0u8; 36];
        data[0..4].copy_from_slice(&1u32.to_le_bytes());
        data[4..36].copy_from_slice(crate::ID.as_ref());
        let metas = [AccountMeta::new(new_account.key(), true, true)];
        invoke_system(system_program, &[new_account], &metas, &data, &signer)?;
    }
    Ok(())
}
