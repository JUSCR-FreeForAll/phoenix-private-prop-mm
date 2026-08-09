//! Streaming JSONL writer with a running sha256 and a finalizing manifest.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::{check_monotonic, Manifest, ReplayRecord, Result};

/// Streams [`ReplayRecord`]s to `<dir>/<name>.jsonl`, hashing the raw bytes
/// as they are written. [`RecordingWriter::finalize`] flushes the data file
/// and writes `<dir>/<name>.manifest.json`.
///
/// `append` enforces the ordering contract (seq strictly increasing, ts/slot
/// non-decreasing) so a recording can never be produced out of order.
pub struct RecordingWriter {
    out: BufWriter<File>,
    data_path: PathBuf,
    manifest_path: PathBuf,
    name: String,
    description: String,
    created_by: String,
    hasher: Sha256,
    count: u64,
    start_ts_ms: i64,
    end_ts_ms: i64,
    last: Option<(u64, i64, u64)>,
}

impl RecordingWriter {
    /// Create `<dir>/<name>.jsonl` (truncating any existing file).
    pub fn create(
        dir: impl AsRef<Path>,
        name: &str,
        description: &str,
        created_by: &str,
    ) -> Result<Self> {
        let dir = dir.as_ref();
        let data_path = dir.join(Manifest::data_file_name(name));
        let manifest_path = dir.join(Manifest::manifest_file_name(name));
        let out = BufWriter::new(File::create(&data_path)?);
        Ok(Self {
            out,
            data_path,
            manifest_path,
            name: name.to_owned(),
            description: description.to_owned(),
            created_by: created_by.to_owned(),
            hasher: Sha256::new(),
            count: 0,
            start_ts_ms: 0,
            end_ts_ms: 0,
            last: None,
        })
    }

    /// Path of the `.jsonl` data file being written.
    pub fn data_path(&self) -> &Path {
        &self.data_path
    }

    /// Path the manifest will be written to on [`Self::finalize`].
    pub fn manifest_path(&self) -> &Path {
        &self.manifest_path
    }

    /// Number of records appended so far.
    pub fn record_count(&self) -> u64 {
        self.count
    }

    /// Append one record, enforcing the ordering contract.
    pub fn append(&mut self, rec: &ReplayRecord) -> Result<()> {
        check_monotonic(self.last, rec)?;
        let mut line = serde_json::to_vec(rec)?;
        line.push(b'\n');
        self.hasher.update(&line);
        self.out.write_all(&line)?;
        if self.count == 0 {
            self.start_ts_ms = rec.ts_ms;
        }
        self.end_ts_ms = rec.ts_ms;
        self.last = Some((rec.seq, rec.ts_ms, rec.slot));
        self.count += 1;
        Ok(())
    }

    /// Flush the data file and write the manifest next to it.
    pub fn finalize(mut self) -> Result<Manifest> {
        self.out.flush()?;
        let manifest = Manifest {
            name: self.name,
            description: self.description,
            created_by: self.created_by,
            record_count: self.count,
            sha256_hex: hex::encode(self.hasher.finalize()),
            start_ts_ms: self.start_ts_ms,
            end_ts_ms: self.end_ts_ms,
        };
        manifest.save(&self.manifest_path)?;
        Ok(manifest)
    }
}
