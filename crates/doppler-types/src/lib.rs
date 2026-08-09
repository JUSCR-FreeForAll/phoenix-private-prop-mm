//! Doppler feed payload and the oracle validity guard (PRD §8).
//!
//! Doppler stores `Oracle<T> = { sequence: u64, payload: T }` as raw
//! little-endian bytes with no discriminator. The deployed oracle program is
//! monomorphized over exactly one payload type, so this crate is the single
//! source of truth for [`MmOraclePayload`]: the vendored doppler program, the
//! publisher, the strategy, and the `prop-vault` guard all use it.
//!
//! Doppler hard requirement: `size_of::<T>() % 8 == 0` (the program's input
//! offsets are derived from the payload size). Enforced by a const assert.

#![no_std]

use bytemuck::{Pod, Zeroable};

/// Publisher marked the feed halted; no trading action may rely on it.
pub const STATUS_HALTED: u8 = 1 << 0;
/// Feed publishes but is degraded for trading (source loss / dispersion).
pub const STATUS_DEGRADED_FOR_TRADING: u8 = 1 << 1;

/// Assumed slot time used to convert the slot-denominated risk config bound
/// into the millisecond timestamps carried by the payload.
pub const MS_PER_SLOT: u64 = 400;

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct MmOraclePayload {
    /// Robust index price, USDC e6 per base unit.
    pub price_e6: u64,
    /// Absolute confidence interval, e6 (same unit as price).
    pub confidence_e6: u64,
    /// Publisher wall-clock at publication, unix milliseconds.
    pub publish_ts_ms: i64,
    pub source_count: u8,
    pub status_flags: u8,
    pub reserved: [u8; 6],
}

impl MmOraclePayload {
    pub const LEN: usize = core::mem::size_of::<Self>();
}

const _: () = {
    assert!(MmOraclePayload::LEN == 32);
    assert!(MmOraclePayload::LEN.is_multiple_of(8));
};

/// `Oracle<MmOraclePayload>` as stored in the feed account: 40 bytes.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Pod, Zeroable)]
pub struct MmOracle {
    pub sequence: u64,
    pub payload: MmOraclePayload,
}

impl MmOracle {
    pub const LEN: usize = core::mem::size_of::<Self>();

    /// Parse from raw feed-account bytes (alignment-safe).
    pub fn read(data: &[u8]) -> Option<Self> {
        if data.len() != Self::LEN {
            return None;
        }
        Some(bytemuck::pod_read_unaligned(data))
    }

    pub fn write(&self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out.copy_from_slice(bytemuck::bytes_of(self));
        out
    }
}

const _: () = assert!(MmOracle::LEN == 40);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleGuardError {
    /// Sequence did not advance past the last consumed value.
    SequenceNotAdvanced,
    Stale,
    ConfidenceTooWide,
    Halted,
    DegradedForTrading,
    /// price == 0 or otherwise unusable.
    InvalidPrice,
    /// Proposal referenced a newer oracle sequence than the feed holds.
    ProposalAheadOfFeed,
    QuoteDeviationExceeded,
}

/// Bounds for [`check_risk_increasing`], mirroring `RiskConfig` fields.
#[derive(Debug, Clone, Copy)]
pub struct OracleGuardConfig {
    pub max_age_slots: u64,
    pub max_confidence_bps: u16,
    pub max_quote_deviation_bps: u16,
}

/// Full guard run before any risk-increasing instruction (PRD §8.4).
///
/// Cancels and risk-reducing actions must NOT call this: they stay available
/// under a stale or degraded oracle.
pub fn check_risk_increasing(
    oracle: &MmOracle,
    last_consumed_sequence: u64,
    proposal_oracle_sequence: u64,
    now_unix_ms: i64,
    cfg: &OracleGuardConfig,
) -> Result<(), OracleGuardError> {
    if oracle.sequence <= last_consumed_sequence {
        return Err(OracleGuardError::SequenceNotAdvanced);
    }
    // The proposal must have been computed from this oracle state or older;
    // a proposal claiming a future oracle sequence is malformed.
    if proposal_oracle_sequence > oracle.sequence {
        return Err(OracleGuardError::ProposalAheadOfFeed);
    }
    let p = &oracle.payload;
    if p.price_e6 == 0 {
        return Err(OracleGuardError::InvalidPrice);
    }
    if p.status_flags & STATUS_HALTED != 0 {
        return Err(OracleGuardError::Halted);
    }
    if p.status_flags & STATUS_DEGRADED_FOR_TRADING != 0 {
        return Err(OracleGuardError::DegradedForTrading);
    }
    let max_age_ms = cfg.max_age_slots.saturating_mul(MS_PER_SLOT) as i64;
    // Saturating: a publisher timestamp in the future counts as fresh rather
    // than wrapping into "stale"; monotone sequence still prevents replay.
    if now_unix_ms.saturating_sub(p.publish_ts_ms) > max_age_ms {
        return Err(OracleGuardError::Stale);
    }
    // confidence / price <= max_confidence_bps
    let lhs = (p.confidence_e6 as u128) * 10_000;
    let rhs = (p.price_e6 as u128) * u128::from(cfg.max_confidence_bps);
    if lhs > rhs {
        return Err(OracleGuardError::ConfidenceTooWide);
    }
    Ok(())
}

