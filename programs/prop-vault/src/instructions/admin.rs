//! Vault administration: initialization, key rotation, risk config, and the
//! guardian pause/resume/unwind controls.

use pinocchio::account_info::AccountInfo;
use pinocchio::program_error::ProgramError;
use pinocchio::pubkey::find_program_address;
use pinocchio::seeds;
use pinocchio::sysvars::clock::Clock;
use pinocchio::sysvars::Sysvar;
use pinocchio::ProgramResult;
use shared_types::{
    u128_to_le, AccountKind, InitializeVaultArgs, RiskConfig, SetKeyArgs, StrategyMode,
    VaultConfig, VaultState, HALT_GUARDIAN, SEED_CONFIG, SEED_EXECUTION_AUTHORITY,
    SEED_VAULT_AUTHORITY, SHARE_SCALE,
};

use crate::error::PropVaultError;
use crate::phoenix::OrderbookView;
use crate::state::{
    create_pda_account, load_config, parse_args, read_token_account, require_key, require_signer,
    write_pod,
};

/// Number of accounts for `InitializeVault`.
const INIT_ACCOUNTS: usize = 16;

pub fn initialize_vault(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: InitializeVaultArgs = parse_args(data)?;
    let [payer, admin, guardian, strategy_signer, settlement_signer, config, usdc_mint, usdc_vault, phoenix_program, ember_program, hawkeye_program, phoenix_market, doppler_program, doppler_feed, recovery_vault, system_program] =
        accounts
    else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    debug_assert_eq!(accounts.len(), INIT_ACCOUNTS);

    require_signer(payer, PropVaultError::MissingSignature)?;
    require_signer(admin, PropVaultError::UnauthorizedAdmin)?;

    // -- args ---------------------------------------------------------------
    if !args.risk.validate() {
        return Err(PropVaultError::InvalidRiskConfig.into());
    }
    if args.share_scale != SHARE_SCALE {
        return Err(PropVaultError::InvalidShareScale.into());
    }
    if args.quote_lot_size_e6 == 0 || args.lot_notional_divisor == 0 {
        return Err(PropVaultError::InvalidLotConfig.into());
    }

    // -- PDAs ---------------------------------------------------------------
    let (config_key, config_bump) = find_program_address(&[SEED_CONFIG], &crate::ID);
    require_key(config, &config_key, PropVaultError::InvalidPda)?;
    let (vault_authority, vault_authority_bump) =
        find_program_address(&[SEED_VAULT_AUTHORITY, config_key.as_ref()], &crate::ID);
    let (_execution_authority, execution_authority_bump) =
        find_program_address(&[SEED_EXECUTION_AUTHORITY, config_key.as_ref()], &crate::ID);

    // -- linked accounts ----------------------------------------------------
    let vault_view = read_token_account(usdc_vault)?;
    if vault_view.mint != *usdc_mint.key() {
        return Err(PropVaultError::InvalidMint.into());
    }
    if vault_view.owner != vault_authority {
        return Err(PropVaultError::InvalidTokenOwner.into());
    }

    let orderbook = OrderbookView::load(phoenix_market, phoenix_program.key())?;
    if orderbook.tick_size_in_quote_lots_per_base_lot == 0 {
        return Err(PropVaultError::InvalidMarketAccount.into());
    }
    // lot_notional_divisor = base lots per 1.0 base unit = 10^base_lots_decimals.
    if (0..=12).contains(&orderbook.base_lots_decimals)
        && args.lot_notional_divisor != 10u64.pow(orderbook.base_lots_decimals as u32)
    {
        return Err(PropVaultError::InvalidLotConfig.into());
    }

    if !doppler_feed.is_owned_by(doppler_program.key())
        || doppler_feed.data_len() != doppler_types::MmOracle::LEN
    {
        return Err(PropVaultError::InvalidDopplerFeed.into());
    }

    // Phoenix trader PDA for the vault authority (registered later via
    // RegisterPhoenixTrader): ["trader", vault_authority, [pda, subaccount]].
    let pda_schema = [args.portfolio_index, args.subaccount_index];
    let (phoenix_trader, _) = find_program_address(
        &[b"trader", vault_authority.as_ref(), &pda_schema],
        phoenix_program.key(),
    );

    // -- create + write config ----------------------------------------------
    let bump_seed = [config_bump];
    let seeds = seeds!(SEED_CONFIG, &bump_seed);
    create_pda_account(payer, config, system_program, VaultConfig::LEN, &seeds)?;

    let mut cfg = VaultConfig {
        kind: AccountKind::VaultConfig as u8,
        version: VaultConfig::VERSION,
        state: VaultState::Active as u8,
        strategy_mode: StrategyMode::Normal as u8,
        config_bump,
        vault_authority_bump,
        execution_authority_bump,
        portfolio_index: args.portfolio_index,
        subaccount_index: args.subaccount_index,
        _pad0: [0; 7],
        admin: *admin.key(),
        guardian: *guardian.key(),
        strategy_signer: *strategy_signer.key(),
        settlement_signer: *settlement_signer.key(),
        usdc_mint: *usdc_mint.key(),
        usdc_vault: *usdc_vault.key(),
        phoenix_program: *phoenix_program.key(),
        ember_program: *ember_program.key(),
        hawkeye_program: *hawkeye_program.key(),
        phoenix_market: *phoenix_market.key(),
        phoenix_trader,
        doppler_program: *doppler_program.key(),
        doppler_feed: *doppler_feed.key(),
        recovery_vault: *recovery_vault.key(),
        share_scale: args.share_scale,
        current_epoch: 0,
        last_proposal_sequence: 0,
        last_consumed_oracle_sequence: 0,
        last_quote_slot: 0,
        halt_flags: 0,
        total_shares: u128_to_le(0),
        epoch_opening_nav_e6: u128_to_le(0),
        last_nav_e6: u128_to_le(0),
        last_nav_slot: 0,
        epoch_withdrawn_e6: 0,
        risk: args.risk,
        quote_lot_size_e6: args.quote_lot_size_e6,
        lot_notional_divisor: args.lot_notional_divisor,
        reserved: [0; 48],
    };
    // Deterministic even if the clock is unavailable is not acceptable here;
    // record the initialization slot as the initial NAV slot reference.
    cfg.last_nav_slot = Clock::get()?.slot;
    write_pod(config, &cfg)
}

