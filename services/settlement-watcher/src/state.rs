//! Local cursor cache.
//!
//! The state file only remembers *where scanning left off* (the last fully
//! processed intake signature). It is never authoritative: every settlement
//! decision re-reads on-chain state first, and deleting this file merely
//! makes the next tick rescan (all replays are absorbed by the idempotence
//! guards).

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CursorState {
    pub version: u32,
    /// Intake token account this cursor belongs to; a mismatch resets it.
    pub intake: String,
    /// Last intake signature that was fully processed (oldest-first order).
    pub last_processed_signature: Option<String>,
    /// Observed intake credits not yet matched to an intent: (sig, amount).
    /// Cache only — a rescan from genesis rebuilds it.
    #[serde(default)]
    pub pending_payments: Vec<(String, u64)>,
    /// Payment signature per derived batch id, kept until activation.
    #[serde(default)]
    pub confirmed_sigs: Vec<(u64, String)>,
}

impl CursorState {
    pub fn new(intake: String) -> Self {
        Self {
            version: 1,
            intake,
            last_processed_signature: None,
            pending_payments: Vec::new(),
            confirmed_sigs: Vec::new(),
        }
    }
}

pub fn load(path: &Path, intake: &str) -> Result<CursorState> {
    if !path.exists() {
        return Ok(CursorState::new(intake.to_string()));
    }
    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("read state file {}", path.display()))?;
    let state: CursorState = serde_json::from_str(&raw)
        .with_context(|| format!("parse state file {}", path.display()))?;
    if state.intake != intake {
        tracing::warn!(
            "state file {} belongs to another intake account; resetting cursor",
            path.display()
        );
        return Ok(CursorState::new(intake.to_string()));
    }
    Ok(state)
}

pub fn save(path: &Path, state: &CursorState) -> Result<()> {
    let raw = serde_json::to_string_pretty(state)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, raw).with_context(|| format!("write {}", tmp.display()))?;
    std::fs::rename(&tmp, path).with_context(|| format!("rename into {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_intake_mismatch_reset() {
        let dir = std::env::temp_dir().join(format!("sw-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cursor.json");

        let mut state = CursorState::new("intakeA".to_string());
        state.last_processed_signature = Some("sig1".to_string());
        save(&path, &state).unwrap();

        let loaded = load(&path, "intakeA").unwrap();
        assert_eq!(loaded.last_processed_signature.as_deref(), Some("sig1"));

        // Cursor for a different intake is discarded, not reused.
        let reset = load(&path, "intakeB").unwrap();
        assert_eq!(reset.last_processed_signature, None);

        std::fs::remove_dir_all(&dir).ok();
    }
}
