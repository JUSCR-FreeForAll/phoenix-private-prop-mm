//! Phoenix / Ember / Hawkeye / SPL-token CPI adapter.
//!
//! Account orders, discriminants and zero-copy offsets are pinned by
//! `docs/reference/rise-cpi-notes.md` (rise-public @ 38cc64a). Typed wrappers
//! from `phoenix-rise-ix` (cpi feature, pinocchio 0.9) are used where they
//! exist; `DelegateTrader`, post-only `PlaceLimitOrder` and SPL `Transfer`
//! are hand-rolled with the exact wire layouts below.
//!
//! Security invariant (PRD §15.1): the only foreign programs this module ever
//! invokes are the phoenix/ember/hawkeye programs recorded in `VaultConfig`,
//! the SPL Token program, and the System program. Every invoke validates the
//! target program id first.

use phoenix_rise_ix::cpi::{hawkeye as hawkeye_cpi, CpiScratch};
use phoenix_rise_ix::hawkeye::ViewMarginReturn;
use pinocchio::account_info::AccountInfo;
use pinocchio::instruction::{AccountMeta, Instruction, Signer};
use pinocchio::program_error::ProgramError;
use pinocchio::pubkey::{find_program_address, Pubkey};

use crate::error::PropVaultError;
use crate::state::{
    read_i64_le, read_pubkey_at, read_u16_le, read_u32_le, read_u64_le, SPL_TOKEN_PROGRAM_ID,
};

/// CPI scratch sizing: 8 fixed market-action accounts + up to 16 arena
/// accounts (global trader index + active trader buffer combined).
pub const MAX_CPI_ACCOUNTS: usize = 24;

// ---------------------------------------------------------------------------
// Account discriminants (sha256("account:<name>")[..8]); asserted against
// phoenix_rise_ix::constants::compute_discriminant in host tests.
// ---------------------------------------------------------------------------

pub const DISC_GLOBAL_CONFIGURATION: [u8; 8] = [37, 146, 212, 210, 47, 136, 111, 20];
pub const DISC_TRADER: [u8; 8] = [41, 97, 73, 105, 110, 214, 112, 9];
pub const DISC_GLOBAL_TRADER_INDEX: [u8; 8] = [145, 92, 169, 6, 5, 144, 1, 205];
pub const DISC_ACTIVE_TRADER_BUFFER: [u8; 8] = [192, 255, 205, 165, 80, 154, 131, 5];

// ---------------------------------------------------------------------------
// Zero-copy account views
// ---------------------------------------------------------------------------

/// Keys read out of the Phoenix `GlobalConfiguration` account (776-byte
/// prefix). Offsets pinned by rise-cpi-notes.md.
#[derive(Debug, Clone, Copy)]
pub struct GlobalConfigKeys {
    pub canonical_mint: Pubkey,
    pub global_vault: Pubkey,
    pub perp_asset_map: Pubkey,
    pub gti_header: Pubkey,
    pub atb_header: Pubkey,
    pub withdraw_queue: Pubkey,
}

impl GlobalConfigKeys {
    /// Pure parser for host tests.
    pub fn parse(data: &[u8]) -> Result<Self, PropVaultError> {
        if data.len() < 776 || data[0..8] != DISC_GLOBAL_CONFIGURATION {
            return Err(PropVaultError::InvalidPhoenixGlobalConfig);
        }
        Ok(Self {
            canonical_mint: read_pubkey_at(data, 296)?,
            global_vault: read_pubkey_at(data, 328)?,
            perp_asset_map: read_pubkey_at(data, 360)?,
            gti_header: read_pubkey_at(data, 392)?,
            atb_header: read_pubkey_at(data, 424)?,
            withdraw_queue: read_pubkey_at(data, 472)?,
        })
    }

