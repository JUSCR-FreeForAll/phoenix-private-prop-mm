//! Host-side unit tests: wire formats, seed layouts, parsers and pure math.
//!
//! PDA math uses `solana-pubkey` because pinocchio's derivation only works on
//! the SBF target; the tests lock the *seed layouts* the program feeds into
//! `find_program_address`/`create_program_address` on-chain.

use bytemuck::Zeroable;
use phoenix_rise_ix::constants::compute_discriminant;
use phoenix_rise_ix::hawkeye::ViewMarginReturn;
use prop_vault::error::PropVaultError;
use prop_vault::instructions::quoting::{implied_margin_bps, lots_notional_e6, price_e6_to_ticks};
use prop_vault::phoenix::{
    encode_post_only, equity_quote_lots, parse_trader_base_lots, quote_lots_to_e6_clamped,
    GlobalConfigKeys, OrderbookView, PostOnlyOrder, DELEGATE_TRADER_DATA,
    DISC_ACTIVE_TRADER_BUFFER, DISC_GLOBAL_CONFIGURATION, DISC_GLOBAL_TRADER_INDEX, DISC_TRADER,
    ORDER_FLAG_REDUCE_ONLY, PLACE_LIMIT_ORDER_DISC, POST_ONLY_MAX_DATA_LEN,
};
use prop_vault::state::{parse_args, parse_token_account};
use shared_types::{
    u128_to_le, CreateBatchArgs, InitializeVaultArgs, MovePhoenixFundsArgs, OpenEpochArgs,
    PlaceReduceOnlyArgs, QuoteProposal, RiskConfig, SetKeyArgs, SettleBatchArgs, SyncNavArgs,
    SEED_BATCH, SEED_CONFIG, SEED_EPOCH, SEED_EXECUTION_AUTHORITY, SEED_VAULT_AUTHORITY,
};
use solana_pubkey::Pubkey;

const PROGRAM_ID: Pubkey = Pubkey::new_from_array(prop_vault::ID);

// ---------------------------------------------------------------------------
// Instruction-data round-trips (strict length + byte identity)
// ---------------------------------------------------------------------------

fn roundtrip<T: bytemuck::Pod + core::fmt::Debug + PartialEq + Copy>(value: T) {
    let bytes = bytemuck::bytes_of(&value);
    let parsed: T = parse_args(bytes).expect("exact-length parse");
    assert_eq!(parsed, value);
    // one byte short and one byte long must both be rejected
    assert!(parse_args::<T>(&bytes[..bytes.len() - 1]).is_err());
    let mut long = bytes.to_vec();
    long.push(0);
    assert!(parse_args::<T>(&long).is_err());
}

// Pod structs in shared-types don't all derive PartialEq; compare bytes.
fn roundtrip_bytes<T: bytemuck::Pod + Copy>(value: T) {
    let bytes = bytemuck::bytes_of(&value).to_vec();
    let parsed: T = parse_args(&bytes).expect("exact-length parse");
    assert_eq!(bytemuck::bytes_of(&parsed), bytes.as_slice());
    assert!(parse_args::<T>(&bytes[..bytes.len() - 1]).is_err());
    let mut long = bytes.clone();
    long.push(0);
    assert!(parse_args::<T>(&long).is_err());
}

