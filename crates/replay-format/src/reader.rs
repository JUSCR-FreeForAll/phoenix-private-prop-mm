//! JSONL reader with ordering enforcement and manifest verification.

use std::fs::{self, File};
use std::io::{BufRead, BufReader, Lines};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{check_monotonic, Manifest, ReplayError, ReplayRecord, Result};

/// Iterates the records of a `.jsonl` recording.
///
/// The iterator yields `Result<ReplayRecord>`; the first ordering violation
/// or parse error is returned as an `Err` and the iterator is fused
/// afterwards (subsequent calls yield `None`).
pub struct RecordingReader {
    lines: Lines<BufReader<File>>,
    path: PathBuf,
    last: Option<(u64, i64, u64)>,
    poisoned: bool,
}

impl RecordingReader {
    /// Open a recording data file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        Ok(Self {
            lines: BufReader::new(file).lines(),
            path,
            last: None,
            poisoned: false,
        })
    }

    /// Path of the data file being read.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Read the whole recording into memory, enforcing ordering.
    pub fn read_all(path: impl AsRef<Path>) -> Result<Vec<ReplayRecord>> {
        Self::open(path)?.collect()
    }

    /// Verify a data file against its manifest.
    ///
    /// Checks, in order:
    /// 1. sha256 of the raw file bytes matches `manifest.sha256_hex`
    ///    (checked *before* parsing, so any tampering — even one that keeps
    ///    the JSON valid — surfaces as [`ReplayError::HashMismatch`]);
    /// 2. every record parses and satisfies the ordering contract;
    /// 3. record count and start/end timestamps match the manifest.
    pub fn verify(path: impl AsRef<Path>, manifest: &Manifest) -> Result<()> {
        let bytes = fs::read(path.as_ref())?;
        let actual = hex::encode(Sha256::digest(&bytes));
        if actual != manifest.sha256_hex {
            return Err(ReplayError::HashMismatch {
                expected: manifest.sha256_hex.clone(),
                actual,
            });
        }

        let mut last: Option<(u64, i64, u64)> = None;
        let mut count: u64 = 0;
        let mut start_ts_ms: i64 = 0;
        let mut end_ts_ms: i64 = 0;
        for line in bytes.split(|&b| b == b'\n') {
            if line.is_empty() {
                continue; // trailing newline
            }
            let rec: ReplayRecord = serde_json::from_slice(line)?;
            check_monotonic(last, &rec)?;
            if count == 0 {
                start_ts_ms = rec.ts_ms;
            }
            end_ts_ms = rec.ts_ms;
            last = Some((rec.seq, rec.ts_ms, rec.slot));
            count += 1;
        }

        if count != manifest.record_count {
            return Err(ReplayError::RecordCountMismatch {
                expected: manifest.record_count,
                actual: count,
            });
        }
        if count > 0 {
            if start_ts_ms != manifest.start_ts_ms {
                return Err(ReplayError::ManifestFieldMismatch {
                    field: "start_ts_ms",
                    expected: manifest.start_ts_ms,
                    actual: start_ts_ms,
                });
            }
            if end_ts_ms != manifest.end_ts_ms {
                return Err(ReplayError::ManifestFieldMismatch {
                    field: "end_ts_ms",
                    expected: manifest.end_ts_ms,
                    actual: end_ts_ms,
                });
            }
        }
        Ok(())
    }
}

impl Iterator for RecordingReader {
    type Item = Result<ReplayRecord>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.poisoned {
            return None;
        }
        loop {
            match self.lines.next()? {
                Err(e) => {
                    self.poisoned = true;
                    return Some(Err(e.into()));
                }
                Ok(line) => {
                    if line.is_empty() {
                        continue;
                    }
                    let rec: ReplayRecord = match serde_json::from_str(&line) {
                        Ok(rec) => rec,
                        Err(e) => {
                            self.poisoned = true;
                            return Some(Err(e.into()));
                        }
                    };
                    if let Err(e) = check_monotonic(self.last, &rec) {
                        self.poisoned = true;
                        return Some(Err(e));
                    }
                    self.last = Some((rec.seq, rec.ts_ms, rec.slot));
                    return Some(Ok(rec));
                }
            }
        }
    }
}
