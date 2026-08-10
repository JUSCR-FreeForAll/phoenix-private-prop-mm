//! Group H — failure and recovery transitions (PRD §14.4-H).

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::vault;
use shared_types::{PropVaultInstruction as Tag, QuoteMode, VaultState};
use solana_signer::Signer;

const PRICE: u64 = 150_000_000;
const BID: u64 = 149_900_000;
const ASK: u64 = 150_100_000;

#[test]
fn group_h_failure_recovery() {
    let env = Env::boot().expect("env boot");
    let ctx = env
        .setup_vault(&VaultSetup::default())
        .expect("vault setup");
    env.fix
        .update_oracle_price(&env.surf, "SOL", 150_000)
        .expect("phoenix oracle");

    run_group(
        "H",
        vec![
            (
                "H4_pda_rederivation_deterministic",
                Box::new(|| {
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(cfg.usdc_vault == ctx.keys.usdc_vault.to_bytes());
                    ensure!(cfg.phoenix_trader == ctx.keys.trader.to_bytes());
                    ensure!(cfg.doppler_feed == env.oracle.feed.to_bytes());
                    ensure!(
                        ctx.keys.trader
                            == vault::phoenix_trader_pda(cfg.portfolio_index, cfg.subaccount_index)
                    );
                    Ok(())
                }),
            ),
            (
                "H1_guardian_pause_and_admin_resume",
                Box::new(|| {
                    // Post quotes, pause, verify quoting blocked but cancel free.
                    env.quote(&ctx.keys, PRICE, BID, 10, ASK, 10, QuoteMode::BothSides)?
                        .assert_ok();
                    let ix = vault::state_toggle(Tag::Pause, &env.guardian.pubkey());
                    env.send_pv(Tag::Pause, &[&env.guardian], ix)?.assert_ok();
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(cfg.state == VaultState::Paused as u8);

                    let out =
                        env.quote(&ctx.keys, PRICE, BID, 10, ASK, 10, QuoteMode::BothSides)?;
                    let code = out.custom_code();
                    ensure!(
                        code == Some(60) || code == Some(77),
                        "paused vault must reject quotes, got {:?}",
                        out.err
                    );
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();

                    // Guardian cannot resume; admin can.
                    let ix = vault::state_toggle(Tag::Resume, &env.guardian.pubkey());
                    let out = env.send_pv(Tag::Resume, &[&env.guardian], ix)?;
                    ensure!(!out.is_ok(), "guardian must not resume");
                    let ix = vault::state_toggle(Tag::Resume, &env.admin.pubkey());
                    env.send_pv(Tag::Resume, &[&env.admin], ix)?.assert_ok();
                    env.quote(&ctx.keys, PRICE, BID, 10, ASK, 10, QuoteMode::BothSides)?
                        .assert_ok();
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "H2_emergency_unwind_is_terminal",
                Box::new(|| {
                    let ix = vault::state_toggle(Tag::BeginEmergencyUnwind, &env.guardian.pubkey());
                    env.send_pv(Tag::BeginEmergencyUnwind, &[&env.guardian], ix)?
                        .assert_ok();
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(cfg.state == VaultState::EmergencyUnwind as u8);

                    // Quoting is dead.
                    env.quote(&ctx.keys, PRICE, BID, 10, ASK, 10, QuoteMode::BothSides)?
                        .assert_custom(60);
                    // Deposits into Phoenix are blocked.
                    let ix = vault::move_phoenix_funds(
                        &env.surf,
                        Tag::DepositToPhoenix,
                        &env.settlement.pubkey(),
                        &ctx.keys,
                        100_000_000,
                    )?;
                    env.send_pv(Tag::DepositToPhoenix, &[&env.settlement], ix)?
                        .assert_custom(56); // DepositsBlocked
                                            // Resume cannot leave EmergencyUnwind.
                    let ix = vault::state_toggle(Tag::Resume, &env.admin.pubkey());
                    let out = env.send_pv(Tag::Resume, &[&env.admin], ix)?;
                    ensure!(!out.is_ok(), "unwind must be irreversible in v0");
                    // Risk-reducing collateral withdrawal is still allowed.
                    let ix = vault::move_phoenix_funds(
                        &env.surf,
                        Tag::WithdrawFromPhoenix,
                        &env.settlement.pubkey(),
                        &ctx.keys,
                        0,
                    )?;
                    env.send_pv(Tag::WithdrawFromPhoenix, &[&env.settlement], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
        ],
    );
}
