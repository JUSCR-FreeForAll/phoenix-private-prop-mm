//! Focused debug of the F4 fill path. `cargo run -p itests --bin debug_f4`

use anyhow::Result;
use itests::harness::{Env, VaultSetup};
use itests::vault;
use shared_types::QuoteMode;

fn main() -> Result<()> {
    let env = Env::boot()?;
    let ctx = env.setup_vault(&VaultSetup {
        phoenix_deposit_e6: 100_000_000,
        ..VaultSetup::default()
    })?;
    env.fix.update_oracle_price(&env.surf, "SOL", 150_000)?;

    let ob0 = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
    println!("order_sequence before quote: {}", ob0.order_sequence);
    let out = env.quote(
        &ctx.keys,
        150_000_000,
        149_000_000,
        30,
        149_600_000,
        30,
        QuoteMode::AskOnly,
    )?;
    println!("quote err={:?}", out.err);
    let ob1 = vault::read_orderbook(&env.surf, &ctx.keys.orderbook)?;
    println!("order_sequence after quote: {}", ob1.order_sequence);

    let taker = env.fix.actor("taker0");
    let t_before = vault::read_trader(&env.surf, &taker.trader_account)?;
    println!("taker0 positions before: {:?}", t_before.positions);

    let out = env
        .fix
        .taker_market_order(&env.surf, "taker0", "SOL", true, 30)?;
    println!("taker err={:?}", out.err);
    for l in &out.logs {
        println!("  {l}");
    }
    let t_after = vault::read_trader(&env.surf, &taker.trader_account)?;
    println!("taker0 positions after: {:?}", t_after.positions);
    let v = vault::read_trader(&env.surf, &ctx.keys.trader)?;
    println!("vault positions after: {:?}", v.positions);
    Ok(())
}
