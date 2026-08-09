//! `phoenix-recorder` — market-state capture into the replay format
//! (PRD §11.3).
//!
//! Polls the Rise orderbook account (and, when given, a mm-oracle feed) over
//! JSON-RPC on a fixed cadence and appends derived events to an append-only
//! recording: `<out-dir>/<name>.jsonl` plus a sha256 manifest written at
//! finalization (SIGINT or `--duration-s`). Polling is the v0 transport;
//! WebSocket subscription slots in behind the same [`pipeline::ChainView`]
//! trait later.
//!
//! Gap policy (PRD alerting hook): a failed poll is logged and skipped; more
//! than `--max-consecutive-failures` in a row finalizes the manifest (the
//! recording stays verifiable) and exits non-zero.
//!
//! See [`pipeline`] for the v0 honesty notes on what is and is not
//! reconstructed from raw account data.

mod header;
mod pipeline;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use pipeline::{capture_tick, ChainSample, ChainView, LevelsSource, Recorder};
use replay_format::RecordingWriter;
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;

#[derive(Parser)]
#[command(
    name = "phoenix-recorder",
    version,
    about = "Record Rise market state into an append-only replay-format recording (PRD §11.3)",
    long_about = "Record Rise market state into an append-only replay-format recording \
        (PRD §11.3).\n\n\
        Each tick polls the orderbook account (market_status, order_sequence, \
        trade_sequence from the documented header offsets) and, when configured, the \
        mm-oracle feed. Index events are emitted when the feed sequence advances; Trade \
        events approximate fills from the trade_sequence delta priced at the latest \
        index observation (aggressor unknown, recorded as Bid). Full L2 book \
        reconstruction from raw account internals is future work: book snapshots come \
        from --levels-source. The v0 recorder validates the schema, integrity, and \
        cadence machinery; production capture feeds richer sources through the same \
        pipeline."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start recording until SIGINT or --duration-s elapses.
    Record(RecordArgs),
}

#[derive(Args)]
struct RecordArgs {
    /// JSON-RPC endpoint, e.g. `http://127.0.0.1:8899`
    #[arg(long)]
    rpc_url: String,
    /// Rise orderbook account to poll.
    #[arg(long)]
    orderbook: Pubkey,
    /// mm-oracle feed account (optional; enables Index events and trade
    /// pricing).
    #[arg(long)]
    feed: Option<Pubkey>,
    /// Directory for `<name>.jsonl` and `<name>.manifest.json` (created if
    /// missing).
    #[arg(long)]
    out_dir: PathBuf,
    /// Recording name (data file stem).
    #[arg(long)]
    name: String,
    /// Poll cadence in milliseconds.
    #[arg(long, default_value_t = 100)]
    interval_ms: u64,
    /// Stop and finalize after this many seconds (default: run until SIGINT).
    #[arg(long)]
    duration_s: Option<u64>,
    /// Book-level source: `none` (skip book events) or `sim:<path>` (JSONL of
    /// `{"bids": [{"price_e6", "lots"}...], "asks": [...]}` snapshots, one
    /// per tick, for testing).
    #[arg(long, default_value = "none")]
    levels_source: String,
    /// Finalize and exit non-zero after this many consecutive poll failures.
    #[arg(long, default_value_t = 50)]
    max_consecutive_failures: u32,
}

fn init_tracing() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    match Cli::parse().command {
        Command::Record(args) => record(args).await,
    }
}

/// Live [`ChainView`]: one `getSlot` plus `getAccountInfo` per configured
/// account per tick.
struct RpcChainView {
    client: RpcClient,
    orderbook: Pubkey,
    feed: Option<Pubkey>,
}

impl ChainView for RpcChainView {
    async fn fetch(&mut self) -> Result<ChainSample> {
        let slot = self.client.get_slot().await.context("getSlot")?;
        let orderbook = self
            .client
            .get_account(&self.orderbook)
            .await
            .context("getAccountInfo(orderbook)")?
            .data;
        let feed = match self.feed {
            Some(feed) => Some(
                self.client
                    .get_account(&feed)
                    .await
                    .context("getAccountInfo(feed)")?
                    .data,
            ),
            None => None,
        };
        Ok(ChainSample {
            slot,
            orderbook,
            feed,
        })
    }
}

async fn record(args: RecordArgs) -> Result<()> {
    std::fs::create_dir_all(&args.out_dir)
        .with_context(|| format!("create out dir {}", args.out_dir.display()))?;
    let levels = LevelsSource::from_spec(&args.levels_source)?;
    let feed_desc = match args.feed {
        Some(feed) => feed.to_string(),
        None => "none".to_owned(),
    };
    let description = format!(
        "phoenix-recorder v0 RPC-poll capture: orderbook {}, feed {feed_desc}, levels {}, \
         interval {}ms. Trade prices approximate (latest index observation); see PRD §11.3.",
        args.orderbook, args.levels_source, args.interval_ms
    );
    let created_by = concat!("phoenix-recorder ", env!("CARGO_PKG_VERSION"));

    let mut writer = RecordingWriter::create(&args.out_dir, &args.name, &description, created_by)?;
    let data_path = writer.data_path().to_path_buf();
    let manifest_path = writer.manifest_path().to_path_buf();
    let mut recorder = Recorder::new(levels);
    let mut view = RpcChainView {
        client: RpcClient::new_with_commitment(args.rpc_url.clone(), CommitmentConfig::confirmed()),
        orderbook: args.orderbook,
        feed: args.feed,
    };

    tracing::info!(
        orderbook = %args.orderbook,
        feed = feed_desc,
        data = %data_path.display(),
        interval_ms = args.interval_ms,
        duration_s = args.duration_s,
        "recording"
    );

    let mut ticker = tokio::time::interval(Duration::from_millis(args.interval_ms.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let deadline = args
        .duration_s
        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds));
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);

    let mut consecutive_failures: u32 = 0;
    let mut failure_overflow = false;
    loop {
        tokio::select! {
            _ = &mut ctrl_c => {
                tracing::info!("SIGINT received; finalizing recording");
                break;
            }
            _ = ticker.tick() => {
                match capture_tick(&mut view, &mut recorder, &mut writer, now_ms()).await {
                    Ok(appended) => {
                        consecutive_failures = 0;
                        if appended > 0 {
                            tracing::debug!(appended, total = writer.record_count(), "tick");
                        }
                    }
                    Err(e) => {
                        consecutive_failures += 1;
                        tracing::warn!(
                            consecutive_failures,
                            max = args.max_consecutive_failures,
                            error = %format!("{e:#}"),
                            "poll failed; continuing"
                        );
                        if consecutive_failures > args.max_consecutive_failures {
                            failure_overflow = true;
                            break;
                        }
                    }
                }
                if deadline.is_some_and(|at| tokio::time::Instant::now() >= at) {
                    tracing::info!("duration elapsed; finalizing recording");
                    break;
                }
            }
        }
    }

    let manifest = writer.finalize()?;
    tracing::info!(
        records = manifest.record_count,
        sha256 = manifest.sha256_hex,
        skipped_trades = recorder.skipped_trades(),
        manifest = %manifest_path.display(),
        "recording finalized"
    );
    println!("{}", manifest_path.display());
    if failure_overflow {
        anyhow::bail!(
            "exceeded {} consecutive poll failures; recording finalized at {} records",
            args.max_consecutive_failures,
            manifest.record_count
        );
    }
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
