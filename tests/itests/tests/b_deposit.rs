//! Group B — deposit rail and receipt settlement (PRD §14.4-B).
//!
//! The MagicBlock private-payment rail is replaced by the deterministic
//! adapter the PRD specifies: an SPL transfer into the batch intake account
//! plus a settlement envelope whose `payment_sig_hash` is the sha256 of the
//! funding transaction signature. The two-phase state machine under test is
//! identical to production.

use anyhow::{ensure, Result};
use itests::harness::{run_group, Env, VaultSetup};
use itests::{ledger, vault};
use sha2::{Digest, Sha256};
use shared_types::{u128_from_le, IntentStatus, PropVaultInstruction as Tag, ReceiptStatus};
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;

fn spl_transfer(src: &Pubkey, dst: &Pubkey, owner: &Pubkey, amount: u64) -> Instruction {
    let mut data = vec![3u8];
    data.extend_from_slice(&amount.to_le_bytes());
    Instruction {
        program_id: vault::SPL_TOKEN,
        accounts: vec![
            AccountMeta::new(*src, false),
            AccountMeta::new(*dst, false),
            AccountMeta::new_readonly(*owner, true),
        ],
        data,
    }
}

fn sig_hash(sig: &str) -> [u8; 32] {
    Sha256::digest(sig.as_bytes()).into()
}

