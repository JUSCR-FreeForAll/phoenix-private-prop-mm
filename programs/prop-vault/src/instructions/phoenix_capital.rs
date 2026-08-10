//! Phoenix trader lifecycle and collateral movement (PRD §6.4).
//!
//! Fund-flow invariant (PRD §15.1): USDC only ever moves along
//! `usdc_vault ↔ vault-authority ATAs ↔ Ember/Phoenix`. The withdraw path
//! terminates in `config.usdc_vault` unconditionally — no caller-supplied
//! destination exists in the ABI.

use phoenix_rise_ix::cpi::{ember as ember_cpi, phoenix as phx_cpi, CpiScratch};
use pinocchio::account_info::AccountInfo;
use pinocchio::instruction::Signer;
use pinocchio::program_error::ProgramError;
use pinocchio::pubkey::find_program_address;
use pinocchio::seeds;
use pinocchio::ProgramResult;
use shared_types::{
    u128_from_le, MovePhoenixFundsArgs, VaultConfig, VaultState, SEED_VAULT_AUTHORITY,
};

use crate::error::PropVaultError;
use crate::phoenix::{
    delegate_trader, derive_ember_state, derive_ember_vault, spl_transfer, split_arena_tail,
    GlobalConfigKeys, MAX_CPI_ACCOUNTS,
};
use crate::state::{
    load_config, parse_args, read_token_account, require_key, require_signer,
    verify_execution_authority, verify_vault_authority, SPL_TOKEN_PROGRAM_ID, SYSTEM_PROGRAM_ID,
};

/// Cross-margin trader accounts must be registered with 128 position slots
/// (Phoenix rejects other values for the `(_, 0)` subaccount).
const MAX_POSITIONS: u64 = 128;

pub fn register_phoenix_trader(accounts: &[AccountInfo]) -> ProgramResult {
    let [admin, config, phoenix_program, log_authority, phoenix_global_config, vault_authority, trader_account, system_program] =
        accounts
    else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let cfg = load_config(config)?;
    require_signer(admin, PropVaultError::UnauthorizedAdmin)?;
    require_key(admin, &cfg.admin, PropVaultError::UnauthorizedAdmin)?;
    require_key(
        phoenix_program,
        &cfg.phoenix_program,
        PropVaultError::InvalidPhoenixProgram,
    )?;
    require_key(
        system_program,
        &SYSTEM_PROGRAM_ID,
        PropVaultError::InvalidSystemProgram,
    )?;
    // Validates owner + discriminant of the global configuration account.
    GlobalConfigKeys::load(phoenix_global_config, &cfg.phoenix_program)?;
    verify_vault_authority(vault_authority, config.key(), cfg.vault_authority_bump)?;

    // Trader PDA: ["trader", vault_authority, [pda_index, subaccount_index]].
    let pda_schema = [cfg.portfolio_index, cfg.subaccount_index];
    let (expected_trader, _) = find_program_address(
        &[b"trader", vault_authority.key().as_ref(), &pda_schema],
        phoenix_program.key(),
    );
    require_key(
        trader_account,
        &expected_trader,
        PropVaultError::InvalidTraderAccount,
    )?;
    require_key(
        trader_account,
        &cfg.phoenix_trader,
        PropVaultError::InvalidTraderAccount,
    )?;

    // Key finding (rise-cpi-notes): the trader authority does NOT sign
    // RegisterTrader — only the payer. The vault authority PDA is accepted
    // off-curve as authority.
    let register = phx_cpi::RegisterTrader {
        phoenix_program,
        log_authority,
        global_config: phoenix_global_config,
        payer: admin,
        trader: vault_authority,
        trader_account,
        system_program,
    };
    let mut scratch = CpiScratch::<
        { phx_cpi::RegisterTrader::ACCOUNT_COUNT },
        { phx_cpi::RegisterTrader::DATA_LEN },
    >::new(phoenix_program);
    register.invoke(
        phx_cpi::RegisterTraderArgs::new(MAX_POSITIONS, cfg.portfolio_index, cfg.subaccount_index),
        &mut scratch,
    )
}

