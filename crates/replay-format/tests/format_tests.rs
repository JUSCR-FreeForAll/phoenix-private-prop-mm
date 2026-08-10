//! Round-trip, tamper-detection and monotonicity tests for the JSONL
//! recording format.

use std::fs;
use std::path::PathBuf;

use proptest::prelude::*;
use replay_format::{
    Level, Manifest, RecordingReader, RecordingWriter, ReplayError, ReplayEvent, ReplayRecord, Side,
};
use sha2::{Digest, Sha256};

fn tmp_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn sample_records() -> Vec<ReplayRecord> {
    vec![
        ReplayRecord {
            seq: 0,
            ts_ms: 1_000,
            slot: 10,
            event: ReplayEvent::MarketStatus { status: 1 },
        },
        ReplayRecord {
            seq: 1,
            ts_ms: 1_000,
            slot: 10,
            event: ReplayEvent::L2Snapshot {
                bids: vec![Level {
                    price_e6: 149_998_000,
                    lots: 100,
                }],
                asks: vec![Level {
                    price_e6: 150_002_000,
                    lots: 120,
                }],
            },
        },
        ReplayRecord {
            seq: 2,
            ts_ms: 1_100,
            slot: 10,
            event: ReplayEvent::Trade {
                price_e6: 149_998_000,
                lots: 5,
                aggressor: Side::Ask,
            },
        },
        ReplayRecord {
            seq: 3,
            ts_ms: 1_100,
            slot: 10,
            event: ReplayEvent::L2Delta {
                side: Side::Bid,
                price_e6: 149_998_000,
                new_lots: 95,
            },
        },
        ReplayRecord {
            seq: 4,
            ts_ms: 1_200,
            slot: 11,
            event: ReplayEvent::Funding { rate_e9: -42 },
        },
        ReplayRecord {
            seq: 5,
            ts_ms: 1_300,
            slot: 11,
            event: ReplayEvent::Index {
                price_e6: 150_000_000,
                confidence_e6: 12_000,
                source_count: 3,
                status_flags: 0,
            },
        },
    ]
}

fn write_sample(dir: &std::path::Path, name: &str) -> (Manifest, PathBuf) {
    let mut w = RecordingWriter::create(dir, name, "test recording", "format_tests").unwrap();
    for rec in sample_records() {
        w.append(&rec).unwrap();
    }
    let data_path = w.data_path().to_path_buf();
    let manifest = w.finalize().unwrap();
    (manifest, data_path)
}

#[test]
fn roundtrip_and_verify() {
    let dir = tmp_dir("roundtrip");
    let (manifest, data_path) = write_sample(&dir, "sample");

    assert_eq!(manifest.record_count, 6);
    assert_eq!(manifest.start_ts_ms, 1_000);
    assert_eq!(manifest.end_ts_ms, 1_300);

    let read: Vec<ReplayRecord> = RecordingReader::read_all(&data_path).unwrap();
    assert_eq!(read, sample_records());

    // Manifest round-trips through disk and verification passes.
    let loaded = Manifest::load(dir.join(Manifest::manifest_file_name("sample"))).unwrap();
    assert_eq!(loaded, manifest);
    RecordingReader::verify(&data_path, &loaded).unwrap();
}

#[test]
fn tamper_detection_flipped_byte() {
    let dir = tmp_dir("tamper");
    let (manifest, data_path) = write_sample(&dir, "tamper");

    let mut bytes = fs::read(&data_path).unwrap();
    let idx = bytes.len() / 2;
    bytes[idx] ^= 0x01;
    fs::write(&data_path, &bytes).unwrap();

    let err = RecordingReader::verify(&data_path, &manifest).unwrap_err();
    assert!(
        matches!(err, ReplayError::HashMismatch { .. }),
        "expected HashMismatch, got {err:?}"
    );
}

#[test]
fn tamper_detection_dropped_record() {
    let dir = tmp_dir("tamper_drop");
    let (manifest, data_path) = write_sample(&dir, "tamper_drop");

    let text = fs::read_to_string(&data_path).unwrap();
    let kept: Vec<&str> = text.lines().take(5).collect();
    fs::write(&data_path, format!("{}\n", kept.join("\n"))).unwrap();

    let err = RecordingReader::verify(&data_path, &manifest).unwrap_err();
    assert!(matches!(err, ReplayError::HashMismatch { .. }));
}

#[test]
fn writer_rejects_non_monotonic() {
    let dir = tmp_dir("writer_mono");
    let base = ReplayRecord {
        seq: 5,
        ts_ms: 1_000,
        slot: 10,
        event: ReplayEvent::MarketStatus { status: 1 },
    };

    // seq must strictly increase (equal rejected).
    let mut w = RecordingWriter::create(&dir, "w1", "", "t").unwrap();
    w.append(&base).unwrap();
    let dup = base.clone();
    assert!(matches!(
        w.append(&dup).unwrap_err(),
        ReplayError::SequenceOrder { prev: 5, got: 5 }
    ));

    // ts_ms must be non-decreasing.
    let mut w = RecordingWriter::create(&dir, "w2", "", "t").unwrap();
    w.append(&base).unwrap();
    let mut bad = base.clone();
    bad.seq = 6;
    bad.ts_ms = 999;
    assert!(matches!(
        w.append(&bad).unwrap_err(),
        ReplayError::TimestampOrder {
            prev: 1_000,
            got: 999
        }
    ));

    // slot must be non-decreasing.
    let mut w = RecordingWriter::create(&dir, "w3", "", "t").unwrap();
    w.append(&base).unwrap();
    let mut bad = base.clone();
    bad.seq = 6;
    bad.slot = 9;
    assert!(matches!(
        w.append(&bad).unwrap_err(),
        ReplayError::SlotOrder { prev: 10, got: 9 }
    ));
}

