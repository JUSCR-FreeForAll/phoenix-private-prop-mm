//! Typed prop-vault instruction builders (from docs/reference/prop-vault-abi.md),
//! PDA derivations, POD account readers, and Phoenix zero-copy readers.

use anyhow::{anyhow, Result};
use bytemuck::Zeroable;
use shared_types::{
    CreateBatchArgs, InitializeVaultArgs, MovePhoenixFundsArgs, OpenEpochArgs, PlaceReduceOnlyArgs,
    PropVaultInstruction, QuoteProposal, RiskConfig, SetKeyArgs, SettleBatchArgs, SettlementBatch,
    SyncNavArgs, VaultConfig,
};
use solana_instruction::{AccountMeta, Instruction};
use solana_pubkey::Pubkey;

use crate::rise_fixture::RiseFixture;
use crate::surfnet::Surfnet;

pub const PROP_VAULT_ID: Pubkey =
    Pubkey::from_str_const("CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3");
pub const PRIVATE_LEDGER_ID: Pubkey =
    Pubkey::from_str_const("5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ");
pub const MM_ORACLE_ID: Pubkey =
    Pubkey::from_str_const("6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag");
pub const PHOENIX_ID: Pubkey =
    Pubkey::from_str_const("EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih");
pub const EMBER_ID: Pubkey = Pubkey::from_str_const("EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy");
pub const HAWKEYE_ID: Pubkey =
    Pubkey::from_str_const("RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj");
pub const PHOENIX_LOG_AUTHORITY: Pubkey =
    Pubkey::from_str_const("GdxfTLSsdSY37G6fZoYtdGDSfgFnbT2EmRpuePZxWShS");
pub const PHOENIX_GLOBAL_CONFIG: Pubkey =
    Pubkey::from_str_const("2zskx2iyCvb6Stg7RBZkt1f6MrF4dpYtMG3yMvKwqtUZ");
pub const SYSTEM_PROGRAM: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");
pub const SPL_TOKEN: Pubkey = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

// ---------------------------------------------------------------------------
// PDAs
// ---------------------------------------------------------------------------

pub fn config_pda() -> Pubkey {
    Pubkey::find_program_address(&[b"config"], &PROP_VAULT_ID).0
}

pub fn vault_authority_pda() -> Pubkey {
    Pubkey::find_program_address(&[b"vault_authority", config_pda().as_ref()], &PROP_VAULT_ID).0
}

pub fn execution_authority_pda() -> Pubkey {
    Pubkey::find_program_address(
        &[b"execution_authority", config_pda().as_ref()],
        &PROP_VAULT_ID,
    )
    .0
}

pub fn epoch_pda(epoch: u64) -> Pubkey {
    Pubkey::find_program_address(
        &[b"epoch", config_pda().as_ref(), &epoch.to_le_bytes()],
        &PROP_VAULT_ID,
    )
    .0
}

pub fn batch_pda(epoch: u64, batch_id: u64, kind: u8) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"batch",
            config_pda().as_ref(),
            &epoch.to_le_bytes(),
            &batch_id.to_le_bytes(),
            &[kind],
        ],
        &PROP_VAULT_ID,
    )
    .0
}

/// Phoenix trader PDA for the vault authority (2 index bytes = ONE seed).
pub fn phoenix_trader_pda(portfolio_index: u8, subaccount_index: u8) -> Pubkey {
    Pubkey::find_program_address(
        &[
            b"trader",
            vault_authority_pda().as_ref(),
            &[portfolio_index, subaccount_index],
        ],
        &PHOENIX_ID,
    )
    .0
}

pub fn spline_pda(orderbook: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[b"spline", orderbook.as_ref()], &PHOENIX_ID).0
}

pub fn ember_state_pda() -> Pubkey {
    Pubkey::find_program_address(&[PHOENIX_ID.as_ref(), b"state"], &EMBER_ID).0
}

pub fn ember_vault_pda() -> Pubkey {
    Pubkey::find_program_address(&[PHOENIX_ID.as_ref(), b"vault"], &EMBER_ID).0
}

