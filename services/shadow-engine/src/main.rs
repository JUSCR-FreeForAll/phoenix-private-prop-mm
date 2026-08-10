//! Shadow engine (PRD §11.5, §14.7 stage 2).
//!
//! Consumes a `replay-format` stream (a finished recording, or one being
//! appended to by `phoenix-recorder` via `--follow`) and runs the full v0
//! strategy against THREE virtual accounts — one per fill model — emitting an
//! append-only `WOULD_*` decision log. No Solana transaction can be built or
//! submitted by this binary: the capability is absent from its dependency
//! graph, not merely disabled (see `tests/no_transaction_path.rs`).
//!
//! Checkpointing: the checkpoint stores the last processed record seq. On
//! resume the engine re-folds the stream from genesis (deterministically
//! reconstructing identical state) and suppresses re-emission of records at
//! or below the checkpoint. `verify-replay` re-runs a recording and diffs the
//! produced log against an existing one.

use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, ensure, Context, Result};
use clap::{Parser, Subcommand};
use driver::{make_policy, Driver, DriverEvent, PolicyKind};
use execution_model::{FillModelKind, SimConfig};
use replay_format::{RecordingReader, ReplayRecord};
use serde::{Deserialize, Serialize};

const TICK_E6: u64 = 1_000;
const DIVISOR: u64 = 100;
const SNAPSHOT_EVERY: u64 = 500;

