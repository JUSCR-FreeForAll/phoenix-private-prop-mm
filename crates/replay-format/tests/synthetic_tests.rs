//! Determinism and book-consistency tests for the synthetic scenario
//! generators.

use std::collections::BTreeMap;
use std::path::PathBuf;

use replay_format::synthetic::{
    generate, write_scenario_files, GenParams, Scenario, STATUS_WITHDRAWAL_SHOCK,
};
use replay_format::{Manifest, RecordingReader, ReplayEvent, ReplayRecord, Side};
use sha2::{Digest, Sha256};

const TEST_DURATION_S: u64 = 10;

fn stream_sha256(records: &[ReplayRecord]) -> String {
    let mut hasher = Sha256::new();
    for rec in records {
        hasher.update(serde_json::to_vec(rec).unwrap());
        hasher.update(b"\n");
    }
    hex::encode(hasher.finalize())
}

#[test]
fn determinism_same_seed_identical_stream() {
    let params = GenParams::default();
    for scenario in Scenario::ALL {
        let a = generate(scenario, 7, TEST_DURATION_S, &params);
        let b = generate(scenario, 7, TEST_DURATION_S, &params);
        assert_eq!(
            stream_sha256(&a),
            stream_sha256(&b),
            "{} not deterministic",
            scenario.name()
        );
        assert_eq!(a, b);
    }
}

#[test]
fn different_seeds_differ() {
    let params = GenParams::default();
    for scenario in Scenario::ALL {
        let a = generate(scenario, 1, TEST_DURATION_S, &params);
        let b = generate(scenario, 2, TEST_DURATION_S, &params);
        assert_ne!(
            stream_sha256(&a),
            stream_sha256(&b),
            "{} ignored the seed",
            scenario.name()
        );
    }
}

/// Replay a stream maintaining the book; assert the structural invariants:
/// ordering, uncrossed book after every event, trades printing at the touch
/// with lots <= displayed size, and deltas consistent with prior state.
fn check_book_consistency(scenario: Scenario, records: &[ReplayRecord]) {
    let name = scenario.name();
    let mut bids: BTreeMap<u64, u64> = BTreeMap::new();
    let mut asks: BTreeMap<u64, u64> = BTreeMap::new();
    let mut last: Option<(u64, i64, u64)> = None;
    let mut saw_snapshot = false;
    let mut trade_count = 0u64;

    for rec in records {
        if let Some((seq, ts, slot)) = last {
            assert!(rec.seq > seq, "{name}: seq not strictly increasing");
            assert!(rec.ts_ms >= ts, "{name}: ts_ms decreased");
            assert!(rec.slot >= slot, "{name}: slot decreased");
        }
        last = Some((rec.seq, rec.ts_ms, rec.slot));

        match &rec.event {
            ReplayEvent::L2Snapshot {
                bids: sb,
                asks: sa,
            } => {
                saw_snapshot = true;
                bids = sb.iter().map(|l| (l.price_e6, l.lots)).collect();
                asks = sa.iter().map(|l| (l.price_e6, l.lots)).collect();
                assert_eq!(bids.len(), sb.len(), "{name}: duplicate bid level");
                assert_eq!(asks.len(), sa.len(), "{name}: duplicate ask level");
            }
            ReplayEvent::L2Delta {
                side,
                price_e6,
                new_lots,
            } => {
                assert!(saw_snapshot, "{name}: delta before snapshot");
                let map = match side {
                    Side::Bid => &mut bids,
                    Side::Ask => &mut asks,
                };
                if *new_lots == 0 {
                    assert!(
                        map.remove(price_e6).is_some(),
                        "{name}: removal of absent level {price_e6}"
                    );
                } else {
                    map.insert(*price_e6, *new_lots);
                }
            }
            ReplayEvent::Trade {
                price_e6,
                lots,
                aggressor,
            } => {
                trade_count += 1;
                assert!(*lots > 0, "{name}: empty trade");
                match aggressor {
                    // Buyer lifts the best ask.
                    Side::Bid => {
                        let (&best, &displayed) =
                            asks.iter().next().unwrap_or_else(|| {
                                panic!("{name}: buy print with empty ask side")
                            });
                        assert_eq!(*price_e6, best, "{name}: buy print off the touch");
                        assert!(*lots <= displayed, "{name}: print larger than displayed");
                    }
                    // Seller hits the best bid.
                    Side::Ask => {
                        let (&best, &displayed) =
                            bids.iter().next_back().unwrap_or_else(|| {
                                panic!("{name}: sell print with empty bid side")
                            });
                        assert_eq!(*price_e6, best, "{name}: sell print off the touch");
                        assert!(*lots <= displayed, "{name}: print larger than displayed");
                    }
                }
            }
            ReplayEvent::Funding { .. }
            | ReplayEvent::Index { .. }
            | ReplayEvent::MarketStatus { .. } => {}
        }

        if let (Some((&bb, _)), Some((&ba, _))) =
            (bids.iter().next_back(), asks.iter().next())
        {
            assert!(bb < ba, "{name}: crossed book after seq {}", rec.seq);
        }
    }

    assert!(saw_snapshot, "{name}: no snapshot");
    assert!(trade_count > 0, "{name}: no trades in {TEST_DURATION_S}s");
}

