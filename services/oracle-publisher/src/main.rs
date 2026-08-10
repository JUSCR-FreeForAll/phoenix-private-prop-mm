//! `oracle-publisher` — mm-oracle feed lifecycle and publishing loop
//! (PRD §11.6).
//!
//! * `create-feed` creates the 40-byte feed account with system
//!   `CreateAccountWithSeed` (base = publisher, owner = mm-oracle program)
//!   and prints its address. Idempotent.
//! * `publish` samples the configured sources each tick, aggregates them with
//!   the PRD §8.3 robust-median policy ([`sources::aggregate`]) and sends the
//!   raw 40-byte update (`sequence u64 LE ++ MmOraclePayload`, no
//!   discriminator) to the feed. The next sequence is derived from the feed
//!   account read back each tick (stored sequence + 1), so restarts and
//!   competing publishers are handled without local state.
//!
//! Key isolation (PRD §11.6): this binary links no strategy, risk, venue, or
//! settlement code — asserted by the `no_strategy_or_settlement_deps` test.
//! The publisher keypair is loaded, used for signing, and never logged.

mod sources;

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use clap::{Args, Parser, Subcommand};
use doppler_types::{MmOracle, MmOraclePayload};
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::nonblocking::rpc_client::RpcClient;
use solana_signer::Signer as _;
use solana_transaction::Transaction;
use sources::{aggregate, Observation, Source};

/// mm-oracle program id (docs/reference/private-ledger-abi.md).
const MM_ORACLE_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag");

/// Total attempts for each RPC operation before the process exits non-zero.
const RPC_ATTEMPTS: u32 = 3;
const RPC_RETRY_BACKOFF: Duration = Duration::from_millis(500);

#[derive(Parser)]
#[command(
    name = "oracle-publisher",
    version,
    about = "mm-oracle feed publisher (PRD §11.6): create seed-derived feed accounts and \
             publish robust-median index updates",
    long_about = "mm-oracle feed publisher (PRD §11.6).\n\n\
        Feeds are plain 40-byte accounts created with create_account_with_seed \
        (base = publisher key, owner = mm-oracle program). Updates are the raw \
        40 bytes `sequence u64 LE ++ MmOraclePayload` — no discriminator.\n\n\
        v0 sources are deterministic dev/test inputs (static, jitter, file); \
        production market-data adapters are deployment configuration, not code \
        changes (PRD §8.3)."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the 40-byte feed account (idempotent) and print its address.
    CreateFeed(CreateFeedArgs),
    /// Publish oracle updates to an existing feed on an interval.
    Publish(PublishArgs),
}

#[derive(Args)]
struct CreateFeedArgs {
    /// JSON-RPC endpoint, e.g. `http://127.0.0.1:8899`
    #[arg(long)]
    rpc_url: String,
    /// Path to the publisher keypair JSON file (also pays rent).
    #[arg(long)]
    publisher_keypair: PathBuf,
    /// Human-readable seed string, e.g. "SOL-PERP/IDX". The feed address is
    /// `create_with_seed(publisher, seed, mm-oracle program)`.
    #[arg(long)]
    seed: String,
}

#[derive(Args)]
struct PublishArgs {
    /// JSON-RPC endpoint, e.g. `http://127.0.0.1:8899`
    #[arg(long)]
    rpc_url: String,
    /// Path to the publisher keypair JSON file (must match the program's
    /// admin key).
    #[arg(long)]
    publisher_keypair: PathBuf,
    /// Seed string the feed was created with.
    #[arg(long)]
    seed: String,
    /// Comma-separated source specs: `static:<price_e6>`,
    /// `jitter:<price_e6>:<bps>`, `file:<path>` (JSON `{"price_e6": u64}`,
    /// re-read each tick).
    #[arg(long)]
    source: String,
    /// Milliseconds between updates.
    #[arg(long, default_value_t = 1_000)]
    interval_ms: u64,
    /// Publish exactly one update, then exit (used by integration tests).
    #[arg(long)]
    once: bool,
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
        Command::CreateFeed(args) => create_feed(&args).await,
        Command::Publish(args) => publish(&args).await,
    }
}

