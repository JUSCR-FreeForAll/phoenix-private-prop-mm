# Private Prop MM Vault for Phoenix

A pooled, prop-style market-making vault for **Phoenix Perps**:

- **Private strategy, privacy-preserving capital intake, public Phoenix liquidity.**
- A **Pinocchio vault program** (`prop-vault`) owns all capital and is the only
  authority that can move funds into or out of Phoenix. It enforces oracle,
  inventory, margin, drawdown, and quote-deviation limits before any CPI.
- A **private ledger program** (`private-ledger`) holds non-transferable
  investor receipts keyed to fresh deposit identities (PER-compatible state;
  runs as a normal program under Surfpool).
- A **deterministic inventory-aware maker** (`strategy-core`) computes quotes
  off-chain; only the selected bid/ask reach the chain as a signed
  `QuoteProposal`.
- A **no-money validation stack**: Surfpool protocol integration, deterministic
  historical replay with three fill models, and a shadow engine whose build
  contains no transaction-submission path.

This is **not** a private order book and it is **not** anonymous. Phoenix
positions, collateral, resting orders, fills, and PnL remain public. Deposits
are *privacy-preserving*: private from ordinary public-chain observers under
the stated threat model, with authorized auditability. See `docs/` and PRD §3.

## Status

Prototype / research code. No funded Phoenix order is ever submitted by this
repository: the shadow build has no transaction sender, and live deployment is
explicitly out of scope for v0.

## Layout

```
programs/            SBF programs (own workspace, pinocchio 0.9.2)
  prop-vault/        vault + execution guard (Phoenix CPI via phoenix-rise-ix)
  private-ledger/    private receipt/intent state machine
  mm-oracle/         Doppler-derived index oracle, payload = MmOraclePayload
crates/              host + on-chain shared crates
  shared-types/      wire/account layouts (no_std POD, the cross-boundary contract)
  vault-math/        NAV/share fixed-point math (ERC-4626-style virtual offsets)
  doppler-types/     oracle payload + on-chain validity guard
  strategy-core/     pure deterministic quoting policy (PRD §9)
  risk-engine/       projected-fill inventory/margin checks (shared on/off chain)
  execution-model/   optimistic / queue-aware / adversarial fill simulation
  replay-format/     deterministic event schema + synthetic scenario worlds
services/            replay-engine, shadow-engine, oracle-publisher,
                     phoenix-recorder, strategy-runner, settlement-watcher, nav-keeper
tests/itests/        Surfpool integration suite (groups A–I)
fixtures/            deterministic fixtures; rise localnet bootstrap; TEST-ONLY keys
docs/reference/      pinned ABI notes (Rise CPI, localnet harness, program ABIs)
```

## Validation

| layer | what it proves | command |
|---|---|---|
| unit + property tests | share math conservation, guard logic, strategy invariants, fill models | `just test && just test-programs` |
| Surfpool integration | PDA authority over a real Phoenix trader account, CPI flows, epoch/settlement state machine, privacy invariants | `just itest` |
| historical replay | execution economics under 3 fill models across 10 scenario worlds vs baselines | `just replay` |
| shadow mode | live-shaped operation with zero transactions (structurally absent sender) | `just shadow <recording>` |
| repo hygiene | no secrets / raw recordings / stray keys | `just leak-check` |

The Phoenix, Ember, and Hawkeye programs used in tests are the **real mainnet
binaries** (fetched and hash-pinned via `scripts/fetch-phoenix-programs.sh`),
bootstrapped with the deterministic Rise localnet fixture. No protocol mocks.

Surfpool does not validate MagicBlock TEE confidentiality, live liquidity, or
strategy profitability; the deposit rail uses a deterministic payment adapter
that reproduces the MagicBlock settlement envelope (PRD §14.1).

## Toolchain

- SBF builds require `cargo-build-sbf` 4.x (platform-tools v1.54 / rustc 1.89):
  `scripts/build-programs.sh` selects it. The Agave 2.1-era default toolchain
  cannot build this dependency graph.
- surfpool ≥ 1.5, host Rust ≥ 1.89.

## Two-repo model

This public repo is self-contained for local validation. Deployment shells,
credentials, live endpoints, raw recordings, and proprietary parameter sets
live in the private `phoenix-private-prop-infra` repository, which pins this
repo by commit/image SHA. The dependency is strictly one-way.

## v0 scope decisions

- One market (SOL-PERP fixture), one FIFO post-only bid/ask, no Splines.
- Epoch-based pooled accounting, non-transferable private receipts, no LP token.
- Operator/depositor surfaces are exercised through services + integration
  tests; a web UI is out of scope for this prototype (program-first).