pub fn set_phoenix_position_authority(accounts: &[AccountInfo]) -> ProgramResult {
    let [admin, config, phoenix_program, log_authority, phoenix_global_config, vault_authority, trader_account, execution_authority] =
        accounts
    else {
        return Err(PropVaultError::NotEnoughAccounts.into());
    };
    let cfg = load_config(config)?;
    require_signer(admin, PropVaultError::UnauthorizedAdmin)?;
    require_key(admin, &cfg.admin, PropVaultError::UnauthorizedAdmin)?;
    require_key(
        phoenix_program,
        &cfg.phoenix_program,
        PropVaultError::InvalidPhoenixProgram,
    )?;
    GlobalConfigKeys::load(phoenix_global_config, &cfg.phoenix_program)?;
    verify_vault_authority(vault_authority, config.key(), cfg.vault_authority_bump)?;
    verify_execution_authority(
        execution_authority,
        config.key(),
        cfg.execution_authority_bump,
    )?;
    require_key(
        trader_account,
        &cfg.phoenix_trader,
        PropVaultError::InvalidTraderAccount,
    )?;

    // Only the wallet authority (vault authority PDA) can delegate.
    let bump_seed = [cfg.vault_authority_bump];
    let va_seeds = seeds!(SEED_VAULT_AUTHORITY, config.key().as_ref(), &bump_seed);
    let signer = [Signer::from(&va_seeds)];
    delegate_trader(
        phoenix_program,
        log_authority,
        phoenix_global_config,
        vault_authority,
        trader_account,
        execution_authority,
        &signer,
    )
}

/// Accounts shared by the deposit and withdraw capital paths.
struct CapitalContext<'a> {
    cfg: VaultConfig,
    config: &'a AccountInfo,
    usdc_vault: &'a AccountInfo,
    vault_authority: &'a AccountInfo,
    vault_usdc_ata: &'a AccountInfo,
    vault_canonical_ata: &'a AccountInfo,
    usdc_mint: &'a AccountInfo,
    canonical_mint: &'a AccountInfo,
    ember_program: &'a AccountInfo,
    ember_state: &'a AccountInfo,
    ember_vault: &'a AccountInfo,
    phoenix_program: &'a AccountInfo,
    log_authority: &'a AccountInfo,
    phoenix_global_config: &'a AccountInfo,
    trader_account: &'a AccountInfo,
    token_program: &'a AccountInfo,
    gc: GlobalConfigKeys,
}