fn load_admin_gated(
    admin: &AccountInfo,
    config: &AccountInfo,
) -> Result<VaultConfig, ProgramError> {
    let cfg = load_config(config)?;
    require_signer(admin, PropVaultError::UnauthorizedAdmin)?;
    require_key(admin, &cfg.admin, PropVaultError::UnauthorizedAdmin)?;
    Ok(cfg)
}

/// `SetStrategySigner` (1), `SetSettlementSigner` (2), `RotateGuardian` (4).
pub fn set_key(accounts: &[AccountInfo], data: &[u8], tag: u8) -> ProgramResult {
    let args: SetKeyArgs = parse_args(data)?;
    let [admin, config] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_admin_gated(admin, config)?;
    match tag {
        1 => cfg.strategy_signer = args.new_key,
        2 => cfg.settlement_signer = args.new_key,
        4 => cfg.guardian = args.new_key,
        _ => return Err(PropVaultError::InvalidInstruction.into()),
    }
    write_pod(config, &cfg)
}

pub fn set_risk_config(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: RiskConfig = parse_args(data)?;
    let [admin, config] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_admin_gated(admin, config)?;
    if !args.validate() {
        return Err(PropVaultError::InvalidRiskConfig.into());
    }
    cfg.risk = args;
    write_pod(config, &cfg)
}

fn require_guardian_or_admin(
    signer: &AccountInfo,
    cfg: &VaultConfig,
) -> Result<(), ProgramError> {
    require_signer(signer, PropVaultError::MissingSignature)?;
    if signer.key() != &cfg.guardian && signer.key() != &cfg.admin {
        return Err(PropVaultError::UnauthorizedGuardian.into());
    }
    Ok(())
}

/// Guardian OR admin. Any state except EmergencyUnwind (irreversible).
pub fn pause(accounts: &[AccountInfo]) -> ProgramResult {
    let [signer, config] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_config(config)?;
    require_guardian_or_admin(signer, &cfg)?;
    if cfg.state == VaultState::EmergencyUnwind as u8 {
        return Err(PropVaultError::InvalidVaultState.into());
    }
    cfg.state = VaultState::Paused as u8;
    cfg.strategy_mode = StrategyMode::Halted as u8;
    cfg.halt_flags |= HALT_GUARDIAN;
    write_pod(config, &cfg)
}

/// Admin only, and only from Paused. Clears all halt flags.
pub fn resume(accounts: &[AccountInfo]) -> ProgramResult {
    let [admin, config] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_admin_gated(admin, config)?;
    if cfg.state != VaultState::Paused as u8 {
        return Err(PropVaultError::InvalidVaultState.into());
    }
    cfg.state = VaultState::Active as u8;
    cfg.strategy_mode = StrategyMode::Normal as u8;
    cfg.halt_flags = 0;
    write_pod(config, &cfg)
}

/// Guardian OR admin. Irreversible in v0.
pub fn begin_emergency_unwind(accounts: &[AccountInfo]) -> ProgramResult {
    let [signer, config] = accounts else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let mut cfg = load_config(config)?;
    require_guardian_or_admin(signer, &cfg)?;
    cfg.state = VaultState::EmergencyUnwind as u8;
    cfg.strategy_mode = StrategyMode::Halted as u8;
    write_pod(config, &cfg)
}