// ---------------------------------------------------------------------------
// Phoenix account readers (offsets from docs/reference/rise-cpi-notes.md)
// ---------------------------------------------------------------------------

pub struct GlobalConfigView {
    pub canonical_mint: Pubkey,
    pub global_vault: Pubkey,
    pub perp_asset_map: Pubkey,
    pub gti_header: Pubkey,
    pub atb_header: Pubkey,
    pub withdraw_queue: Pubkey,
    pub exchange_status: u8,
}

fn pubkey_at(data: &[u8], off: usize) -> Pubkey {
    Pubkey::new_from_array(data[off..off + 32].try_into().unwrap())
}

pub fn read_global_config(surf: &Surfnet) -> Result<GlobalConfigView> {
    let data = surf
        .account_data(&PHOENIX_GLOBAL_CONFIG)
        .ok_or_else(|| anyhow!("global config missing"))?;
    Ok(GlobalConfigView {
        canonical_mint: pubkey_at(&data, 296),
        global_vault: pubkey_at(&data, 328),
        perp_asset_map: pubkey_at(&data, 360),
        gti_header: pubkey_at(&data, 392),
        atb_header: pubkey_at(&data, 424),
        withdraw_queue: pubkey_at(&data, 472),
        exchange_status: data[504],
    })
}

/// The arena-tail account groups: `[gti header (+arenas), atb header (+arenas)]`.
/// The fixture exchange has exactly one account per group; assert that.
pub fn arena_tail(surf: &Surfnet) -> Result<(Vec<Pubkey>, Vec<Pubkey>)> {
    let gc = read_global_config(surf)?;
    let mut groups = Vec::new();
    for header in [gc.gti_header, gc.atb_header] {
        let data = surf
            .account_data(&header)
            .ok_or_else(|| anyhow!("arena header {header} missing"))?;
        let n = u16::from_le_bytes(data[52..54].try_into().unwrap());
        anyhow::ensure!(n == 1, "unexpected arena group size {n} for {header}");
        groups.push(vec![header]);
    }
    let atb = groups.pop().unwrap();
    let gti = groups.pop().unwrap();
    Ok((gti, atb))
}

pub struct TraderView {
    pub authority: Pubkey,
    pub position_authority: Pubkey,
    pub quote_lot_collateral: i64,
    /// (asset_id, base_lot_position) pairs from the position map.
    pub positions: Vec<(u64, i64)>,
}

pub fn read_trader(surf: &Surfnet, trader: &Pubkey) -> Result<TraderView> {
    let data = surf
        .account_data(trader)
        .ok_or_else(|| anyhow!("trader account {trader} missing"))?;
    let len = u64::from_le_bytes(data[224..232].try_into().unwrap());
    let mut positions = Vec::new();
    for i in 0..usize::try_from(len).unwrap() {
        let off = 240 + i * 40;
        let asset_id = u64::from_le_bytes(data[off..off + 8].try_into().unwrap());
        let base = i64::from_le_bytes(data[off + 8..off + 16].try_into().unwrap());
        positions.push((asset_id, base));
    }
    Ok(TraderView {
        authority: pubkey_at(&data, 56),
        position_authority: pubkey_at(&data, 120),
        quote_lot_collateral: i64::from_le_bytes(data[88..96].try_into().unwrap()),
        positions,
    })
}

pub struct OrderbookView {
    pub asset_id: u32,
    pub tick_size: u64,
    pub order_sequence: u64,
}

pub fn read_orderbook(surf: &Surfnet, orderbook: &Pubkey) -> Result<OrderbookView> {
    let data = surf
        .account_data(orderbook)
        .ok_or_else(|| anyhow!("orderbook missing"))?;
    Ok(OrderbookView {
        asset_id: u32::from_le_bytes(data[32..36].try_into().unwrap()),
        tick_size: u64::from_le_bytes(data[56..64].try_into().unwrap()),
        order_sequence: u64::from_le_bytes(data[64..72].try_into().unwrap()),
    })
}