impl<'a> CapitalContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn validate(
        authority: &AccountInfo,
        config: &'a AccountInfo,
        usdc_vault: &'a AccountInfo,
        vault_authority: &'a AccountInfo,
        vault_usdc_ata: &'a AccountInfo,
        vault_canonical_ata: &'a AccountInfo,
        usdc_mint: &'a AccountInfo,
        canonical_mint: &'a AccountInfo,
        ember_program: &'a AccountInfo,
        ember_state: &'a AccountInfo,
        ember_vault: &'a AccountInfo,
        phoenix_program: &'a AccountInfo,
        log_authority: &'a AccountInfo,
        phoenix_global_config: &'a AccountInfo,
        trader_account: &'a AccountInfo,
        token_program: &'a AccountInfo,
    ) -> Result<Self, ProgramError> {
        let cfg = load_config(config)?;
        // Admin OR settlement signer may move collateral.
        require_signer(authority, PropVaultError::MissingSignature)?;
        if authority.key() != &cfg.admin && authority.key() != &cfg.settlement_signer {
            return Err(PropVaultError::UnauthorizedAdmin.into());
        }
        require_key(usdc_vault, &cfg.usdc_vault, PropVaultError::ConfigMismatch)?;
        verify_vault_authority(vault_authority, config.key(), cfg.vault_authority_bump)?;
        require_key(usdc_mint, &cfg.usdc_mint, PropVaultError::ConfigMismatch)?;
        require_key(
            ember_program,
            &cfg.ember_program,
            PropVaultError::InvalidEmberProgram,
        )?;
        require_key(
            phoenix_program,
            &cfg.phoenix_program,
            PropVaultError::InvalidPhoenixProgram,
        )?;
        require_key(
            trader_account,
            &cfg.phoenix_trader,
            PropVaultError::InvalidTraderAccount,
        )?;
        require_key(
            token_program,
            &SPL_TOKEN_PROGRAM_ID,
            PropVaultError::InvalidTokenProgram,
        )?;

        let gc = GlobalConfigKeys::load(phoenix_global_config, &cfg.phoenix_program)?;
        require_key(
            canonical_mint,
            &gc.canonical_mint,
            PropVaultError::InvalidPhoenixAccountGroup,
        )?;

        // Ember PDAs are derived from the recorded program ids, never taken
        // on trust from the caller.
        let expected_state = derive_ember_state(&cfg.phoenix_program, &cfg.ember_program);
        require_key(
            ember_state,
            &expected_state,
            PropVaultError::InvalidEmberAccount,
        )?;
        let expected_vault = derive_ember_vault(&cfg.phoenix_program, &cfg.ember_program);
        require_key(
            ember_vault,
            &expected_vault,
            PropVaultError::InvalidEmberAccount,
        )?;

        // Both intermediate token accounts belong to the vault authority.
        let usdc_view = read_token_account(vault_usdc_ata)?;
        if usdc_view.mint != cfg.usdc_mint {
            return Err(PropVaultError::InvalidMint.into());
        }
        if usdc_view.owner != *vault_authority.key() {
            return Err(PropVaultError::InvalidTokenOwner.into());
        }
        let canonical_view = read_token_account(vault_canonical_ata)?;
        if canonical_view.mint != gc.canonical_mint {
            return Err(PropVaultError::InvalidMint.into());
        }
        if canonical_view.owner != *vault_authority.key() {
            return Err(PropVaultError::InvalidTokenOwner.into());
        }

        Ok(Self {
            cfg,
            config,
            usdc_vault,
            vault_authority,
            vault_usdc_ata,
            vault_canonical_ata,
            usdc_mint,
            canonical_mint,
            ember_program,
            ember_state,
            ember_vault,
            phoenix_program,
            log_authority,
            phoenix_global_config,
            trader_account,
            token_program,
            gc,
        })
    }

    fn token_amount(account: &AccountInfo) -> Result<u64, ProgramError> {
        Ok(read_token_account(account)?.amount)
    }
}

