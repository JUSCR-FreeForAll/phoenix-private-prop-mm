//! Epoch lifecycle and aggregate settlement batches (PRD §6.3, §7).
//!
//! Privacy invariant (I3/I4): nothing in this module logs or stores receipt
//! ids, depositor identities, or lock durations. Only aggregate batch
//! ids/epochs/amounts appear on-chain and in logs.

use pinocchio::account_info::AccountInfo;
use pinocchio::msg;
use pinocchio::pubkey::{create_program_address, find_program_address, Pubkey};
use pinocchio::seeds;
use pinocchio::sysvars::clock::Clock;
use pinocchio::sysvars::Sysvar;
use pinocchio::ProgramResult;
use shared_types::{
    u128_from_le, u128_to_le, AccountKind, CreateBatchArgs, EpochState, EpochStatus,
    OpenEpochArgs, SettleBatchArgs, SettlementBatch, SettlementKind, SettlementStatus,
    SyncNavArgs, VaultConfig, VaultState, HALT_DRAWDOWN, MIN_DEPOSIT_E6, MIN_INITIAL_SEED_E6,
    SEED_BATCH, SEED_EPOCH, SEED_VAULT_AUTHORITY,
};

use crate::error::PropVaultError;
use crate::phoenix::{
    equity_quote_lots, quote_lots_to_e6_clamped, split_arena_tail, spl_transfer, view_margin,
    GlobalConfigKeys,
};
use crate::state::{
    create_pda_account, load_batch, load_config, load_epoch, parse_args, read_token_account,
    require_key, require_signer, verify_vault_authority, write_pod,
};

/// CloseEpoch requires a SyncNav within this many slots (PRD §6.3).
pub const NAV_FRESHNESS_SLOTS: u64 = 25;

fn require_settlement_signer(
    signer: &AccountInfo,
    cfg: &VaultConfig,
) -> Result<(), pinocchio::program_error::ProgramError> {
    require_signer(signer, PropVaultError::UnauthorizedSettlementSigner)?;
    require_key(
        signer,
        &cfg.settlement_signer,
        PropVaultError::UnauthorizedSettlementSigner,
    )
}

pub fn open_epoch(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: OpenEpochArgs = parse_args(data)?;
    let [settlement_signer, config, epoch_state, system_program] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;

    let state = VaultState::from_u8(cfg.state).ok_or(PropVaultError::InvalidVaultState)?;
    if !matches!(state, VaultState::Active | VaultState::Wide) {
        return Err(PropVaultError::InvalidVaultState.into());
    }
    if args.epoch != cfg.current_epoch + 1 {
        return Err(PropVaultError::EpochSequence.into());
    }

    let epoch_le = args.epoch.to_le_bytes();
    let (epoch_key, _) =
        find_program_address(&[SEED_EPOCH, config.key().as_ref(), &epoch_le], &crate::ID);
    require_key(epoch_state, &epoch_key, PropVaultError::InvalidPda)?;

    // Re-derive with find (the epoch layout stores no bump) for creation.
    let (_, bump) =
        find_program_address(&[SEED_EPOCH, config.key().as_ref(), &epoch_le], &crate::ID);
    let bump_seed = [bump];
    let seeds = seeds!(SEED_EPOCH, config.key().as_ref(), &epoch_le, &bump_seed);
    create_pda_account(
        settlement_signer,
        epoch_state,
        system_program,
        EpochState::LEN,
        &seeds,
    )?;

    let clock = Clock::get()?;
    let state = EpochState {
        kind: AccountKind::EpochState as u8,
        version: 1,
        status: EpochStatus::Open as u8,
        _pad0: [0; 5],
        epoch: args.epoch,
        start_slot: clock.slot,
        end_slot: args.end_slot,
        opening_nav_e6: cfg.last_nav_e6,
        closing_nav_e6: u128_to_le(0),
        opening_total_shares: cfg.total_shares,
        closing_total_shares: u128_to_le(0),
        pending_deposits_e6: 0,
        _pad1: [0; 8],
        pending_withdraw_shares: u128_to_le(0),
        deposit_root: [0; 32],
        withdrawal_root: [0; 32],
        reserved: [0; 32],
    };
    write_pod(epoch_state, &state)?;

    cfg.current_epoch = args.epoch;
    cfg.epoch_opening_nav_e6 = cfg.last_nav_e6;
    cfg.epoch_withdrawn_e6 = 0;
    write_pod(config, &cfg)
}

