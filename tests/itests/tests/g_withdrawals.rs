//! Group G — withdrawal liquidity (PRD §14.4-G).

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::vault;
use sha2::{Digest, Sha256};
use shared_types::{u128_from_le, PropVaultInstruction as Tag, RiskConfig};
use solana_pubkey::Pubkey;
use solana_signer::Signer;

/// Shares whose floor value is approximately `usdc_e6` at the current NAV.
fn shares_for_value(env: &Env, usdc_e6: u64) -> u128 {
    let cfg = vault::read_config(&env.surf).unwrap();
    let total = u128_from_le(&cfg.total_shares);
    let nav = u128_from_le(&cfg.last_nav_e6);
    u128::from(usdc_e6) * total / nav
}

fn payout_account(env: &Env) -> Pubkey {
    env.fix
        .create_token_account(
            &env.surf,
            &env.fix.addresses.fake_usdc_mint,
            &env.admin.pubkey(),
        )
        .unwrap()
}

#[test]
fn group_g_withdrawals() {
    let env = Env::boot().expect("env boot");
    let mut risk = RiskConfig::research_defaults();
    risk.max_withdrawal_bps_per_epoch = 6_000; // 60% cap so G3 hits the idle floor first
    let ctx = env
        .setup_vault(&VaultSetup {
            risk,
            ..VaultSetup::default() // 10k seed, 5k in Phoenix -> idle 5k
        })
        .expect("vault setup");

    run_group(
        "G",
        vec![
            (
                "G1_withdrawal_within_cap_settles",
                Box::new(|| {
                    let shares = shares_for_value(&env, 3_000_000_000);
                    let cfg = vault::read_config(&env.surf)?;
                    let expected = vault_math::usdc_for_shares(
                        shares,
                        u128_from_le(&cfg.last_nav_e6),
                        u128_from_le(&cfg.total_shares),
                    )
                    .unwrap();
                    let payout = payout_account(&env);
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        1,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        0,
                        shares,
                        [6u8; 32],
                        &payout,
                    );
                    env.send_pv(Tag::CreateWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = vault::settle_withdrawal_batch(
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        Sha256::digest(b"g1").into(),
                        &ctx.keys.usdc_vault,
                        &payout,
                    );
                    env.send_pv(Tag::SettleWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    ensure!(env.surf.token_balance(&payout) == expected);
                    Ok(())
                }),
            ),
            (
                "G2_per_epoch_cap_enforced",
                Box::new(|| {
                    // ~3k settled of a 6k cap (60% of ~10k NAV): another 3.5k
                    // crosses the cap at creation time.
                    let shares = shares_for_value(&env, 3_500_000_000);
                    let payout = payout_account(&env);
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        1,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        0,
                        shares,
                        [7u8; 32],
                        &payout,
                    );
                    env.send_pv(Tag::CreateWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_custom(49); // WithdrawalCapExceeded
                    Ok(())
                }),
            ),
            (
                "G3_idle_floor_forces_phoenix_release",
                Box::new(|| {
                    // Idle is ~2k (5k - 3k paid); NAV ~10k, floor 10% = ~1k.
                    // A 1.6k withdrawal would leave ~0.4k idle -> rejected until
                    // collateral is released from Phoenix.
                    let shares = shares_for_value(&env, 1_600_000_000);
                    let payout = payout_account(&env);
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        1,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        0,
                        shares,
                        [8u8; 32],
                        &payout,
                    );
                    env.send_pv(Tag::CreateWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let settle = || {
                        vault::settle_withdrawal_batch(
                            &env.settlement.pubkey(),
                            1,
                            batch_id,
                            Sha256::digest(b"g3").into(),
                            &ctx.keys.usdc_vault,
                            &payout,
                        )
                    };
                    env.send_pv(Tag::SettleWithdrawalBatch, &[&env.settlement], settle())?
                        .assert_custom(51); // InsufficientIdleLiquidity

                    // Free 2k from Phoenix: jump past the 150-slot deposit
                    // cooldown, request the withdrawal, then sweep.
                    env.surf.advance_slots(160)?;
                    env.fix.update_oracle_price(&env.surf, "SOL", 150_000)?;
                    let ix = vault::move_phoenix_funds(
                        &env.surf,
                        Tag::WithdrawFromPhoenix,
                        &env.settlement.pubkey(),
                        &ctx.keys,
                        2_000_000_000,
                    )?;
                    env.send_pv(Tag::WithdrawFromPhoenix, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = vault::move_phoenix_funds(
                        &env.surf,
                        Tag::WithdrawFromPhoenix,
                        &env.settlement.pubkey(),
                        &ctx.keys,
                        0, // sweep-only leg
                    )?;
                    env.send_pv(Tag::WithdrawFromPhoenix, &[&env.settlement], ix)?
                        .assert_ok();
                    env.sync_nav(&ctx.keys)?.assert_ok();

                    let idle = env.surf.token_balance(&ctx.keys.usdc_vault);
                    ensure!(idle >= 3_500_000_000, "phoenix release failed: idle {idle}");

                    env.send_pv(Tag::SettleWithdrawalBatch, &[&env.settlement], settle())?
                        .assert_ok();
                    ensure!(env.surf.token_balance(&payout) > 0);

                    // G4: the settled batch cannot pay twice.
                    env.send_pv(Tag::SettleWithdrawalBatch, &[&env.settlement], settle())?
                        .assert_custom(44); // BatchNotPending
                    Ok(())
                }),
            ),
        ],
    );
}
