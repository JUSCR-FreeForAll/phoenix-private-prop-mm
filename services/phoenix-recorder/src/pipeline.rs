//! The recorder tick pipeline, factored free of RPC so it is unit-testable:
//! [`ChainView`] abstracts the client, [`Recorder::on_tick`] is a pure state
//! machine from raw account bytes to [`ReplayRecord`]s, and [`capture_tick`]
//! is the fetch → derive → append core shared by the live loop and tests.
//!
//! # v0 honesty notes (PRD §11.3)
//!
//! What v0 validates is the recording machinery — schema, strictly-monotone
//! sequencing, sha256 manifest integrity, cadence, gap handling — driven by
//! the mm-oracle feed and the orderbook header counters. Explicitly *not*
//! reconstructed in v0:
//!
//! * **Book levels.** Full L2 reconstruction from the raw Rise orderbook
//!   account internals is future work; `L2Snapshot` events come from
//!   `--levels-source` (`none` skips book events, `sim:<path>` replays a
//!   JSONL file of `{"bids": [...], "asks": [...]}` snapshots, one per tick,
//!   for testing).
//! * **Trade detail.** A `Trade` event is emitted when the header's
//!   `trade_sequence` advances, with `lots` = the sequence delta (fill
//!   count, not size), `price_e6` = the latest mm-oracle index observation
//!   (the schema has no provenance field, so this approximation is a
//!   documented property of v0 recordings rather than a per-event marker),
//!   and `aggressor` recorded as `Bid` because the header does not expose
//!   the taker side. Real capture uses the WS trade stream in the private
//!   infra. If no index price has been seen yet, the trade is counted in
//!   [`Recorder::skipped_trades`] and logged instead of being emitted with
//!   an invented price.

use std::collections::VecDeque;
use std::future::Future;

use anyhow::{anyhow, Context, Result};
use doppler_types::MmOracle;
use replay_format::{Level, RecordingWriter, ReplayEvent, ReplayRecord, Side};
use serde::Deserialize;

use crate::header::OrderbookHeader;

/// One poll of chain state: current slot plus raw account bytes.
#[derive(Debug, Clone)]
pub struct ChainSample {
    pub slot: u64,
    pub orderbook: Vec<u8>,
    /// Raw mm-oracle feed bytes, when a feed is configured.
    pub feed: Option<Vec<u8>>,
}

/// The minimal chain access one recorder tick needs. The RPC client lives
/// behind this trait so the pipeline runs in tests without a validator.
pub trait ChainView {
    fn fetch(&mut self) -> impl Future<Output = Result<ChainSample>> + Send;
}

/// Where `L2Snapshot` events come from (see module docs).
#[derive(Debug)]
pub enum LevelsSource {
    /// Skip book events entirely.
    None,
    /// Replay pre-built snapshots, one per tick, until exhausted.
    Sim(VecDeque<SimSnapshot>),
}

/// One line of a `sim:<path>` JSONL file.
#[derive(Debug, Clone, Deserialize)]
pub struct SimSnapshot {
    pub bids: Vec<Level>,
    pub asks: Vec<Level>,
}

impl LevelsSource {
    /// Parse a `--levels-source` spec: `none` or `sim:<path>`.
    pub fn from_spec(spec: &str) -> Result<Self> {
        if spec == "none" {
            return Ok(Self::None);
        }
        if let Some(path) = spec.strip_prefix("sim:") {
            let text = std::fs::read_to_string(path)
                .with_context(|| format!("read levels file {path}"))?;
            let mut snapshots = VecDeque::new();
            for (index, line) in text.lines().enumerate() {
                if line.trim().is_empty() {
                    continue;
                }
                let snapshot: SimSnapshot = serde_json::from_str(line)
                    .with_context(|| format!("{path}:{}: bad snapshot line", index + 1))?;
                snapshots.push_back(snapshot);
            }
            return Ok(Self::Sim(snapshots));
        }
        anyhow::bail!("--levels-source must be `none` or `sim:<path>` (got `{spec}`)");
    }
}

