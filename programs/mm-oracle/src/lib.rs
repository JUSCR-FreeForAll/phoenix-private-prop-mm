//! `mm-oracle` — Doppler-derived push oracle, monomorphized over
//! [`doppler_types::MmOraclePayload`] (32-byte payload, 40-byte oracle
//! account: `sequence: u64 ++ payload`).
//!
//! This mirrors the upstream doppler program exactly (see
//! `vendor/doppler/PROVENANCE.md`): no instruction dispatch, a raw
//! `entrypoint(input: *mut u8)` that checks the admin signer and applies the
//! sequence-guarded update in place.
//!
//! Account convention (fixed offsets in the vendored crate depend on it):
//! - `[0]` admin — signer, non-duplicate, **0 bytes of data** (the publisher
//!   key; TEST-ONLY key `gK6wUe7seknNttsuAUuTb4qrwntcLxwsHg12MDUrMB5`,
//!   keypair at `fixtures/keys/publisher.json`)
//! - `[1]` oracle — writable, data length exactly 40 bytes, owned by this
//!   program
//!
//! Instruction data: `sequence: u64 (LE) ++ payload: MmOraclePayload (32B)`.
//! The update is rejected (exit code 2) unless `sequence` strictly increases;
//! a non-admin caller exits with code 1.
//!
//! Feed accounts are created off-chain via `create_account_with_seed`
//! (base = publisher, seed = e.g. `"SOL-PERP/IDX"`, owner = this program,
//! space = 40).

#![no_std]
#![cfg_attr(target_os = "solana", feature(asm_experimental_arch))]

use doppler::{nostd_panic_handler, prelude::*};
use doppler_types::MmOraclePayload;

/// Program ID: `6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag`.
pub const ID: [u8; 32] =
    five8_const::decode_32_const("6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag");

nostd_panic_handler!();

/// # Safety
///
/// This is a permissioned entrypoint only invokable by the ADMIN keypair
/// (the test publisher). It performs raw offset reads/writes on the
/// serialized input; the account convention documented above must hold.
#[no_mangle]
pub unsafe extern "C" fn entrypoint(input: *mut u8) {
    Admin::check(input);
    Oracle::<MmOraclePayload>::check_and_update(input);
}
