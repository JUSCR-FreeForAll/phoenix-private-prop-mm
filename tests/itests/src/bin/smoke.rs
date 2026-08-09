//! Manual smoke run of the full harness pipeline (not part of the suite).
//! `cargo run -p itests --bin smoke`

use anyhow::Result;
use itests::harness::{Env, VaultSetup};
use itests::vault;
use shared_types::{QuoteMode, u128_from_le};
use solana_signer::Signer;

fn main() -> Result<()> {
    let t0 = std::time::Instant::now();
    let env = Env::boot()?;
    println!("boot: {:?}", t0.elapsed());

    let t1 = std::time::Instant::now();
    let ctx = env.setup_vault(&VaultSetup::default())?;
    println!("vault setup: {:?}", t1.elapsed());

    let cfg = vault::read_config(&env.surf)?;
    println!(
        "config: state={} shares={} nav={} trader={}",
        cfg.state,
        u128_from_le(&cfg.total_shares),
        u128_from_le(&cfg.last_nav_e6),
        solana_pubkey::Pubkey::new_from_array(cfg.phoenix_trader),
    );

    let trader = vault::read_trader(&env.surf, &ctx.keys.trader)?;
    println!(
        "trader authority={} position_authority={} collateral={}",
        trader.authority, trader.position_authority, trader.quote_lot_collateral
    );
    assert_eq!(trader.authority, vault::vault_authority_pda());
    assert_eq!(trader.position_authority, vault::execution_authority_pda());

    // First quote end-to-end.
    let ob_before = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
    let out = env.quote(
        &ctx.keys,
        150_000_000,
        149_900_000,
        50,
        150_100_000,
        50,
        QuoteMode::BothSides,
    )?;
    println!(
        "quote: err={:?} cu={:?}\nlogs:\n{}",
        out.err,
        out.cu,
        out.logs.join("\n")
    );
    let ob_after = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
    println!(
        "order_sequence {} -> {}",
        ob_before.order_sequence, ob_after.order_sequence
    );

    let ix = vault::cancel_all(&env.surf, &env.strategy.pubkey(), &ctx.keys)?;
    let out = env.send_pv(
        shared_types::PropVaultInstruction::CancelAll,
        &[&env.strategy],
        ix,
    )?;
    println!("cancel_all: err={:?}", out.err);

    println!("TOTAL: {:?}", t0.elapsed());
    Ok(())
}
