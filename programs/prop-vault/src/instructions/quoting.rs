//! Quoting path (PRD §5/§6.5): ReplaceQuotePair, CancelAll,
//! PlaceReduceOnlyOrder, AcknowledgeFillState.
//!
//! SIMPLIFICATION (v0, documented loudly): the `bid_price_ticks` /
//! `ask_price_ticks` fields of `QuoteProposal` carry prices in **USDC e6 per
//! base unit**, not ticks. The program converts to ticks on-chain with
//! `ticks = price_e6 / (tick_size_in_quote_lots_per_base_lot *
//! lot_notional_divisor * quote_lot_size_e6)` — the inverse of the identity
//! `price_e6 = ticks * tick_size * lots_per_unit * quote_lot_size_e6`; SOL
//! sanity anchor: $150 → 150_000_000 e6 / (10 * 100 * 1) = 150_000 ticks —
//! and rejects any price that does not divide exactly; the strategy
//! pre-rounds.
//!
//! This keeps the oracle-deviation check and the risk engine in e6 units
//! without a second on-chain conversion.

use pinocchio::account_info::AccountInfo;
use pinocchio::instruction::Signer;
use pinocchio::program_error::ProgramError;
use pinocchio::pubkey::find_program_address;
use pinocchio::seeds;
use pinocchio::sysvars::clock::Clock;
use pinocchio::sysvars::Sysvar;
use pinocchio::ProgramResult;
use shared_types::{
    u128_from_le, PlaceReduceOnlyArgs, QuoteMode, QuoteProposal, VaultConfig, VaultState,
    HALT_MARGIN, SEED_EXECUTION_AUTHORITY,
};

use crate::error::PropVaultError;
use crate::phoenix::{
    split_arena_tail, trader_base_lots, view_margin, GlobalConfigKeys, MarketAccounts,
    OrderbookView, PostOnlyOrder, ORDER_FLAG_REDUCE_ONLY,
};
use crate::state::{load_config, parse_args, require_key, require_signer,
    verify_execution_authority, write_pod};

/// Pure tick conversion (host-tested). Errors if the price is zero, the
/// denominator is zero/overflowing, or the price does not divide exactly.
pub fn price_e6_to_ticks(
    price_e6: u64,
    tick_size_in_quote_lots_per_base_lot: u64,
    lot_notional_divisor: u64,
    quote_lot_size_e6: u64,
) -> Result<u64, PropVaultError> {
    let denom = (tick_size_in_quote_lots_per_base_lot as u128)
        .checked_mul(lot_notional_divisor as u128)
        .and_then(|v| v.checked_mul(quote_lot_size_e6 as u128))
        .ok_or(PropVaultError::MathOverflow)?;
    if denom == 0 || price_e6 == 0 {
        return Err(PropVaultError::PriceNotTickAligned);
    }
    let price = price_e6 as u128;
    if !price.is_multiple_of(denom) {
        return Err(PropVaultError::PriceNotTickAligned);
    }
    let ticks = price / denom;
    if ticks == 0 {
        return Err(PropVaultError::PriceNotTickAligned);
    }
    u64::try_from(ticks).map_err(|_| PropVaultError::MathOverflow)
}

/// Notional (USDC e6) of `lots` base lots at `price_e6` per base unit.
pub fn lots_notional_e6(
    lots: i64,
    price_e6: u64,
    lot_notional_divisor: u64,
) -> Result<i128, PropVaultError> {
    if lot_notional_divisor == 0 {
        return Err(PropVaultError::InvalidLotConfig);
    }
    let n = (lots as i128)
        .checked_mul(price_e6 as i128)
        .ok_or(PropVaultError::MathOverflow)?;
    Ok(n / lot_notional_divisor as i128)
}

/// Fallback initial-margin rate assumed when the vault is flat and the
/// venue's schedule cannot be implied from the Hawkeye snapshot (bps of
/// notional; 2000 = 5x max leverage — conservative for v0 research).
pub const FALLBACK_INITIAL_MARGIN_BPS: u16 = 2_000;
/// Fallback maintenance rate (informational to the risk engine).
pub const FALLBACK_MAINTENANCE_MARGIN_BPS: u16 = 1_000;

