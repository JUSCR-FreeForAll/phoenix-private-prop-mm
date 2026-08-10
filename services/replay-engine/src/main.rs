//! Deterministic replay engine (PRD §11.4, §14.6).
//!
//! Fill models are NEVER blended: every run is reported per model, and the
//! ADVERSARIAL model is the primary research gate. Results contain no wall
//! clock — reruns are byte-identical.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use driver::{make_policy, Driver, PolicyKind};
use execution_model::{FillModelKind, MarkoutReport, SimConfig};
use replay_format::{synthetic, RecordingReader, ReplayRecord};
use serde::{Deserialize, Serialize};

/// Scenario tick/lot wiring matches the synthetic SOL-PERP-like generator.
const TICK_E6: u64 = 1_000;
const DIVISOR: u64 = 100;

#[derive(Parser)]
#[command(
    name = "replay-engine",
    about = "Deterministic strategy replay over recorded/synthetic market events"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Run the full PRD §14.6 matrix: 10 scenarios x 4 makers x 3 fill models.
    RunMatrix {
        #[arg(long, default_value = "fixtures/synthetic")]
        fixtures: PathBuf,
        #[arg(long, default_value = "target/replay-report")]
        out: PathBuf,
    },
    /// Run a single recording through one maker and one fill model.
    Run {
        #[arg(long)]
        recording: PathBuf,
        #[arg(long, value_parser = parse_model)]
        fill_model: FillModelKind,
        #[arg(long, value_parser = parse_policy, default_value = "full_v0")]
        maker: PolicyKind,
        #[arg(long, default_value = "target/replay-report")]
        out: PathBuf,
    },
}

fn parse_model(s: &str) -> Result<FillModelKind, String> {
    match s {
        "optimistic" => Ok(FillModelKind::Optimistic),
        "queue_aware" => Ok(FillModelKind::QueueAware),
        "adversarial" => Ok(FillModelKind::Adversarial),
        _ => Err("expected optimistic|queue_aware|adversarial".into()),
    }
}