/// Hand-craft a file with a seq regression but a *correct* hash: the hash
/// check passes and verification must still fail on ordering. The reader
/// iterator must reject it too.
#[test]
fn reader_rejects_non_monotonic() {
    let dir = tmp_dir("reader_mono");
    let recs = [
        ReplayRecord {
            seq: 3,
            ts_ms: 1_000,
            slot: 10,
            event: ReplayEvent::MarketStatus { status: 1 },
        },
        ReplayRecord {
            seq: 2,
            ts_ms: 1_100,
            slot: 10,
            event: ReplayEvent::MarketStatus { status: 1 },
        },
    ];
    let mut bytes = Vec::new();
    for r in &recs {
        bytes.extend_from_slice(&serde_json::to_vec(r).unwrap());
        bytes.push(b'\n');
    }
    let path = dir.join("bad_seq.jsonl");
    fs::write(&path, &bytes).unwrap();
    let manifest = Manifest {
        name: "bad_seq".into(),
        description: String::new(),
        created_by: "t".into(),
        record_count: 2,
        sha256_hex: hex::encode(Sha256::digest(&bytes)),
        start_ts_ms: 1_000,
        end_ts_ms: 1_100,
    };

    let err = RecordingReader::verify(&path, &manifest).unwrap_err();
    assert!(matches!(
        err,
        ReplayError::SequenceOrder { prev: 3, got: 2 }
    ));

    let mut reader = RecordingReader::open(&path).unwrap();
    assert!(reader.next().unwrap().is_ok());
    assert!(matches!(
        reader.next().unwrap().unwrap_err(),
        ReplayError::SequenceOrder { prev: 3, got: 2 }
    ));
    // Fused after the first error.
    assert!(reader.next().is_none());
}

#[test]
fn verify_rejects_count_mismatch() {
    let dir = tmp_dir("count");
    let (mut manifest, data_path) = write_sample(&dir, "count");
    manifest.record_count = 7;
    assert!(matches!(
        RecordingReader::verify(&data_path, &manifest).unwrap_err(),
        ReplayError::RecordCountMismatch {
            expected: 7,
            actual: 6
        }
    ));
}

// ---------------------------------------------------------------------------
// Property: any record survives a JSON round-trip unchanged.
// ---------------------------------------------------------------------------

fn arb_side() -> impl Strategy<Value = Side> {
    prop_oneof![Just(Side::Bid), Just(Side::Ask)]
}

fn arb_event() -> impl Strategy<Value = ReplayEvent> {
    prop_oneof![
        (
            proptest::collection::vec((any::<u64>(), any::<u64>()), 0..4),
            proptest::collection::vec((any::<u64>(), any::<u64>()), 0..4)
        )
            .prop_map(|(b, a)| {
                let to_levels = |v: Vec<(u64, u64)>| {
                    v.into_iter()
                        .map(|(price_e6, lots)| Level { price_e6, lots })
                        .collect()
                };
                ReplayEvent::L2Snapshot {
                    bids: to_levels(b),
                    asks: to_levels(a),
                }
            }),
        (arb_side(), any::<u64>(), any::<u64>()).prop_map(|(side, price_e6, new_lots)| {
            ReplayEvent::L2Delta {
                side,
                price_e6,
                new_lots,
            }
        }),
        (any::<u64>(), any::<u64>(), arb_side()).prop_map(|(price_e6, lots, aggressor)| {
            ReplayEvent::Trade {
                price_e6,
                lots,
                aggressor,
            }
        }),
        any::<i64>().prop_map(|rate_e9| ReplayEvent::Funding { rate_e9 }),
        (any::<u64>(), any::<u64>(), any::<u8>(), any::<u8>()).prop_map(
            |(price_e6, confidence_e6, source_count, status_flags)| ReplayEvent::Index {
                price_e6,
                confidence_e6,
                source_count,
                status_flags,
            }
        ),
        any::<u8>().prop_map(|status| ReplayEvent::MarketStatus { status }),
    ]
}

proptest! {
    #[test]
    fn record_json_roundtrip(
        seq in any::<u64>(),
        ts_ms in any::<i64>(),
        slot in any::<u64>(),
        event in arb_event(),
    ) {
        let rec = ReplayRecord { seq, ts_ms, slot, event };
        let json = serde_json::to_string(&rec).unwrap();
        let back: ReplayRecord = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(rec, back);
    }
}
