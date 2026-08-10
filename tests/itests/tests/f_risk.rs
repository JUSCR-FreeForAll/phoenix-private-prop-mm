//! Group F — Phoenix margin and risk transitions (PRD §14.4-F).
//!
//! Setup notes:
//! - Phoenix collateral is deliberately small ($100) so the margin-buffer
//!   gate is reachable with a u16 buffer parameter (F5).
//! - The drawdown gate measures against the EPOCH OPENING NAV, so the group
//!   closes epoch 1 (opened pre-funding at NAV 0) and opens a funded epoch 2
//!   before the F4 scenario.
//! - F4's ask is priced just above the fixture best bid so the taker's
//!   market buy hits OUR order and not the fixture maker/spline liquidity.

use anyhow::ensure;
use itests::harness::{run_group, Env, VaultSetup};
use itests::vault;
use shared_types::{PropVaultInstruction as Tag, QuoteMode, RiskConfig, VaultState, HALT_DRAWDOWN};
use solana_signer::Signer;

const PRICE: u64 = 150_000_000;
const BID: u64 = 149_900_000;
const ASK: u64 = 150_100_000;

fn set_risk(env: &Env, risk: &RiskConfig) {
    let ix = vault::set_risk_config(&env.admin.pubkey(), risk);
    env.send_pv(Tag::SetRiskConfig, &[&env.admin], ix)
        .unwrap()
        .assert_ok();
}

