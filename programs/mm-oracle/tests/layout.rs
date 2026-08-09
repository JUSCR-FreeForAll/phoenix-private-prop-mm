//! Host-side layout and configuration checks for `mm-oracle`.
//!
//! The vendored doppler crate hardcodes input offsets that are only correct
//! when the oracle account is exactly `8 + size_of::<payload>()` bytes and
//! the payload is 8-byte aligned with a size that is a multiple of 8. These
//! tests pin those requirements to `doppler_types::MmOraclePayload`.

use core::mem::{align_of, size_of};

use doppler::prelude::{Oracle, ADMIN};
use doppler_types::{MmOracle, MmOraclePayload};

#[test]
fn oracle_account_is_40_bytes() {
    assert_eq!(size_of::<Oracle<MmOraclePayload>>(), 40);
    // The monomorphized on-chain layout must match the shared wire type.
    assert_eq!(size_of::<Oracle<MmOraclePayload>>(), MmOracle::LEN);
}

#[test]
fn payload_meets_doppler_offset_math_requirements() {
    // Doppler derives INSTRUCTION_* offsets from size_of::<T>() and assumes
    // 8-byte granularity throughout.
    assert_eq!(size_of::<MmOraclePayload>(), 32);
    assert_eq!(size_of::<MmOraclePayload>() % 8, 0);
    assert_eq!(align_of::<MmOraclePayload>(), 8);
    assert_eq!(align_of::<Oracle<MmOraclePayload>>(), 8);
}

#[test]
fn admin_is_the_test_publisher_key() {
    // TEST-ONLY admin patch: must equal the publisher pubkey both as base58
    // and as the last 32 bytes of the 64-byte keypair JSON fixture.
    let expected =
        five8_const::decode_32_const("gK6wUe7seknNttsuAUuTb4qrwntcLxwsHg12MDUrMB5");
    assert_eq!(ADMIN, expected, "vendored ADMIN != publisher base58 key");

    let fixture = include_str!("../../../fixtures/keys/publisher.json");
    let bytes: Vec<u8> = fixture
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|s| s.trim().parse::<u8>().expect("fixture is a u8 array"))
        .collect();
    assert_eq!(bytes.len(), 64, "keypair fixture must be 64 bytes");
    assert_eq!(
        ADMIN,
        bytes[32..64],
        "vendored ADMIN != pubkey half of fixtures/keys/publisher.json"
    );
}

#[test]
fn program_id_decodes() {
    assert_eq!(
        mm_oracle::ID,
        five8_const::decode_32_const("6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag")
    );
}