fn parse_policy(s: &str) -> Result<PolicyKind, String> {
    match s {
        "symmetric" => Ok(PolicyKind::Symmetric),
        "inventory" => Ok(PolicyKind::Inventory),
        "inventory_vol" => Ok(PolicyKind::InventoryVol),
        "full_v0" => Ok(PolicyKind::FullV0),
        _ => Err("expected symmetric|inventory|inventory_vol|full_v0".into()),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RunResult {
    pub scenario: String,
    pub fixture_sha256: String,
    pub policy: String,
    pub fill_model: String,
    pub summary: execution_model::SimSummary,
    pub markouts: MarkoutReport,
    pub decisions: u64,
    pub replaces: u64,
    pub holds: u64,
    pub cancels: u64,
    pub skipped_would_cross: u64,
    /// Fills inside stress windows (records within 2s after a >25 bps
    /// one-step index move) — the toxic-flow exposure proxy.
    pub toxic_fills: u64,
}

fn model_name(k: FillModelKind) -> &'static str {
    match k {
        FillModelKind::Optimistic => "optimistic",
        FillModelKind::QueueAware => "queue_aware",
        FillModelKind::Adversarial => "adversarial",
    }
}

/// Stress windows: ts ranges within 2s after a one-step index jump > 25 bps.
fn stress_windows(records: &[ReplayRecord]) -> Vec<(i64, i64)> {
    let mut out = Vec::new();
    let mut last_index: Option<u64> = None;
    for r in records {
        if let replay_format::ReplayEvent::Index { price_e6, .. } = &r.event {
            if let Some(prev) = last_index {
                if prev > 0 {
                    let bps = (i128::from(*price_e6) - i128::from(prev)).unsigned_abs() * 10_000
                        / u128::from(prev);
                    if bps > 25 {
                        out.push((r.ts_ms, r.ts_ms + 2_000));
                    }
                }
            }
            last_index = Some(*price_e6);
        }
    }
    out
}

fn run_one(
    scenario: &str,
    fixture_sha256: &str,
    records: &[ReplayRecord],
    policy: PolicyKind,
    model: FillModelKind,
) -> RunResult {
    let cfg = SimConfig {
        lot_notional_divisor: DIVISOR,
        initial_collateral_e6: 10_000_000_000, // 10k USDC research notional
        ..SimConfig::default()
    };
    let horizons = cfg.markout_horizons_ms.clone();
    let mut d = Driver::new(model, cfg, make_policy(policy, TICK_E6, DIVISOR));
    for r in records {
        d.on_record(r);
    }
    let windows = stress_windows(records);
    let toxic_fills = d
        .venue
        .sim()
        .account()
        .fills
        .iter()
        .filter(|f| windows.iter().any(|(a, b)| f.ts_ms >= *a && f.ts_ms <= *b))
        .count() as u64;
    RunResult {
        scenario: scenario.to_string(),
        fixture_sha256: fixture_sha256.to_string(),
        policy: policy.name().to_string(),
        fill_model: model_name(model).to_string(),
        summary: d.summary(),
        markouts: MarkoutReport::compute(d.venue.sim().account(), &horizons),
        decisions: d.decisions,
        replaces: d.replaces,
        holds: d.holds,
        cancels: d.cancels,
        skipped_would_cross: d.skipped_cross,
        toxic_fills,
    }
}

fn load_recording(path: &Path) -> Result<(Vec<ReplayRecord>, String)> {
    let records =
        RecordingReader::read_all(path).with_context(|| format!("reading {}", path.display()))?;
    let bytes = std::fs::read(path)?;
    let sha = hex::encode(<sha2::Sha256 as sha2::Digest>::digest(&bytes));
    Ok((records, sha))
}

fn ensure_fixtures(dir: &Path) -> Result<()> {
    let missing = synthetic::Scenario::ALL.iter().any(|s| {
        !dir.join(format!("{:02}_{}.jsonl", s.id(), s.name()))
            .exists()
    });
    if missing {
        std::fs::create_dir_all(dir)?;
        eprintln!(
            "generating synthetic scenario fixtures into {}",
            dir.display()
        );
        synthetic::write_scenario_files(dir)?;
    }
    Ok(())
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Run {
            recording,
            fill_model,
            maker,
            out,
        } => {
            let (records, sha) = load_recording(&recording)?;
            let name = recording
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let res = run_one(&name, &sha, &records, maker, fill_model);
            std::fs::create_dir_all(&out)?;
            let path = out.join(format!("{name}-{}-{}.json", res.policy, res.fill_model));
            std::fs::write(&path, serde_json::to_string_pretty(&res)?)?;
            println!("{}", serde_json::to_string_pretty(&res.summary)?);
            println!("wrote {}", path.display());
        }
        Cmd::RunMatrix { fixtures, out } => {
            ensure_fixtures(&fixtures)?;
            let mut matrix: BTreeMap<String, RunResult> = BTreeMap::new();
            for scenario in synthetic::Scenario::ALL {
                let path = fixtures.join(format!("{:02}_{}.jsonl", scenario.id(), scenario.name()));
                let (records, sha) = load_recording(&path)?;
                for policy in PolicyKind::ALL {
                    for model in [
                        FillModelKind::Optimistic,
                        FillModelKind::QueueAware,
                        FillModelKind::Adversarial,
                    ] {
                        let res = run_one(scenario.name(), &sha, &records, policy, model);
                        let key = format!(
                            "{}/{}/{}",
                            scenario.name(),
                            policy.name(),
                            model_name(model)
                        );
                        matrix.insert(key, res);
                    }
                }
                eprintln!("scenario {} done", scenario.name());
            }
            std::fs::create_dir_all(&out)?;
            std::fs::write(
                out.join("matrix.json"),
                serde_json::to_string_pretty(&matrix)?,
            )?;
            let md = summary_md(&matrix);
            std::fs::write(out.join("summary.md"), md)?;
            println!("wrote {}/matrix.json and summary.md", out.display());
        }
    }
    Ok(())
}