#[derive(Parser)]
#[command(
    name = "shadow-engine",
    about = "No-money shadow trading: real market data in, WOULD_* decisions out, zero transactions"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run over a recording (optionally following live appends).
    Run {
        #[arg(long)]
        recording: PathBuf,
        /// Keep polling the file for new records until interrupted.
        #[arg(long)]
        follow: bool,
        #[arg(long, default_value = "target/shadow/checkpoint.json")]
        checkpoint: PathBuf,
        #[arg(long, default_value = "target/shadow")]
        out: PathBuf,
        #[arg(long, default_value_t = 10_000_000_000)]
        virtual_collateral_e6: u64,
    },
    /// Re-run a recording and verify the shadow log is reproduced exactly.
    VerifyReplay {
        #[arg(long)]
        recording: PathBuf,
        #[arg(long)]
        shadow_log: PathBuf,
        #[arg(long, default_value_t = 10_000_000_000)]
        virtual_collateral_e6: u64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
struct Checkpoint {
    last_seq: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
struct LogLine {
    model: String,
    #[serde(flatten)]
    event: DriverEvent,
}

#[derive(Debug, Serialize, Deserialize)]
struct SnapshotLine {
    kind: &'static str,
    seq: u64,
    model: String,
    summary: execution_model::SimSummary,
}

pub struct ShadowEngine {
    drivers: Vec<(FillModelKind, Driver)>,
    pub emitted: u64,
}

fn model_name(k: FillModelKind) -> &'static str {
    match k {
        FillModelKind::Optimistic => "optimistic",
        FillModelKind::QueueAware => "queue_aware",
        FillModelKind::Adversarial => "adversarial",
    }
}

impl ShadowEngine {
    pub fn new(virtual_collateral_e6: u64) -> Self {
        let drivers = [
            FillModelKind::Optimistic,
            FillModelKind::QueueAware,
            FillModelKind::Adversarial,
        ]
        .into_iter()
        .map(|kind| {
            let cfg = SimConfig {
                lot_notional_divisor: DIVISOR,
                initial_collateral_e6: virtual_collateral_e6,
                ..SimConfig::default()
            };
            (
                kind,
                Driver::new(kind, cfg, make_policy(PolicyKind::FullV0, TICK_E6, DIVISOR)),
            )
        })
        .collect();
        Self {
            drivers,
            emitted: 0,
        }
    }

    /// Process one record; emit decision lines when `emit` (checkpoint gate).
    pub fn step(&mut self, rec: &ReplayRecord, emit: bool, sink: &mut dyn Write) -> Result<()> {
        for (kind, d) in &mut self.drivers {
            let before = d.events.len();
            d.on_record(rec);
            if emit {
                for ev in &d.events[before..] {
                    let line = LogLine {
                        model: model_name(*kind).to_string(),
                        event: ev.clone(),
                    };
                    serde_json::to_writer(&mut *sink, &line)?;
                    sink.write_all(b"\n")?;
                    self.emitted += 1;
                }
                if rec.seq.is_multiple_of(SNAPSHOT_EVERY) {
                    let snap = SnapshotLine {
                        kind: "SNAPSHOT",
                        seq: rec.seq,
                        model: model_name(*kind).to_string(),
                        summary: d.summary(),
                    };
                    serde_json::to_writer(&mut *sink, &snap)?;
                    sink.write_all(b"\n")?;
                }
            }
            // Bound memory on long runs: events are already persisted.
            if d.events.len() > 100_000 {
                d.events.clear();
            }
        }
        Ok(())
    }
}

fn read_records(path: &Path) -> Result<Vec<ReplayRecord>> {
    RecordingReader::read_all(path).with_context(|| format!("reading {}", path.display()))
}

fn run(
    recording: &Path,
    follow: bool,
    checkpoint_path: &Path,
    out: &Path,
    virtual_collateral_e6: u64,
) -> Result<()> {
    std::fs::create_dir_all(out)?;
    let log_path = out.join("shadow-log.jsonl");
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;

    let resume_seq: Option<u64> = std::fs::read_to_string(checkpoint_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Checkpoint>(&s).ok())
        .map(|c| c.last_seq);
    if let Some(seq) = resume_seq {
        eprintln!("resuming from checkpoint seq {seq} (deterministic re-fold)");
    }

    let mut engine = ShadowEngine::new(virtual_collateral_e6);
    let mut last_seq = 0u64;
    let mut processed = 0usize;

    loop {
        let records = read_records(recording)?;
        for rec in records.iter().skip(processed) {
            engine.step(rec, resume_seq.is_none_or(|s| rec.seq > s), &mut log)?;
            last_seq = rec.seq;
            processed += 1;
            if processed.is_multiple_of(1000) {
                write_checkpoint(checkpoint_path, last_seq)?;
            }
        }
        write_checkpoint(checkpoint_path, last_seq)?;
        log.flush()?;
        if !follow {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    eprintln!(
        "shadow run complete: {} records, {} decision lines, log at {}",
        processed,
        engine.emitted,
        log_path.display()
    );
    for (kind, d) in &engine.drivers {
        eprintln!(
            "[{}] {}",
            model_name(*kind),
            serde_json::to_string(&d.summary())?
        );
    }
    Ok(())
}

fn write_checkpoint(path: &Path, last_seq: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, serde_json::to_string(&Checkpoint { last_seq })?)?;
    Ok(())
}

fn verify_replay(recording: &Path, shadow_log: &Path, collateral: u64) -> Result<()> {
    let records = read_records(recording)?;
    let mut engine = ShadowEngine::new(collateral);
    let mut buf: Vec<u8> = Vec::new();
    for rec in &records {
        engine.step(rec, true, &mut buf)?;
    }
    let reproduced: Vec<&str> = std::str::from_utf8(&buf)?.lines().collect();
    let existing = std::fs::read_to_string(shadow_log)?;
    let existing: Vec<&str> = existing.lines().collect();
    ensure!(
        reproduced.len() == existing.len(),
        "line count differs: reproduced {} vs log {}",
        reproduced.len(),
        existing.len()
    );
    for (i, (a, b)) in reproduced.iter().zip(existing.iter()).enumerate() {
        if a != b {
            bail!("divergence at line {i}:\n re-run: {a}\n log:    {b}");
        }
    }
    println!("verify-replay: {} lines identical", existing.len());
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Run {
            recording,
            follow,
            checkpoint,
            out,
            virtual_collateral_e6,
        } => run(&recording, follow, &checkpoint, &out, virtual_collateral_e6),
        Cmd::VerifyReplay {
            recording,
            shadow_log,
            virtual_collateral_e6,
        } => verify_replay(&recording, &shadow_log, virtual_collateral_e6),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_format::synthetic::{generate, GenParams, Scenario};

    fn run_records(records: &[ReplayRecord], emit_after: u64) -> Vec<u8> {
        let mut engine = ShadowEngine::new(10_000_000_000);
        let mut buf = Vec::new();
        for rec in records {
            engine.step(rec, rec.seq > emit_after, &mut buf).unwrap();
        }
        buf
    }

    /// PRD §14.7 shadow acceptance #3: a genesis run and a checkpoint-resumed
    /// run produce identical log suffixes.
    #[test]
    fn checkpoint_resume_is_deterministic() {
        let recs = generate(Scenario::MeanRevertingChop, 7, 90, &GenParams::default());
        let full = run_records(&recs, 0);
        let full_str = String::from_utf8(full).unwrap();

        let mid_seq = recs[recs.len() / 2].seq;
        let resumed = run_records(&recs, mid_seq);
        let resumed_str = String::from_utf8(resumed).unwrap();

        // The resumed log must be exactly the suffix of the full log made of
        // lines whose seq > mid_seq.
        let expected_suffix: Vec<&str> = full_str
            .lines()
            .filter(|l| {
                let v: serde_json::Value = serde_json::from_str(l).unwrap();
                v["seq"].as_u64().unwrap_or(0) > mid_seq
            })
            .collect();
        let resumed_lines: Vec<&str> = resumed_str.lines().collect();
        assert_eq!(expected_suffix, resumed_lines);
    }

    #[test]
    fn emits_would_events_and_zero_transactions() {
        let recs = generate(Scenario::StationarySymmetric, 3, 60, &GenParams::default());
        let buf = run_records(&recs, 0);
        let s = String::from_utf8(buf).unwrap();
        assert!(s.contains("WouldPlace"), "no WOULD_PLACE decisions emitted");
        // "signature" appearing anywhere in the decision log would indicate
        // transaction machinery; there is none.
        assert!(!s.to_lowercase().contains("signature"));
    }
}