pub fn deposit_to_phoenix(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: MovePhoenixFundsArgs = parse_args(data)?;
    if args.amount_e6 == 0 {
        return Err(PropVaultError::ZeroAmount.into());
    }
    if accounts.len() < 18 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let ctx = CapitalContext::validate(
        &accounts[0],
        &accounts[1],
        &accounts[2],
        &accounts[3],
        &accounts[4],
        &accounts[5],
        &accounts[6],
        &accounts[7],
        &accounts[8],
        &accounts[9],
        &accounts[10],
        &accounts[11],
        &accounts[12],
        &accounts[13],
        &accounts[14],
        &accounts[16],
    );
    let ctx = ctx?;
    let global_vault = &accounts[15];
    require_key(
        global_vault,
        &ctx.gc.global_vault,
        PropVaultError::InvalidPhoenixAccountGroup,
    )?;
    let (gti, atb) = split_arena_tail(accounts, 17, &ctx.gc)?;

    // Deposits are risk-increasing: only Active/Wide.
    if !matches!(
        VaultState::from_u8(ctx.cfg.state),
        Some(VaultState::Active) | Some(VaultState::Wide)
    ) {
        return Err(PropVaultError::DepositsBlocked.into());
    }

    // Post-transfer idle floor (PRD §6.2 min_idle_liquidity_bps_nav).
    let vault_balance = CapitalContext::token_amount(ctx.usdc_vault)?;
    if vault_balance < args.amount_e6 {
        return Err(PropVaultError::InsufficientVaultBalance.into());
    }
    let nav = u128_from_le(&ctx.cfg.last_nav_e6);
    let min_idle = vault_math::bps_of(nav, ctx.cfg.risk.min_idle_liquidity_bps_nav);
    if u128::from(vault_balance - args.amount_e6) < min_idle {
        return Err(PropVaultError::InsufficientIdleLiquidity.into());
    }

    let bump_seed = [ctx.cfg.vault_authority_bump];
    let va_seeds = seeds!(SEED_VAULT_AUTHORITY, ctx.config.key().as_ref(), &bump_seed);
    let signer = [Signer::from(&va_seeds)];

    // 1. usdc_vault → vault-authority USDC ATA.
    spl_transfer(
        ctx.token_program,
        ctx.usdc_vault,
        ctx.vault_usdc_ata,
        ctx.vault_authority,
        args.amount_e6,
        &signer,
    )?;

    // 2. Ember: USDC → canonical mint.
    let ember_deposit = ember_cpi::EmberDeposit {
        ember_program: ctx.ember_program,
        trader: ctx.vault_authority,
        ember_state: ctx.ember_state,
        usdc_mint: ctx.usdc_mint,
        canonical_mint: ctx.canonical_mint,
        trader_usdc_account: ctx.vault_usdc_ata,
        trader_phoenix_account: ctx.vault_canonical_ata,
        ember_vault: ctx.ember_vault,
        token_program: ctx.token_program,
    };
    let mut ember_scratch = CpiScratch::<
        { ember_cpi::EmberDeposit::ACCOUNT_COUNT },
        { ember_cpi::EmberDeposit::DATA_LEN },
    >::new(ctx.ember_program);
    ember_deposit.invoke_signed(
        ember_cpi::EmberDepositArgs {
            amount: args.amount_e6,
        },
        &signer,
        &mut ember_scratch,
    )?;

    // 3. Phoenix: canonical → trader collateral.
    let phoenix_deposit = phx_cpi::PhoenixDeposit {
        phoenix_program: ctx.phoenix_program,
        log_authority: ctx.log_authority,
        global_config: ctx.phoenix_global_config,
        trader: ctx.vault_authority,
        trader_token_account: ctx.vault_canonical_ata,
        trader_account: ctx.trader_account,
        global_vault,
        token_program: ctx.token_program,
        global_trader_index: gti,
        active_trader_buffer: atb,
        permission_account: None,
    };
    let mut scratch = CpiScratch::<MAX_CPI_ACCOUNTS, { phx_cpi::PhoenixDeposit::DATA_LEN }>::new(
        ctx.phoenix_program,
    );
    phoenix_deposit.invoke_signed(
        phx_cpi::PhoenixDepositArgs {
            amount: args.amount_e6,
        },
        &signer,
        &mut scratch,
    )
}

