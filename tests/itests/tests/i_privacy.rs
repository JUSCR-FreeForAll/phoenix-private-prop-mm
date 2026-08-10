//! Group I — public privacy invariants (PRD §14.4-I).

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::{ledger, vault};
use sha2::{Digest, Sha256};
use shared_types::{u128_from_le, PropVaultInstruction as Tag, SettlementKind};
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

#[test]
fn group_i_privacy() {
    let env = Env::boot().expect("env boot");
    let ctx = env
        .setup_vault(&VaultSetup::default())
        .expect("vault setup");

    // Full deposit flow with a distinct wallet + fresh deposit identity so
    // the invariants below run over a realistic transaction trail.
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
        .unwrap();
    env.fix
        .mint_fake_usdc(&env.surf, &wallet_usdc, 500_000_000)
        .unwrap();
    let receipt_id: [u8; 32] = Sha256::digest(b"group-i-receipt").into();
    let amount: u64 = 150_000_000;
    let batch_id = std::cell::Cell::new(0u64);

    run_group(
        "I",
        vec![
            (
                "I0_deposit_flow_preamble",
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
                    let now = env.surf.chain_time_ms()? / 1000;
                    let ix = ledger::create_deposit_intent(
                        &identity.pubkey(),
                        receipt_id,
                        1,
                        amount,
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
                    let ix = spl_transfer(&wallet_usdc, &ctx.intake, &wallet.pubkey(), amount);
                    let pay = env
                        .surf
                        .send_ixs("payment", &env.payer, &[&wallet], &[ix])?;
                    pay.assert_ok();
                    let hash: [u8; 32] = Sha256::digest(pay.signature.as_bytes()).into();
                    let ix =
                        ledger::confirm_payment(&env.settlement.pubkey(), &receipt_id, 1, hash);
                    env.surf
                        .send_ixs("confirm", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();

                    let cfg = vault::read_config(&env.surf)?;
                    let expected = vault_math::shares_for_deposit(
                        amount,
                        u128_from_le(&cfg.total_shares),
                        u128_from_le(&cfg.last_nav_e6),
                    )
                    .unwrap();
                    let bid = env.seed_deposit(&ctx.keys, &ctx.intake, 1, amount)?;
                    batch_id.set(bid);
                    let ix = ledger::activate_shares(
                        &env.settlement.pubkey(),
                        &receipt_id,
                        1,
                        bid,
                        1,
                        expected,
                        1,
                    );
                    env.surf
                        .send_ixs("activate", &env.payer, &[&env.settlement], &[ix])?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "I1_no_public_share_mint",
                Box::new(|| {
                    // Shares exist only as an internal counter: nonzero supply,
                    // and neither vault PDA is an SPL mint.
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(u128_from_le(&cfg.total_shares) > 0);
                    for pda in [vault::config_pda(), vault::vault_authority_pda()] {
                        if let Some(data) = env.surf.account_data(&pda) {
                            // SPL mints are exactly 82 bytes and token-owned.
                            ensure!(data.len() != 82, "vault PDA looks like a mint");
                        }
                    }
                    Ok(())
                }),
            ),
            (
                "I2_no_wallet_in_receipt_state_or_seeds",
                Box::new(|| {
                    // PDA derives from receipt_id alone.
                    let derived = ledger::receipt_pda(&receipt_id);
                    let data = env
                        .surf
                        .account_data(&derived)
                        .ok_or_else(|| anyhow::anyhow!("receipt missing"))?;
                    // The funding wallet's pubkey bytes must not appear anywhere
                    // in the receipt account.
                    let w = wallet.pubkey().to_bytes();
                    ensure!(
                        !data.windows(32).any(|win| win == w),
                        "funding wallet bytes found in receipt account"
                    );
                    Ok(())
                }),
            ),
            (
                "I3_I4_no_identities_in_program_logs",
                Box::new(|| {
                    let receipt_b58 = bs58::encode(&receipt_id).into_string();
                    let identity_b58 = identity.pubkey().to_string();
                    let wallet_b58 = wallet.pubkey().to_string();
                    let lock_marker = "lock_epochs";
                    let log = env.surf.tx_log.lock().unwrap();
                    for out in log.iter() {
                        for line in &out.logs {
                            if !line.starts_with("Program log:")
                                && !line.starts_with("Program data:")
                            {
                                continue;
                            }
                            for needle in [&receipt_b58, &identity_b58, &wallet_b58] {
                                ensure!(
                                    !line.contains(needle.as_str()),
                                    "identity material leaked into logs: {line}"
                                );
                            }
                            ensure!(
                                !line.contains(lock_marker),
                                "lock duration leaked into logs: {line}"
                            );
                        }
                    }
                    Ok(())
                }),
            ),
            (
                "I5_identity_differs_from_wallet",
                Box::new(|| {
                    ensure!(identity.pubkey() != wallet.pubkey());
                    let r = ledger::read_receipt(&env.surf, &receipt_id)?;
                    ensure!(r.deposit_identity == identity.pubkey().to_bytes());
                    ensure!(r.deposit_identity != wallet.pubkey().to_bytes());
                    Ok(())
                }),
            ),
            (
                "I8_aggregate_state_is_public",
                Box::new(|| {
                    // Positive control: the aggregate rail is fully readable.
                    let b = vault::read_batch(
                        &env.surf,
                        1,
                        batch_id.get(),
                        SettlementKind::Deposit as u8,
                    )?;
                    ensure!(b.amount_e6 == amount);
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(u128_from_le(&cfg.last_nav_e6) > 0);
                    let _ = Tag::SyncNav;
                    Ok(())
                }),
            ),
        ],
    );
}