#[test]
fn arg_structs_roundtrip() {
    let mut risk = RiskConfig::research_defaults();
    risk.max_quote_age_slots = 77;
    roundtrip(risk);

    roundtrip_bytes(InitializeVaultArgs {
        risk,
        share_scale: shared_types::SHARE_SCALE,
        quote_lot_size_e6: 1,
        lot_notional_divisor: 100,
        portfolio_index: 0,
        subaccount_index: 0,
        _pad: [0; 6],
    });
    roundtrip_bytes(SetKeyArgs { new_key: [7u8; 32] });
    roundtrip_bytes(OpenEpochArgs {
        epoch: 1,
        end_slot: 12_345,
    });
    roundtrip_bytes(CreateBatchArgs {
        epoch: 1,
        batch_id: 42,
        amount_e6: 5_000_000,
        shares: u128_to_le(123_456_789_000),
        receipt_root: [9u8; 32],
    });
    roundtrip_bytes(SettleBatchArgs {
        epoch: 1,
        batch_id: 42,
        settled_signature_hash: [3u8; 32],
    });
    roundtrip_bytes(SyncNavArgs {
        phoenix_equity_e6: -1_234_567,
        positive_pnl_haircut_bps: 250,
        _pad: [0; 6],
    });
    roundtrip_bytes(MovePhoenixFundsArgs {
        amount_e6: 987_654_321,
    });
    roundtrip_bytes(PlaceReduceOnlyArgs {
        price_ticks: 150_000,
        base_lots: 10,
        side: 1,
        _pad: [0; 7],
    });
    let proposal = QuoteProposal {
        market: [4u8; 32],
        sequence: 9,
        valid_until_slot: 100,
        bid_price_ticks: 149_000_000,
        bid_base_lots: 10,
        ask_price_ticks: 151_000_000,
        ask_base_lots: 10,
        oracle_sequence: 5,
        mode: 0,
        _pad0: [0; 7],
        state_hash: [1u8; 32],
    };
    assert_eq!(core::mem::size_of::<QuoteProposal>(), 128);
    roundtrip(proposal);
}

// ---------------------------------------------------------------------------
// PDA seed layouts
// ---------------------------------------------------------------------------

#[test]
fn pda_seed_layouts_are_stable_and_distinct() {
    let (config, _) = Pubkey::find_program_address(&[SEED_CONFIG], &PROGRAM_ID);
    let (va, _) =
        Pubkey::find_program_address(&[SEED_VAULT_AUTHORITY, config.as_ref()], &PROGRAM_ID);
    let (ea, _) =
        Pubkey::find_program_address(&[SEED_EXECUTION_AUTHORITY, config.as_ref()], &PROGRAM_ID);
    assert_ne!(va, ea);

    // epoch = ["epoch", config, epoch_le]
    let e1 = Pubkey::find_program_address(
        &[SEED_EPOCH, config.as_ref(), &1u64.to_le_bytes()],
        &PROGRAM_ID,
    )
    .0;
    let e2 = Pubkey::find_program_address(
        &[SEED_EPOCH, config.as_ref(), &2u64.to_le_bytes()],
        &PROGRAM_ID,
    )
    .0;
    assert_ne!(e1, e2);

    // batch = ["batch", config, epoch_le, batch_le, [kind]]
    let batch = |epoch: u64, id: u64, kind: u8| {
        Pubkey::find_program_address(
            &[
                SEED_BATCH,
                config.as_ref(),
                &epoch.to_le_bytes(),
                &id.to_le_bytes(),
                &[kind],
            ],
            &PROGRAM_ID,
        )
        .0
    };
    assert_ne!(batch(1, 1, 0), batch(1, 1, 1)); // kind byte separates namespaces
    assert_ne!(batch(1, 1, 0), batch(1, 2, 0));
    assert_ne!(batch(1, 1, 0), batch(2, 1, 0));

    // Phoenix trader PDA: ["trader", authority, [pda_index, subaccount_index]]
    // — the two index bytes are ONE seed (rise-cpi-notes.md).
    let phoenix = Pubkey::new_unique();
    let t00 = Pubkey::find_program_address(&[b"trader", va.as_ref(), &[0u8, 0u8]], &phoenix).0;
    let t01 = Pubkey::find_program_address(&[b"trader", va.as_ref(), &[0u8, 1u8]], &phoenix).0;
    assert_ne!(t00, t01);

    // Ember PDAs: [phoenix_program_id, b"state"] / [.., b"vault"] vs Ember.
    let ember = Pubkey::new_unique();
    let s = Pubkey::find_program_address(&[phoenix.as_ref(), b"state"], &ember).0;
    let v = Pubkey::find_program_address(&[phoenix.as_ref(), b"vault"], &ember).0;
    assert_ne!(s, v);
}

// ---------------------------------------------------------------------------
// Token-account parser
// ---------------------------------------------------------------------------

fn token_account_bytes(mint: [u8; 32], owner: [u8; 32], amount: u64, state: u8) -> Vec<u8> {
    let mut data = vec![0u8; 165];
    data[0..32].copy_from_slice(&mint);
    data[32..64].copy_from_slice(&owner);
    data[64..72].copy_from_slice(&amount.to_le_bytes());
    data[108] = state;
    data
}

