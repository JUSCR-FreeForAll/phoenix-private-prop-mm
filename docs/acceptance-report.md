# Acceptance report — Private Prop MM Vault for Phoenix (v0 prototype)

Date: 2026-08-09. Scope: PRD §14.8. This report claims exactly what was
validated and nothing more.

## Executive summary

The four properties the PRD names as the critical experiment (§21) were all
demonstrated against the **real mainnet Phoenix Eternal / Ember / Hawkeye
binaries** (hash-pinned, no protocol mocks) on a deterministic Surfpool
localnet bootstrapped with the official Rise fixture:

1. **The strategy cannot steal collateral.** The strategy signer is rejected
   from every asset-moving path (A7); the delegated position authority
   cannot invoke Phoenix withdrawals (A8); withdrawal destinations are
   hardcoded to the vault (program design, exercised in G).
2. **Proprietary pre-trade state stays off-chain.** Only the 128-byte
   `QuoteProposal` reaches the chain; program logs are static strings
   (B9/I3/I4); the strategy state appears on-chain only as a hash.
3. **Deposits hold receipts without a public wallet-to-share link.** Receipt
   PDAs derive from fresh deposit identities only; the funding wallet's
   bytes appear nowhere in ledger state (I2); no share mint exists (I1);
   aggregate state remains fully public as designed (I8).
4. **The inventory-aware maker beats the symmetric baseline under stress in
   reproducible scenarios** — with honest caveats (see Research results).

Central novel result: **a Phoenix trader account whose wallet authority is a
program PDA works end-to-end** — registration, position-authority
delegation, Ember+Phoenix funding, post-only quoting through CPI
(`invoke_signed`), cancellation, and collateral withdrawal (groups A/G).
PRD open question #1 is answered affirmatively at runtime, not just at the
encoding level.

## Environment

| component | version / pin |
|---|---|
| surfpool | 1.5.0 (offline mode, Mode B) |
| cargo-build-sbf | 4.1.0 (stable-6a8c724a…, platform-tools v1.54, rustc 1.89) |
| host rust | 1.97.1 |
| pinocchio (programs) | 0.9.2 (matches phoenix-rise-ix `cpi`) |
| rise-public | git rev `38cc64a9cd7b7301639cf2df30b53e8a3747b723` |
| blueshift doppler (vendored) | `8d42c87f483de59c7c58c2e6d7d5dbb16481b7fe` (MIT, 2 patches documented) |
| phoenix_eternal.so | sha256 `3385df6f…` (mainnet dump; see fixtures/programs-cache/MANIFEST.sha256) |
| phoenix_ember.so | `cbf33bb0…` |
| phoenix_hawkeye.so | `9bd8c7db…` |

## Test results

### Unit + property tests (host)

~200 tests green across two workspaces: share-math conservation
(4096-case proptests: round-trip never profits, burns never exceed NAV,
donation attacks strictly lossy), oracle guard branches, strategy e1–e13,
risk-engine violation branches + monotonicity properties, fill-model
semantics + `adversarial ≤ queue_aware ≤ optimistic` dominance, recording
integrity (tamper detection), settlement idempotence (mocked chain),
ViewMargin decode at documented offsets, receipt state machine (exhaustive
transition tables), instruction wire formats byte-asserted against the Rise
ABI. `cargo clippy` (pedantic): zero warnings in both workspaces.

### Surfpool integration suite (groups A–I): 50/50 PASS

| group | cases | result | highlights |
|---|---|---|---|
| A authority | 10 | PASS | PDA trader authority (A3), execution-PDA delegation (A4), end-to-end post-only CPI quote + cancel (A5), impersonation rejected (A6), collateral separation (A7/A8), signer rotation (A9) |
| B deposit rail | 8 | PASS | two-phase machine, client-ref + payment-sig replay guards, underfunded-settle rejection, single-use batches, on-chain share issuance == vault-math to the unit |
| C shares/locks | 6 | PASS | 100-USDC seed floor, non-unit share price math, floor-rounded payouts, early-withdrawal rejection, exact-unlock acceptance, zero-PnL epoch conservation |
| D oracle guard | 8 | PASS | sequence/staleness/confidence/status/deviation/expiry/replay rejections; cancel stays available under a stale feed |
| F margin/risk | 6 | PASS | per-order + net-inventory caps, crossed quotes, margin-buffer gate at $100 collateral, **real taker fill → drawdown → ReduceOnly + HALT_DRAWDOWN → reduce-only-side enforcement** |
| G withdrawals | 3 | PASS | per-epoch cap, idle-liquidity floor forcing a Phoenix collateral release (incl. the 150-slot cooldown via slot travel), double-settle rejection |
| H failure/recovery | 3 | PASS | guardian pause / admin resume asymmetry, emergency unwind irreversibility (quoting + deposits dead, risk-reducing withdrawal alive), PDA re-derivation determinism |
| I privacy invariants | 6 | PASS | no share mint, no wallet bytes in receipts, no identities/lock durations in program logs, identity≠wallet, aggregates public (positive control) |

Suite runtime ≈ 6 min (8 independent surfnet boots). Failing-path
transactions assert **exact custom error codes** from the ABI docs.

### Compute units (max observed per instruction, whole-tx)

ReplaceQuotePair 224,100 · PlaceReduceOnlyOrder 81,266 · WithdrawFromPhoenix
71,614 · CancelAll 60,790 · DepositToPhoenix 49,777 · SyncNav 33,481 ·
RegisterPhoenixTrader 32,329 · SetPhoenixPositionAuthority 25,787 ·
InitializeVault 14,813 · batch/epoch ops 4–10k · admin ops ~2.2k.
All comfortably inside the 1.4M budget; ReplaceQuotePair includes CancelAll +
two post-only placements + a Hawkeye ViewMargin CPI.