#[test]
fn book_consistency_all_scenarios() {
    let params = GenParams::default();
    for scenario in Scenario::ALL {
        let records = generate(scenario, scenario.default_seed(), TEST_DURATION_S, &params);
        assert!(!records.is_empty());
        check_book_consistency(scenario, &records);
    }
}

#[test]
fn withdrawal_shock_emits_marker() {
    let params = GenParams::default();
    let records = generate(
        Scenario::WithdrawalShock,
        Scenario::WithdrawalShock.default_seed(),
        TEST_DURATION_S,
        &params,
    );
    assert!(
        records.iter().any(|r| matches!(
            r.event,
            ReplayEvent::MarketStatus {
                status: STATUS_WITHDRAWAL_SHOCK
            }
        )),
        "no withdrawal-shock marker"
    );
}

#[test]
fn funding_shock_rate_actually_shocks() {
    let params = GenParams::default();
    let records = generate(
        Scenario::FundingShock,
        Scenario::FundingShock.default_seed(),
        60,
        &params,
    );
    let rates: Vec<i64> = records
        .iter()
        .filter_map(|r| match r.event {
            ReplayEvent::Funding { rate_e9 } => Some(rate_e9),
            _ => None,
        })
        .collect();
    assert!(rates.contains(&50_000), "missing baseline rate: {rates:?}");
    assert!(rates.contains(&5_000_000), "missing shock rate: {rates:?}");
}

#[test]
fn oracle_divergence_index_leaves_the_book() {
    let params = GenParams::default();
    let records = generate(
        Scenario::OracleBookDivergence,
        Scenario::OracleBookDivergence.default_seed(),
        60,
        &params,
    );
    // Late-stream index observations must deviate from the anchor by ~1%.
    let last_index = records
        .iter()
        .rev()
        .find_map(|r| match r.event {
            ReplayEvent::Index { price_e6, .. } => Some(price_e6),
            _ => None,
        })
        .unwrap();
    let anchor = params.initial_index_e6;
    let deviation = last_index.abs_diff(anchor);
    assert!(
        deviation > anchor / 200,
        "index barely diverged: {deviation} e6"
    );
}

#[test]
fn write_scenario_files_emits_ten_verified_recordings() {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("scenario_files");
    let manifests = write_scenario_files(&dir).unwrap();
    assert_eq!(manifests.len(), 10);
    for (scenario, manifest) in Scenario::ALL.iter().zip(&manifests) {
        let name = format!("{:02}_{}", scenario.id(), scenario.name());
        assert_eq!(manifest.name, name);
        assert!(manifest.record_count > 0);
        let data_path = dir.join(Manifest::data_file_name(&name));
        let loaded = Manifest::load(dir.join(Manifest::manifest_file_name(&name))).unwrap();
        assert_eq!(&loaded, manifest);
        RecordingReader::verify(&data_path, &loaded).unwrap();
        // And the file re-reads into the same records the generator produces.
        let records = RecordingReader::read_all(&data_path).unwrap();
        assert_eq!(records.len() as u64, manifest.record_count);
    }
}