/// Imply a margin rate (bps of notional) from a Hawkeye absolute requirement
/// and the current gross position notional, ceiling rounding (conservative).
/// Falls back when flat or when the venue reports a zero requirement.
pub fn implied_margin_bps(margin_e6: u128, gross_notional_e6: u128, fallback_bps: u16) -> u16 {
    if gross_notional_e6 == 0 || margin_e6 == 0 {
        return fallback_bps;
    }
    let bps = margin_e6
        .saturating_mul(10_000)
        .div_ceil(gross_notional_e6);
    u16::try_from(bps).unwrap_or(u16::MAX)
}

/// Market-action account block shared by ReplaceQuotePair / CancelAll /
/// PlaceReduceOnlyOrder starting at `start`:
/// `[phoenix_program, log_authority, phoenix_global_config w,
///   execution_authority, trader_account w, perp_asset_map w, orderbook w,
///   spline_collection w, gti.. w, atb.. w]`.
struct MarketBlock<'a> {
    phoenix_program: &'a AccountInfo,
    log_authority: &'a AccountInfo,
    phoenix_global_config: &'a AccountInfo,
    execution_authority: &'a AccountInfo,
    trader_account: &'a AccountInfo,
    perp_asset_map: &'a AccountInfo,
    orderbook: &'a AccountInfo,
    spline_collection: &'a AccountInfo,
    gti: &'a [AccountInfo],
    atb: &'a [AccountInfo],
    orderbook_view: OrderbookView,
}

impl<'a> MarketBlock<'a> {
    fn load(
        accounts: &'a [AccountInfo],
        start: usize,
        cfg: &VaultConfig,
        config_key: &pinocchio::pubkey::Pubkey,
    ) -> Result<Self, ProgramError> {
        if accounts.len() < start + 8 {
            return Err(PropVaultError::NotEnoughAccounts.into());
        }
        let phoenix_program = &accounts[start];
        let log_authority = &accounts[start + 1];
        let phoenix_global_config = &accounts[start + 2];
        let execution_authority = &accounts[start + 3];
        let trader_account = &accounts[start + 4];
        let perp_asset_map = &accounts[start + 5];
        let orderbook = &accounts[start + 6];
        let spline_collection = &accounts[start + 7];

        require_key(
            phoenix_program,
            &cfg.phoenix_program,
            PropVaultError::InvalidPhoenixProgram,
        )?;
        verify_execution_authority(
            execution_authority,
            config_key,
            cfg.execution_authority_bump,
        )?;
        require_key(
            trader_account,
            &cfg.phoenix_trader,
            PropVaultError::InvalidTraderAccount,
        )?;
        require_key(
            orderbook,
            &cfg.phoenix_market,
            PropVaultError::InvalidMarketAccount,
        )?;
        let orderbook_view = OrderbookView::load(orderbook, &cfg.phoenix_program)?;
        // Spline collection PDA: ["spline", market] vs Phoenix.
        let (expected_spline, _) = find_program_address(
            &[b"spline", orderbook.key().as_ref()],
            phoenix_program.key(),
        );
        require_key(
            spline_collection,
            &expected_spline,
            PropVaultError::InvalidPhoenixAccountGroup,
        )?;
        let gc = GlobalConfigKeys::load(phoenix_global_config, &cfg.phoenix_program)?;
        require_key(
            perp_asset_map,
            &gc.perp_asset_map,
            PropVaultError::InvalidPhoenixAccountGroup,
        )?;
        let (gti, atb) = split_arena_tail(accounts, start + 8, &gc)?;

        Ok(Self {
            phoenix_program,
            log_authority,
            phoenix_global_config,
            execution_authority,
            trader_account,
            perp_asset_map,
            orderbook,
            spline_collection,
            gti,
            atb,
            orderbook_view,
        })
    }

