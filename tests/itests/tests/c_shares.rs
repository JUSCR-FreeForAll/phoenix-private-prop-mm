//! Group C — share and lock accounting (PRD §14.4-C).

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::{ledger, vault};
use sha2::{Digest, Sha256};
use shared_types::{
    u128_from_le, EpochStatus, PropVaultInstruction as Tag, ReceiptStatus, RiskConfig,
};
use solana_keypair::Keypair;
use solana_signer::Signer;

#[test]
fn group_c_shares_and_locks() {
    let env = Env::boot().expect("env boot");
    // No seed deposit: group C exercises the first-deposit path itself.
    // Phoenix wiring on (SyncNav needs the trader account for Hawkeye), but
    // no Phoenix funding: zero-PnL accounting stays exact.
    let mut risk = RiskConfig::research_defaults();
    risk.max_withdrawal_bps_per_epoch = 8_000; // group focuses on math, not caps
    let ctx = env
        .setup_vault(&VaultSetup {
            risk,
            seed_deposit_e6: 0,
            phoenix_deposit_e6: 0,
            wire_phoenix: true,
        })
        .expect("vault setup");

    let identity = Keypair::new();
    env.surf.airdrop(&identity.pubkey(), 5_000_000_000).unwrap();
    let receipt_id: [u8; 32] = Sha256::digest(b"group-c-receipt").into();
    let first_deposit: u64 = 100_000_000; // exactly the minimum seed
    let second_deposit: u64 = 250_000_000;
    let shares_second = std::cell::Cell::new(0u128);
    let payout_value = std::cell::Cell::new(0u64);
    let withdrawn_shares = std::cell::Cell::new(0u128);

    run_group(
        "C",
        vec![
            (
                "C0_open_epoch_and_ledger",
                Box::new(|| {
                    let slot = env.surf.slot()?;
                    let ix = vault::open_epoch(&env.settlement.pubkey(), 1, slot + 100_000);
                    env.send_pv(Tag::OpenEpoch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = ledger::init_ledger(
                        &env.payer.pubkey(),
                        &env.settlement.pubkey(),
                        &env.guardian.pubkey(),
                        &vault::config_pda(),
                    );
                    env.surf
                        .send_ixs("init-ledger", &env.payer, &[], &[ix])?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "C1_first_deposit_minimum_seed",
                Box::new(|| {
                    // Below the 100 USDC initial seed: rejected at batch creation.
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        0,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        50_000_000,
                        0,
                        [4u8; 32],
                        &ctx.intake,
                    );
                    env.send_pv(Tag::CreateDepositBatch, &[&env.settlement], ix)?
                        .assert_custom(47); // InitialSeedTooSmall
                                            // Exactly the minimum: accepted, shares match vault-math with
                                            // zero prior supply and zero NAV.
                    let bid = env.seed_deposit(&ctx.keys, &ctx.intake, 1, first_deposit)?;
                    let _ = bid;
                    let cfg = vault::read_config(&env.surf)?;
                    let expected = vault_math::shares_for_deposit(first_deposit, 0, 0).unwrap();
                    ensure!(
                        u128_from_le(&cfg.total_shares) == expected,
                        "first-deposit shares: {} vs {}",
                        u128_from_le(&cfg.total_shares),
                        expected
                    );
                    env.sync_nav(&ctx.keys)?.assert_ok();
                    Ok(())
                }),
            ),
            (
                "C2_second_deposit_at_nonunit_price",
                Box::new(|| {
                    let cfg = vault::read_config(&env.surf)?;
                    let s_before = u128_from_le(&cfg.total_shares);
                    let nav_before = u128_from_le(&cfg.last_nav_e6);
                    ensure!(nav_before > 0, "nav must be synced");
                    env.seed_deposit(&ctx.keys, &ctx.intake, 1, second_deposit)?;
                    let cfg2 = vault::read_config(&env.surf)?;
                    let minted = u128_from_le(&cfg2.total_shares) - s_before;
                    let expected =
                        vault_math::shares_for_deposit(second_deposit, s_before, nav_before)
                            .unwrap();
                    ensure!(minted == expected, "shares: {minted} vs {expected}");
                    shares_second.set(expected);
                    env.sync_nav(&ctx.keys)?.assert_ok();
                    Ok(())
                }),
            ),
            (
                "C4_withdrawal_rounding_floor",
                Box::new(|| {
                    let cfg = vault::read_config(&env.surf)?;
                    let total = u128_from_le(&cfg.total_shares);
                    let nav = u128_from_le(&cfg.last_nav_e6);
                    let burn = total / 3;
                    withdrawn_shares.set(burn);
                    let expected = vault_math::usdc_for_shares(burn, nav, total).unwrap();
                    let payout = env.fix.create_token_account(
                        &env.surf,
                        &env.fix.addresses.fake_usdc_mint,
                        &env.admin.pubkey(),
                    )?;
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        1,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        0,
                        burn,
                        [5u8; 32],
                        &payout,
                    );
                    env.send_pv(Tag::CreateWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = vault::settle_withdrawal_batch(
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        Sha256::digest(b"c4-payout").into(),
                        &ctx.keys.usdc_vault,
                        &payout,
                    );
                    env.send_pv(Tag::SettleWithdrawalBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let got = env.surf.token_balance(&payout);
                    ensure!(got == expected, "payout {got} != floor value {expected}");
                    payout_value.set(got);
                    Ok(())
                }),
            ),
            (
                "C6_early_withdrawal_rejected",
                Box::new(|| {
                    // Activate the receipt in epoch 1 with a 1-epoch lock: unlock
                    // epoch is 2; a request quoting epoch 1 must fail.
                    let now = env.surf.chain_time_ms()? / 1000;
                    let ix = ledger::create_deposit_intent(
                        &identity.pubkey(),
                        receipt_id,
                        1,
                        second_deposit,
                        1,
                        0,
                        now + 3600,
                    );
                    env.surf
                        .send_ixs("intent", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let ix = ledger::record_payment_submitted(&identity.pubkey(), &receipt_id, 1);
                    env.surf
                        .send_ixs("submitted", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let ix = ledger::confirm_payment(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        Sha256::digest(b"c6-payment").into(),
                    );
                    env.surf
                        .send_ixs("confirm", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();
                    let ix = ledger::activate_shares(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        1,
                        1,
                        shares_second.get(),
                        1,
                    );
                    env.surf
                        .send_ixs("activate", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.unlock_epoch == 2, "unlock epoch {} != 2", r.unlock_epoch);

                    let ix = ledger::request_withdrawal(
                        &identity.pubkey(),
                        &receipt_id,
                        shares_second.get(),
                        1,
                    );
                    let out =
                        env.surf
                            .send_ixs("early-withdraw", &env.payer, &[&identity], &[ix])?;
                    out.assert_custom(20); // Locked
                    Ok(())
                }),
            ),
            (
                "C7_C10_epoch_close_conserves_and_unlocks",
                Box::new(|| {
                    // Close epoch 1 (fresh NAV first) and verify conservation.
                    env.sync_nav(&ctx.keys)?.assert_ok();
                    let cfg = vault::read_config(&env.surf)?;
                    let nav_now = u128_from_le(&cfg.last_nav_e6);
                    let deposits = u128::from(first_deposit + second_deposit);
                    let paid = u128::from(payout_value.get());
                    ensure!(
                        nav_now == deposits - paid,
                        "zero-PnL NAV drifted: {nav_now} != {deposits} - {paid}"
                    );
                    let ix = vault::close_epoch(&env.settlement.pubkey(), 1);
                    env.send_pv(Tag::CloseEpoch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ep = vault::read_epoch(&env.surf, 1)?;
                    ensure!(ep.status == EpochStatus::Closed as u8);
                    ensure!(u128_from_le(&ep.closing_nav_e6) == nav_now);

                    let slot = env.surf.slot()?;
                    let ix = vault::open_epoch(&env.settlement.pubkey(), 2, slot + 100_000);
                    env.send_pv(Tag::OpenEpoch, &[&env.settlement], ix)?
                        .assert_ok();

                    // C7: at the exact unlock epoch the request is accepted.
                    let ix = ledger::request_withdrawal(
                        &identity.pubkey(),
                        &receipt_id,
                        shares_second.get(),
                        2,
                    );
                    env.surf
                        .send_ixs("unlock-withdraw", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.status == ReceiptStatus::WithdrawalRequested as u8);
                    ensure!(u128_from_le(&r.pending_withdraw_shares) == shares_second.get());
                    Ok(())
                }),
            ),
        ],
    );
}