fn vault_authority_key(
    config_key: &Pubkey,
    bump: u8,
) -> Result<Pubkey, pinocchio::program_error::ProgramError> {
    create_program_address(
        &[SEED_VAULT_AUTHORITY, config_key.as_ref(), &[bump]],
        &crate::ID,
    )
    .map_err(|_| PropVaultError::InvalidPda.into())
}

fn create_batch_account(
    payer: &AccountInfo,
    batch: &AccountInfo,
    system_program: &AccountInfo,
    config_key: &Pubkey,
    epoch: u64,
    batch_id: u64,
    kind: u8,
) -> ProgramResult {
    let epoch_le = epoch.to_le_bytes();
    let batch_le = batch_id.to_le_bytes();
    let kind_seed = [kind];
    let (batch_key, bump) = find_program_address(
        &[
            SEED_BATCH,
            config_key.as_ref(),
            &epoch_le,
            &batch_le,
            &kind_seed,
        ],
        &crate::ID,
    );
    require_key(batch, &batch_key, PropVaultError::InvalidPda)?;
    let bump_seed = [bump];
    let seeds = seeds!(
        SEED_BATCH,
        config_key.as_ref(),
        &epoch_le,
        &batch_le,
        &kind_seed,
        &bump_seed
    );
    create_pda_account(payer, batch, system_program, SettlementBatch::LEN, &seeds)
}

pub fn create_deposit_batch(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: CreateBatchArgs = parse_args(data)?;
    let [settlement_signer, config, epoch_state, batch, intake, system_program] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    if cfg.state == VaultState::EmergencyUnwind as u8
        || cfg.state == VaultState::Uninitialized as u8
    {
        return Err(PropVaultError::DepositsBlocked.into());
    }
    if args.epoch != cfg.current_epoch {
        return Err(PropVaultError::EpochMismatch.into());
    }
    let mut epoch = load_epoch(epoch_state, config.key(), args.epoch)?;
    if epoch.status != EpochStatus::Open as u8 {
        return Err(PropVaultError::EpochNotOpen.into());
    }
    if args.amount_e6 < MIN_DEPOSIT_E6 {
        return Err(PropVaultError::DepositTooSmall.into());
    }
    if u128_from_le(&cfg.total_shares) == 0 && args.amount_e6 < MIN_INITIAL_SEED_E6 {
        return Err(PropVaultError::InitialSeedTooSmall.into());
    }

    // The intake account is USDC held by the vault authority so settlement
    // can only ever move it into the vault.
    let intake_view = read_token_account(intake)?;
    if intake_view.mint != cfg.usdc_mint {
        return Err(PropVaultError::InvalidMint.into());
    }
    let vault_authority = vault_authority_key(config.key(), cfg.vault_authority_bump)?;
    if intake_view.owner != vault_authority {
        return Err(PropVaultError::InvalidTokenOwner.into());
    }

    create_batch_account(
        settlement_signer,
        batch,
        system_program,
        config.key(),
        args.epoch,
        args.batch_id,
        SettlementKind::Deposit as u8,
    )?;
    let record = SettlementBatch {
        kind: AccountKind::SettlementBatch as u8,
        version: 1,
        batch_kind: SettlementKind::Deposit as u8,
        status: SettlementStatus::Pending as u8,
        _pad0: [0; 4],
        epoch: args.epoch,
        batch_id: args.batch_id,
        amount_e6: args.amount_e6,
        shares: u128_to_le(0),
        receipt_root: args.receipt_root,
        intake_or_payout_account: *intake.key(),
        settled_signature_hash: [0; 32],
        reserved: [0; 16],
    };
    write_pod(batch, &record)?;

    epoch.pending_deposits_e6 = epoch
        .pending_deposits_e6
        .checked_add(args.amount_e6)
        .ok_or(PropVaultError::MathOverflow)?;
    write_pod(epoch_state, &epoch)
}