#[test]
fn group_f_risk() {
    let env = Env::boot().expect("env boot");
    let mut risk = RiskConfig::research_defaults();
    risk.max_order_notional_bps_nav = 500;
    // 3 bps: reachable by a ~$4.5 loss on ~$10k NAV in the F4 scenario.
    risk.max_epoch_drawdown_bps = 3;
    let ctx = env
        .setup_vault(&VaultSetup {
            risk,
            seed_deposit_e6: 10_000_000_000,
            phoenix_deposit_e6: 100_000_000, // $100 — see header note
            wire_phoenix: true,
        })
        .expect("vault setup");
    env.fix
        .update_oracle_price(&env.surf, "SOL", 150_000)
        .expect("phoenix oracle");

    let base_risk = risk;
    let sol_asset_id = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)
        .map(|o| u64::from(o.asset_id))
        .expect("orderbook");
    let inventory = |env: &Env| -> i64 {
        vault::read_trader(&env.surf, &ctx.keys.trader)
            .ok()
            .and_then(|t| {
                t.positions
                    .iter()
                    .find(|(a, _)| *a == sol_asset_id)
                    .map(|(_, b)| *b)
            })
            .unwrap_or(0)
    };

    run_group(
        "F",
        vec![
            (
                "F1_per_order_notional_cap",
                Box::new(|| {
                    // NAV ~10k, cap 5% => $500. 400 lots at $150 = $600 notional.
                    env.quote(&ctx.keys, PRICE, BID, 400, ASK, 400, QuoteMode::BothSides)?
                        .assert_custom(80); // RiskPerOrderNotional
                    Ok(())
                }),
            ),
            (
                "F2_net_inventory_cap",
                Box::new(|| {
                    // Tighten the net-inventory cap to 0.1% NAV (~$10): a normal
                    // 20-lot ($30) order breaches the projected-fill bound.
                    let mut tight = base_risk;
                    tight.max_net_inventory_bps_nav = 10;
                    set_risk(&env, &tight);
                    env.quote(&ctx.keys, PRICE, BID, 20, ASK, 20, QuoteMode::BothSides)?
                        .assert_custom(82); // RiskNetInventory
                    set_risk(&env, &base_risk);
                    Ok(())
                }),
            ),
            (
                "F3_crossed_quotes_rejected",
                Box::new(|| {
                    env.quote(&ctx.keys, PRICE, ASK, 20, BID, 20, QuoteMode::BothSides)?
                        .assert_custom(73); // CrossedQuotes (on-chain pre-check)
                    Ok(())
                }),
            ),
            (
                "F5_margin_buffer_gate",
                Box::new(|| {
                    // ~$100 free collateral in Phoenix. A $450-notional order at
                    // the implied 20% initial-margin fallback needs $90; with a
                    // 99.99% buffer that becomes ~$180 > free -> rejected.
                    let mut strict = base_risk;
                    strict.min_margin_buffer_bps = 9_999;
                    set_risk(&env, &strict);
                    let out =
                        env.quote(&ctx.keys, PRICE, BID, 300, ASK, 300, QuoteMode::BothSides)?;
                    let code = out.custom_code();
                    ensure!(
                        code == Some(83) || code == Some(76),
                        "expected margin gate, got {:?}",
                        out.err
                    );
                    set_risk(&env, &base_risk);
                    Ok(())
                }),
            ),
            (
                "F4_drawdown_transitions_to_reduce_only",
                Box::new(|| {
                    // Open a FUNDED epoch so the drawdown baseline is real.
                    env.sync_nav(&ctx.keys)?.assert_ok();
                    let ix = vault::close_epoch(&env.settlement.pubkey(), 1);
                    env.send_pv(Tag::CloseEpoch, &[&env.settlement], ix)?
                        .assert_ok();
                    let slot = env.surf.slot()?;
                    let ix = vault::open_epoch(&env.settlement.pubkey(), 2, slot + 100_000);
                    env.send_pv(Tag::OpenEpoch, &[&env.settlement], ix)?
                        .assert_ok();

                    // Ask just above the fixture best bid (149.5): best in book,
                    // so the taker buy fills US, not the fixture maker levels.
                    env.quote(
                        &ctx.keys,
                        PRICE,
                        149_000_000,
                        30,
                        149_600_000,
                        30,
                        QuoteMode::AskOnly,
                    )?
                    .assert_ok();
                    env.fix
                        .taker_market_order(&env.surf, "taker0", "SOL", true, 30)?
                        .assert_ok();
                    // Maker fills settle lazily; crank the permissionless
                    // update_trader_state before reading the position map.
                    let ix = vault::update_trader_state(&env.surf, &ctx.keys.trader, &ctx.keys)?;
                    env.surf
                        .send_ixs("crank-uts", &env.payer, &[], &[ix])?
                        .assert_ok();
                    let inv = inventory(&env);
                    println!("[F4] inventory after taker lift: {inv} lots");
                    ensure!(inv < 0, "vault should be short after its ask was lifted");

                    // Adverse move for a short: +10%.
                    env.fix.update_oracle_price(&env.surf, "SOL", 165_000)?;
                    env.oracle.push_price(&env.surf, &env.payer, 165_000_000)?;
                    env.sync_nav(&ctx.keys)?.assert_ok();

                    let cfg = vault::read_config(&env.surf)?;
                    ensure!(
                        cfg.state == VaultState::ReduceOnly as u8,
                        "state {} != ReduceOnly after drawdown",
                        cfg.state
                    );
                    ensure!(cfg.halt_flags & HALT_DRAWDOWN != 0, "HALT_DRAWDOWN not set");

                    // Risk-increasing quotes now rejected...
                    env.quote(
                        &ctx.keys,
                        165_000_000,
                        164_800_000,
                        10,
                        165_200_000,
                        10,
                        QuoteMode::BothSides,
                    )?
                    .assert_custom(60); // QuotingNotAllowed

                    // ...but a reduce-only order on the correct side works.
                    // NOTE: the BOOK is still at ~150 (only the index moved); a
                    // post-only bid must rest below the best ask (150.5).
                    let market = env.fix.market("SOL");
                    let ticks = market.price_e6_to_ticks(150_400_000);
                    let ix = vault::place_reduce_only(
                        &env.surf,
                        &env.strategy.pubkey(),
                        &env.admin.pubkey(),
                        false,
                        &ctx.keys,
                        ticks,
                        10,
                        0, // bid reduces a short
                    )?;
                    env.send_pv(Tag::PlaceReduceOnlyOrder, &[&env.strategy], ix)?
                        .assert_ok();
                    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
                    env.send_pv(Tag::CancelAll, &[&env.strategy], ix)?
                        .assert_ok();
                    Ok(())
                }),
            ),
            (
                "F4b_wrong_reduce_side_rejected",
                Box::new(|| {
                    ensure!(inventory(&env) < 0, "F4 must have left a short");
                    let market = env.fix.market("SOL");
                    let ticks = market.price_e6_to_ticks(166_000_000);
                    let ix = vault::place_reduce_only(
                        &env.surf,
                        &env.strategy.pubkey(),
                        &env.admin.pubkey(),
                        false,
                        &ctx.keys,
                        ticks,
                        10,
                        1, // ask on a short book = wrong side
                    )?;
                    env.send_pv(Tag::PlaceReduceOnlyOrder, &[&env.strategy], ix)?
                        .assert_custom(91); // WrongReduceSide
                    Ok(())
                }),
            ),
        ],
    );
}
