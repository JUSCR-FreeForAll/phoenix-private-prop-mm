# Private Prop MM Vault for Phoenix

**An experiment in Solana composability: private capital intake through
MagicBlock, public perp liquidity on Phoenix, glued together by a Pinocchio
program that owns the money — validated end-to-end against the real mainnet
binaries with zero funded transactions.**

> ⚠️ **This is a research prototype, not a product.** Unaudited, never
> deployed with real funds, not investment advice. It exists to demonstrate
> what these protocols can do when composed — and to document, with passing
> tests, exactly where the trust boundaries sit.

## The experiment

Can you run a prop-style market-making vault where:

1. **depositors fund it privately** — deposits route through a
   [MagicBlock](https://docs.magicblock.gg)-style private-payment rail into
   aggregate batches, with individual receipts held as non-transferable
   entries in a PER-compatible ledger program (no public wallet→share link,
   no LP token);
2. **a program, not a person, owns the capital** — the vault's Pinocchio
   program is the Phoenix trader-account *authority* (a PDA), and a separate
   non-withdrawing PDA is the delegated *position authority*: the strategy
   can quote but structurally cannot move collateral;
3. **the strategy stays private** — only a 128-byte signed `QuoteProposal`
   reaches the chain; fair-value models, curves, and toxicity state stay
   off-chain, while on-chain guards (oracle band, inventory, margin,
   drawdown) bound what any proposal can do;
4. **liquidity is public** — real post-only FIFO orders on
   [Phoenix Perps](https://docs.phoenix.trade), placed by CPI through the
   official [Rise](https://github.com/Ellipsis-Labs/rise-public) surface?

Answer: **yes** — every leg above runs green in the integration suite,
including the load-bearing novelty: a Phoenix trader account whose wallet
authority is an off-curve program PDA, registered, delegated, funded through
Ember, quoting and cancelling via `invoke_signed`. See
[`docs/acceptance-report.md`](docs/acceptance-report.md) for the full
evidence, compute-unit costs, and honest limitations.

## Architecture

```mermaid
flowchart LR
    U[Depositor] -->|private intent + transfer| PER[private-ledger\nPER-compatible receipts]
    PER -->|aggregate batch| VAULT[prop-vault program\nowns USDC + trader authority]
    VAULT -->|Ember CPI: USDC->collateral| PHX[Phoenix Perps\ntrader account]
    RUNNER[private strategy runner] -->|signed QuoteProposal| VAULT
    VAULT -->|guarded post-only CPI| PHX
    DOP[mm-oracle\nDoppler-style index feed] --> VAULT
    DOP --> RUNNER
```

Trust boundaries, stated plainly: Phoenix positions, orders, fills, and
aggregate vault balances are **public** — this is privacy-preserving capital
intake, not an anonymous system. The settlement signer is trusted in v0
(PRD §7.3); a production system needs attested settlement. The MagicBlock
rail here is a deterministic adapter that reproduces the documented
settlement envelope so the two-phase state machine is testable on a local
validator; the live API integration is the production path.

## What's in the box

```
programs/            SBF programs (pinocchio 0.9.2, matching Rise's cpi feature)
  prop-vault/        vault + execution guard: 23 instructions, §6.5 checks, Phoenix/Ember/Hawkeye CPI
  private-ledger/    receipt/intent state machine keyed to fresh deposit identities
  mm-oracle/         Doppler-derived index oracle (vendored, patched, 21 CU updates)
crates/
  shared-types/      POD account/wire layouts — the cross-boundary contract
  vault-math/        ERC-4626-style share math (property-tested: round-trips can't profit)
  doppler-types/     oracle payload + staleness/confidence/deviation guard
  strategy-core/     pure deterministic inventory-aware maker (Avellaneda-Stoikov-flavored)
  risk-engine/       projected-fill inventory/margin checks, shared on- and off-chain
  execution-model/   optimistic / queue-aware / adversarial fill simulation
  replay-format/     deterministic event schema + 10 synthetic scenario worlds
  venue/, driver/    ExecutionVenue abstraction — LivePhoenix intentionally absent
services/            replay-engine, shadow-engine, strategy-runner, oracle-publisher,
                     phoenix-recorder, settlement-watcher, nav-keeper
tests/itests/        Surfpool integration suite (test groups A–I)
docs/                acceptance report + pinned ABI reference notes
```

## Validation (all reproducible locally)

| layer | what it proves | status |
|---|---|---|
| unit + property tests | share-math conservation, guard logic, strategy invariants, fill-model dominance | 187 tests green |
| **Surfpool integration** | **PDA authority over a real Phoenix trader, full CPI flows, epoch/settlement machine, privacy invariants — against the hash-pinned mainnet Phoenix/Ember/Hawkeye binaries** | **50/50 cases green** |
| historical replay | 10 scenario worlds × 4 maker profiles × 3 fill models, deterministic | matrix + honest gate table |
| shadow mode | zero-transaction operation proven structurally (no tx crate in the dependency graph) | byte-identical verify-replay |

```
just test && just test-programs   # host + program tests
just build-sbf                    # pinned toolchain (cargo-build-sbf 4.x)
just itest                        # boots surfpool, installs mainnet ELFs, runs A–I
just replay                       # economics matrix -> target/replay-report
```

Toolchain notes: SBF builds need platform-tools v1.54 / rustc 1.89
(`scripts/build-programs.sh` selects it); surfpool ≥ 1.5. The mainnet Phoenix
ELFs are fetched and sha256-pinned by `scripts/fetch-phoenix-programs.sh` —
no protocol mocks anywhere in the test path.

## Things we learned (the fun part)

- **Phoenix accepts an off-curve PDA as trader authority** — `RegisterTrader`
  only requires the payer to sign, and market actions accept the authority
  via `invoke_signed`. Collateral withdrawal still requires the wallet
  authority, so the trade/withdraw separation holds (test group A).
- **Maker fills settle lazily**: a taker's transaction can't touch the
  maker's trader account, so position maps update via the permissionless
  `update_trader_state` crank. Keepers must crank before trusting inventory.
- **Post-only is `place_limit_order` with OrderPacket tag 0**; `slide=false`
  *is* the reject-on-cross semantic. `last_valid_slot` TTLs are free
  cancellation — quotes die without paying churn.
- **Index-anchored quoting fails exactly where you'd expect**: our replay's
  `oracle_book_divergence` scenario is the strategy's worst world — and the
  strongest argument in the data for the on-chain deviation band.
- The full list, with numbers, lives in the acceptance report.

## Credits

Built on the shoulders of: [Ellipsis Labs' Rise](https://github.com/Ellipsis-Labs/rise-public)
(MIT — CPI surface + the deterministic localnet fixture this suite replays),
[Blueshift's Doppler](https://github.com/blueshift-gg/doppler) (MIT — vendored
in `programs/mm-oracle/vendor` with documented patches),
[Surfpool](https://github.com/solana-foundation/surfpool), and
[MagicBlock](https://docs.magicblock.gg)'s PER/private-payments design.
Test keypairs in `fixtures/keys/` are localnet-only and committed on purpose
for reproducibility.

MIT licensed. Fork it, break it, tell us what we got wrong.