pub fn settle_deposit_batch(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: SettleBatchArgs = parse_args(data)?;
    let [settlement_signer, config, batch, intake, usdc_vault, vault_authority, token_program] =
        accounts
    else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    if cfg.state == VaultState::EmergencyUnwind as u8 {
        return Err(PropVaultError::DepositsBlocked.into());
    }
    if args.settled_signature_hash == [0u8; 32] {
        return Err(PropVaultError::ZeroSignatureHash.into());
    }

    let mut record = load_batch(
        batch,
        config.key(),
        args.epoch,
        args.batch_id,
        SettlementKind::Deposit as u8,
    )?;
    // Single-use: only a Pending batch can settle, and settling flips the
    // status in the same transaction.
    if record.status != SettlementStatus::Pending as u8 {
        return Err(PropVaultError::BatchNotPending.into());
    }
    require_key(
        intake,
        &record.intake_or_payout_account,
        PropVaultError::BatchMismatch,
    )?;
    require_key(usdc_vault, &cfg.usdc_vault, PropVaultError::ConfigMismatch)?;
    verify_vault_authority(vault_authority, config.key(), cfg.vault_authority_bump)?;

    let intake_view = read_token_account(intake)?;
    if intake_view.amount < record.amount_e6 {
        return Err(PropVaultError::IntakeBalanceInsufficient.into());
    }

    let bump_seed = [cfg.vault_authority_bump];
    let va_seeds = seeds!(SEED_VAULT_AUTHORITY, config.key().as_ref(), &bump_seed);
    let signer = [pinocchio::instruction::Signer::from(&va_seeds)];
    spl_transfer(
        token_program,
        intake,
        usdc_vault,
        vault_authority,
        record.amount_e6,
        &signer,
    )?;

    let total_shares = u128_from_le(&cfg.total_shares);
    let nav = u128_from_le(&cfg.last_nav_e6);
    let shares = vault_math::shares_for_deposit(record.amount_e6, total_shares, nav)
        .map_err(PropVaultError::from)?;
    let new_total = total_shares
        .checked_add(shares)
        .ok_or(PropVaultError::MathOverflow)?;

    record.shares = u128_to_le(shares);
    record.status = SettlementStatus::Settled as u8;
    record.settled_signature_hash = args.settled_signature_hash;
    write_pod(batch, &record)?;

    cfg.total_shares = u128_to_le(new_total);
    write_pod(config, &cfg)?;

    // Aggregate-only log (privacy invariant I3/I4).
    msg!("prop-vault: deposit batch settled");
    Ok(())
}

pub fn create_withdrawal_batch(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: CreateBatchArgs = parse_args(data)?;
    let [settlement_signer, config, epoch_state, batch, payout, system_program] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    if cfg.state == VaultState::Uninitialized as u8 {
        return Err(PropVaultError::InvalidVaultState.into());
    }
    if args.epoch != cfg.current_epoch {
        return Err(PropVaultError::EpochMismatch.into());
    }
    let mut epoch = load_epoch(epoch_state, config.key(), args.epoch)?;
    if epoch.status != EpochStatus::Open as u8 {
        return Err(PropVaultError::EpochNotOpen.into());
    }

    let total_shares = u128_from_le(&cfg.total_shares);
    let nav = u128_from_le(&cfg.last_nav_e6);
    let shares = u128_from_le(&args.shares);
    if shares == 0 || shares > total_shares {
        return Err(PropVaultError::SharesOutOfRange.into());
    }
    // Per-epoch cap, valued at the last synced NAV (PRD §6.3).
    let value = vault_math::usdc_for_shares(shares, nav, total_shares)
        .map_err(PropVaultError::from)?;
    let cap = vault_math::bps_of(nav, cfg.risk.max_withdrawal_bps_per_epoch);
    let already = u128::from(cfg.epoch_withdrawn_e6);
    if u128::from(value)
        .checked_add(already)
        .ok_or(PropVaultError::MathOverflow)?
        > cap
    {
        return Err(PropVaultError::WithdrawalCapExceeded.into());
    }

    // Payout destination is recorded now and is the only account the settle
    // step may pay into. It must be a USDC token account.
    let payout_view = read_token_account(payout)?;
    if payout_view.mint != cfg.usdc_mint {
        return Err(PropVaultError::InvalidMint.into());
    }

    create_batch_account(
        settlement_signer,
        batch,
        system_program,
        config.key(),
        args.epoch,
        args.batch_id,
        SettlementKind::Withdrawal as u8,
    )?;
    let record = SettlementBatch {
        kind: AccountKind::SettlementBatch as u8,
        version: 1,
        batch_kind: SettlementKind::Withdrawal as u8,
        status: SettlementStatus::Pending as u8,
        _pad0: [0; 4],
        epoch: args.epoch,
        batch_id: args.batch_id,
        amount_e6: value,
        shares: args.shares,
        receipt_root: args.receipt_root,
        intake_or_payout_account: *payout.key(),
        settled_signature_hash: [0; 32],
        reserved: [0; 16],
    };
    write_pod(batch, &record)?;

    let pending = u128_from_le(&epoch.pending_withdraw_shares)
        .checked_add(shares)
        .ok_or(PropVaultError::MathOverflow)?;
    epoch.pending_withdraw_shares = u128_to_le(pending);
    write_pod(epoch_state, &epoch)
}