// ---------------------------------------------------------------------------
// prop-vault account readers
// ---------------------------------------------------------------------------

pub fn read_config(surf: &Surfnet) -> Result<VaultConfig> {
    let data = surf
        .account_data(&config_pda())
        .ok_or_else(|| anyhow!("vault config missing"))?;
    anyhow::ensure!(data.len() >= VaultConfig::LEN, "config too short");
    Ok(bytemuck::pod_read_unaligned(&data[..VaultConfig::LEN]))
}

pub fn read_epoch(surf: &Surfnet, epoch: u64) -> Result<shared_types::EpochState> {
    let data = surf
        .account_data(&epoch_pda(epoch))
        .ok_or_else(|| anyhow!("epoch state missing"))?;
    Ok(bytemuck::pod_read_unaligned(
        &data[..shared_types::EpochState::LEN],
    ))
}

pub fn read_batch(surf: &Surfnet, epoch: u64, batch_id: u64, kind: u8) -> Result<SettlementBatch> {
    let data = surf
        .account_data(&batch_pda(epoch, batch_id, kind))
        .ok_or_else(|| anyhow!("batch missing"))?;
    Ok(bytemuck::pod_read_unaligned(&data[..SettlementBatch::LEN]))
}

// ---------------------------------------------------------------------------
// Hawkeye ViewMargin (host-side, via simulateTransaction return data)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
pub struct ViewMargin {
    pub risk_tier: u8,
    pub is_liquidatable: bool,
    pub collateral: i64,
    pub effective_collateral: i64,
    pub discounted_upnl: i64,
    pub unsettled_funding: i64,
}

impl ViewMargin {
    /// On-chain equity rule: `min(effective, collateral + disc_upnl + funding)`
    /// in quote lots.
    pub fn equity_lots(&self) -> i64 {
        let sum = self.collateral + self.discounted_upnl + self.unsettled_funding;
        self.effective_collateral.min(sum)
    }
}

pub fn view_margin(
    surf: &Surfnet,
    payer: &solana_keypair::Keypair,
    trader: &Pubkey,
) -> Result<ViewMargin> {
    let (gti, atb) = arena_tail(surf)?;
    let gc = read_global_config(surf)?;
    let mut accounts = vec![
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
    ];
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new_readonly(*k, false));
    }
    accounts.push(AccountMeta::new_readonly(gc.perp_asset_map, false));
    accounts.push(AccountMeta::new_readonly(*trader, false));
    let ix = Instruction {
        program_id: HAWKEYE_ID,
        accounts,
        data: crate::rise_fixture::discriminant("view_margin").to_vec(),
    };
    let data = surf.simulate_return_data(payer, &[ix])?;
    anyhow::ensure!(
        data.len() >= 112,
        "short ViewMargin return ({})",
        data.len()
    );
    let i64_at = |off: usize| i64::from_le_bytes(data[off..off + 8].try_into().unwrap());
    Ok(ViewMargin {
        risk_tier: data[13],
        is_liquidatable: data[14] != 0,
        collateral: i64_at(16),
        effective_collateral: i64_at(24),
        discounted_upnl: i64_at(96),
        unsettled_funding: i64_at(104),
    })
}

// ---------------------------------------------------------------------------
// Instruction builders
// ---------------------------------------------------------------------------

fn data_of<T: bytemuck::Pod>(tag: PropVaultInstruction, args: &T) -> Vec<u8> {
    let mut d = vec![tag as u8];
    d.extend_from_slice(bytemuck::bytes_of(args));
    d
}

fn data_tag(tag: PropVaultInstruction) -> Vec<u8> {
    vec![tag as u8]
}

/// All the well-known keys a builder needs (mostly from the fixture).
#[derive(Debug, Clone)]
pub struct VaultKeys {
    pub usdc_mint: Pubkey,
    pub usdc_vault: Pubkey,
    pub orderbook: Pubkey,
    pub doppler_feed: Pubkey,
    pub recovery_vault: Pubkey,
    pub vault_usdc_ata: Pubkey,
    pub vault_canonical_ata: Pubkey,
    pub canonical_mint: Pubkey,
    pub perp_asset_map: Pubkey,
    pub global_vault: Pubkey,
    pub withdraw_queue: Pubkey,
    pub trader: Pubkey,
}