### Historical replay (PRD §14.6) — research gates, honest reading

10 deterministic scenario worlds × 4 maker profiles × 3 fill models
(`target/replay-report/{matrix.json,summary.md}`; fixtures committed under
`fixtures/synthetic/`, 60s @ 100ms each). Adversarial model is the gate;
models are never blended.

Where the gates PASS (adversarial fills): in every stress world
(mean-reverting chop, vol-regime jump, downward jump, persistent trend) the
full v0 maker holds peak inventory at its base order size (66 lots) while
the tight symmetric baseline accumulates 2–13× that and takes the large
sweeps (chop: −189k e6 vs −11k; vol jump: −223k vs −11k; stationary
queue-aware: −505k vs −11k).

Where the gates FAIL (reported, not hidden): in calm regimes the wide-spread
v0 maker underperforms the baselines' small positive capture; and in
`oracle_book_divergence` v0 is the WORST performer (peak 533 lots, −117k)
because it anchors on the index while fills come from the book. On-chain
this class of quote is exactly what the §6.5 deviation band rejects — the
replay driver deliberately runs the pure strategy without the on-chain
guard, so this is a finding about the strategy, not the system. It is also
the strongest argument in the data for keeping the independent on-chain
deviation guard.

Caveats: 60-second synthetic worlds are machinery validation, not market
evidence; fill counts under the adversarial model are small; no live
Phoenix data was recorded in v0 (the recorder validates schema/integrity
machinery; production capture lives in the private infra).

### Shadow mode (PRD §14.7 stage 2)

- `verify-replay`: 93/93 log lines byte-identical on re-run.
- Checkpoint-resume determinism: genesis run vs mid-checkpoint resume
  produce identical log suffixes (unit test + CLI path).
- **Zero-transaction claim is structural**: `no_transaction_path` tests
  assert no transaction/signing/RPC crate exists anywhere in
  shadow-engine's resolved dependency graph and no send/sign call sites
  exist in its sources. There is no flag that enables live trading; a
  funded adapter would require a different repository (per PRD §11.1).
- 24h+ continuous soak was NOT run (requires the deployed recorder from the
  private infra); listed as remaining work.

### Infrastructure (private repo, validated shell — no deployment)

`phoenix-private-prop-infra`: Terraform 1.15.8 + `stategraph/fly` v0.2.4
(schema-verified resources: fly_app/fly_machine/fly_volume), three
private Machine shells (recorder / shadow / control), lock file committed,
`terraform fmt -check` + `terraform validate` green. **No plan/apply was
run and no credentials were used** — deployment intentionally stops here.

## Deviations and simplifications (complete list)

1. **Web UI descoped.** Depositor/operator flows are exercised through the
   integration suite and service CLIs (program-first prototype). PRD §10
   remains future work.
2. **MagicBlock rail = deterministic adapter.** Real PER/private-payment
   API is replaced by an SPL-transfer intake watcher emitting the identical
   settlement envelope (sig-hash); the two-phase machine and replay guards
   are the real ones. A synthetic contract-test fixture pins the documented
   `POST /v1/spl/transfer` response schema. MagicBlock TEE confidentiality
   is NOT validated (PRD §14.1 says it cannot be).
3. **Trusted settlement signer** (v0 per PRD §7.3): receipt roots are
   audit-trail hashes, not verified Merkle roots.
4. **Proposal authentication** = strategy signer co-signs the transaction
   carrying the proposal (equivalent to, and simpler than, a detached
   ed25519 signature; sequence + expiry provide replay protection).
5. **SyncNav liabilities term** is zero in v0; pending-withdrawal
   liabilities are enforced via the idle-liquidity floor + caps instead.
6. **quote_lot_size_e6 / lot_notional_divisor** are init-time config
   validated against the market account (divisor == 10^base_lot_decimals),
   not re-derived per quote.
7. **Single vault per program deployment** (config PDA has no vault seed).
8. **H4 restart test** asserts deterministic PDA re-derivation rather than
   a true validator restart (surfpool state is in-memory).
9. **Baseline maker calibration**: baselines quote 2 ticks from mid to be
   fillable in the synthetic books; v0 uses its research-default spread.

## Operational findings worth carrying forward

- **Maker fills settle lazily on Phoenix.** A taker's transaction cannot
  mutate the maker's trader account (it is not in the account list); the
  position map updates only after a permissionless `update_trader_state`
  crank. Keepers MUST crank before trusting position-map inventory; Hawkeye
  margin views are the safer real-time source. (Discovered in F4;
  encoded in the harness.)
- The solana CLI derives its pubsub port as RPC+1: surfnet port pairs must
  be adjacent or `program deploy` fails.
- Phoenix's internal oracle margin-inflates when its own feed goes soft-stale;
  long-running tests must keep pushing `update_oracle_prices`.

## Unresolved assumptions / remaining work

- PDA authority across *all* Phoenix paths: register/delegate/deposit/
  withdraw/place/cancel are proven; spline registration, subaccounts, and
  liquidation-adjacent flows are not exercised.
- Group E's quote-lifecycle economics (hysteresis quality, queue value) are
  unit-tested and replay-tested but not measured on live flow; group H's
  data-divergence scenarios (H1–H3 WebSocket/RPC disagreement) are future
  work at the service layer.
- 24h shadow soak + live Phoenix recording (needs deployed private infra).
- Production hardening per PRD §20: attested settlement, key ceremony,
  regulatory review — all explicitly out of v0 scope.

## Reproduction

```
just test && just test-programs   # ~200 host tests
just build-sbf                    # pinned toolchain
just itest                        # groups A–I (boots surfpool per group)
just replay                       # 10×4×3 matrix -> target/replay-report
just leak-check                   # public-repo hygiene
```
