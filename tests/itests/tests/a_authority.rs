//! Group A — initialization and authority (PRD §14.4-A).
//!
//! The central experiment lives here: a Phoenix trader account whose wallet
//! authority is a program PDA (A3), with a separate non-withdrawing position
//! authority (A4), driven end-to-end through real Phoenix CPI (A5).

use anyhow::ensure;
use itests::harness::{load_key, run_group, Env, VaultSetup};
use itests::{rise_fixture, vault};
use shared_types::{PropVaultInstruction as Tag, QuoteMode};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_signer::Signer;

#[test]
fn group_a_authority() {
    let env = Env::boot().expect("env boot");

    // --- Phase 1: negative inits require a virgin config PDA. --------------
    let vault_auth = vault::vault_authority_pda();
    let wrong_mint_vault = env
        .fix
        .create_token_account(
            &env.surf,
            &env.fix.addresses.phoenix_collateral_mint,
            &vault_auth,
        )
        .expect("wrong-mint vault");
    let good_vault = env
        .fix
        .create_token_account(&env.surf, &env.fix.addresses.fake_usdc_mint, &vault_auth)
        .expect("usdc vault");
    let recovery = env
        .fix
        .create_token_account(
            &env.surf,
            &env.fix.addresses.fake_usdc_mint,
            &env.admin.pubkey(),
        )
        .expect("recovery vault");

    let market = env.fix.market("SOL");
    let mut keys = vault::VaultKeys::from_fixture(&env.fix, good_vault, recovery);
    keys.doppler_feed = env.oracle.feed;

    let init_ix = |k: &vault::VaultKeys| {
        vault::initialize_vault(
            &env.payer.pubkey(),
            &env.admin.pubkey(),
            &env.guardian.pubkey(),
            &env.strategy.pubkey(),
            &env.settlement.pubkey(),
            k,
            shared_types::RiskConfig::research_defaults(),
            market.lots_per_unit(),
        )
    };

    run_group(
        "A",
        vec![
            (
                "A2a_reject_wrong_usdc_mint",
                Box::new(|| {
                    let mut bad = keys.clone();
                    bad.usdc_vault = wrong_mint_vault;
                    env.send_pv(Tag::InitializeVault, &[&env.admin], init_ix(&bad))?
                        .assert_custom(18); // InvalidMint
                    Ok(())
                }),
            ),
            (
                "A2b_reject_wrong_doppler_feed",
                Box::new(|| {
                    let mut bad = keys.clone();
                    bad.doppler_feed = env.admin.pubkey(); // system-owned, wrong len
                    env.send_pv(Tag::InitializeVault, &[&env.admin], init_ix(&bad))?
                        .assert_custom(20); // InvalidDopplerFeed
                    Ok(())
                }),
            ),
        ],
    );

    // --- Phase 2: real setup, then the positive/authority cases. -----------
    let ctx = env
        .setup_vault(&VaultSetup::default())
        .expect("vault setup");

    run_group(
        "A",
        vec![
            (
                "A1_initialize_exactly_once",
                Box::new(|| {
                    let out = env.send_pv(Tag::InitializeVault, &[&env.admin], init_ix(&keys))?;
                    ensure!(!out.is_ok(), "second initialize_vault must fail");
                    Ok(())
                }),
            ),
            (
                "A3_trader_authority_is_vault_pda",
                Box::new(|| {
                    let t = vault::read_trader(&env.surf, &ctx.keys.trader)?;
                    ensure!(
                        t.authority == vault::vault_authority_pda(),
                        "PHOENIX TRADER AUTHORITY IS NOT THE VAULT PDA: {} != {}",
                        t.authority,
                        vault::vault_authority_pda()
                    );
                    println!(
                    ">>> CENTRAL EXPERIMENT: Phoenix trader {} authority == vault_authority PDA {}",
                    ctx.keys.trader, t.authority
                );
                    Ok(())
                }),
            ),
            (
                "A4_position_authority_is_execution_pda",
                Box::new(|| {
                    let t = vault::read_trader(&env.surf, &ctx.keys.trader)?;
                    ensure!(
                        t.position_authority == vault::execution_authority_pda(),
                        "position_authority {} != execution PDA {}",
                        t.position_authority,
                        vault::execution_authority_pda()
                    );
                    Ok(())
                }),
            ),
            (
                "A5_post_only_quote_via_pda_cpi",
                Box::new(|| {
                    env.fix.update_oracle_price(&env.surf, "SOL", 150_000)?;
                    let before = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
                    env.quote(
                        &ctx.keys,
                        150_000_000,
                        149_900_000,
                        50,
                        150_100_000,
                        50,
                        QuoteMode::BothSides,
                    )?
                    .assert_ok();
                    let after = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
                    ensure!(
                        after.order_sequence >= before.order_sequence + 2,
                        "expected 2 new orders ({} -> {})",
                        before.order_sequence,
                        after.order_sequence
                    );
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "A6_external_pda_impersonation_fails",
                Box::new(|| {
                    let (gti, atb) = vault::arena_tail(&env.surf)?;
                    let build = |trader_meta: AccountMeta| -> Instruction {
                        let mut accounts = vec![
                            AccountMeta::new_readonly(vault::PHOENIX_ID, false),
                            AccountMeta::new_readonly(vault::PHOENIX_LOG_AUTHORITY, false),
                            AccountMeta::new(vault::PHOENIX_GLOBAL_CONFIG, false),
                            trader_meta,
                            AccountMeta::new(ctx.keys.trader, false),
                            AccountMeta::new(ctx.keys.perp_asset_map, false),
                        ];
                        for k in gti.iter().chain(atb.iter()) {
                            accounts.push(AccountMeta::new(*k, false));
                        }
                        accounts.push(AccountMeta::new(ctx.keys.orderbook, false));
                        accounts.push(AccountMeta::new(
                            vault::spline_pda(&ctx.keys.orderbook),
                            false,
                        ));
                        Instruction {
                            program_id: vault::PHOENIX_ID,
                            accounts,
                            data: rise_fixture::discriminant("cancel_all").to_vec(),
                        }
                    };
                    // (a) PDA present but not a signer.
                    let out = env.surf.send_ixs(
                        "phx-cancel-nosign",
                        &env.payer,
                        &[],
                        &[build(AccountMeta::new_readonly(
                            vault::vault_authority_pda(),
                            false,
                        ))],
                    )?;
                    ensure!(!out.is_ok(), "phoenix must reject unsigned PDA authority");
                    // (b) random signer that is not the authority.
                    let mallory = Keypair::new();
                    env.surf.airdrop(&mallory.pubkey(), 1_000_000_000)?;
                    let out = env.surf.send_ixs(
                        "phx-cancel-mallory",
                        &env.payer,
                        &[&mallory],
                        &[build(AccountMeta::new_readonly(mallory.pubkey(), true))],
                    )?;
                    ensure!(!out.is_ok(), "phoenix must reject a non-authority signer");
                    Ok(())
                }),
            ),
            (
                "A7_strategy_cannot_move_collateral",
                Box::new(|| {
                    let ix = vault::move_phoenix_funds(
                        &env.surf,
                        Tag::WithdrawFromPhoenix,
                        &env.strategy.pubkey(),
                        &ctx.keys,
                        1_000_000,
                    )?;
                    let out = env.send_pv(Tag::WithdrawFromPhoenix, &[&env.strategy], ix)?;
                    let code = out.custom_code();
                    ensure!(
                        code == Some(11) || code == Some(13),
                        "expected UnauthorizedAdmin/Settlement, got {:?}",
                        out.err
                    );
                    Ok(())
                }),
            ),
            (
                "A8_position_authority_cannot_withdraw",
                Box::new(|| {
                    // Raw Phoenix withdraw_funds naming the execution PDA in the
                    // trader slot without a signature — must be rejected.
                    let (gti, atb) = vault::arena_tail(&env.surf)?;
                    let gc = vault::read_global_config(&env.surf)?;
                    let mut accounts = vec![
                        AccountMeta::new_readonly(vault::PHOENIX_ID, false),
                        AccountMeta::new_readonly(vault::PHOENIX_LOG_AUTHORITY, false),
                        AccountMeta::new(vault::PHOENIX_GLOBAL_CONFIG, false),
                        AccountMeta::new_readonly(vault::execution_authority_pda(), false),
                        AccountMeta::new(ctx.keys.trader, false),
                        AccountMeta::new(ctx.keys.perp_asset_map, false),
                        AccountMeta::new(ctx.keys.global_vault, false),
                        AccountMeta::new(ctx.keys.vault_canonical_ata, false),
                        AccountMeta::new_readonly(vault::SPL_TOKEN, false),
                    ];
                    for k in gti.iter().chain(atb.iter()) {
                        accounts.push(AccountMeta::new(*k, false));
                    }
                    accounts.push(AccountMeta::new(gc.withdraw_queue, false));
                    let mut data = rise_fixture::discriminant("withdraw_funds").to_vec();
                    data.extend_from_slice(&1_000_000u64.to_le_bytes());
                    let out = env.surf.send_ixs(
                        "phx-withdraw-exec-pda",
                        &env.payer,
                        &[],
                        &[Instruction {
                            program_id: vault::PHOENIX_ID,
                            accounts,
                            data,
                        }],
                    )?;
                    ensure!(
                        !out.is_ok(),
                        "phoenix must reject withdraw for unsigned execution PDA"
                    );
                    Ok(())
                }),
            ),
            (
                "A9_rotate_strategy_signer",
                Box::new(|| {
                    let new_strategy = load_key("guardian"); // funded key, reused as signer
                    let ix = vault::set_key(
                        Tag::SetStrategySigner,
                        &env.admin.pubkey(),
                        &new_strategy.pubkey(),
                    );
                    env.send_pv(Tag::SetStrategySigner, &[&env.admin], ix)?
                        .assert_ok();

                    // Old signer is rejected with UnauthorizedStrategySigner.
                    env.fix.update_oracle_price(&env.surf, "SOL", 150_000)?;
                    env.quote(
                        &ctx.keys,
                        150_000_000,
                        149_900_000,
                        10,
                        150_100_000,
                        10,
                        QuoteMode::BothSides,
                    )?
                    .assert_custom(14);

                    // New signer works.
                    let oracle_seq = env.oracle.push_price(&env.surf, &env.payer, 150_000_000)?;
                    let slot = env.surf.slot()?;
                    let p = itests::proposals::proposal(
                        &ctx.keys.orderbook,
                        env.prop.next_sequence(),
                        slot + 100,
                        149_900_000,
                        10,
                        150_100_000,
                        10,
                        oracle_seq,
                        QuoteMode::BothSides,
                    );
                    let ix = vault::replace_quote_pair(
                        &env.surf,
                        &new_strategy.pubkey(),
                        &ctx.keys,
                        &p,
                    )?;
                    env.send_pv(Tag::ReplaceQuotePair, &[&new_strategy], ix)?
                        .assert_ok();

                    // Restore for hygiene.
                    let ix = vault::set_key(
                        Tag::SetStrategySigner,
                        &env.admin.pubkey(),
                        &env.strategy.pubkey(),
                    );
                    env.send_pv(Tag::SetStrategySigner, &[&env.admin], ix)?
                        .assert_ok();
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
        ],
    );
}