/// PRD §2.4 research-gate comparison, adversarial model only, full honesty.
fn summary_md(matrix: &BTreeMap<String, RunResult>) -> String {
    use std::fmt::Write;
    let mut md = String::new();
    let _ = writeln!(md, "# Replay matrix — research gates (PRD §2.4)\n");
    let _ = writeln!(
        md,
        "Primary gate: the **adversarial** fill model. Optimistic and \
         queue-aware results live in `matrix.json`; models are never blended.\n"
    );
    let _ = writeln!(
        md,
        "| scenario | policy | net capture e6 (after fees+funding) | realized e6 | peak inv (lots) | inv half-life ms | markout@5s e6/lot | toxic fills | fills |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|---|---|---|");
    for (key, r) in matrix {
        if !key.ends_with("/adversarial") {
            continue;
        }
        let net =
            r.summary.gross_spread_capture_e6 - r.summary.fees_e6.abs() + r.summary.funding_e6;
        let m5 = markout_at(r, 5_000);
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} | {m5:.1} | {} | {} |",
            r.scenario,
            r.policy,
            net,
            r.summary.realized_e6,
            r.summary.max_abs_inventory,
            r.summary
                .inventory_half_life_ms
                .map_or("-".into(), |v| v.to_string()),
            r.toxic_fills,
            r.summary.fills,
        );
    }
    let _ = writeln!(md, "\n## Gate check: full_v0 vs symmetric (adversarial)\n");
    let _ = writeln!(
        md,
        "| scenario | peak inv better-or-equal? | markout@5s better-or-equal? | fewer-or-equal toxic fills? |"
    );
    let _ = writeln!(md, "|---|---|---|");
    let scenarios: Vec<String> = matrix
        .values()
        .map(|r| r.scenario.clone())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    for s in scenarios {
        let get = |p: &str| matrix.get(&format!("{s}/{p}/adversarial"));
        let (Some(full), Some(base)) = (get("full_v0"), get("symmetric")) else {
            continue;
        };
        let cmp = |b: bool| if b { "yes" } else { "**no**" };
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} |",
            s,
            cmp(full.summary.max_abs_inventory <= base.summary.max_abs_inventory),
            cmp(markout_at(full, 5_000) >= markout_at(base, 5_000)),
            cmp(full.toxic_fills <= base.toxic_fills),
        );
    }
    md
}

fn markout_at(r: &RunResult, horizon_ms: i64) -> f64 {
    r.markouts
        .horizons
        .iter()
        .find(|h| h.horizon_ms == horizon_ms)
        .map_or(0.0, |h| h.mean_markout_e6_per_lot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use replay_format::synthetic::{generate, GenParams, Scenario};

    #[test]
    fn matrix_run_is_deterministic() {
        let recs = generate(Scenario::StationarySymmetric, 1, 60, &GenParams::default());
        let a = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::FullV0,
            FillModelKind::Adversarial,
        );
        let b = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::FullV0,
            FillModelKind::Adversarial,
        );
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            serde_json::to_string(&b).unwrap()
        );
    }

    #[test]
    fn baseline_and_full_both_act_and_models_dominate() {
        let recs = generate(Scenario::StationarySymmetric, 2, 120, &GenParams::default());
        let base = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::Symmetric,
            FillModelKind::QueueAware,
        );
        let full = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::FullV0,
            FillModelKind::QueueAware,
        );
        assert!(base.replaces > 0, "baseline never quoted");
        assert!(full.decisions > 0);
        let adv = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::Symmetric,
            FillModelKind::Adversarial,
        );
        let opt = run_one(
            "s",
            "x",
            &recs,
            PolicyKind::Symmetric,
            FillModelKind::Optimistic,
        );
        assert!(adv.summary.fills <= opt.summary.fills);
    }
}
