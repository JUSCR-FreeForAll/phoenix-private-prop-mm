# Vendored crate: `doppler`

- Upstream repository: https://github.com/blueshift-gg/doppler
- Vendored subdirectory: `doppler/` (the zero-dependency building-blocks crate)
- Commit: `8d42c87f483de59c7c58c2e6d7d5dbb16481b7fe`
  ("Merge pull request #23 from BretasArthur1/feat/surfpool")
- License: MIT (Copyright (c) 2025 Blueshift Labs Limited) — copied verbatim
  from the upstream repository root into `LICENSE` in this directory.

## Why vendored

`doppler` is not published to crates.io as a standalone crate at this commit,
and the `mm-oracle` program needs two local patches (below). The crate is tiny
(4 source files, zero dependencies), so it is vendored as a path dependency of
`programs/mm-oracle` only.

## Local patches (diff vs upstream commit above)

1. `src/panic_handler.rs` — removed `#[no_mangle]` from the `#[panic_handler]`
   function emitted by the `nostd_panic_handler!` macro. The extra
   `#[no_mangle]` breaks builds with platform-tools v1.54 (cargo-build-sbf
   4.1.0): the compiler rejects the mangled/unmangled duplicate of the
   reserved `panic_handler` lang-item symbol. `#[panic_handler]` alone is
   sufficient.

2. `src/admin.rs` — **TEST-ONLY**: replaced the upstream production `ADMIN`
   const (`admnz5UvRa93HM5nTrxXmsJ1rw2tvXMBFGauvCgzQhE`) with the local test
   publisher key `gK6wUe7seknNttsuAUuTb4qrwntcLxwsHg12MDUrMB5` (keypair at
   `fixtures/keys/publisher.json`; the pubkey is the last 32 bytes of the
   64-byte JSON array, verified by base58 decode and asserted by
   `programs/mm-oracle/tests/layout.rs`). Do not deploy outside local/test
   environments.

3. `Cargo.toml` — rewritten standalone (upstream inherits
   `repository`/`readme`/`license-file`/`edition`/`version` from its workspace
   `[workspace.package]`, which does not exist here). No behavioral change.

Confirmed as-is (no patch needed): the instruction-data offsets in
`src/oracle.rs` (`INSTRUCTION_SEQUENCE = 0x50d8 + size_of::<T>()`,
`INSTRUCTION_PAYLOAD = 0x50e0 + size_of::<T>()`) derive from
`core::mem::size_of::<T>()`, so monomorphizing over the 32-byte
`doppler_types::MmOraclePayload` needs no offset edits. The fixed account-data
offsets (`ORACLE_SEQUENCE = 0x28c0`, `ORACLE_PAYLOAD = 0x28c8`) encode the
program's account convention: account[0] is a zero-data signer and account[1]
is the oracle account whose data is exactly `8 + size_of::<T>()` bytes.