impl VaultKeys {
    pub fn from_fixture(fix: &RiseFixture, usdc_vault: Pubkey, recovery_vault: Pubkey) -> Self {
        let a = &fix.addresses;
        let vault_auth = vault_authority_pda();
        let vault_usdc_ata =
            spl_associated_token_account_interface::address::get_associated_token_address(
                &vault_auth,
                &a.fake_usdc_mint,
            );
        let vault_canonical_ata =
            spl_associated_token_account_interface::address::get_associated_token_address(
                &vault_auth,
                &a.phoenix_collateral_mint,
            );
        Self {
            usdc_mint: a.fake_usdc_mint,
            usdc_vault,
            orderbook: fix.market("SOL").orderbook,
            doppler_feed: Pubkey::default(), // set by caller
            recovery_vault,
            vault_usdc_ata,
            vault_canonical_ata,
            canonical_mint: a.phoenix_collateral_mint,
            perp_asset_map: a.perp_asset_map,
            global_vault: a.global_vault,
            withdraw_queue: a.withdraw_queue,
            trader: phoenix_trader_pda(0, 0),
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn initialize_vault(
    payer: &Pubkey,
    admin: &Pubkey,
    guardian: &Pubkey,
    strategy: &Pubkey,
    settlement: &Pubkey,
    keys: &VaultKeys,
    risk: RiskConfig,
    lot_notional_divisor: u64,
) -> Instruction {
    let mut args = InitializeVaultArgs::zeroed();
    args.risk = risk;
    args.share_scale = 1_000_000;
    args.quote_lot_size_e6 = 1;
    args.lot_notional_divisor = lot_notional_divisor;
    args.portfolio_index = 0;
    args.subaccount_index = 0;
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new(*payer, true),
            AccountMeta::new_readonly(*admin, true),
            AccountMeta::new_readonly(*guardian, false),
            AccountMeta::new_readonly(*strategy, false),
            AccountMeta::new_readonly(*settlement, false),
            AccountMeta::new(config_pda(), false),
            AccountMeta::new_readonly(keys.usdc_mint, false),
            AccountMeta::new_readonly(keys.usdc_vault, false),
            AccountMeta::new_readonly(PHOENIX_ID, false),
            AccountMeta::new_readonly(EMBER_ID, false),
            AccountMeta::new_readonly(HAWKEYE_ID, false),
            AccountMeta::new_readonly(keys.orderbook, false),
            AccountMeta::new_readonly(MM_ORACLE_ID, false),
            AccountMeta::new_readonly(keys.doppler_feed, false),
            AccountMeta::new_readonly(keys.recovery_vault, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: data_of(PropVaultInstruction::InitializeVault, &args),
    }
}

/// Tags 1, 2, 4 (SetStrategySigner / SetSettlementSigner / RotateGuardian).
pub fn set_key(tag: PropVaultInstruction, admin: &Pubkey, new_key: &Pubkey) -> Instruction {
    let args = SetKeyArgs {
        new_key: new_key.to_bytes(),
    };
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*admin, true),
            AccountMeta::new(config_pda(), false),
        ],
        data: data_of(tag, &args),
    }
}

pub fn set_risk_config(admin: &Pubkey, risk: &RiskConfig) -> Instruction {
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*admin, true),
            AccountMeta::new(config_pda(), false),
        ],
        data: data_of(PropVaultInstruction::SetRiskConfig, risk),
    }
}

/// Tags 5, 6, 7 (Pause / Resume / BeginEmergencyUnwind).
pub fn state_toggle(tag: PropVaultInstruction, signer: &Pubkey) -> Instruction {
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*signer, true),
            AccountMeta::new(config_pda(), false),
        ],
        data: data_tag(tag),
    }
}