/// Event-derivation state machine. Owns the strictly-increasing record `seq`
/// (the [`RecordingWriter`] enforces it, the recorder generates it) and
/// clamps `ts_ms`/`slot` to non-decreasing so wall-clock skew or a
/// lower-slot RPC response can never poison the recording.
pub struct Recorder {
    next_seq: u64,
    last_ts_ms: i64,
    last_slot: u64,
    last_market_status: Option<u8>,
    last_trade_sequence: Option<u64>,
    last_oracle_sequence: Option<u64>,
    last_index_price_e6: Option<u64>,
    levels: LevelsSource,
    skipped_trades: u64,
}

impl Recorder {
    pub fn new(levels: LevelsSource) -> Self {
        Self {
            next_seq: 1,
            last_ts_ms: 0,
            last_slot: 0,
            last_market_status: None,
            last_trade_sequence: None,
            last_oracle_sequence: None,
            last_index_price_e6: None,
            levels,
            skipped_trades: 0,
        }
    }

    /// Fills observed via `trade_sequence` that were dropped because no
    /// index price was known yet (reported at finalization).
    pub fn skipped_trades(&self) -> u64 {
        self.skipped_trades
    }

    /// Derive the records for one poll. Emission order within a tick:
    /// `MarketStatus` (first tick and on change), `Index` (first fetch and
    /// when the feed sequence advances — so a same-tick trade prices off the
    /// fresh observation), `L2Snapshot` (sim source), `Trade` (on
    /// `trade_sequence` delta). The first tick only baselines
    /// `trade_sequence`; deltas start with the second poll.
    pub fn on_tick(
        &mut self,
        ts_ms: i64,
        slot: u64,
        orderbook: &[u8],
        feed: Option<&[u8]>,
    ) -> Result<Vec<ReplayRecord>> {
        let header = OrderbookHeader::parse(orderbook)?;
        let oracle = feed
            .map(|bytes| {
                MmOracle::read(bytes).ok_or_else(|| {
                    anyhow!(
                        "feed account holds {} bytes; expected exactly {} — not a mm-oracle feed",
                        bytes.len(),
                        MmOracle::LEN
                    )
                })
            })
            .transpose()?;

        let ts_ms = ts_ms.max(self.last_ts_ms);
        let slot = slot.max(self.last_slot);
        self.last_ts_ms = ts_ms;
        self.last_slot = slot;

        if self.last_market_status.is_none() {
            tracing::info!(
                asset_id = header.asset_id,
                market_status = header.market_status,
                tick_size = header.tick_size,
                base_lot_decimals = header.base_lot_decimals,
                lots_per_unit = header.lots_per_unit(),
                price_e6_per_tick = header.price_e6_from_ticks(1),
                order_sequence = header.order_sequence,
                trade_sequence = header.trade_sequence,
                "first orderbook sample"
            );
        }

        let mut events: Vec<ReplayEvent> = Vec::new();

        if self.last_market_status != Some(header.market_status) {
            events.push(ReplayEvent::MarketStatus {
                status: header.market_status,
            });
            self.last_market_status = Some(header.market_status);
        }

        if let Some(oracle) = oracle {
            if self
                .last_oracle_sequence
                .is_none_or(|seen| oracle.sequence > seen)
            {
                let payload = oracle.payload;
                events.push(ReplayEvent::Index {
                    price_e6: payload.price_e6,
                    confidence_e6: payload.confidence_e6,
                    source_count: payload.source_count,
                    status_flags: payload.status_flags,
                });
                self.last_oracle_sequence = Some(oracle.sequence);
                self.last_index_price_e6 = Some(payload.price_e6);
            }
        }

        if let LevelsSource::Sim(snapshots) = &mut self.levels {
            if let Some(snapshot) = snapshots.pop_front() {
                events.push(ReplayEvent::L2Snapshot {
                    bids: snapshot.bids,
                    asks: snapshot.asks,
                });
            }
        }

        if let Some(previous) = self.last_trade_sequence {
            let delta = header.trade_sequence.saturating_sub(previous);
            if delta > 0 {
                if let Some(price_e6) = self.last_index_price_e6 {
                    // v0 approximation — see module docs.
                    events.push(ReplayEvent::Trade {
                        price_e6,
                        lots: delta,
                        aggressor: Side::Bid,
                    });
                } else {
                    self.skipped_trades += delta;
                    tracing::warn!(
                        delta,
                        "trade_sequence advanced before any index price was seen; \
                         skipping Trade emission"
                    );
                }
            }
        }
        self.last_trade_sequence = Some(header.trade_sequence);

        Ok(events
            .into_iter()
            .map(|event| {
                let seq = self.next_seq;
                self.next_seq += 1;
                ReplayRecord {
                    seq,
                    ts_ms,
                    slot,
                    event,
                }
            })
            .collect())
    }
}

