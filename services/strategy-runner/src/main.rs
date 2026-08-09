//! Strategy runner (PRD §11.2): the same deterministic driver loop the
//! replay and shadow engines use, exposed as a thin operator binary.
//!
//! Venues available here: `replay` and `shadow` (both simulated fills over a
//! recording; `shadow` = adversarial model). The Surfpool venue lives in
//! `tests/itests`; a live funded venue is INTENTIONALLY ABSENT from this
//! workspace (PRD §11.1) — there is no flag that enables one.

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::Parser;
use driver::{Driver, MakerPolicy, policy::FullV0};
use execution_model::{FillModelKind, SimConfig};
use replay_format::RecordingReader;
use serde::Deserialize;

const TICK_E6: u64 = 1_000;
const DIVISOR: u64 = 100;

#[derive(Parser)]
#[command(name = "strategy-runner")]
struct Cli {
    /// `replay` (queue-aware fills) or `shadow` (adversarial fills). A live
    /// venue does not exist in this workspace.
    #[arg(long, default_value = "replay")]
    venue: String,
    #[arg(long)]
    recording: PathBuf,
    /// Optional TOML overrides for `StrategyParams` research defaults.
    #[arg(long)]
    params: Option<PathBuf>,
    #[arg(long, default_value = "target/runner")]
    out: PathBuf,
}

/// The operator-tunable subset of `StrategyParams` (all optional; anything
/// unset keeps `research_defaults()`).
#[derive(Debug, Default, Deserialize)]
struct ParamsOverride {
    maker_fee_bps_e2: Option<u32>,
    min_edge_bps_e2: Option<u32>,
    max_toxicity_bps: Option<u16>,
    inventory_skew_at_limit_bps: Option<u16>,
    soft_inventory_bps_nav: Option<u16>,
    hard_inventory_bps_nav: Option<u16>,
    base_order_notional_bps_nav: Option<u16>,
    max_quote_deviation_bps: Option<u16>,
    tick_size_e6: Option<u64>,
    lot_notional_divisor: Option<u64>,
}

#[allow(clippy::items_after_statements)]
fn main() -> Result<()> {
    let cli = Cli::parse();
    let model = match cli.venue.as_str() {
        "replay" => FillModelKind::QueueAware,
        "shadow" => FillModelKind::Adversarial,
        other => anyhow::bail!(
            "unknown venue `{other}` — only replay|shadow exist here; a live venue is \
             intentionally not part of this workspace"
        ),
    };

    let mut policy = FullV0::new(TICK_E6, DIVISOR);
    if let Some(path) = &cli.params {
        let raw = std::fs::read_to_string(path)?;
        let o: ParamsOverride = toml::from_str(&raw).context("parsing --params TOML")?;
        let p = &mut policy.params;
        macro_rules! apply {
            ($($f:ident),*) => { $( if let Some(v) = o.$f { p.$f = v; } )* };
        }
        apply!(
            maker_fee_bps_e2,
            min_edge_bps_e2,
            max_toxicity_bps,
            inventory_skew_at_limit_bps,
            soft_inventory_bps_nav,
            hard_inventory_bps_nav,
            base_order_notional_bps_nav,
            max_quote_deviation_bps,
            tick_size_e6,
            lot_notional_divisor
        );
        anyhow::ensure!(p.validate(), "params override failed validation");
    }

    let records = RecordingReader::read_all(&cli.recording)?;
    let cfg = SimConfig {
        lot_notional_divisor: DIVISOR,
        ..SimConfig::default()
    };
    let mut d = Driver::new(model, cfg, Box::new(policy) as Box<dyn MakerPolicy>);

    std::fs::create_dir_all(&cli.out)?;
    let log_path = cli.out.join("runner-log.jsonl");
    let mut log = std::io::BufWriter::new(std::fs::File::create(&log_path)?);
    for rec in &records {
        let before = d.events.len();
        d.on_record(rec);
        for ev in &d.events[before..] {
            use std::io::Write;
            serde_json::to_writer(&mut log, ev)?;
            log.write_all(b"\n")?;
        }
    }
    use std::io::Write;
    log.flush()?;

    println!("{}", serde_json::to_string_pretty(&d.summary())?);
    eprintln!(
        "decisions={} replaces={} holds={} cancels={} skipped_cross={} log={}",
        d.decisions,
        d.replaces,
        d.holds,
        d.cancels,
        d.skipped_cross,
        log_path.display()
    );
    Ok(())
}