pub fn open_epoch(settlement: &Pubkey, epoch: u64, end_slot: u64) -> Instruction {
    let args = OpenEpochArgs { epoch, end_slot };
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new(*settlement, true),
            AccountMeta::new(config_pda(), false),
            AccountMeta::new(epoch_pda(epoch), false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: data_of(PropVaultInstruction::OpenEpoch, &args),
    }
}

#[allow(clippy::too_many_arguments)]
pub fn create_batch(
    kind: u8, // 0 deposit / 1 withdrawal
    settlement: &Pubkey,
    epoch: u64,
    batch_id: u64,
    amount_e6: u64,
    shares: u128,
    receipt_root: [u8; 32],
    intake_or_payout: &Pubkey,
) -> Instruction {
    let args = CreateBatchArgs {
        epoch,
        batch_id,
        amount_e6,
        shares: shares.to_le_bytes(),
        receipt_root,
    };
    let tag = if kind == 0 {
        PropVaultInstruction::CreateDepositBatch
    } else {
        PropVaultInstruction::CreateWithdrawalBatch
    };
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new(*settlement, true),
            AccountMeta::new_readonly(config_pda(), false),
            AccountMeta::new(epoch_pda(epoch), false),
            AccountMeta::new(batch_pda(epoch, batch_id, kind), false),
            AccountMeta::new_readonly(*intake_or_payout, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: data_of(tag, &args),
    }
}

pub fn settle_deposit_batch(
    settlement: &Pubkey,
    epoch: u64,
    batch_id: u64,
    sig_hash: [u8; 32],
    intake: &Pubkey,
    usdc_vault: &Pubkey,
) -> Instruction {
    let args = SettleBatchArgs {
        epoch,
        batch_id,
        settled_signature_hash: sig_hash,
    };
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement, true),
            AccountMeta::new(config_pda(), false),
            AccountMeta::new(batch_pda(epoch, batch_id, 0), false),
            AccountMeta::new(*intake, false),
            AccountMeta::new(*usdc_vault, false),
            AccountMeta::new_readonly(vault_authority_pda(), false),
            AccountMeta::new_readonly(SPL_TOKEN, false),
        ],
        data: data_of(PropVaultInstruction::SettleDepositBatch, &args),
    }
}

pub fn settle_withdrawal_batch(
    settlement: &Pubkey,
    epoch: u64,
    batch_id: u64,
    sig_hash: [u8; 32],
    usdc_vault: &Pubkey,
    payout: &Pubkey,
) -> Instruction {
    let args = SettleBatchArgs {
        epoch,
        batch_id,
        settled_signature_hash: sig_hash,
    };
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement, true),
            AccountMeta::new(config_pda(), false),
            AccountMeta::new(batch_pda(epoch, batch_id, 1), false),
            AccountMeta::new(*usdc_vault, false),
            AccountMeta::new(*payout, false),
            AccountMeta::new_readonly(vault_authority_pda(), false),
            AccountMeta::new_readonly(SPL_TOKEN, false),
        ],
        data: data_of(PropVaultInstruction::SettleWithdrawalBatch, &args),
    }
}

pub fn sync_nav(
    surf: &Surfnet,
    settlement: &Pubkey,
    usdc_vault: &Pubkey,
    trader: &Pubkey,
    phoenix_equity_e6: i64,
    haircut_bps: u16,
) -> Result<Instruction> {
    let (gti, atb) = arena_tail(surf)?;
    let gc = read_global_config(surf)?;
    let mut args = SyncNavArgs::zeroed();
    args.phoenix_equity_e6 = phoenix_equity_e6;
    args.positive_pnl_haircut_bps = haircut_bps;
    let mut accounts = vec![
        AccountMeta::new_readonly(*settlement, true),
        AccountMeta::new(config_pda(), false),
        AccountMeta::new_readonly(*usdc_vault, false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(HAWKEYE_ID, false),
        AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new_readonly(gc.perp_asset_map, false),
        AccountMeta::new_readonly(*trader, false),
    ];
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new_readonly(*k, false));
    }
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_of(PropVaultInstruction::SyncNav, &args),
    })
}