pub fn withdraw_from_phoenix(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: MovePhoenixFundsArgs = parse_args(data)?;
    if accounts.len() < 20 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let ctx = CapitalContext::validate(
        &accounts[0],
        &accounts[1],
        &accounts[2],
        &accounts[3],
        &accounts[4],
        &accounts[5],
        &accounts[6],
        &accounts[7],
        &accounts[8],
        &accounts[9],
        &accounts[10],
        &accounts[11],
        &accounts[12],
        &accounts[13],
        &accounts[14],
        &accounts[18],
    )?;
    let perp_asset_map = &accounts[15];
    let global_vault = &accounts[16];
    let withdraw_queue = &accounts[17];
    require_key(
        perp_asset_map,
        &ctx.gc.perp_asset_map,
        PropVaultError::InvalidPhoenixAccountGroup,
    )?;
    require_key(
        global_vault,
        &ctx.gc.global_vault,
        PropVaultError::InvalidPhoenixAccountGroup,
    )?;
    require_key(
        withdraw_queue,
        &ctx.gc.withdraw_queue,
        PropVaultError::InvalidPhoenixAccountGroup,
    )?;
    let (gti, atb) = split_arena_tail(accounts, 19, &ctx.gc)?;

    // Risk-reducing: allowed in every state except Uninitialized.
    if ctx.cfg.state == VaultState::Uninitialized as u8 {
        return Err(PropVaultError::InvalidVaultState.into());
    }

    let bump_seed = [ctx.cfg.vault_authority_bump];
    let va_seeds = seeds!(SEED_VAULT_AUTHORITY, ctx.config.key().as_ref(), &bump_seed);
    let signer = [Signer::from(&va_seeds)];

    // 1. Phoenix: request collateral withdrawal (may be queued by Phoenix's
    //    withdraw cooldown; amount 0 skips this leg so a later call can sweep
    //    funds released from the queue).
    if args.amount_e6 > 0 {
        let phoenix_withdraw = phx_cpi::PhoenixWithdraw {
            phoenix_program: ctx.phoenix_program,
            log_authority: ctx.log_authority,
            global_config: ctx.phoenix_global_config,
            trader: ctx.vault_authority,
            trader_account: ctx.trader_account,
            perp_asset_map,
            global_vault,
            trader_token_account: ctx.vault_canonical_ata,
            token_program: ctx.token_program,
            global_trader_index: gti,
            active_trader_buffer: atb,
            withdraw_queue,
        };
        let mut scratch =
            CpiScratch::<MAX_CPI_ACCOUNTS, { phx_cpi::PhoenixWithdraw::DATA_LEN }>::new(
                ctx.phoenix_program,
            );
        phoenix_withdraw.invoke_signed(
            phx_cpi::PhoenixWithdrawArgs {
                amount: args.amount_e6,
            },
            &signer,
            &mut scratch,
        )?;
    }

    // 2. Ember: convert whatever canonical balance arrived back to USDC.
    let canonical_balance = CapitalContext::token_amount(ctx.vault_canonical_ata)?;
    if canonical_balance > 0 {
        let ember_withdraw = ember_cpi::EmberWithdraw {
            ember_program: ctx.ember_program,
            trader: ctx.vault_authority,
            ember_state: ctx.ember_state,
            usdc_mint: ctx.usdc_mint,
            canonical_mint: ctx.canonical_mint,
            trader_usdc_account: ctx.vault_usdc_ata,
            trader_phoenix_account: ctx.vault_canonical_ata,
            ember_vault: ctx.ember_vault,
            token_program: ctx.token_program,
        };
        let mut scratch = CpiScratch::<
            { ember_cpi::EmberWithdraw::ACCOUNT_COUNT },
            { ember_cpi::EmberWithdraw::MAX_DATA_LEN },
        >::new(ctx.ember_program);
        ember_withdraw.invoke_signed(
            ember_cpi::EmberWithdrawArgs {
                amount: Some(canonical_balance),
            },
            &signer,
            &mut scratch,
        )?;
    }

    // 3. Sweep the USDC ATA into the vault. Destination is hardcoded to
    //    config.usdc_vault (PRD §15.1) — verified in validate().
    let usdc_balance = CapitalContext::token_amount(ctx.vault_usdc_ata)?;
    if usdc_balance > 0 {
        spl_transfer(
            ctx.token_program,
            ctx.vault_usdc_ata,
            ctx.usdc_vault,
            ctx.vault_authority,
            usdc_balance,
            &signer,
        )?;
    }
    Ok(())
}