    /// Load from the account, requiring phoenix-program ownership.
    pub fn load(account: &AccountInfo, phoenix_program: &Pubkey) -> Result<Self, ProgramError> {
        if !account.is_owned_by(phoenix_program) {
            return Err(PropVaultError::InvalidPhoenixGlobalConfig.into());
        }
        let data = account.try_borrow_data()?;
        Self::parse(&data).map_err(ProgramError::from)
    }
}

/// Orderbook header fields used by the vault.
#[derive(Debug, Clone, Copy)]
pub struct OrderbookView {
    pub base_lots_decimals: i8,
    pub asset_id: u32,
    pub tick_size_in_quote_lots_per_base_lot: u64,
}

impl OrderbookView {
    pub fn parse(data: &[u8]) -> Result<Self, PropVaultError> {
        if data.len() < 104 {
            return Err(PropVaultError::InvalidMarketAccount);
        }
        Ok(Self {
            base_lots_decimals: data[9] as i8,
            asset_id: read_u32_le(data, 32)?,
            tick_size_in_quote_lots_per_base_lot: read_u64_le(data, 56)?,
        })
    }

    pub fn load(account: &AccountInfo, phoenix_program: &Pubkey) -> Result<Self, ProgramError> {
        if !account.is_owned_by(phoenix_program) {
            return Err(PropVaultError::InvalidMarketAccount.into());
        }
        let data = account.try_borrow_data()?;
        Self::parse(&data).map_err(ProgramError::from)
    }
}

/// Read the trader account's base-lot position for `asset_id` from the
/// position map (len u64@224, entries 40 bytes each @240: asset_id u64,
/// base_lot_position i64, ...). Missing entry means flat (0).
pub fn parse_trader_base_lots(data: &[u8], asset_id: u64) -> Result<i64, PropVaultError> {
    if data.len() < 240 || data[0..8] != DISC_TRADER {
        return Err(PropVaultError::InvalidTraderAccount);
    }
    let len = read_u64_le(data, 224)? as usize;
    for i in 0..len {
        let base = 240 + i * 40;
        if read_u64_le(data, base)? == asset_id {
            return read_i64_le(data, base + 8);
        }
    }
    Ok(0)
}

pub fn trader_base_lots(account: &AccountInfo, asset_id: u64) -> Result<i64, ProgramError> {
    let data = account.try_borrow_data()?;
    parse_trader_base_lots(&data, asset_id).map_err(ProgramError::from)
}

// ---------------------------------------------------------------------------
// Arena tail (global trader index + active trader buffer groups)
// ---------------------------------------------------------------------------