/// Load the publisher keypair. The secret is never logged or echoed; errors
/// mention only the path.
fn load_keypair(path: &Path) -> Result<Keypair> {
    solana_keypair::read_keypair_file(path)
        .map_err(|e| anyhow!("failed to read publisher keypair {}: {e}", path.display()))
}

/// Run `op` up to [`RPC_ATTEMPTS`] times with a fixed backoff; the caller
/// exits non-zero when the final attempt fails.
async fn with_retries<T, F, Fut>(what: &str, mut op: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut last_err = None;
    for attempt in 1..=RPC_ATTEMPTS {
        match op().await {
            Ok(value) => return Ok(value),
            Err(e) => {
                tracing::warn!(what, attempt, error = %format!("{e:#}"), "rpc call failed");
                last_err = Some(e);
                if attempt < RPC_ATTEMPTS {
                    tokio::time::sleep(RPC_RETRY_BACKOFF).await;
                }
            }
        }
    }
    Err(last_err.expect("at least one attempt ran"))
        .with_context(|| format!("{what}: giving up after {RPC_ATTEMPTS} attempts"))
}

fn derive_feed(publisher: &Pubkey, seed: &str) -> Result<Pubkey> {
    Pubkey::create_with_seed(publisher, seed, &MM_ORACLE_PROGRAM_ID)
        .map_err(|e| anyhow!("cannot derive feed address from seed `{seed}`: {e}"))
}

async fn create_feed(args: &CreateFeedArgs) -> Result<()> {
    let publisher = load_keypair(&args.publisher_keypair)?;
    let publisher_pk = publisher.pubkey();
    let feed = derive_feed(&publisher_pk, &args.seed)?;
    let client =
        RpcClient::new_with_commitment(args.rpc_url.clone(), CommitmentConfig::confirmed());

    let existing = with_retries("getAccountInfo(feed)", || {
        let client = &client;
        async move {
            Ok(client
                .get_account_with_commitment(&feed, CommitmentConfig::confirmed())
                .await?
                .value)
        }
    })
    .await?;

    if let Some(account) = existing {
        if account.owner == MM_ORACLE_PROGRAM_ID && account.data.len() == MmOracle::LEN {
            tracing::info!(%feed, seed = args.seed, "feed already exists; nothing to do");
            println!("{feed}");
            return Ok(());
        }
        bail!(
            "account {feed} exists but is not a mm-oracle feed (owner {}, {} bytes; expected \
             owner {MM_ORACLE_PROGRAM_ID}, {} bytes)",
            account.owner,
            account.data.len(),
            MmOracle::LEN
        );
    }

    let lamports = with_retries("getMinimumBalanceForRentExemption", || {
        let client = &client;
        async move {
            Ok(client
                .get_minimum_balance_for_rent_exemption(MmOracle::LEN)
                .await?)
        }
    })
    .await?;

    let ix = solana_system_interface::instruction::create_account_with_seed(
        &publisher_pk,
        &feed,
        &publisher_pk,
        &args.seed,
        lamports,
        MmOracle::LEN as u64,
        &MM_ORACLE_PROGRAM_ID,
    );
    let tx = send_signed(&client, &publisher, &[ix], "createAccountWithSeed").await?;
    tracing::info!(%feed, seed = args.seed, signature = %tx.signatures[0], "feed created");
    println!("{feed}");
    Ok(())
}

/// Sign `instructions` with the publisher and send with retries.
async fn send_signed(
    client: &RpcClient,
    publisher: &Keypair,
    instructions: &[Instruction],
    what: &str,
) -> Result<solana_transaction::Transaction> {
    let blockhash = with_retries("getLatestBlockhash", || async move {
        Ok(client.get_latest_blockhash().await?)
    })
    .await?;
    let tx = Transaction::new_signed_with_payer(
        instructions,
        Some(&publisher.pubkey()),
        &[publisher],
        blockhash,
    );
    with_retries(what, || {
        let tx = tx.clone();
        async move {
            client.send_and_confirm_transaction(&tx).await?;
            Ok(())
        }
    })
    .await?;
    Ok(tx)
}