    fn market_accounts(&self) -> MarketAccounts<'a> {
        MarketAccounts {
            phoenix_program: self.phoenix_program,
            log_authority: self.log_authority,
            global_config: self.phoenix_global_config,
            trader: self.execution_authority,
            trader_account: self.trader_account,
            perp_asset_map: self.perp_asset_map,
            global_trader_index: self.gti,
            active_trader_buffer: self.atb,
            orderbook: self.orderbook,
            spline_collection: self.spline_collection,
        }
    }

    fn inventory_base_lots(&self) -> Result<i64, ProgramError> {
        trader_base_lots(self.trader_account, u64::from(self.orderbook_view.asset_id))
    }
}

pub fn replace_quote_pair(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let proposal: QuoteProposal = parse_args(data)?;
    if accounts.len() < 12 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let strategy_signer = &accounts[0];
    let config = &accounts[1];
    let doppler_feed = &accounts[2];
    let hawkeye_program = &accounts[3];

    let mut cfg = load_config(config)?;

    // (1) state must allow risk increase.
    let state = VaultState::from_u8(cfg.state).ok_or(PropVaultError::InvalidVaultState)?;
    if !state.allows_risk_increase() {
        return Err(PropVaultError::QuotingNotAllowed.into());
    }

    // (2) strategy signer authenticates the proposal.
    require_signer(strategy_signer, PropVaultError::UnauthorizedStrategySigner)?;
    require_key(
        strategy_signer,
        &cfg.strategy_signer,
        PropVaultError::UnauthorizedStrategySigner,
    )?;

    // (3) monotonic anti-replay.
    if proposal.sequence <= cfg.last_proposal_sequence {
        return Err(PropVaultError::SequenceNotAdvanced.into());
    }

    // (4) proposal liveness window.
    let clock = Clock::get()?;
    if clock.slot > proposal.valid_until_slot {
        return Err(PropVaultError::ProposalExpired.into());
    }
    if proposal.valid_until_slot - clock.slot > u64::from(cfg.risk.max_quote_age_slots) {
        return Err(PropVaultError::ProposalTooLongLived.into());
    }

    // (5) market binding.
    if proposal.market != cfg.phoenix_market {
        return Err(PropVaultError::MarketMismatch.into());
    }

    // (6) oracle guard (risk-increasing rules, PRD §8.4).
    require_key(doppler_feed, &cfg.doppler_feed, PropVaultError::InvalidDopplerFeed)?;
    if !doppler_feed.is_owned_by(&cfg.doppler_program) {
        return Err(PropVaultError::InvalidDopplerFeed.into());
    }
    let oracle = {
        let feed = doppler_feed.try_borrow_data()?;
        doppler_types::MmOracle::read(&feed).ok_or(PropVaultError::InvalidDopplerFeed)?
    };
    let guard = doppler_types::OracleGuardConfig {
        max_age_slots: cfg.risk.max_oracle_age_slots,
        max_confidence_bps: cfg.risk.max_oracle_confidence_bps,
        max_quote_deviation_bps: cfg.risk.max_quote_deviation_bps,
    };
    let now_ms = clock
        .unix_timestamp
        .checked_mul(1000)
        .ok_or(PropVaultError::MathOverflow)?;
    doppler_types::check_risk_increasing(
        &oracle,
        cfg.last_consumed_oracle_sequence,
        proposal.oracle_sequence,
        now_ms,
        &guard,
    )
    .map_err(PropVaultError::from)?;

    // (7) mode and side sanity. v0 SIMPLIFICATION: proposal prices are e6.
    let mode = QuoteMode::from_u8(proposal.mode).ok_or(PropVaultError::InvalidQuoteMode)?;
    let bid_price_e6 = proposal.bid_price_ticks;
    let ask_price_e6 = proposal.ask_price_ticks;
    if mode.wants_bid() && (bid_price_e6 == 0 || proposal.bid_base_lots == 0) {
        return Err(PropVaultError::ZeroAmount.into());
    }
    if mode.wants_ask() && (ask_price_e6 == 0 || proposal.ask_base_lots == 0) {
        return Err(PropVaultError::ZeroAmount.into());
    }
    if mode.wants_bid() && mode.wants_ask() && bid_price_e6 >= ask_price_e6 {
        return Err(PropVaultError::CrossedQuotes.into());
    }
    // (8) post-only is guaranteed by construction: the placement below emits
    //     OrderPacket tag 0 with slide = 0 (reject on cross).

    // Market account block (validates phoenix accounts + reads tick size).
    let block = MarketBlock::load(accounts, 4, &cfg, config.key())?;
    let hawkeye = hawkeye_program;
    require_key(hawkeye, &cfg.hawkeye_program, PropVaultError::InvalidHawkeyeProgram)?;

    // (9) e6 → ticks with exact divisibility, then oracle deviation bound.
    let tick_size = block.orderbook_view.tick_size_in_quote_lots_per_base_lot;
    let mut bid_ticks = 0u64;
    let mut ask_ticks = 0u64;
    if mode.wants_bid() {
        bid_ticks = price_e6_to_ticks(
            bid_price_e6,
            tick_size,
            cfg.lot_notional_divisor,
            cfg.quote_lot_size_e6,
        )
        .map_err(ProgramError::from)?;
        doppler_types::check_quote_deviation(
            bid_price_e6,
            oracle.payload.price_e6,
            cfg.risk.max_quote_deviation_bps,
        )
        .map_err(PropVaultError::from)?;
    }
    if mode.wants_ask() {
        ask_ticks = price_e6_to_ticks(
            ask_price_e6,
            tick_size,
            cfg.lot_notional_divisor,
            cfg.quote_lot_size_e6,
        )
        .map_err(ProgramError::from)?;
        doppler_types::check_quote_deviation(
            ask_price_e6,
            oracle.payload.price_e6,
            cfg.risk.max_quote_deviation_bps,
        )
        .map_err(PropVaultError::from)?;
    }

    // (10) inventory from the trader position map.
    let inventory = block.inventory_base_lots()?;
    let inventory_notional =
        lots_notional_e6(inventory, oracle.payload.price_e6, cfg.lot_notional_divisor)
            .map_err(ProgramError::from)?;

    // (11) live margin via Hawkeye; §9.13: any tier above Safe rejects here
    // (the durable state transition is persisted by AcknowledgeFillState).
    let margin = view_margin(
        hawkeye,
        block.phoenix_program,
        block.phoenix_global_config,
        block.gti,
        block.atb,
        block.perp_asset_map,
        block.trader_account,
    )?;
    if margin.risk_tier != 0 || margin.is_liquidatable != 0 {
        return Err(PropVaultError::MarginAtRisk.into());
    }
    let free_collateral_e6 =
        margin.free_collateral_quote_lots as i128 * cfg.quote_lot_size_e6 as i128;

    // (12)–(13) position/order/margin/drawdown limits in the risk engine.
    let nav = u128_from_le(&cfg.last_nav_e6);
    let opening = u128_from_le(&cfg.epoch_opening_nav_e6);
    let drawdown = vault_math::drawdown_bps(opening, nav);
    let position = risk_engine::PositionSnapshot {
        inventory_base_lots: inventory,
        inventory_notional_e6: inventory_notional,
        free_collateral_e6,
        nav_e6: nav,
        epoch_drawdown_bps: drawdown,
    };
    // Margin schedule (bps of notional) implied from the Hawkeye absolute
    // requirements; conservative fallback when flat (documented in the ABI).
    let gross_now = inventory_notional.unsigned_abs();
    let initial_margin_e6 =
        u128::from(margin.initial_margin_quote_lots) * u128::from(cfg.quote_lot_size_e6);
    let maintenance_margin_e6 =
        u128::from(margin.maintenance_margin_quote_lots) * u128::from(cfg.quote_lot_size_e6);
    let margin_params = risk_engine::MarginParams {
        initial_margin_bps: implied_margin_bps(
            initial_margin_e6,
            gross_now,
            FALLBACK_INITIAL_MARGIN_BPS,
        ),
        maintenance_margin_bps: implied_margin_bps(
            maintenance_margin_e6,
            gross_now,
            FALLBACK_MAINTENANCE_MARGIN_BPS,
        ),
    };
    let inputs = risk_engine::QuoteCheckInputs {
        proposal_bid_price_e6: bid_price_e6,
        proposal_bid_lots: proposal.bid_base_lots,
        proposal_ask_price_e6: ask_price_e6,
        proposal_ask_lots: proposal.ask_base_lots,
        mode,
        lot_notional_divisor: cfg.lot_notional_divisor,
        reference_price_e6: oracle.payload.price_e6,
        position: &position,
        risk: &cfg.risk,
        margin: &margin_params,
    };
    risk_engine::check_replace_quote_pair(&inputs)
        .map_err(|v| ProgramError::from(PropVaultError::from(v)))?;

    // (14) all halt flags must be clear.
    if cfg.halt_flags != 0 {
        return Err(PropVaultError::HaltFlagsSet.into());
    }

    // -- execute: cancel resting quotes, then post the wanted sides ---------
    let bump_seed = [cfg.execution_authority_bump];
    let ea_seeds = seeds!(
        SEED_EXECUTION_AUTHORITY,
        config.key().as_ref(),
        &bump_seed
    );
    let signer = [Signer::from(&ea_seeds)];
    let market = block.market_accounts();
    market.cancel_all(&signer)?;
    if mode.wants_bid() {
        market.place_post_only(
            &PostOnlyOrder {
                side: 0,
                price_in_ticks: bid_ticks,
                num_base_lots: proposal.bid_base_lots,
                client_order_id: u128::from(proposal.sequence),
                last_valid_slot: Some(proposal.valid_until_slot),
                order_flags: 0,
            },
            &signer,
        )?;
    }
    if mode.wants_ask() {
        market.place_post_only(
            &PostOnlyOrder {
                side: 1,
                price_in_ticks: ask_ticks,
                num_base_lots: proposal.ask_base_lots,
                client_order_id: u128::from(proposal.sequence),
                last_valid_slot: Some(proposal.valid_until_slot),
                order_flags: 0,
            },
            &signer,
        )?;
    }

    cfg.last_proposal_sequence = proposal.sequence;
    cfg.last_consumed_oracle_sequence = oracle.sequence;
    cfg.last_quote_slot = clock.slot;
    write_pod(config, &cfg)
}

