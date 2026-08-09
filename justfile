# Private Prop MM Vault for Phoenix — task runner

# Host crates: unit + property tests
test:
    cargo test --workspace

# On-chain programs: host-side unit tests
test-programs:
    cd programs && cargo test --workspace

# Build all SBF programs (pinned toolchain; see scripts/build-programs.sh)
build-sbf:
    bash scripts/build-programs.sh

# Fetch + verify mainnet Phoenix protocol ELFs
fetch-programs:
    bash scripts/fetch-phoenix-programs.sh

# Surfpool integration suite (boots its own surfnet; needs built programs)
itest: build-sbf fetch-programs
    cargo test -p itests -- --test-threads=1 --nocapture

# Deterministic replay: regenerate synthetic fixtures + run scenario matrix
replay:
    cargo run -p replay-engine --release -- run-matrix --fixtures fixtures/synthetic --out target/replay-report

# Shadow engine against a recorded stream (no transaction path exists)
shadow recording:
    cargo run -p shadow-engine --release -- --recording {{recording}}

# Lints
check:
    cargo fmt --all --check
    cargo clippy --workspace --all-targets -- -D warnings
    cd programs && cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings

# Public-repo hygiene: no secrets, no raw recordings, no private keys outside fixtures/keys (test-only)
leak-check:
    bash scripts/leak-check.sh