async fn publish(args: &PublishArgs) -> Result<()> {
    let publisher = load_keypair(&args.publisher_keypair)?;
    let publisher_pk = publisher.pubkey();
    let feed = derive_feed(&publisher_pk, &args.seed)?;
    let sources = Source::parse_list(&args.source)?;
    let client =
        RpcClient::new_with_commitment(args.rpc_url.clone(), CommitmentConfig::confirmed());
    tracing::info!(
        publisher = %publisher_pk,
        %feed,
        seed = args.seed,
        sources = sources.len(),
        interval_ms = args.interval_ms,
        once = args.once,
        "publishing"
    );

    let mut ticker = tokio::time::interval(Duration::from_millis(args.interval_ms.max(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut tick: u64 = 0;
    loop {
        ticker.tick().await;
        let mut healthy: Vec<Observation> = Vec::with_capacity(sources.len());
        for (index, source) in sources.iter().enumerate() {
            match source.sample(tick) {
                Ok(observation) => healthy.push(observation),
                Err(e) => tracing::warn!(
                    index,
                    kind = source.kind(),
                    error = %format!("{e:#}"),
                    "source unhealthy this tick"
                ),
            }
        }
        tick += 1;

        let Some(agg) = aggregate(&healthy, sources.len()) else {
            if args.once {
                bail!("no healthy price source; nothing published");
            }
            tracing::warn!("no healthy price source; skipping this tick");
            continue;
        };

        publish_update(&client, &publisher, feed, &agg).await?;
        if args.once {
            return Ok(());
        }
    }
}

/// Read the feed's stored sequence, then send `stored + 1` with the freshly
/// aggregated payload. Exactly 40 bytes of instruction data; accounts per the
/// mm-oracle ABI: `[publisher signer (ro), feed (w)]`.
async fn publish_update(
    client: &RpcClient,
    publisher: &Keypair,
    feed: Pubkey,
    agg: &sources::Aggregate,
) -> Result<()> {
    let account = with_retries("getAccountInfo(feed)", || async move {
        Ok(client
            .get_account_with_commitment(&feed, CommitmentConfig::confirmed())
            .await?
            .value)
    })
    .await?
    .with_context(|| format!("feed {feed} does not exist; run create-feed first"))?;
    let stored = MmOracle::read(&account.data).with_context(|| {
        format!(
            "feed {feed} holds {} bytes; expected exactly {} — not a mm-oracle feed",
            account.data.len(),
            MmOracle::LEN
        )
    })?;

    let update = MmOracle {
        sequence: stored.sequence + 1,
        payload: MmOraclePayload {
            price_e6: agg.price_e6,
            confidence_e6: agg.confidence_e6,
            publish_ts_ms: now_ms(),
            source_count: agg.source_count,
            status_flags: agg.status_flags,
            reserved: [0; 6],
        },
    };
    let ix = Instruction::new_with_bytes(
        MM_ORACLE_PROGRAM_ID,
        &update.write(),
        vec![
            AccountMeta::new_readonly(publisher.pubkey(), true),
            AccountMeta::new(feed, false),
        ],
    );
    send_signed(client, publisher, &[ix], "sendTransaction(update)").await?;
    tracing::info!(
        sequence = update.sequence,
        price_e6 = agg.price_e6,
        confidence_e6 = agg.confidence_e6,
        source_count = agg.source_count,
        status_flags = agg.status_flags,
        "published update"
    );
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    /// PRD §11.6 key isolation: the publisher binary must never link
    /// strategy, risk, venue, or settlement code, so a compromise of any of
    /// those crates cannot reach the signing key. Asserted at the dependency
    /// level: the manifest must not name them.
    #[test]
    fn no_strategy_or_settlement_deps() {
        let manifest = include_str!("../Cargo.toml");
        let banned = [
            "strategy-core",
            "risk-engine",
            "execution-model",
            "venue",
            "shared-types",
            "vault-math",
            "replay-format",
            "phoenix-rise",
        ];
        for name in banned {
            let needle = format!("{name} =");
            assert!(
                !manifest.contains(&needle),
                "oracle-publisher must not depend on `{name}` (PRD §11.6 key isolation)"
            );
        }
    }
}