#[test]
fn token_account_parser() {
    let mint = [5u8; 32];
    let owner = [6u8; 32];
    let data = token_account_bytes(mint, owner, 123_456, 1);
    let view = parse_token_account(&data).unwrap();
    assert_eq!(view.mint, mint);
    assert_eq!(view.owner, owner);
    assert_eq!(view.amount, 123_456);
    assert_eq!(view.state, 1);

    // uninitialized and frozen are rejected
    assert!(parse_token_account(&token_account_bytes(mint, owner, 1, 0)).is_err());
    assert!(parse_token_account(&token_account_bytes(mint, owner, 1, 2)).is_err());
    // short buffer rejected
    assert!(parse_token_account(&data[..164]).is_err());
}

// ---------------------------------------------------------------------------
// Tick conversion (corrected identity:
//   price_e6 = ticks * tick_size * lot_notional_divisor * quote_lot_size_e6)
// ---------------------------------------------------------------------------

#[test]
fn tick_conversion_sol_anchor() {
    // SOL fixture market: tick_size 10, 100 lots per SOL, quote lot = 1 atom.
    assert_eq!(price_e6_to_ticks(150_000_000, 10, 100, 1), Ok(150_000));
    // Round trip.
    assert_eq!(150_000u64 * 10 * 100, 150_000_000);
}

#[test]
fn tick_conversion_rejects_misaligned_and_degenerate() {
    // Not divisible by 10*100*1=1000.
    assert_eq!(
        price_e6_to_ticks(150_000_001, 10, 100, 1),
        Err(PropVaultError::PriceNotTickAligned)
    );
    assert_eq!(
        price_e6_to_ticks(999, 10, 100, 1),
        Err(PropVaultError::PriceNotTickAligned)
    );
    // Zero price / zero denominator components.
    assert_eq!(
        price_e6_to_ticks(0, 10, 100, 1),
        Err(PropVaultError::PriceNotTickAligned)
    );
    assert_eq!(
        price_e6_to_ticks(150_000_000, 0, 100, 1),
        Err(PropVaultError::PriceNotTickAligned)
    );
}

#[test]
fn lots_notional_matches_definition() {
    // 300 lots of SOL (3 SOL) at $150 = $450.
    assert_eq!(lots_notional_e6(300, 150_000_000, 100), Ok(450_000_000));
    assert_eq!(lots_notional_e6(-300, 150_000_000, 100), Ok(-450_000_000));
    assert_eq!(
        lots_notional_e6(1, 1, 0),
        Err(PropVaultError::InvalidLotConfig)
    );
}

// ---------------------------------------------------------------------------
// Post-only + delegate-trader wire formats (rise-cpi-notes.md layouts)
// ---------------------------------------------------------------------------

#[test]
fn discriminants_match_reference_crate() {
    assert_eq!(
        PLACE_LIMIT_ORDER_DISC,
        compute_discriminant("global:place_limit_order")
    );
    assert_eq!(
        DELEGATE_TRADER_DATA,
        compute_discriminant("global:delegate_trader")
    );
    assert_eq!(
        [98u8, 191, 75, 220, 115, 40, 71, 237],
        compute_discriminant("global:cancel_all")
    );
    assert_eq!(
        DISC_GLOBAL_CONFIGURATION,
        compute_discriminant("account:global_configuration")
    );
    assert_eq!(DISC_TRADER, compute_discriminant("account:trader"));
    assert_eq!(
        DISC_GLOBAL_TRADER_INDEX,
        compute_discriminant("account:global_trader_index")
    );
    assert_eq!(
        DISC_ACTIVE_TRADER_BUFFER,
        compute_discriminant("account:active_trader_buffer")
    );
}