pub fn close_epoch(settlement: &Pubkey, epoch: u64) -> Instruction {
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*settlement, true),
            AccountMeta::new_readonly(config_pda(), false),
            AccountMeta::new(epoch_pda(epoch), false),
        ],
        data: data_tag(PropVaultInstruction::CloseEpoch),
    }
}

pub fn register_phoenix_trader(admin: &Pubkey, trader: &Pubkey) -> Instruction {
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new(*admin, true),
            AccountMeta::new_readonly(config_pda(), false),
            AccountMeta::new_readonly(PHOENIX_ID, false),
            AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
            AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
            AccountMeta::new_readonly(vault_authority_pda(), false),
            AccountMeta::new(*trader, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM, false),
        ],
        data: data_tag(PropVaultInstruction::RegisterPhoenixTrader),
    }
}

pub fn set_phoenix_position_authority(admin: &Pubkey, trader: &Pubkey) -> Instruction {
    Instruction {
        program_id: PROP_VAULT_ID,
        accounts: vec![
            AccountMeta::new_readonly(*admin, true),
            AccountMeta::new_readonly(config_pda(), false),
            AccountMeta::new_readonly(PHOENIX_ID, false),
            AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
            AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
            AccountMeta::new_readonly(vault_authority_pda(), false),
            AccountMeta::new(*trader, false),
            AccountMeta::new_readonly(execution_authority_pda(), false),
        ],
        data: data_tag(PropVaultInstruction::SetPhoenixPositionAuthority),
    }
}

/// Tags 17 / 18 (DepositToPhoenix / WithdrawFromPhoenix).
pub fn move_phoenix_funds(
    surf: &Surfnet,
    tag: PropVaultInstruction,
    authority: &Pubkey,
    keys: &VaultKeys,
    amount_e6: u64,
) -> Result<Instruction> {
    let (gti, atb) = arena_tail(surf)?;
    let args = MovePhoenixFundsArgs { amount_e6 };
    let mut accounts = vec![
        AccountMeta::new_readonly(*authority, true),
        AccountMeta::new_readonly(config_pda(), false),
        AccountMeta::new(keys.usdc_vault, false),
        AccountMeta::new_readonly(vault_authority_pda(), false),
        AccountMeta::new(keys.vault_usdc_ata, false),
        AccountMeta::new(keys.vault_canonical_ata, false),
        AccountMeta::new_readonly(keys.usdc_mint, false),
        AccountMeta::new(keys.canonical_mint, false),
        AccountMeta::new_readonly(EMBER_ID, false),
        AccountMeta::new_readonly(ember_state_pda(), false),
        AccountMeta::new(ember_vault_pda(), false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
        AccountMeta::new(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new(keys.trader, false),
    ];
    if tag == PropVaultInstruction::WithdrawFromPhoenix {
        accounts.push(AccountMeta::new(keys.perp_asset_map, false));
        accounts.push(AccountMeta::new(keys.global_vault, false));
        accounts.push(AccountMeta::new(keys.withdraw_queue, false));
    } else {
        accounts.push(AccountMeta::new(keys.global_vault, false));
    }
    accounts.push(AccountMeta::new_readonly(SPL_TOKEN, false));
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new(*k, false));
    }
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_of(tag, &args),
    })
}

/// Common market-action tail for 19/20/21.
/// Permissionless Phoenix `update_trader_state` crank: applies lazily-settled
/// maker fills to the trader account's position map. Phoenix cannot mutate a
/// maker's trader account inside the TAKER's transaction (it isn't in the
/// account list), so tests (and keepers) crank this before reading inventory.
pub fn update_trader_state(
    surf: &Surfnet,
    trader: &Pubkey,
    keys: &VaultKeys,
) -> Result<Instruction> {
    let (gti, atb) = arena_tail(surf)?;
    let mut accounts = vec![
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
        AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new(*trader, false),
        AccountMeta::new_readonly(keys.perp_asset_map, false),
    ];
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new(*k, false));
    }
    Ok(Instruction {
        program_id: PHOENIX_ID,
        accounts,
        data: crate::rise_fixture::discriminant("update_trader_state").to_vec(),
    })
}