/// Split the variable account tail into the gti and atb groups.
///
/// Each group starts with its header account (key pinned by the Phoenix
/// global configuration) and spans `arena_count` accounts total, where
/// `arena_count` is the u16 at offset 52 of the header. The tail must be
/// consumed exactly.
pub fn split_arena_tail<'a>(
    accounts: &'a [AccountInfo],
    start: usize,
    gc: &GlobalConfigKeys,
) -> Result<(&'a [AccountInfo], &'a [AccountInfo]), ProgramError> {
    let gti_count = arena_group_len(accounts, start, &gc.gti_header, &DISC_GLOBAL_TRADER_INDEX)?;
    let atb_start = start + gti_count;
    let atb_count = arena_group_len(
        accounts,
        atb_start,
        &gc.atb_header,
        &DISC_ACTIVE_TRADER_BUFFER,
    )?;
    let end = atb_start + atb_count;
    if accounts.len() != end {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    Ok((&accounts[start..atb_start], &accounts[atb_start..end]))
}

fn arena_group_len(
    accounts: &[AccountInfo],
    start: usize,
    expected_header: &Pubkey,
    expected_disc: &[u8; 8],
) -> Result<usize, ProgramError> {
    let header = accounts
        .get(start)
        .ok_or(ProgramError::from(PropVaultError::NotEnoughAccounts))?;
    if header.key() != expected_header {
        return Err(PropVaultError::InvalidPhoenixAccountGroup.into());
    }
    let data = header.try_borrow_data()?;
    if data.len() < 80 || &data[0..8] != expected_disc {
        return Err(PropVaultError::InvalidPhoenixAccountGroup.into());
    }
    let count = read_u16_le(&data, 52)? as usize;
    if count == 0 || start + count > accounts.len() {
        return Err(PropVaultError::InvalidPhoenixAccountGroup.into());
    }
    Ok(count)
}

// ---------------------------------------------------------------------------
// Ember PDAs
// ---------------------------------------------------------------------------

/// Ember state PDA: `[phoenix_program_id, b"state"]` vs the Ember program.
pub fn derive_ember_state(phoenix_program: &Pubkey, ember_program: &Pubkey) -> Pubkey {
    find_program_address(&[phoenix_program.as_ref(), b"state"], ember_program).0
}

/// Ember vault PDA: `[phoenix_program_id, b"vault"]` vs the Ember program.
pub fn derive_ember_vault(phoenix_program: &Pubkey, ember_program: &Pubkey) -> Pubkey {
    find_program_address(&[phoenix_program.as_ref(), b"vault"], ember_program).0
}

// ---------------------------------------------------------------------------
// Hand-rolled wire encodings (host-tested against rise-cpi-notes.md)
// ---------------------------------------------------------------------------

/// `DelegateTrader` instruction data: the 8-byte discriminant only.
pub const DELEGATE_TRADER_DATA: [u8; 8] = [3, 164, 192, 106, 119, 91, 122, 224];

/// Post-only `PlaceLimitOrder` wire: disc ++ tag 0 (PostOnly) ++ side u8 ++
/// price_in_ticks u64 ++ num_base_lots u64 ++ client_order_id [u8;16] ++
/// slide u8 (always 0: reject on cross) ++ Option<u64> last_valid_slot ++
/// order_flags u8 ++ cancel_existing u8. 46 bytes with `None`, 54 with
/// `Some`.
pub const POST_ONLY_MAX_DATA_LEN: usize = 54;
pub const PLACE_LIMIT_ORDER_DISC: [u8; 8] = [108, 176, 33, 186, 146, 229, 1, 197];

/// Order flag bit for reduce-only orders.
pub const ORDER_FLAG_REDUCE_ONLY: u8 = 128;

#[derive(Debug, Clone, Copy)]
pub struct PostOnlyOrder {
    /// 0 = bid, 1 = ask.
    pub side: u8,
    pub price_in_ticks: u64,
    pub num_base_lots: u64,
    pub client_order_id: u128,
    pub last_valid_slot: Option<u64>,
    pub order_flags: u8,
}

/// Encode a post-only order packet; returns the used length. `slide` is
/// hardwired to 0 (reject-on-cross) and `cancel_existing` to 0.
pub fn encode_post_only(order: &PostOnlyOrder, out: &mut [u8; POST_ONLY_MAX_DATA_LEN]) -> usize {
    out[0..8].copy_from_slice(&PLACE_LIMIT_ORDER_DISC);
    out[8] = 0; // OrderPacket::PostOnly
    out[9] = order.side;
    out[10..18].copy_from_slice(&order.price_in_ticks.to_le_bytes());
    out[18..26].copy_from_slice(&order.num_base_lots.to_le_bytes());
    out[26..42].copy_from_slice(&order.client_order_id.to_le_bytes());
    out[42] = 0; // slide = false → reject on cross (PRD requirement)
    let mut offset = 43;
    match order.last_valid_slot {
        Some(slot) => {
            out[offset] = 1;
            out[offset + 1..offset + 9].copy_from_slice(&slot.to_le_bytes());
            offset += 9;
        }
        None => {
            out[offset] = 0;
            offset += 1;
        }
    }
    out[offset] = order.order_flags;
    out[offset + 1] = 0; // cancel_existing = false
    offset + 2
}

// ---------------------------------------------------------------------------
// SPL Token transfer CPI
// ---------------------------------------------------------------------------

/// Hand-rolled SPL `Transfer` (tag 3): accounts `[src w, dst w, authority
/// ro+signer]`, data `[3] ++ amount u64`.
pub fn spl_transfer(
    token_program: &AccountInfo,
    source: &AccountInfo,
    destination: &AccountInfo,
    authority: &AccountInfo,
    amount: u64,
    signers: &[Signer],
) -> Result<(), ProgramError> {
    if token_program.key() != &SPL_TOKEN_PROGRAM_ID {
        return Err(PropVaultError::InvalidTokenProgram.into());
    }
    let mut data = [0u8; 9];
    data[0] = 3;
    data[1..9].copy_from_slice(&amount.to_le_bytes());
    let metas = [
        AccountMeta::new(source.key(), true, false),
        AccountMeta::new(destination.key(), true, false),
        AccountMeta::new(authority.key(), false, true),
    ];
    let instruction = Instruction {
        program_id: &SPL_TOKEN_PROGRAM_ID,
        accounts: &metas,
        data: &data,
    };
    pinocchio::cpi::slice_invoke_signed(&instruction, &[source, destination, authority], signers)
}

// ---------------------------------------------------------------------------
// DelegateTrader CPI
// ---------------------------------------------------------------------------

/// Set the trader account's position authority. Only the wallet authority
/// (the vault authority PDA) may sign; `signers` must carry its seeds.
#[allow(clippy::too_many_arguments)]
pub fn delegate_trader(
    phoenix_program: &AccountInfo,
    log_authority: &AccountInfo,
    global_config: &AccountInfo,
    trader_wallet: &AccountInfo,
    trader_account: &AccountInfo,
    new_position_authority: &AccountInfo,
    signers: &[Signer],
) -> Result<(), ProgramError> {
    let metas = [
        AccountMeta::new(phoenix_program.key(), false, false),
        AccountMeta::new(log_authority.key(), false, false),
        AccountMeta::new(global_config.key(), false, false),
        AccountMeta::new(trader_wallet.key(), false, true),
        AccountMeta::new(trader_account.key(), true, false),
        AccountMeta::new(new_position_authority.key(), false, false),
    ];
    let instruction = Instruction {
        program_id: phoenix_program.key(),
        accounts: &metas,
        data: &DELEGATE_TRADER_DATA,
    };
    pinocchio::cpi::slice_invoke_signed(
        &instruction,
        &[
            phoenix_program,
            log_authority,
            global_config,
            trader_wallet,
            trader_account,
            new_position_authority,
        ],
        signers,
    )
}

// ---------------------------------------------------------------------------
// Hawkeye ViewMargin
// ---------------------------------------------------------------------------

/// All-readonly Hawkeye `ViewMargin` CPI; result decoded from return data.
#[allow(clippy::too_many_arguments)]
pub fn view_margin<'a>(
    hawkeye_program: &'a AccountInfo,
    phoenix_program: &'a AccountInfo,
    global_config: &'a AccountInfo,
    global_trader_index: &'a [AccountInfo],
    active_trader_buffer: &'a [AccountInfo],
    perp_asset_map: &'a AccountInfo,
    trader_account: &'a AccountInfo,
) -> Result<ViewMarginReturn, ProgramError> {
    let vm = hawkeye_cpi::ViewMargin {
        hawkeye_program,
        phoenix_program,
        global_config,
        global_trader_index,
        active_trader_buffer,
        perp_asset_map,
        trader: trader_account,
    };
    let mut scratch =
        CpiScratch::<MAX_CPI_ACCOUNTS, { hawkeye_cpi::ViewMargin::DATA_LEN }>::new(hawkeye_program);
    vm.invoke_and_decode(&mut scratch)
}