pub fn settle_withdrawal_batch(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: SettleBatchArgs = parse_args(data)?;
    let [settlement_signer, config, batch, usdc_vault, payout, vault_authority, token_program] =
        accounts
    else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    if args.settled_signature_hash == [0u8; 32] {
        return Err(PropVaultError::ZeroSignatureHash.into());
    }

    let mut record = load_batch(
        batch,
        config.key(),
        args.epoch,
        args.batch_id,
        SettlementKind::Withdrawal as u8,
    )?;
    if record.status != SettlementStatus::Pending as u8 {
        return Err(PropVaultError::BatchNotPending.into());
    }
    require_key(
        payout,
        &record.intake_or_payout_account,
        PropVaultError::BatchMismatch,
    )?;
    require_key(usdc_vault, &cfg.usdc_vault, PropVaultError::ConfigMismatch)?;
    verify_vault_authority(vault_authority, config.key(), cfg.vault_authority_bump)?;

    let total_shares = u128_from_le(&cfg.total_shares);
    let nav = u128_from_le(&cfg.last_nav_e6);
    let shares = u128_from_le(&record.shares);
    let usdc = vault_math::usdc_for_shares(shares, nav, total_shares)
        .map_err(PropVaultError::from)?;

    let vault_view = read_token_account(usdc_vault)?;
    if vault_view.amount < usdc {
        return Err(PropVaultError::InsufficientVaultBalance.into());
    }
    let remaining = vault_view.amount - usdc;
    let min_idle = vault_math::bps_of(nav, cfg.risk.min_idle_liquidity_bps_nav);
    if u128::from(remaining) < min_idle {
        return Err(PropVaultError::InsufficientIdleLiquidity.into());
    }

    let bump_seed = [cfg.vault_authority_bump];
    let va_seeds = seeds!(SEED_VAULT_AUTHORITY, config.key().as_ref(), &bump_seed);
    let signer = [pinocchio::instruction::Signer::from(&va_seeds)];
    spl_transfer(
        token_program,
        usdc_vault,
        payout,
        vault_authority,
        usdc,
        &signer,
    )?;

    record.amount_e6 = usdc;
    record.status = SettlementStatus::Settled as u8;
    record.settled_signature_hash = args.settled_signature_hash;
    write_pod(batch, &record)?;

    cfg.total_shares = u128_to_le(total_shares - shares);
    cfg.epoch_withdrawn_e6 = cfg
        .epoch_withdrawn_e6
        .checked_add(usdc)
        .ok_or(PropVaultError::MathOverflow)?;
    write_pod(config, &cfg)?;

    msg!("prop-vault: withdrawal batch settled");
    Ok(())
}