#[test]
fn post_only_wire_format_54_bytes_exact() {
    // With Some(last_valid_slot): 54 bytes.
    let order = PostOnlyOrder {
        side: 0,
        price_in_ticks: 149_000,
        num_base_lots: 25,
        client_order_id: 7,
        last_valid_slot: Some(1_000_000),
        order_flags: 0,
    };
    let mut out = [0u8; POST_ONLY_MAX_DATA_LEN];
    let len = encode_post_only(&order, &mut out);
    assert_eq!(len, 54);

    let mut expected = Vec::new();
    expected.extend_from_slice(&compute_discriminant("global:place_limit_order"));
    expected.push(0); // OrderPacket::PostOnly
    expected.push(0); // side = bid
    expected.extend_from_slice(&149_000u64.to_le_bytes());
    expected.extend_from_slice(&25u64.to_le_bytes());
    expected.extend_from_slice(&7u128.to_le_bytes()); // client_order_id [u8;16]
    expected.push(0); // slide = false → reject on cross
    expected.push(1); // Option::Some
    expected.extend_from_slice(&1_000_000u64.to_le_bytes());
    expected.push(0); // order_flags
    expected.push(0); // cancel_existing
    assert_eq!(&out[..len], expected.as_slice());
}

#[test]
fn post_only_wire_format_46_bytes_exact() {
    // With None: 46 bytes; reduce-only flag set.
    let order = PostOnlyOrder {
        side: 1,
        price_in_ticks: 151_000,
        num_base_lots: 3,
        client_order_id: u128::MAX,
        last_valid_slot: None,
        order_flags: ORDER_FLAG_REDUCE_ONLY,
    };
    let mut out = [0u8; POST_ONLY_MAX_DATA_LEN];
    let len = encode_post_only(&order, &mut out);
    assert_eq!(len, 46);

    let mut expected = Vec::new();
    expected.extend_from_slice(&compute_discriminant("global:place_limit_order"));
    expected.push(0); // PostOnly
    expected.push(1); // side = ask
    expected.extend_from_slice(&151_000u64.to_le_bytes());
    expected.extend_from_slice(&3u64.to_le_bytes());
    expected.extend_from_slice(&u128::MAX.to_le_bytes());
    expected.push(0); // slide
    expected.push(0); // Option::None
    expected.push(128); // ReduceOnly
    expected.push(0); // cancel_existing
    assert_eq!(&out[..len], expected.as_slice());
}

#[test]
fn delegate_trader_data_is_disc_only() {
    assert_eq!(DELEGATE_TRADER_DATA.len(), 8);
    assert_eq!(
        DELEGATE_TRADER_DATA,
        compute_discriminant("global:delegate_trader")
    );
}

// ---------------------------------------------------------------------------
// Zero-copy account views
// ---------------------------------------------------------------------------

#[test]
fn global_config_key_offsets() {
    let mut data = vec![0u8; 776];
    data[0..8].copy_from_slice(&compute_discriminant("account:global_configuration"));
    let put = |data: &mut [u8], offset: usize, byte: u8| {
        data[offset..offset + 32].copy_from_slice(&[byte; 32]);
    };
    put(&mut data, 296, 1); // canonical mint
    put(&mut data, 328, 2); // global vault
    put(&mut data, 360, 3); // perp asset map
    put(&mut data, 392, 4); // gti header
    put(&mut data, 424, 5); // atb header
    put(&mut data, 472, 6); // withdraw queue
    let keys = GlobalConfigKeys::parse(&data).unwrap();
    assert_eq!(keys.canonical_mint, [1u8; 32]);
    assert_eq!(keys.global_vault, [2u8; 32]);
    assert_eq!(keys.perp_asset_map, [3u8; 32]);
    assert_eq!(keys.gti_header, [4u8; 32]);
    assert_eq!(keys.atb_header, [5u8; 32]);
    assert_eq!(keys.withdraw_queue, [6u8; 32]);

    // Wrong discriminant rejected.
    data[0] ^= 0xff;
    assert!(GlobalConfigKeys::parse(&data).is_err());
}

#[test]
fn orderbook_view_offsets() {
    let mut data = vec![0u8; 200];
    data[9] = 2; // base_lots_decimals (SOL fixture)
    data[32..36].copy_from_slice(&2u32.to_le_bytes()); // asset_id
    data[56..64].copy_from_slice(&10u64.to_le_bytes()); // tick size
    let view = OrderbookView::parse(&data).unwrap();
    assert_eq!(view.base_lots_decimals, 2);
    assert_eq!(view.asset_id, 2);
    assert_eq!(view.tick_size_in_quote_lots_per_base_lot, 10);
}

