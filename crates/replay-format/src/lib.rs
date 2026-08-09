//! Deterministic, append-only market-event replay format (PRD §11.3).
//!
//! A recording is a JSONL file — one [`ReplayRecord`] per line, serialized
//! with `serde_json` (events use the default externally-tagged enum
//! representation) — plus a sidecar [`Manifest`] carrying a sha256 over the
//! *exact* file bytes and the record count, so any post-hoc edit is
//! detectable.
//!
//! Ordering contract (checked by [`RecordingWriter::append`] on the way in,
//! by the [`RecordingReader`] iterator on the way out, and again by
//! [`RecordingReader::verify`]):
//!
//! * `seq` is strictly increasing,
//! * `ts_ms` is non-decreasing,
//! * `slot` is non-decreasing.
//!
//! Conventions match the rest of the workspace: prices are USDC scaled by
//! 1e6 (`*_e6`), sizes are Phoenix-style base lots, funding rates are scaled
//! by 1e9 (`*_e9`).
//!
//! The [`synthetic`] module generates the ten PRD §14.6 scenario worlds as
//! deterministic (seeded `ChaCha20`) record streams.

#![forbid(unsafe_code)]

mod reader;
mod writer;

pub mod synthetic;

pub use reader::RecordingReader;
pub use writer::RecordingWriter;

use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Result alias for this crate.
pub type Result<T> = std::result::Result<T, ReplayError>;

/// Errors produced by writers, readers and verification.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("seq must be strictly increasing: prev {prev}, got {got}")]
    SequenceOrder { prev: u64, got: u64 },
    #[error("ts_ms must be non-decreasing: prev {prev}, got {got}")]
    TimestampOrder { prev: i64, got: i64 },
    #[error("slot must be non-decreasing: prev {prev}, got {got}")]
    SlotOrder { prev: u64, got: u64 },
    #[error("sha256 mismatch: manifest {expected}, recomputed {actual}")]
    HashMismatch { expected: String, actual: String },
    #[error("record count mismatch: manifest {expected}, found {actual}")]
    RecordCountMismatch { expected: u64, actual: u64 },
    #[error("manifest field `{field}` mismatch: manifest {expected}, found {actual}")]
    ManifestFieldMismatch {
        field: &'static str,
        expected: i64,
        actual: i64,
    },
}

/// Book side.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    Bid,
    Ask,
}

impl Side {
    /// The opposite side.
    #[must_use]
    pub fn flip(self) -> Self {
        match self {
            Self::Bid => Self::Ask,
            Self::Ask => Self::Bid,
        }
    }
}

/// One displayed price level: price in USDC e6, size in base lots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub price_e6: u64,
    pub lots: u64,
}

/// A single market event.
///
/// `L2Snapshot` fully replaces the book (bids best-first / descending, asks
/// best-first / ascending). `L2Delta` sets the *absolute* new size of one
/// level (`new_lots == 0` removes it). `Trade` is a print; it does **not**
/// itself mutate the book — a consistent stream follows each print with the
/// `L2Delta`s that reflect the consumed liquidity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplayEvent {
    L2Snapshot {
        bids: Vec<Level>,
        asks: Vec<Level>,
    },
    L2Delta {
        side: Side,
        price_e6: u64,
        new_lots: u64,
    },
    Trade {
        price_e6: u64,
        lots: u64,
        aggressor: Side,
    },
    Funding {
        rate_e9: i64,
    },
    /// Doppler-style index observation.
    Index {
        price_e6: u64,
        confidence_e6: u64,
        source_count: u8,
        status_flags: u8,
    },
    MarketStatus {
        status: u8,
    },
}

/// One replay record: monotone header plus the event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayRecord {
    pub seq: u64,
    pub ts_ms: i64,
    pub slot: u64,
    pub event: ReplayEvent,
}

/// Integrity manifest written next to the `.jsonl` data file.
///
/// `sha256_hex` is the digest of the raw data-file bytes exactly as written
/// (each line's JSON plus its trailing `\n`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub description: String,
    pub created_by: String,
    pub record_count: u64,
    pub sha256_hex: String,
    pub start_ts_ms: i64,
    pub end_ts_ms: i64,
}

impl Manifest {
    /// Canonical data-file name for a recording called `name`.
    pub fn data_file_name(name: &str) -> String {
        format!("{name}.jsonl")
    }

    /// Canonical manifest-file name for a recording called `name`.
    pub fn manifest_file_name(name: &str) -> String {
        format!("{name}.manifest.json")
    }

    /// Load a manifest from a JSON file.
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let bytes = fs::read(path)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Write the manifest as pretty JSON.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let mut json = serde_json::to_vec_pretty(self)?;
        json.push(b'\n');
        fs::write(path, json)?;
        Ok(())
    }
}

/// Shared ordering check: `prev` is the previously accepted
/// `(seq, ts_ms, slot)` triple, if any.
pub(crate) fn check_monotonic(prev: Option<(u64, i64, u64)>, rec: &ReplayRecord) -> Result<()> {
    if let Some((seq, ts, slot)) = prev {
        if rec.seq <= seq {
            return Err(ReplayError::SequenceOrder {
                prev: seq,
                got: rec.seq,
            });
        }
        if rec.ts_ms < ts {
            return Err(ReplayError::TimestampOrder {
                prev: ts,
                got: rec.ts_ms,
            });
        }
        if rec.slot < slot {
            return Err(ReplayError::SlotOrder {
                prev: slot,
                got: rec.slot,
            });
        }
    }
    Ok(())
}