/// CancelAll: strategy signer OR guardian OR admin, in ANY state, and never
/// gated on the oracle (stale-oracle safety, PRD §8.4).
pub fn cancel_all(accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < 10 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let signer_account = &accounts[0];
    let config = &accounts[1];
    let cfg = load_config(config)?;
    require_signer(signer_account, PropVaultError::MissingSignature)?;
    let key = signer_account.key();
    if key != &cfg.strategy_signer && key != &cfg.guardian && key != &cfg.admin {
        return Err(PropVaultError::UnauthorizedStrategySigner.into());
    }
    let block = MarketBlock::load(accounts, 2, &cfg, config.key())?;
    let bump_seed = [cfg.execution_authority_bump];
    let ea_seeds = seeds!(
        SEED_EXECUTION_AUTHORITY,
        config.key().as_ref(),
        &bump_seed
    );
    let signer = [Signer::from(&ea_seeds)];
    block.market_accounts().cancel_all(&signer)
}

/// Post-only reduce-only order. Strategy signer; allowed in
/// Active/Wide/ReduceOnly, and in Halted when the admin co-signs (account 1).
/// Never gated on the oracle (risk-reducing).
pub fn place_reduce_only(accounts: &[AccountInfo], data: &[u8]) -> ProgramResult {
    let args: PlaceReduceOnlyArgs = parse_args(data)?;
    if accounts.len() < 11 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let strategy_signer = &accounts[0];
    let co_signer = &accounts[1];
    let config = &accounts[2];
    let cfg = load_config(config)?;
    require_signer(strategy_signer, PropVaultError::UnauthorizedStrategySigner)?;
    require_key(
        strategy_signer,
        &cfg.strategy_signer,
        PropVaultError::UnauthorizedStrategySigner,
    )?;
    match VaultState::from_u8(cfg.state) {
        Some(VaultState::Active) | Some(VaultState::Wide) | Some(VaultState::ReduceOnly) => {}
        Some(VaultState::Halted) => {
            // Halted requires an admin co-signature.
            if !co_signer.is_signer() || co_signer.key() != &cfg.admin {
                return Err(PropVaultError::CoSignerRequired.into());
            }
        }
        _ => return Err(PropVaultError::InvalidVaultState.into()),
    }
    if args.price_ticks == 0 || args.base_lots == 0 {
        return Err(PropVaultError::ZeroAmount.into());
    }
    if args.side > 1 {
        return Err(PropVaultError::InvalidArgs.into());
    }

    let block = MarketBlock::load(accounts, 3, &cfg, config.key())?;
    let inventory = block.inventory_base_lots()?;
    if inventory == 0 {
        return Err(PropVaultError::NoInventory.into());
    }
    // Long inventory is reduced by an ask (side 1); short by a bid (side 0).
    let required_side = if inventory > 0 { 1 } else { 0 };
    if args.side != required_side {
        return Err(PropVaultError::WrongReduceSide.into());
    }
    if u128::from(args.base_lots) > inventory.unsigned_abs() as u128 {
        return Err(PropVaultError::ReduceSizeExceedsInventory.into());
    }

    let bump_seed = [cfg.execution_authority_bump];
    let ea_seeds = seeds!(
        SEED_EXECUTION_AUTHORITY,
        config.key().as_ref(),
        &bump_seed
    );
    let signer = [Signer::from(&ea_seeds)];
    block.market_accounts().place_post_only(
        &PostOnlyOrder {
            side: args.side,
            price_in_ticks: args.price_ticks,
            num_base_lots: args.base_lots,
            client_order_id: u128::from(cfg.last_proposal_sequence),
            last_valid_slot: None,
            order_flags: ORDER_FLAG_REDUCE_ONLY,
        },
        &signer,
    )
}

