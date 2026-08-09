//! Settlement watcher (PRD §11.7): the single-key daemon that drives the
//! two-phase deposit machine (PRD §7.3) idempotently.
//!
//! Every transition is decided from freshly-read on-chain state, never from
//! the local cursor file. Steps already taken are skipped; ambiguous
//! failures are retried only after re-reading. The `MagicBlock` private rail
//! is represented by the deterministic intake watcher (same settlement
//! envelope; see `magicblock_adapter`).
//!
//! Privacy: info-level logs carry batch ids/amounts/status only — never
//! receipt ids or deposit identities.

mod b64;
mod chain;
mod ixn;
mod machine;
mod magicblock_adapter;
mod pda;
mod state;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;

use chain::{ChainSender, RpcChain};
use ixn::{LedgerKeys, VaultKeys};
use shared_types::{
    ActivateSharesArgs, CreateBatchArgs, OpenEpochArgs, SettleBatchArgs, SettlementKind,
    u128_to_le,
};

#[derive(Parser)]
#[command(
    name = "settlement-watcher",
    about = "Idempotent deposit/withdrawal settlement keeper (deterministic MagicBlock adapter)"
)]
struct Cli {
    #[arg(long, default_value = "http://127.0.0.1:8899")]
    rpc_url: String,
    #[arg(long)]
    settlement_keypair: std::path::PathBuf,
    /// prop-vault program id.
    #[arg(long, default_value = "CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3")]
    vault_program: Pubkey,
    /// private-ledger program id.
    #[arg(long, default_value = "5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ")]
    ledger_program: Pubkey,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Watch the intake account and drive pending deposits to activation.
    Run {
        #[arg(long)]
        intake: Pubkey,
        #[arg(long, default_value = "target/settlement-cursor.json")]
        state: std::path::PathBuf,
        #[arg(long, default_value_t = 2_000)]
        interval_ms: u64,
        /// Process one tick and exit (used by tests/operators).
        #[arg(long)]
        once: bool,
    },
    OpenEpoch {
        #[arg(long)]
        epoch: u64,
        #[arg(long)]
        end_slot: u64,
    },
    CloseEpoch,
    CreateWithdrawalBatch {
        #[arg(long)]
        batch_id: u64,
        #[arg(long)]
        shares: u128,
        #[arg(long, value_parser = pda::parse_hex32)]
        receipt_root: [u8; 32],
        #[arg(long)]
        payout: Pubkey,
    },
    SettleWithdrawalBatch {
        #[arg(long)]
        batch_id: u64,
        #[arg(long)]
        payment_sig: String,
        #[arg(long)]
        payout: Pubkey,
    },
    ActivateShares {
        #[arg(long, value_parser = pda::parse_hex32)]
        receipt_id: [u8; 32],
        #[arg(long)]
        client_ref_id: u64,
        #[arg(long)]
        batch_id: u64,
        #[arg(long)]
        shares: u128,
    },
    ConfirmPayment {
        #[arg(long, value_parser = pda::parse_hex32)]
        receipt_id: [u8; 32],
        #[arg(long)]
        client_ref_id: u64,
        #[arg(long)]
        payment_sig: String,
    },
}

fn load_keypair(path: &std::path::Path) -> Result<Keypair> {
    let raw = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let bytes: Vec<u8> = serde_json::from_str(&raw).context("keypair json")?;
    Keypair::try_from(bytes.as_slice()).context("keypair bytes")
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    let keypair = load_keypair(&cli.settlement_keypair)?;
    let signer = keypair.pubkey();
    let chain = RpcChain::new(&cli.rpc_url, keypair);

    let config = pda::config(&cli.vault_program);
    let cfg = machine::read_vault_config(&chain, &config)?;
    let vault = VaultKeys {
        program: cli.vault_program,
        config,
        settlement_signer: signer,
        usdc_vault: Pubkey::new_from_array(cfg.usdc_vault),
    };
    let ledger = LedgerKeys {
        program: cli.ledger_program,
        config: pda::ledger_config(&cli.ledger_program),
        settlement_signer: signer,
    };

    match cli.cmd {
        Cmd::Run {
            intake,
            state,
            interval_ms,
            once,
        } => loop {
            let mut cursor = state::load(&state, &intake.to_string())?;
            let n = machine::tick(&chain, &chain, &vault, &ledger, &intake, &mut cursor)?;
            state::save(&state, &cursor)?;
            if n > 0 {
                tracing::info!(actions = n, "settlement tick complete");
            }
            if once {
                break Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(interval_ms));
        },
        Cmd::OpenEpoch { epoch, end_slot } => {
            let ix = ixn::open_epoch(&vault, &OpenEpochArgs { epoch, end_slot });
            let sig = chain.send("open-epoch", &[ix])?;
            println!("{sig}");
            Ok(())
        }
        Cmd::CloseEpoch => {
            let ix = ixn::close_epoch(&vault, cfg.current_epoch);
            let sig = chain.send("close-epoch", &[ix])?;
            println!("{sig}");
            Ok(())
        }
        Cmd::CreateWithdrawalBatch {
            batch_id,
            shares,
            receipt_root,
            payout,
        } => {
            let args = CreateBatchArgs {
                epoch: cfg.current_epoch,
                batch_id,
                amount_e6: 0,
                shares: u128_to_le(shares),
                receipt_root,
            };
            let ix = ixn::create_batch(&vault, SettlementKind::Withdrawal, &payout, &args);
            println!("{}", chain.send("create-withdrawal-batch", &[ix])?);
            Ok(())
        }
        Cmd::SettleWithdrawalBatch {
            batch_id,
            payment_sig,
            payout,
        } => {
            let args = SettleBatchArgs {
                epoch: cfg.current_epoch,
                batch_id,
                settled_signature_hash: magicblock_adapter::settlement_sig_hash(&payment_sig)?,
            };
            let ix = ixn::settle_withdrawal_batch(&vault, &payout, &args);
            println!("{}", chain.send("settle-withdrawal-batch", &[ix])?);
            Ok(())
        }
        Cmd::ActivateShares {
            receipt_id,
            client_ref_id,
            batch_id,
            shares,
        } => {
            let args = ActivateSharesArgs {
                batch_id,
                activation_epoch: cfg.current_epoch,
                shares: u128_to_le(shares),
                min_lock_epochs: cfg.risk.min_lock_epochs,
                _pad: [0; 6],
            };
            let ix = ixn::activate_shares(&ledger, &receipt_id, client_ref_id, &args);
            println!("{}", chain.send("activate-shares", &[ix])?);
            Ok(())
        }
        Cmd::ConfirmPayment {
            receipt_id,
            client_ref_id,
            payment_sig,
        } => {
            let hash = magicblock_adapter::settlement_sig_hash(&payment_sig)?;
            let ix = ixn::confirm_payment(&ledger, &receipt_id, client_ref_id, hash);
            println!("{}", chain.send("confirm-payment", &[ix])?);
            Ok(())
        }
    }
}