#[test]
fn trader_position_map_read() {
    // Header (240 bytes) + two entries of 40 bytes.
    let mut data = vec![0u8; 240 + 80];
    data[0..8].copy_from_slice(&compute_discriminant("account:trader"));
    data[224..232].copy_from_slice(&2u64.to_le_bytes()); // len
    data[232..240].copy_from_slice(&8u64.to_le_bytes()); // capacity
                                                         // entry 0: asset 1, +50 lots
    data[240..248].copy_from_slice(&1u64.to_le_bytes());
    data[248..256].copy_from_slice(&50i64.to_le_bytes());
    // entry 1: asset 2, -75 lots
    data[280..288].copy_from_slice(&2u64.to_le_bytes());
    data[288..296].copy_from_slice(&(-75i64).to_le_bytes());

    assert_eq!(parse_trader_base_lots(&data, 1), Ok(50));
    assert_eq!(parse_trader_base_lots(&data, 2), Ok(-75));
    assert_eq!(parse_trader_base_lots(&data, 3), Ok(0)); // absent = flat
    data[0] ^= 1;
    assert!(parse_trader_base_lots(&data, 1).is_err());
}

#[test]
fn view_margin_return_layout_matches_notes() {
    // 112-byte repr(C): offsets pinned in rise-cpi-notes.md.
    assert_eq!(core::mem::size_of::<ViewMarginReturn>(), 112);
    let mut m = ViewMarginReturn::zeroed();
    m.magic = 0x1111_1111_1111_1111;
    m.risk_tier = 7;
    m.is_liquidatable = 1;
    m.collateral_quote_lots = -5;
    m.effective_collateral_quote_lots = 42;
    m.free_collateral_quote_lots = 43;
    m.unsettled_funding_quote_lots = -9;
    let b = bytemuck::bytes_of(&m);
    assert_eq!(&b[0..8], &0x1111_1111_1111_1111u64.to_le_bytes());
    assert_eq!(b[13], 7); // risk_tier
    assert_eq!(b[14], 1); // is_liquidatable
    assert_eq!(&b[16..24], &(-5i64).to_le_bytes()); // collateral
    assert_eq!(&b[24..32], &42i64.to_le_bytes()); // effective
    assert_eq!(&b[32..40], &43i64.to_le_bytes()); // free
    assert_eq!(&b[104..112], &(-9i64).to_le_bytes()); // unsettled funding
}

// ---------------------------------------------------------------------------
// Equity + margin math
// ---------------------------------------------------------------------------

#[test]
fn equity_is_min_of_effective_and_composed() {
    let mut m = ViewMarginReturn::zeroed();
    m.collateral_quote_lots = 1_000;
    m.discounted_unrealized_pnl_quote_lots = 200;
    m.unsettled_funding_quote_lots = -50;
    m.effective_collateral_quote_lots = 2_000;
    // composed = 1150 < effective 2000
    assert_eq!(equity_quote_lots(&m), 1_150);
    m.effective_collateral_quote_lots = 900;
    assert_eq!(equity_quote_lots(&m), 900);
}

#[test]
fn quote_lot_e6_conversion_saturates() {
    assert_eq!(quote_lots_to_e6_clamped(150, 1), 150);
    assert_eq!(quote_lots_to_e6_clamped(-150, 1_000_000), -150_000_000);
    assert_eq!(quote_lots_to_e6_clamped(i64::MAX, u64::MAX), i64::MAX);
    assert_eq!(quote_lots_to_e6_clamped(i64::MIN, u64::MAX), i64::MIN);
}

#[test]
fn implied_margin_rate() {
    // $500 requirement on $10k gross = 500 bps.
    assert_eq!(implied_margin_bps(500_000_000, 10_000_000_000, 2_000), 500);
    // Ceiling rounds against the vault.
    assert_eq!(implied_margin_bps(500_000_001, 10_000_000_000, 2_000), 501);
    // Flat or zero-requirement falls back.
    assert_eq!(implied_margin_bps(0, 10_000_000_000, 2_000), 2_000);
    assert_eq!(implied_margin_bps(500, 0, 2_000), 2_000);
}