/// Refresh margin-driven state transitions. Only ever tightens: loosening
/// requires an explicit admin `Resume`.
pub fn acknowledge_fill_state(accounts: &[AccountInfo]) -> ProgramResult {
    if accounts.len() < 8 {
        return Err(PropVaultError::NotEnoughAccounts.into());
    }
    let strategy_signer = &accounts[0];
    let config = &accounts[1];
    let phoenix_program = &accounts[2];
    let hawkeye_program = &accounts[3];
    let phoenix_global_config = &accounts[4];
    let perp_asset_map = &accounts[5];
    let trader_account = &accounts[6];

    let mut cfg = load_config(config)?;
    require_signer(strategy_signer, PropVaultError::UnauthorizedStrategySigner)?;
    require_key(
        strategy_signer,
        &cfg.strategy_signer,
        PropVaultError::UnauthorizedStrategySigner,
    )?;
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
    let (gti, atb) = split_arena_tail(accounts, 7, &gc)?;

    let margin = view_margin(
        hawkeye_program,
        phoenix_program,
        phoenix_global_config,
        gti,
        atb,
        perp_asset_map,
        trader_account,
    )?;

    let state = VaultState::from_u8(cfg.state).ok_or(PropVaultError::InvalidVaultState)?;
    if margin.risk_tier >= 3 || margin.is_liquidatable != 0 {
        // Liquidatable and worse: stop quoting entirely.
        if matches!(
            state,
            VaultState::Active | VaultState::Wide | VaultState::ReduceOnly
        ) {
            cfg.state = VaultState::Halted as u8;
        }
        cfg.halt_flags |= HALT_MARGIN;
    } else if margin.risk_tier >= 1 {
        // AtRisk / Cancellable: reduce-only.
        if matches!(state, VaultState::Active | VaultState::Wide) {
            cfg.state = VaultState::ReduceOnly as u8;
        }
        cfg.halt_flags |= HALT_MARGIN;
    }
    write_pod(config, &cfg)
}