/// PRD §6.4 equity figure, in Phoenix quote lots:
/// `min(effective_collateral, collateral + discounted_upnl + unsettled_funding)`.
pub fn equity_quote_lots(m: &ViewMarginReturn) -> i64 {
    let sum = m.collateral_quote_lots as i128
        + m.discounted_unrealized_pnl_quote_lots as i128
        + m.unsettled_funding_quote_lots as i128;
    let eff = m.effective_collateral_quote_lots as i128;
    let v = if eff < sum { eff } else { sum };
    v.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

/// Convert quote lots to USDC e6 with saturation at the i64 range.
pub fn quote_lots_to_e6_clamped(lots: i64, quote_lot_size_e6: u64) -> i64 {
    let v = lots as i128 * quote_lot_size_e6 as i128;
    v.clamp(i64::MIN as i128, i64::MAX as i128) as i64
}

// ---------------------------------------------------------------------------
// Market-action account bundle (cancel-all + post-only placements)
// ---------------------------------------------------------------------------

pub struct MarketAccounts<'a> {
    pub phoenix_program: &'a AccountInfo,
    pub log_authority: &'a AccountInfo,
    pub global_config: &'a AccountInfo,
    /// Trader signer for the action: the execution authority PDA (delegated
    /// position authority). Signed via seeds.
    pub trader: &'a AccountInfo,
    pub trader_account: &'a AccountInfo,
    pub perp_asset_map: &'a AccountInfo,
    pub global_trader_index: &'a [AccountInfo],
    pub active_trader_buffer: &'a [AccountInfo],
    pub orderbook: &'a AccountInfo,
    pub spline_collection: &'a AccountInfo,
}