/// One full tick: fetch a chain sample, derive events, append them. Returns
/// the number of records appended. Any error (RPC, parse, or write) is one
/// poll failure for the caller's consecutive-failure accounting.
pub async fn capture_tick<C: ChainView>(
    view: &mut C,
    recorder: &mut Recorder,
    writer: &mut RecordingWriter,
    ts_ms: i64,
) -> Result<usize> {
    let sample = view.fetch().await?;
    let records = recorder.on_tick(
        ts_ms,
        sample.slot,
        &sample.orderbook,
        sample.feed.as_deref(),
    )?;
    for record in &records {
        writer
            .append(record)
            .with_context(|| format!("append record seq {}", record.seq))?;
    }
    Ok(records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::synthetic;
    use doppler_types::MmOraclePayload;
    use replay_format::{Manifest, RecordingReader};

    fn book(market_status: u8, trade_sequence: u64) -> Vec<u8> {
        synthetic(market_status, 2, 2, 10, 42, trade_sequence)
    }

    fn feed(sequence: u64, price_e6: u64) -> Vec<u8> {
        MmOracle {
            sequence,
            payload: MmOraclePayload {
                price_e6,
                confidence_e6: 25_000,
                publish_ts_ms: 1_000,
                source_count: 1,
                status_flags: 0,
                reserved: [0; 6],
            },
        }
        .write()
        .to_vec()
    }

    #[test]
    fn first_tick_baselines_then_deltas_emit_trades() {
        let mut recorder = Recorder::new(LevelsSource::None);

        // Tick 1: baseline. MarketStatus + Index, no Trade.
        let r1 = recorder
            .on_tick(1_000, 5, &book(0, 100), Some(&feed(1, 150_000_000)))
            .unwrap();
        assert_eq!(r1.len(), 2);
        assert!(matches!(
            r1[0].event,
            ReplayEvent::MarketStatus { status: 0 }
        ));
        assert!(matches!(
            r1[1].event,
            ReplayEvent::Index {
                price_e6: 150_000_000,
                ..
            }
        ));

        // Tick 2: trade_sequence 100 → 103 emits one Trade with lots = 3 at
        // the last index price; feed sequence unchanged → no Index.
        let r2 = recorder
            .on_tick(1_100, 6, &book(0, 103), Some(&feed(1, 150_000_000)))
            .unwrap();
        assert_eq!(r2.len(), 1);
        assert!(matches!(
            r2[0].event,
            ReplayEvent::Trade {
                price_e6: 150_000_000,
                lots: 3,
                aggressor: Side::Bid,
            }
        ));

        // Tick 3: nothing changed → no records.
        let r3 = recorder
            .on_tick(1_200, 7, &book(0, 103), Some(&feed(1, 150_000_000)))
            .unwrap();
        assert!(r3.is_empty());
        assert_eq!(recorder.skipped_trades(), 0);
    }

    #[test]
    fn trades_without_index_price_are_skipped_and_counted() {
        let mut recorder = Recorder::new(LevelsSource::None);
        recorder.on_tick(1_000, 5, &book(0, 10), None).unwrap();
        let records = recorder.on_tick(1_100, 6, &book(0, 15), None).unwrap();
        assert!(records.is_empty(), "no invented prices");
        assert_eq!(recorder.skipped_trades(), 5);
    }

    #[test]
    fn same_tick_index_prices_the_trade() {
        let mut recorder = Recorder::new(LevelsSource::None);
        recorder
            .on_tick(1_000, 5, &book(0, 10), Some(&feed(1, 150_000_000)))
            .unwrap();
        // Feed advanced to a new price in the same tick as the fills: the
        // Trade must use the fresh observation.
        let records = recorder
            .on_tick(1_100, 6, &book(0, 12), Some(&feed(2, 151_000_000)))
            .unwrap();
        assert_eq!(records.len(), 2);
        assert!(matches!(
            records[0].event,
            ReplayEvent::Index {
                price_e6: 151_000_000,
                ..
            }
        ));
        assert!(matches!(
            records[1].event,
            ReplayEvent::Trade {
                price_e6: 151_000_000,
                lots: 2,
                ..
            }
        ));
    }

    #[test]
    fn market_status_changes_are_events() {
        let mut recorder = Recorder::new(LevelsSource::None);
        let r1 = recorder.on_tick(1_000, 5, &book(131, 0), None).unwrap();
        assert!(matches!(
            r1[0].event,
            ReplayEvent::MarketStatus { status: 131 }
        ));
        let r2 = recorder.on_tick(1_100, 6, &book(131, 0), None).unwrap();
        assert!(r2.is_empty(), "unchanged status is not re-emitted");
        let r3 = recorder.on_tick(1_200, 7, &book(0, 0), None).unwrap();
        assert!(matches!(
            r3[0].event,
            ReplayEvent::MarketStatus { status: 0 }
        ));
    }

    #[test]
    fn sim_levels_emit_one_snapshot_per_tick_until_exhausted() {
        let snapshot = SimSnapshot {
            bids: vec![Level {
                price_e6: 149_500_000,
                lots: 10,
            }],
            asks: vec![Level {
                price_e6: 150_500_000,
                lots: 12,
            }],
        };
        let mut recorder = Recorder::new(LevelsSource::Sim(VecDeque::from(vec![
            snapshot.clone(),
            snapshot,
        ])));
        for tick in 0..2 {
            let records = recorder
                .on_tick(
                    1_000 + tick,
                    5 + u64::try_from(tick).unwrap(),
                    &book(0, 0),
                    None,
                )
                .unwrap();
            assert!(
                records.iter().any(
                    |r| matches!(&r.event, ReplayEvent::L2Snapshot { bids, asks }
                        if bids.len() == 1 && asks.len() == 1)
                ),
                "tick {tick} must carry a snapshot"
            );
        }
        let records = recorder.on_tick(1_002, 8, &book(0, 0), None).unwrap();
        assert!(
            !records
                .iter()
                .any(|r| matches!(r.event, ReplayEvent::L2Snapshot { .. })),
            "queue exhausted"
        );
    }

    #[test]
    fn seq_strictly_increases_and_ts_slot_are_clamped() {
        let mut recorder = Recorder::new(LevelsSource::None);
        let r1 = recorder
            .on_tick(2_000, 10, &book(0, 0), Some(&feed(1, 1)))
            .unwrap();
        // Clock skew backwards and a lower slot from another RPC node must
        // not produce non-monotone records.
        let r2 = recorder
            .on_tick(1_500, 8, &book(1, 0), Some(&feed(2, 2)))
            .unwrap();
        let all: Vec<_> = r1.iter().chain(r2.iter()).collect();
        for pair in all.windows(2) {
            assert!(pair[1].seq > pair[0].seq);
            assert!(pair[1].ts_ms >= pair[0].ts_ms);
            assert!(pair[1].slot >= pair[0].slot);
        }
        assert_eq!(r2[0].ts_ms, 2_000);
        assert_eq!(r2[0].slot, 10);
    }

    struct FakeView {
        samples: Vec<ChainSample>,
        cursor: usize,
    }

    impl ChainView for FakeView {
        fn fetch(&mut self) -> impl Future<Output = Result<ChainSample>> + Send {
            let result = self
                .samples
                .get(self.cursor)
                .cloned()
                .ok_or_else(|| anyhow!("fake rpc outage"));
            self.cursor += 1;
            std::future::ready(result)
        }
    }

    /// Smoke test of the full writer path: fake tick loop (no RPC), real
    /// `RecordingWriter`, then manifest verification through the reader.
    #[tokio::test]
    async fn smoke_fake_tick_loop_produces_verifiable_recording() {
        let dir =
            std::env::temp_dir().join(format!("phoenix-recorder-smoke-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let mut view = FakeView {
            samples: vec![
                ChainSample {
                    slot: 100,
                    orderbook: book(0, 50),
                    feed: Some(feed(1, 150_000_000)),
                },
                ChainSample {
                    slot: 101,
                    orderbook: book(0, 52),
                    feed: Some(feed(2, 150_500_000)),
                },
                ChainSample {
                    slot: 102,
                    orderbook: book(0, 52),
                    feed: Some(feed(2, 150_500_000)),
                },
            ],
            cursor: 0,
        };
        let snapshot = SimSnapshot {
            bids: vec![Level {
                price_e6: 149_500_000,
                lots: 10,
            }],
            asks: vec![Level {
                price_e6: 150_500_000,
                lots: 12,
            }],
        };
        let mut recorder = Recorder::new(LevelsSource::Sim(VecDeque::from(vec![snapshot])));
        let mut writer = RecordingWriter::create(&dir, "smoke", "smoke test", "unit-test").unwrap();

        let mut appended = 0;
        for tick in 0..3i64 {
            appended += capture_tick(&mut view, &mut recorder, &mut writer, 1_000 + tick * 100)
                .await
                .unwrap();
        }
        // Exhausted fake view = poll failure, surfaced as an error, not a panic.
        assert!(capture_tick(&mut view, &mut recorder, &mut writer, 1_400)
            .await
            .is_err());

        let data_path = writer.data_path().to_path_buf();
        let manifest = writer.finalize().unwrap();
        assert_eq!(manifest.record_count, appended as u64);

        // Integrity: bytes hash-verify against the manifest and re-read in order.
        RecordingReader::verify(&data_path, &manifest).unwrap();
        let records = RecordingReader::read_all(&data_path).unwrap();
        let events: Vec<&ReplayEvent> = records.iter().map(|r| &r.event).collect();
        // Tick 1: MarketStatus, Index, L2Snapshot. Tick 2: Index (seq 2),
        // Trade (delta 2 at the fresh price). Tick 3: nothing.
        assert_eq!(events.len(), 5);
        assert!(matches!(events[0], ReplayEvent::MarketStatus { status: 0 }));
        assert!(matches!(
            events[1],
            ReplayEvent::Index {
                price_e6: 150_000_000,
                ..
            }
        ));
        assert!(matches!(events[2], ReplayEvent::L2Snapshot { .. }));
        assert!(matches!(
            events[3],
            ReplayEvent::Index {
                price_e6: 150_500_000,
                ..
            }
        ));
        assert!(matches!(
            events[4],
            ReplayEvent::Trade {
                price_e6: 150_500_000,
                lots: 2,
                ..
            }
        ));

        let loaded = Manifest::load(dir.join(Manifest::manifest_file_name("smoke"))).unwrap();
        assert_eq!(loaded, manifest);

        std::fs::remove_dir_all(&dir).ok();
    }
}