pub fn sync_nav(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: SyncNavArgs = parse_args(data)?;
    if args.positive_pnl_haircut_bps > 10_000 {
        return Err(PropVaultError::InvalidArgs.into());
    }
    if accounts.len() < 8 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let settlement_signer = &accounts[0];
    let config = &accounts[1];
    let usdc_vault = &accounts[2];
    let phoenix_program = &accounts[3];
    let hawkeye_program = &accounts[4];
    let phoenix_global_config = &accounts[5];
    let perp_asset_map = &accounts[6];
    let trader_account = &accounts[7];

    let mut cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    require_key(usdc_vault, &cfg.usdc_vault, PropVaultError::ConfigMismatch)?;
    require_key(
        phoenix_program,
        &cfg.phoenix_program,
        PropVaultError::InvalidPhoenixProgram,
    )?;
    require_key(
        hawkeye_program,
        &cfg.hawkeye_program,
        PropVaultError::InvalidHawkeyeProgram,
    )?;
    require_key(
        trader_account,
        &cfg.phoenix_trader,
        PropVaultError::InvalidTraderAccount,
    )?;

    let gc = GlobalConfigKeys::load(phoenix_global_config, &cfg.phoenix_program)?;
    require_key(
        perp_asset_map,
        &gc.perp_asset_map,
        PropVaultError::InvalidPhoenixAccountGroup,
    )?;
    let (gti, atb) = split_arena_tail(accounts, 8, &gc)?;

    let idle = read_token_account(usdc_vault)?.amount;

    let margin = view_margin(
        hawkeye_program,
        phoenix_program,
        phoenix_global_config,
        gti,
        atb,
        perp_asset_map,
        trader_account,
    )?;
    let equity_lots = equity_quote_lots(&margin);
    let equity_e6 = quote_lots_to_e6_clamped(equity_lots, cfg.quote_lot_size_e6);

    // Keeper honesty: the reported figure must be within 1% of the on-chain
    // recomputation (both signs); an exact zero on-chain requires zero input.
    let onchain = equity_e6 as i128;
    let reported = args.phoenix_equity_e6 as i128;
    let diff = (onchain - reported).unsigned_abs();
    if diff * 100 > onchain.unsigned_abs() {
        return Err(PropVaultError::KeeperEquityMismatch.into());
    }

    let nav = vault_math::compose_nav(idle, equity_e6, args.positive_pnl_haircut_bps, 0)
        .map_err(PropVaultError::from)?;

    let clock = Clock::get()?;
    cfg.last_nav_e6 = u128_to_le(nav);
    cfg.last_nav_slot = clock.slot;

    let opening = u128_from_le(&cfg.epoch_opening_nav_e6);
    let dd = vault_math::drawdown_bps(opening, nav);
    if opening > 0 && dd >= cfg.risk.max_epoch_drawdown_bps {
        cfg.halt_flags |= HALT_DRAWDOWN;
        if matches!(
            VaultState::from_u8(cfg.state),
            Some(VaultState::Active) | Some(VaultState::Wide)
        ) {
            cfg.state = VaultState::ReduceOnly as u8;
        }
    }
    write_pod(config, &cfg)
}

pub fn close_epoch(accounts: &[AccountInfo]) -> ProgramResult {
    let [settlement_signer, config, epoch_state] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let cfg = load_config(config)?;
    require_settlement_signer(settlement_signer, &cfg)?;
    if cfg.current_epoch == 0 {
        return Err(PropVaultError::EpochSequence.into());
    }
    let mut epoch = load_epoch(epoch_state, config.key(), cfg.current_epoch)?;
    if epoch.status != EpochStatus::Open as u8 {
        return Err(PropVaultError::EpochNotOpen.into());
    }
    let clock = Clock::get()?;
    if clock.slot.saturating_sub(cfg.last_nav_slot) > NAV_FRESHNESS_SLOTS {
        return Err(PropVaultError::NavTooStale.into());
    }
    epoch.status = EpochStatus::Closed as u8;
    epoch.closing_nav_e6 = cfg.last_nav_e6;
    epoch.closing_total_shares = cfg.total_shares;
    epoch.end_slot = clock.slot;
    write_pod(epoch_state, &epoch)
}