/// |quote - reference| / reference <= max_deviation_bps, in integer math.
pub fn check_quote_deviation(
    quote_price_e6: u64,
    guarded_reference_e6: u64,
    max_deviation_bps: u16,
) -> Result<(), OracleGuardError> {
    if guarded_reference_e6 == 0 {
        return Err(OracleGuardError::InvalidPrice);
    }
    let diff = quote_price_e6.abs_diff(guarded_reference_e6);
    let lhs = (diff as u128) * 10_000;
    let rhs = (guarded_reference_e6 as u128) * u128::from(max_deviation_bps);
    if lhs > rhs {
        return Err(OracleGuardError::QuoteDeviationExceeded);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(price: u64, conf: u64, ts: i64, flags: u8) -> MmOracle {
        MmOracle {
            sequence: 10,
            payload: MmOraclePayload {
                price_e6: price,
                confidence_e6: conf,
                publish_ts_ms: ts,
                source_count: 2,
                status_flags: flags,
                reserved: [0; 6],
            },
        }
    }

    const CFG: OracleGuardConfig = OracleGuardConfig {
        max_age_slots: 25, // 10s
        max_confidence_bps: 50,
        max_quote_deviation_bps: 100,
    };

    #[test]
    fn accepts_fresh_feed() {
        let o = payload(150_000_000, 100_000, 1_000_000, 0);
        assert!(check_risk_increasing(&o, 9, 10, 1_005_000, &CFG).is_ok());
    }

    #[test]
    fn rejects_equal_or_lower_sequence() {
        let o = payload(150_000_000, 0, 1_000_000, 0);
        assert_eq!(
            check_risk_increasing(&o, 10, 10, 1_000_100, &CFG),
            Err(OracleGuardError::SequenceNotAdvanced)
        );
        assert_eq!(
            check_risk_increasing(&o, 11, 10, 1_000_100, &CFG),
            Err(OracleGuardError::SequenceNotAdvanced)
        );
    }

    #[test]
    fn rejects_stale() {
        let o = payload(150_000_000, 0, 1_000_000, 0);
        // 25 slots * 400ms = 10_000 ms budget
        assert_eq!(
            check_risk_increasing(&o, 9, 10, 1_011_000, &CFG),
            Err(OracleGuardError::Stale)
        );
        assert!(check_risk_increasing(&o, 9, 10, 1_010_000, &CFG).is_ok());
    }

    #[test]
    fn rejects_wide_confidence_and_flags() {
        // 50 bps of 150 USDC = 0.75 USDC
        let o = payload(150_000_000, 800_000, 1_000_000, 0);
        assert_eq!(
            check_risk_increasing(&o, 9, 10, 1_000_100, &CFG),
            Err(OracleGuardError::ConfidenceTooWide)
        );
        let h = payload(150_000_000, 0, 1_000_000, STATUS_HALTED);
        assert_eq!(
            check_risk_increasing(&h, 9, 10, 1_000_100, &CFG),
            Err(OracleGuardError::Halted)
        );
        let d = payload(150_000_000, 0, 1_000_000, STATUS_DEGRADED_FOR_TRADING);
        assert_eq!(
            check_risk_increasing(&d, 9, 10, 1_000_100, &CFG),
            Err(OracleGuardError::DegradedForTrading)
        );
    }

    #[test]
    fn rejects_proposal_ahead_of_feed() {
        let o = payload(150_000_000, 0, 1_000_000, 0);
        assert_eq!(
            check_risk_increasing(&o, 9, 11, 1_000_100, &CFG),
            Err(OracleGuardError::ProposalAheadOfFeed)
        );
    }

    #[test]
    fn deviation_bound() {
        // 100 bps of 150 = 1.5 USDC
        assert!(check_quote_deviation(151_500_000, 150_000_000, 100).is_ok());
        assert_eq!(
            check_quote_deviation(151_500_001, 150_000_000, 100),
            Err(OracleGuardError::QuoteDeviationExceeded)
        );
        assert!(check_quote_deviation(148_500_000, 150_000_000, 100).is_ok());
        assert_eq!(
            check_quote_deviation(148_499_999, 150_000_000, 100),
            Err(OracleGuardError::QuoteDeviationExceeded)
        );
    }

    #[test]
    fn bytes_roundtrip() {
        let o = payload(1, 2, 3, 0);
        let bytes = o.write();
        assert_eq!(MmOracle::read(&bytes), Some(o));
        assert!(MmOracle::read(&bytes[..39]).is_none());
    }
}