#[test]
fn group_b_deposit_rail() {
    let env = Env::boot().expect("env boot");
    let ctx = env
        .setup_vault(&VaultSetup::default())
        .expect("vault setup");

    // Ledger + depositor scaffolding (fresh deposit identity != wallet).
    let identity = Keypair::new();
    let wallet = Keypair::new();
    env.surf.airdrop(&identity.pubkey(), 5_000_000_000).unwrap();
    env.surf.airdrop(&wallet.pubkey(), 5_000_000_000).unwrap();
    let wallet_usdc = env
        .fix
        .create_token_account(
            &env.surf,
            &env.fix.addresses.fake_usdc_mint,
            &wallet.pubkey(),
        )
        .expect("wallet usdc");
    env.fix
        .mint_fake_usdc(&env.surf, &wallet_usdc, 1_000_000_000)
        .expect("mint");

    let receipt_id: [u8; 32] = Sha256::digest(b"group-b-receipt-1").into();
    let deposit_e6: u64 = 200_000_000;
    let payment_hash = std::cell::Cell::new([0u8; 32]);

    run_group(
        "B",
        vec![
            (
                "B0_init_ledger",
                Box::new(|| {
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
                "B1_create_intent",
                Box::new(|| {
                    let now = env.surf.chain_time_ms()? / 1000;
                    let ix = ledger::create_deposit_intent(
                        &identity.pubkey(),
                        receipt_id,
                        1,
                        deposit_e6,
                        1,
                        0,
                        now + 3600,
                    );
                    env.surf
                        .send_ixs("create-intent", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.status == ReceiptStatus::PendingPayment as u8);
                    ensure!(r.deposit_identity == identity.pubkey().to_bytes());
                    Ok(())
                }),
            ),
            (
                "B2_payment_confirms_receipt",
                Box::new(|| {
                    let ix = ledger::record_payment_submitted(&identity.pubkey(), &receipt_id, 1);
                    env.surf
                        .send_ixs("payment-submitted", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    // The "private payment": SPL transfer wallet -> batch intake.
                    let ix = spl_transfer(&wallet_usdc, &ctx.intake, &wallet.pubkey(), deposit_e6);
                    let out =
                        env.surf
                            .send_ixs("private-payment", &env.payer, &[&wallet], &[ix])?;
                    out.assert_ok();
                    payment_hash.set(sig_hash(&out.signature));
                    let ix = ledger::confirm_payment(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        payment_hash.get(),
                    );
                    env.surf
                        .send_ixs("confirm-payment", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.status == ReceiptStatus::PendingEpoch as u8);
                    ensure!(r.pending_deposit_e6 == deposit_e6);
                    Ok(())
                }),
            ),
            (
                "B3_replayed_client_ref_id_rejected",
                Box::new(|| {
                    let now = env.surf.chain_time_ms()? / 1000;
                    let ix = ledger::create_deposit_intent(
                        &identity.pubkey(),
                        receipt_id,
                        1, // same client_ref_id -> same intent PDA -> create fails
                        deposit_e6,
                        1,
                        0,
                        now + 3600,
                    );
                    let out =
                        env.surf
                            .send_ixs("replay-intent", &env.payer, &[&identity], &[ix])?;
                    ensure!(!out.is_ok(), "duplicate client_ref_id must fail");
                    Ok(())
                }),
            ),
            (
                "B4_replayed_payment_sig_rejected",
                Box::new(|| {
                    // Double-confirm on the consumed intent: wrong intent state.
                    let ix = ledger::confirm_payment(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        payment_hash.get(),
                    );
                    let out =
                        env.surf
                            .send_ixs("reconfirm", &env.payer, &[&env.settlement], &[ix])?;
                    ensure!(!out.is_ok(), "double confirm must fail");
                    // Fresh intent, same payment signature hash: sig reuse guard.
                    let now = env.surf.chain_time_ms()? / 1000;
                    let ix = ledger::create_deposit_intent(
                        &identity.pubkey(),
                        receipt_id,
                        2,
                        50_000_000,
                        1,
                        0,
                        now + 3600,
                    );
                    env.surf
                        .send_ixs("intent-2", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let ix = ledger::record_payment_submitted(&identity.pubkey(), &receipt_id, 2);
                    env.surf
                        .send_ixs("submit-2", &env.payer, &[&identity], &[ix])?
                        .assert_ok();
                    let ix = ledger::confirm_payment(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        2,
                        payment_hash.get(),
                    );
                    let out = env.surf.send_ixs(
                        "confirm-2-reused-sig",
                        &env.payer,
                        &[&env.settlement],
                        &[ix],
                    )?;
                    ensure!(!out.is_ok(), "reused payment sig hash must fail");
                    let i2 = ledger::read_intent(&env.surf, &receipt_id, 2)?;
                    ensure!(i2.status == IntentStatus::PaymentSubmitted as u8);
                    Ok(())
                }),
            ),
            (
                "B5_settle_underfunded_batch_rejected",
                Box::new(|| {
                    // Intake holds exactly deposit_e6; a larger batch cannot settle.
                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        0,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        deposit_e6 + 100_000_000,
                        0,
                        [2u8; 32],
                        &ctx.intake,
                    );
                    env.send_pv(Tag::CreateDepositBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = vault::settle_deposit_batch(
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        sig_hash("underfunded"),
                        &ctx.intake,
                        &ctx.keys.usdc_vault,
                    );
                    env.send_pv(Tag::SettleDepositBatch, &[&env.settlement], ix)?
                        .assert_custom(55); // IntakeBalanceInsufficient
                    Ok(())
                }),
            ),
            (
                "B7_B8_settle_once_and_share_math",
                Box::new(|| {
                    let cfg_before = vault::read_config(&env.surf)?;
                    let shares_before = u128_from_le(&cfg_before.total_shares);
                    let nav_before = u128_from_le(&cfg_before.last_nav_e6);

                    let batch_id = env.next_batch_id();
                    let ix = vault::create_batch(
                        0,
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        deposit_e6,
                        0,
                        [3u8; 32],
                        &ctx.intake,
                    );
                    env.send_pv(Tag::CreateDepositBatch, &[&env.settlement], ix)?
                        .assert_ok();
                    let ix = vault::settle_deposit_batch(
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        payment_hash.get(),
                        &ctx.intake,
                        &ctx.keys.usdc_vault,
                    );
                    env.send_pv(Tag::SettleDepositBatch, &[&env.settlement], ix)?
                        .assert_ok();

                    // B8: on-chain share issuance matches vault-math exactly.
                    let cfg_after = vault::read_config(&env.surf)?;
                    let shares_after = u128_from_le(&cfg_after.total_shares);
                    let expected =
                        vault_math::shares_for_deposit(deposit_e6, shares_before, nav_before)
                            .expect("share math");
                    ensure!(
                        shares_after - shares_before == expected,
                        "share issuance mismatch: {} vs {}",
                        shares_after - shares_before,
                        expected
                    );

                    // Ledger side: activate the receipt against this batch.
                    let ix = ledger::activate_shares(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        batch_id,
                        1,
                        expected,
                        1,
                    );
                    env.surf
                        .send_ixs("activate", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.status == ReceiptStatus::Active as u8);
                    ensure!(u128_from_le(&r.active_shares) == expected);
                    ensure!(r.unlock_epoch >= 2, "lock must extend at least one epoch");

                    // B7: settling the same batch twice is rejected.
                    let ix = vault::settle_deposit_batch(
                        &env.settlement.pubkey(),
                        1,
                        batch_id,
                        sig_hash("resettle"),
                        &ctx.intake,
                        &ctx.keys.usdc_vault,
                    );
                    env.send_pv(Tag::SettleDepositBatch, &[&env.settlement], ix)?
                        .assert_custom(44); // BatchNotPending
                    Ok(())
                }),
            ),
            (
                "B9_no_identities_in_program_logs",
                Box::new(|| {
                    let receipt_b58 = bs58::encode(&receipt_id).into_string();
                    let identity_b58 = identity.pubkey().to_string();
                    let wallet_b58 = wallet.pubkey().to_string();
                    let log = env.surf.tx_log.lock().unwrap();
                    for out in log.iter() {
                        for line in &out.logs {
                            if !line.starts_with("Program log:") {
                                continue;
                            }
                            ensure!(
                                !line.contains(&receipt_b58),
                                "receipt id leaked into program logs: {line}"
                            );
                            ensure!(
                                !line.contains(&identity_b58),
                                "deposit identity leaked into program logs: {line}"
                            );
                            ensure!(
                                !line.contains(&wallet_b58),
                                "depositor wallet leaked into program logs: {line}"
                            );
                        }
                    }
                    drop(log);
                    Ok(())
                }),
            ),
        ],
    );
}

// Compile-time check that the group uses Result consistently.
#[allow(dead_code)]
fn _sig(_: fn() -> Result<()>) {}