fn market_tail(surf: &Surfnet, keys: &VaultKeys) -> Result<Vec<AccountMeta>> {
    let (gti, atb) = arena_tail(surf)?;
    let mut accounts = vec![
        AccountMeta::new(keys.trader, false),
        AccountMeta::new(keys.perp_asset_map, false),
        AccountMeta::new(keys.orderbook, false),
        AccountMeta::new(spline_pda(&keys.orderbook), false),
    ];
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new(*k, false));
    }
    Ok(accounts)
}

pub fn replace_quote_pair(
    surf: &Surfnet,
    strategy: &Pubkey,
    keys: &VaultKeys,
    proposal: &QuoteProposal,
) -> Result<Instruction> {
    let mut accounts = vec![
        AccountMeta::new_readonly(*strategy, true),
        AccountMeta::new(config_pda(), false),
        AccountMeta::new_readonly(keys.doppler_feed, false),
        AccountMeta::new_readonly(HAWKEYE_ID, false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
        AccountMeta::new(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new_readonly(execution_authority_pda(), false),
    ];
    accounts.extend(market_tail(surf, keys)?);
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_of(PropVaultInstruction::ReplaceQuotePair, proposal),
    })
}

pub fn cancel_all(surf: &Surfnet, signer: &Pubkey, keys: &VaultKeys) -> Result<Instruction> {
    let mut accounts = vec![
        AccountMeta::new_readonly(*signer, true),
        AccountMeta::new_readonly(config_pda(), false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
        AccountMeta::new(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new_readonly(execution_authority_pda(), false),
    ];
    accounts.extend(market_tail(surf, keys)?);
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_tag(PropVaultInstruction::CancelAll),
    })
}

#[allow(clippy::too_many_arguments)]
pub fn place_reduce_only(
    surf: &Surfnet,
    strategy: &Pubkey,
    co_signer: &Pubkey,
    co_signs: bool,
    keys: &VaultKeys,
    price_ticks: u64,
    base_lots: u64,
    side: u8,
) -> Result<Instruction> {
    let mut args = PlaceReduceOnlyArgs::zeroed();
    args.price_ticks = price_ticks;
    args.base_lots = base_lots;
    args.side = side;
    let mut accounts = vec![
        AccountMeta::new_readonly(*strategy, true),
        AccountMeta::new_readonly(*co_signer, co_signs),
        AccountMeta::new_readonly(config_pda(), false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(PHOENIX_LOG_AUTHORITY, false),
        AccountMeta::new(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new_readonly(execution_authority_pda(), false),
    ];
    accounts.extend(market_tail(surf, keys)?);
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_of(PropVaultInstruction::PlaceReduceOnlyOrder, &args),
    })
}

pub fn acknowledge_fill_state(
    surf: &Surfnet,
    strategy: &Pubkey,
    keys: &VaultKeys,
) -> Result<Instruction> {
    let (gti, atb) = arena_tail(surf)?;
    let mut accounts = vec![
        AccountMeta::new_readonly(*strategy, true),
        AccountMeta::new(config_pda(), false),
        AccountMeta::new_readonly(PHOENIX_ID, false),
        AccountMeta::new_readonly(HAWKEYE_ID, false),
        AccountMeta::new_readonly(PHOENIX_GLOBAL_CONFIG, false),
        AccountMeta::new_readonly(keys.perp_asset_map, false),
        AccountMeta::new_readonly(keys.trader, false),
    ];
    for k in gti.iter().chain(atb.iter()) {
        accounts.push(AccountMeta::new_readonly(*k, false));
    }
    Ok(Instruction {
        program_id: PROP_VAULT_ID,
        accounts,
        data: data_tag(PropVaultInstruction::AcknowledgeFillState),
    })
}
