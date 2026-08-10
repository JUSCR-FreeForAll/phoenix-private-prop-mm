//! Group D — Doppler oracle guard on the quoting path (PRD §14.4-D).

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::vault;
use shared_types::{PropVaultInstruction as Tag, QuoteMode};
use solana_signer::Signer;

const PRICE: u64 = 150_000_000;
const BID: u64 = 149_900_000;
const ASK: u64 = 150_100_000;

#[test]
fn group_d_oracle_guard() {
    let env = Env::boot().expect("env boot");
    let ctx = env
        .setup_vault(&VaultSetup::default())
        .expect("vault setup");
    env.fix
        .update_oracle_price(&env.surf, "SOL", 150_000)
        .expect("phoenix oracle");

    run_group(
        "D",
        vec![
            (
                "D1_fresh_sequence_accepted",
                Box::new(|| {
                    let cfg = vault::read_config(&env.surf)?;
                    let consumed_before = cfg.last_consumed_oracle_sequence;
                    env.quote(&ctx.keys, PRICE, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_ok();
                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(cfg.last_consumed_oracle_sequence > consumed_before);
                    Ok(())
                }),
            ),
            (
                "D2_stale_oracle_sequence_rejected",
                Box::new(|| {
                    // Same feed sequence as just consumed: guard must reject.
                    let seq = env.oracle.last_sequence();
                    env.quote_at_oracle(&ctx.keys, seq, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(65); // OracleSequenceNotAdvanced
                    Ok(())
                }),
            ),
            (
                "D3_stale_timestamp_rejected",
                Box::new(|| {
                    // 30s old at max age 25 slots (10s).
                    let seq = env
                        .oracle
                        .push_with(&env.surf, &env.payer, PRICE, 10_000, 0, -30_000)?;
                    env.quote_at_oracle(&ctx.keys, seq, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(70); // OracleStale
                    Ok(())
                }),
            ),
            (
                "D4_wide_confidence_rejected",
                Box::new(|| {
                    // 50 bps of $150 = 0.75 USDC; push 1.0 USDC.
                    let seq = env
                        .oracle
                        .push_with(&env.surf, &env.payer, PRICE, 1_000_000, 0, 0)?;
                    env.quote_at_oracle(&ctx.keys, seq, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(71); // OracleConfidenceTooWide
                    Ok(())
                }),
            ),
            (
                "D5_halted_and_degraded_rejected",
                Box::new(|| {
                    let seq = env.oracle.push_with(
                        &env.surf,
                        &env.payer,
                        PRICE,
                        10_000,
                        doppler_types::STATUS_HALTED,
                        0,
                    )?;
                    env.quote_at_oracle(&ctx.keys, seq, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(68); // OracleHalted
                    let seq = env.oracle.push_with(
                        &env.surf,
                        &env.payer,
                        PRICE,
                        10_000,
                        doppler_types::STATUS_DEGRADED_FOR_TRADING,
                        0,
                    )?;
                    env.quote_at_oracle(&ctx.keys, seq, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(69); // OracleDegraded
                    Ok(())
                }),
            ),
            (
                "D6_deviation_band_rejected",
                Box::new(|| {
                    // Bid 3% below the index at a 100 bps band.
                    env.quote(
                        &ctx.keys,
                        PRICE,
                        145_500_000,
                        20,
                        ASK,
                        20,
                        QuoteMode::BothSides,
                    )?
                    .assert_custom(75); // QuoteDeviationExceeded
                    Ok(())
                }),
            ),
            (
                "D7_cancel_available_under_stale_oracle",
                Box::new(|| {
                    // Make the feed stale, then cancel: must succeed regardless.
                    env.oracle
                        .push_with(&env.surf, &env.payer, PRICE, 10_000, 0, -60_000)?;
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "D8_proposal_replay_and_expiry_rejected",
                Box::new(|| {
                    // Replay: proposal sequence <= last accepted.
                    let oracle_seq = env.oracle.push_price(&env.surf, &env.payer, PRICE)?;
                    let slot = env.surf.slot()?;
                    let stale_seq = {
                        let cfg = vault::read_config(&env.surf)?;
                        cfg.last_proposal_sequence
                    };
                    let p = itests::proposals::proposal(
                        &ctx.keys.orderbook,
                        stale_seq,
                        slot + 100,
                        BID,
                        20,
                        ASK,
                        20,
                        oracle_seq,
                        QuoteMode::BothSides,
                    );
                    let ix = vault::replace_quote_pair(
                        &env.surf,
                        &env.strategy.pubkey(),
                        &ctx.keys,
                        &p,
                    )?;
                    env.send_pv(Tag::ReplaceQuotePair, &[&env.strategy], ix)?
                        .assert_custom(61); // SequenceNotAdvanced

                    // Expired: valid_until_slot in the past.
                    let oracle_seq = env.oracle.push_price(&env.surf, &env.payer, PRICE)?;
                    let slot = env.surf.slot()?;
                    let p = itests::proposals::proposal(
                        &ctx.keys.orderbook,
                        env.prop.next_sequence(),
                        slot.saturating_sub(5),
                        BID,
                        20,
                        ASK,
                        20,
                        oracle_seq,
                        QuoteMode::BothSides,
                    );
                    let ix = vault::replace_quote_pair(
                        &env.surf,
                        &env.strategy.pubkey(),
                        &ctx.keys,
                        &p,
                    )?;
                    env.send_pv(Tag::ReplaceQuotePair, &[&env.strategy], ix)?
                        .assert_custom(62); // ProposalExpired

                    // Too long-lived: window beyond max_quote_age_slots (150).
                    let oracle_seq = env.oracle.push_price(&env.surf, &env.payer, PRICE)?;
                    let slot = env.surf.slot()?;
                    let p = itests::proposals::proposal(
                        &ctx.keys.orderbook,
                        env.prop.next_sequence(),
                        slot + 10_000,
                        BID,
                        20,
                        ASK,
                        20,
                        oracle_seq,
                        QuoteMode::BothSides,
                    );
                    let ix = vault::replace_quote_pair(
                        &env.surf,
                        &env.strategy.pubkey(),
                        &ctx.keys,
                        &p,
                    )?;
                    env.send_pv(Tag::ReplaceQuotePair, &[&env.strategy], ix)?
                        .assert_custom(63); // ProposalTooLongLived
                    Ok(())
                }),
            ),
        ],
    );
}