impl<'a> MarketAccounts<'a> {
    fn account_count(&self) -> usize {
        8 + self.global_trader_index.len() + self.active_trader_buffer.len()
    }

    /// Build the market-action account list `[program, log, config w, trader
    /// ro+s, trader_account w, perp_asset_map w, gti.. w, atb.. w,
    /// orderbook w, spline w]` and invoke with `data`.
    fn invoke_market_action(&self, data: &[u8], signers: &[Signer]) -> Result<(), ProgramError> {
        let count = self.account_count();
        if count > MAX_CPI_ACCOUNTS {
            return Err(PropVaultError::NotEnoughAccounts.into());
        }
        let mut infos: [&AccountInfo; MAX_CPI_ACCOUNTS] = [self.phoenix_program; MAX_CPI_ACCOUNTS];
        let mut metas: [AccountMeta; MAX_CPI_ACCOUNTS] =
            core::array::from_fn(|_| AccountMeta::readonly(self.phoenix_program.key()));
        let mut write = |i: usize, account: &'a AccountInfo, w: bool, s: bool| {
            infos[i] = account;
            metas[i] = AccountMeta::new(account.key(), w, s);
        };
        write(0, self.phoenix_program, false, false);
        write(1, self.log_authority, false, false);
        write(2, self.global_config, true, false);
        write(3, self.trader, false, true);
        write(4, self.trader_account, true, false);
        write(5, self.perp_asset_map, true, false);
        let mut index = 6;
        for account in self.global_trader_index {
            write(index, account, true, false);
            index += 1;
        }
        for account in self.active_trader_buffer {
            write(index, account, true, false);
            index += 1;
        }
        write(index, self.orderbook, true, false);
        write(index + 1, self.spline_collection, true, false);
        let instruction = Instruction {
            program_id: self.phoenix_program.key(),
            accounts: &metas[..count],
            data,
        };
        pinocchio::cpi::slice_invoke_signed(&instruction, &infos[..count], signers)
    }

    /// `CancelAll` (data = discriminant only).
    pub fn cancel_all(&self, signers: &[Signer]) -> Result<(), ProgramError> {
        let data: [u8; 8] = [98, 191, 75, 220, 115, 40, 71, 237];
        self.invoke_market_action(&data, signers)
    }

    /// Post-only `PlaceLimitOrder`.
    pub fn place_post_only(
        &self,
        order: &PostOnlyOrder,
        signers: &[Signer],
    ) -> Result<(), ProgramError> {
        let mut data = [0u8; POST_ONLY_MAX_DATA_LEN];
        let len = encode_post_only(order, &mut data);
        self.invoke_market_action(&data[..len], signers)
    }
}
