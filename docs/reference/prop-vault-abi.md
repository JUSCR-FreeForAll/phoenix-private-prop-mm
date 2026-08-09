# prop-vault on-chain ABI (v0)

Program id: `CBcZthchNws8GsQotgTQMCKeXeFS5fpZMKWq4GAfmDf3`
Source: `programs/prop-vault`. Account/arg layouts are the `shared-types`
crate (frozen contract); Phoenix wire formats follow
`docs/reference/rise-cpi-notes.md` at the pinned rev.

Instruction data = `[tag: u8] ++ args` where `tag` is
`shared_types::PropVaultInstruction` and `args` is the borsh-free `repr(C)`
POD struct serialized as its exact in-memory bytes
(`bytemuck::bytes_of`). Argument length must match **exactly** — anything
else fails with error 2 (`InvalidArgs`).

## PDAs (all vs this program unless stated)

| account | seeds |
|---|---|
| config | `["config"]` |
| vault_authority | `["vault_authority", config]` |
| execution_authority | `["execution_authority", config]` |
| epoch_state(e) | `["epoch", config, u64_le(e)]` |
| batch(e, id, kind) | `["batch", config, u64_le(e), u64_le(id), [kind]]` (kind: 0 deposit / 1 withdrawal) |
| phoenix trader | `["trader", vault_authority, [portfolio_index, subaccount_index]]` vs `phoenix_program` (2 index bytes = ONE seed) |
| ember state / vault | `[phoenix_program_id, "state"]` / `[..., "vault"]` vs `ember_program` |
| spline collection | `["spline", orderbook]` vs `phoenix_program` |

Bumps for config / vault_authority / execution_authority are stored in
`VaultConfig`; epoch/batch PDAs are re-derived with
`find_program_address` on every access.

## The arena tail convention (`gti..`, `atb..`)

Several instructions end with a variable account tail: first the **global
trader index group**, then the **active trader buffer group**. Each group is
`[header, arena1, ...]` and its total length equals the `u16` at offset 52 of
the header account's data (the fixture has 1 account per group). The header
keys must equal the ones recorded in the Phoenix global configuration
(offsets 392 / 424). The tail must be consumed exactly — no extra accounts.
Writable flags: writable for Phoenix market/fund operations, read-only where
noted (SyncNav / AcknowledgeFillState use Hawkeye only).

## v0 simplifications (READ BEFORE BUILDING TXS)

1. **QuoteProposal prices are e6, not ticks.** `bid_price_ticks` /
   `ask_price_ticks` carry USDC-e6-per-base-unit prices. On-chain conversion:
   `ticks = price_e6 / (tick_size_qlpbl * lot_notional_divisor *
   quote_lot_size_e6)`, exact divisibility required (error 74). SOL fixture:
   $150 → `150_000_000 / (10 * 100 * 1) = 150_000` ticks.
   (`tick_size_qlpbl` is the u64 at orderbook offset 56.)
2. **PlaceReduceOnlyOrder takes raw ticks** (`price_ticks`), no e6
   conversion and no oracle gating (risk-reducing path must survive a dead
   oracle).
3. **Margin schedule is implied**: the risk engine wants
   `initial_margin_bps`; the program implies it as
   `ceil(hawkeye.initial_margin * 10_000 / |inventory_notional|)` and falls
   back to **2000 bps** (maintenance: 1000) when flat or when the venue
   reports zero margin. Conservative by construction.
4. **NAV moves only via SyncNav.** Batch settlement prices shares at
   `config.last_nav_e6`. Operational requirement: the keeper must `SyncNav`
   between settlement batches, or later batches settle at a stale share
   price.
5. **RegisterPhoenixTrader leaves the trader FROZEN** on a gated exchange
   (the localnet fixture boots gated): the test harness must run Phoenix
   `set_trader_capabilities_delegated` for the vault's trader account before
   quoting (see rise-localnet-notes.md). The program performs no capability
   management.
6. `ReplaceQuotePair` with `mode = CancelOnly (3)` still runs the full §6.5
   guard (state, signer, sequence, oracle). For unguarded cancels use
   `CancelAll` (tag 20).
7. Multi-CPI instructions (17–21) should be sent with a ComputeBudget limit
   of 1_400_000.

---

## Instructions

Flag legend: `w` = writable, `s` = must sign the transaction. Unmarked =
read-only non-signer.

### 0 — InitializeVault

Args: `InitializeVaultArgs` (64 bytes): `risk: RiskConfig(32)`,
`share_scale: u64` (must be 1_000_000), `quote_lot_size_e6: u64` (>0; e6
value of one Phoenix quote lot — 1 on the fixture markets),
`lot_notional_divisor: u64` (>0; base lots per 1.0 base unit; must equal
`10^base_lots_decimals` of the market, e.g. 100 for SOL),
`portfolio_index: u8`, `subaccount_index: u8` (0,0 = cross-margin), pad 6.

| # | account | flags | notes |
|---|---|---|---|
| 0 | payer | w s | rent for config |
| 1 | admin | s | stored |
| 2 | guardian | | stored |
| 3 | strategy_signer | | stored |
| 4 | settlement_signer | | stored |
| 5 | config | w | PDA `["config"]`, created here |
| 6 | usdc_mint | | stored |
| 7 | usdc_vault | | pre-created SPL token account: owner==vault_authority PDA, mint==usdc_mint, state==initialized |
| 8 | phoenix_program | | stored |
| 9 | ember_program | | stored |
| 10 | hawkeye_program | | stored |
| 11 | phoenix_market | | orderbook account, owner==phoenix_program; tick size read/validated |
| 12 | doppler_program | | stored |
| 13 | doppler_feed | | owner==doppler_program, data len == 40 |
| 14 | recovery_vault | | stored (only allowed unwind destination) |
| 15 | system_program | | |

Effects: state=Active, mode=Normal, epoch=0, `phoenix_trader` computed and
stored, `last_nav_slot` = current slot, NAV/shares = 0.
Errors: 4, 11, 15 (risk invalid), 16 (share scale), 32 (lot config), 17/18/19
(usdc_vault), 29 (market), 20 (feed), 5 (config PDA), 8 (already created).

### 1 — SetStrategySigner / 2 — SetSettlementSigner / 4 — RotateGuardian

Args: `SetKeyArgs` (32 bytes): `new_key: Pubkey`.

| # | account | flags |
|---|---|---|
| 0 | admin | s |
| 1 | config | w |

Errors: 11 (not admin), 2, 3.

### 3 — SetRiskConfig

Args: `RiskConfig` (32 bytes). Same accounts as SetKey. Errors: 11, 15.

### 5 — Pause (guardian OR admin)

No args.

| # | account | flags |
|---|---|---|
| 0 | guardian_or_admin | s |
| 1 | config | w |

state→Paused, mode→Halted, `HALT_GUARDIAN (1<<4)` set. Rejected from
EmergencyUnwind (10). Errors: 12 (neither guardian nor admin), 4.

### 6 — Resume (admin, only from Paused)

Same account shape with admin at 0. state→Active, mode→Normal,
halt_flags→0. Errors: 11, 10 (not Paused).

### 7 — BeginEmergencyUnwind (guardian OR admin, irreversible)

Same shape as Pause. state→EmergencyUnwind, mode→Halted.

### 8 — OpenEpoch (settlement signer)

Args: `OpenEpochArgs` (16): `epoch: u64`, `end_slot: u64`.

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | w s | also pays epoch-state rent |
| 1 | config | w | |
| 2 | epoch_state | w | PDA `["epoch", config, u64_le(epoch)]`, created |
| 3 | system_program | | |

Requires state Active/Wide (10) and `epoch == current_epoch + 1` (40).
Snapshots `opening_nav/opening_shares` from config; resets
`epoch_withdrawn_e6`. Errors: 13, 10, 40, 5, 8.

### 9 — CreateDepositBatch (settlement signer)

Args: `CreateBatchArgs` (72): `epoch: u64`, `batch_id: u64`,
`amount_e6: u64`, `shares: [u8;16]` (u128 LE, ignored for deposits),
`receipt_root: [u8;32]`.

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | w s | pays batch rent |
| 1 | config | | |
| 2 | epoch_state | w | must be Open and == current epoch |
| 3 | batch | w | PDA `["batch", config, epoch, batch_id, [0]]`, created |
| 4 | intake_token_account | | USDC, **owner must be vault_authority PDA** — recorded as the only settle source |
| 5 | system_program | | |

`amount_e6 >= 1_000_000`; if total_shares == 0, `>= 100_000_000`.
Blocked in EmergencyUnwind (56). Errors: 13, 56, 42, 41, 46, 47, 18, 19, 5, 8, 30.

### 10 — SettleDepositBatch (settlement signer; single-use)

Args: `SettleBatchArgs` (48): `epoch: u64`, `batch_id: u64`,
`settled_signature_hash: [u8;32]` (sha256 of the private payment signature;
all-zero rejected).

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | s | |
| 1 | config | w | total_shares grows |
| 2 | batch | w | Pending → Settled exactly once |
| 3 | intake_token_account | w | must equal `batch.intake_or_payout_account`; balance >= amount |
| 4 | usdc_vault | w | must equal `config.usdc_vault` |
| 5 | vault_authority | | PDA; signs the SPL transfer via seeds |
| 6 | token_program | | SPL Token |

SPL-transfers `amount_e6` intake→usdc_vault, mints
`shares_for_deposit(amount, total_shares, last_nav_e6)` into the batch and
`config.total_shares`. Log contains no receipt data. Errors: 13, 56, 44
(already settled/voided), 45, 48, 9, 55, 52/30 (share math), 5.

### 11 — CreateWithdrawalBatch (settlement signer)

Args: `CreateBatchArgs` (72); `shares` (u128 LE) is the amount to burn,
`amount_e6` is ignored (value computed on-chain at last NAV and stored).

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | w s | |
| 1 | config | | |
| 2 | epoch_state | w | Open, current |
| 3 | batch | w | PDA `["batch", config, epoch, batch_id, [1]]`, created |
| 4 | payout_token_account | | USDC token account; recorded as the only payout destination |
| 5 | system_program | | |

Per-epoch cap: `usdc_for_shares(shares) + epoch_withdrawn_e6 <=
bps_of(last_nav, max_withdrawal_bps_per_epoch)` (49). `0 < shares <=
total_shares` (52). Errors: 13, 10, 42, 41, 52, 49, 18, 5, 8, 30.

### 12 — SettleWithdrawalBatch (settlement signer; single-use)

Args: `SettleBatchArgs` (48).

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | s | |
| 1 | config | w | shares burned, epoch_withdrawn grows |
| 2 | batch | w | Pending → Settled |
| 3 | usdc_vault | w | == config.usdc_vault |
| 4 | payout_token_account | w | == batch.intake_or_payout_account |
| 5 | vault_authority | | signs transfer via seeds |
| 6 | token_program | | |

Payout = `usdc_for_shares(batch.shares, last_nav, total_shares)` recomputed
at settle time. Requires vault balance >= payout (50) and post-payout idle
>= `bps_of(last_nav, min_idle_liquidity_bps_nav)` (51) — otherwise the
keeper must `WithdrawFromPhoenix` first. Errors: 13, 44, 45, 48, 9, 50, 51,
52, 5, 30.

### 13 — SyncNav (settlement signer / keeper)

Args: `SyncNavArgs` (16): `phoenix_equity_e6: i64` (keeper-computed, sanity
cross-check), `positive_pnl_haircut_bps: u16` (<= 10_000), pad 6.

| # | account | flags | notes |
|---|---|---|---|
| 0 | settlement_signer | s | |
| 1 | config | w | |
| 2 | usdc_vault | | == config.usdc_vault; `amount` = idle |
| 3 | phoenix_program | | == config |
| 4 | hawkeye_program | | == config |
| 5 | phoenix_global_config | | owner==phoenix, discriminant checked |
| 6 | perp_asset_map | | == key at global-config offset 360 |
| 7 | trader_account | | == config.phoenix_trader |
| 8.. | gti group, atb group | | all read-only (Hawkeye view) |

On-chain equity: `equity_lots = min(effective_collateral, collateral +
discounted_upnl + unsettled_funding)` from Hawkeye ViewMargin;
`equity_e6 = equity_lots * quote_lot_size_e6`. The keeper's
`phoenix_equity_e6` must satisfy `|reported − onchain| * 100 <= |onchain|`
(54). `nav = compose_nav(idle, equity_e6, haircut, 0)`; stores
`last_nav_e6/last_nav_slot`. If `drawdown_bps(epoch_opening_nav, nav) >=
max_epoch_drawdown_bps` (and opening > 0): sets `HALT_DRAWDOWN (1<<3)` and
Active/Wide → ReduceOnly. Errors: 13, 2, 9, 23, 25, 26, 27, 28, 54, 30.

### 14 — CloseEpoch (settlement signer)

No args.

| # | account | flags |
|---|---|---|
| 0 | settlement_signer | s |
| 1 | config | |
| 2 | epoch_state | w |

Closes `config.current_epoch`'s EpochState (Open → Closed; writes closing
nav/shares from config). Requires a SyncNav within the last **25 slots**
(53). Errors: 13, 40 (epoch 0), 41, 53.

### 15 — RegisterPhoenixTrader (admin)

No args. CPI Phoenix `RegisterTrader` with `max_positions=128`,
`(portfolio_index, subaccount_index)` from config. The vault_authority PDA
is the trader **authority and does not sign** (only the payer signs).

| # | account | flags | notes |
|---|---|---|---|
| 0 | admin | w s | payer for the trader account |
| 1 | config | | |
| 2 | phoenix_program | | == config |
| 3 | phoenix_log_authority | | `GdxfTLSsdSY37G6fZoYtdGDSfgFnbT2EmRpuePZxWShS` on mainnet-fork |
| 4 | phoenix_global_config | | validated (owner + discriminant) |
| 5 | vault_authority | | trader authority (PDA, ro, non-signer) |
| 6 | trader_account | w | PDA `["trader", vault_authority, [pi, si]]` vs phoenix; must equal config.phoenix_trader |
| 7 | system_program | | |

Errors: 11, 23, 26, 28, 5, 21.

### 16 — SetPhoenixPositionAuthority (admin)

No args. Hand-rolled Phoenix `DelegateTrader` (data = 8-byte discriminant
`03a4c06a775b7ae0`), signed by vault_authority seeds, delegating the
execution_authority PDA as position authority.

| # | account | flags |
|---|---|---|
| 0 | admin | s |
| 1 | config | |
| 2 | phoenix_program | |
| 3 | phoenix_log_authority | |
| 4 | phoenix_global_config | |
| 5 | vault_authority | |
| 6 | trader_account | w |
| 7 | execution_authority | |

Errors: 11, 23, 26, 28, 5.

### 17 — DepositToPhoenix (admin OR settlement signer)

Args: `MovePhoenixFundsArgs` (8): `amount_e6: u64` (> 0).
State must be Active or Wide (56 otherwise — deposits are risk-increasing).
Three legs: SPL transfer usdc_vault→vault_usdc_ata, `EmberDeposit(amount)`,
Phoenix `DepositFunds(amount)`; all signed by vault_authority seeds.
Post-transfer idle must stay >= `bps_of(last_nav, min_idle_liquidity_bps_nav)` (51).

| # | account | flags | notes |
|---|---|---|---|
| 0 | authority | s | admin or settlement signer |
| 1 | config | | |
| 2 | usdc_vault | w | == config.usdc_vault |
| 3 | vault_authority | | PDA |
| 4 | vault_usdc_ata | w | USDC token account owned by vault_authority |
| 5 | vault_canonical_ata | w | canonical-mint token account owned by vault_authority |
| 6 | usdc_mint | | == config.usdc_mint |
| 7 | canonical_mint | w | == global-config offset 296 |
| 8 | ember_program | | == config |
| 9 | ember_state | | PDA `[phoenix_id, "state"]` vs ember |
| 10 | ember_vault | w | PDA `[phoenix_id, "vault"]` vs ember |
| 11 | phoenix_program | | == config |
| 12 | phoenix_log_authority | | |
| 13 | phoenix_global_config | w | |
| 14 | trader_account | w | == config.phoenix_trader |
| 15 | phoenix_global_vault | w | == global-config offset 328 |
| 16 | token_program | | SPL Token |
| 17.. | gti group, atb group | w | |

Errors: 4/11 (authority), 31, 56, 9, 19, 18, 24, 23, 33 (ember PDAs), 27,
28, 22, 50, 51.

### 18 — WithdrawFromPhoenix (admin OR settlement; any state but Uninitialized)

Args: `MovePhoenixFundsArgs` (8). **Sweep semantics**: `amount_e6 > 0`
requests a Phoenix `WithdrawFunds(amount)` (which the venue may queue under
its withdraw cooldown); afterwards the instruction converts the entire
canonical-ATA balance back through `EmberWithdraw(Some(balance))` and
SPL-transfers the entire USDC-ATA balance into `config.usdc_vault`.
`amount_e6 == 0` skips the Phoenix leg and only sweeps (use after the
cooldown releases queued funds). The destination is hardcoded to
`config.usdc_vault` — there is no caller-controlled destination.

| # | account | flags | notes |
|---|---|---|---|
| 0 | authority | s | admin or settlement signer |
| 1 | config | | |
| 2 | usdc_vault | w | final destination |
| 3 | vault_authority | | |
| 4 | vault_usdc_ata | w | |
| 5 | vault_canonical_ata | w | |
| 6 | usdc_mint | | |
| 7 | canonical_mint | w | |
| 8 | ember_program | | |
| 9 | ember_state | | |
| 10 | ember_vault | w | |
| 11 | phoenix_program | | |
| 12 | phoenix_log_authority | | |
| 13 | phoenix_global_config | w | |
| 14 | trader_account | w | |
| 15 | perp_asset_map | w | == global-config offset 360 |
| 16 | phoenix_global_vault | w | |
| 17 | withdraw_queue | w | == global-config offset 472 |
| 18 | token_program | | |
| 19.. | gti group, atb group | w | |

Errors: 4/11, 10 (uninitialized), 9, 19, 18, 24, 23, 33, 27, 28, 22.

### 19 — ReplaceQuotePair (strategy signer)

Args: `QuoteProposal` (128): `market: Pubkey`, `sequence: u64` (strictly
increasing), `valid_until_slot: u64`, `bid_price_ticks: u64` (**e6 price**,
see simplification 1), `bid_base_lots: u64`, `ask_price_ticks: u64` (**e6
price**), `ask_base_lots: u64`, `oracle_sequence: u64`, `mode: u8`
(`QuoteMode`: 0 both / 1 bid / 2 ask / 3 cancel-only), pad 7,
`state_hash: [u8;32]` (opaque audit trail).

| # | account | flags | notes |
|---|---|---|---|
| 0 | strategy_signer | s | == config.strategy_signer |
| 1 | config | w | sequence/oracle/slot bookkeeping |
| 2 | doppler_feed | | == config.doppler_feed, owner == config.doppler_program |
| 3 | hawkeye_program | | == config |
| 4 | phoenix_program | | == config |
| 5 | phoenix_log_authority | | |
| 6 | phoenix_global_config | w | |
| 7 | execution_authority | | PDA; signs market actions via seeds |
| 8 | trader_account | w | == config.phoenix_trader |
| 9 | perp_asset_map | w | |
| 10 | orderbook | w | == config.phoenix_market |
| 11 | spline_collection | w | PDA `["spline", orderbook]` vs phoenix |
| 12.. | gti group, atb group | w | |

Check order (PRD §6.5) → error code:
1. state Active/Wide → 60
2. strategy signer → 14
3. `sequence > last_proposal_sequence` → 61
4. `slot <= valid_until_slot` → 62; `valid_until_slot - slot <=
   max_quote_age_slots` → 63
5. `market == config.phoenix_market` → 64
6. oracle guard (`check_risk_increasing`, clock ms = unix_timestamp*1000):
   65 seq-not-advanced / 66 proposal-ahead / 67 zero price / 68 halted /
   69 degraded / 70 stale / 71 confidence
7. mode valid → 72; posted side nonzero → 31; both sides → `bid < ask` → 73
8. post-only by construction (OrderPacket tag 0, slide=0)
9. e6→ticks exact → 74; deviation vs oracle → 75
10. inventory read from trader position map (asset_id = orderbook u32@32)
11. Hawkeye ViewMargin: `risk_tier == 0 (Safe) && !is_liquidatable` → 76
    (the durable §9.13 state transition is persisted by
    AcknowledgeFillState, since a failed instruction cannot write state)
12–13. `risk_engine::check_replace_quote_pair` → 80–89 (table below)
14. `halt_flags == 0` → 77

Execution: Phoenix `CancelAll`, then post-only `PlaceLimitOrder` per wanted
side (client_order_id = sequence as u128, last_valid_slot =
valid_until_slot, order_flags = 0, slide = 0, cancel_existing = 0), all
signed by execution_authority. Then stores `last_proposal_sequence =
sequence`, `last_consumed_oracle_sequence = feed.sequence`,
`last_quote_slot`.

### 20 — CancelAll (strategy OR guardian OR admin; ANY state; no oracle gate)

No args.

| # | account | flags |
|---|---|---|
| 0 | signer | s |
| 1 | config | |
| 2 | phoenix_program | |
| 3 | phoenix_log_authority | |
| 4 | phoenix_global_config | w |
| 5 | execution_authority | |
| 6 | trader_account | w |
| 7 | perp_asset_map | w |
| 8 | orderbook | w |
| 9 | spline_collection | w |
| 10.. | gti group, atb group | w |

Errors: 4, 14 (unauthorized), 23, 26, 27, 28, 29, 5.

### 21 — PlaceReduceOnlyOrder (strategy signer)

Args: `PlaceReduceOnlyArgs` (24): `price_ticks: u64` (**raw ticks**),
`base_lots: u64`, `side: u8` (0 bid = reduce short / 1 ask = reduce long),
pad 7.

Allowed states: Active, Wide, ReduceOnly; Halted **only** if account 1 is
the admin and signs (93 otherwise); Paused/Unwind rejected (10). No oracle
checks. The order must strictly reduce inventory: nonzero position (90),
side opposite to inventory sign (91), `base_lots <= |inventory|` (92).
Posted post-only with `order_flags = 128` (ReduceOnly), `client_order_id =
config.last_proposal_sequence`, no last_valid_slot.

| # | account | flags | notes |
|---|---|---|---|
| 0 | strategy_signer | s | |
| 1 | co_signer | (s) | required admin+signer only in Halted; otherwise pass any account (e.g. repeat account 0) |
| 2 | config | | |
| 3 | phoenix_program | | |
| 4 | phoenix_log_authority | | |
| 5 | phoenix_global_config | w | |
| 6 | execution_authority | | |
| 7 | trader_account | w | |
| 8 | perp_asset_map | w | |
| 9 | orderbook | w | |
| 10 | spline_collection | w | |
| 11.. | gti group, atb group | w | |

### 22 — AcknowledgeFillState (strategy signer)

No args. Reads Hawkeye margin and persists **tightening-only** transitions:
`risk_tier >= 3 (Liquidatable) or is_liquidatable` → state Halted +
`HALT_MARGIN (1<<2)`; `risk_tier >= 1 (AtRisk/Cancellable)` → Active/Wide →
ReduceOnly + `HALT_MARGIN`. Never loosens (admin `Resume` does that).
Always succeeds if accounts validate.

| # | account | flags |
|---|---|---|
| 0 | strategy_signer | s |
| 1 | config | w |
| 2 | phoenix_program | |
| 3 | hawkeye_program | |
| 4 | phoenix_global_config | |
| 5 | perp_asset_map | |
| 6 | trader_account | |
| 7.. | gti group, atb group (read-only) | |

---

## Error codes (`ProgramError::Custom`)

| code | name | meaning |
|---|---|---|
| 1 | InvalidInstruction | unknown tag / wrong program id |
| 2 | InvalidArgs | wrong args length or values |
| 3 | NotEnoughAccounts | account list too short / tail not consumed |
| 4 | MissingSignature | required signer missing |
| 5 | InvalidPda | PDA re-derivation mismatch |
| 6 | InvalidOwner | account not owned by this program |
| 7 | InvalidAccountData | length/kind/version mismatch |
| 8 | AlreadyInitialized | target PDA already exists |
| 9 | ConfigMismatch | account != key recorded in config |
| 10 | InvalidVaultState | state machine rejects the action |
| 11 | UnauthorizedAdmin | signer is not admin (or admin/settlement where allowed) |
| 12 | UnauthorizedGuardian | signer is neither guardian nor admin |
| 13 | UnauthorizedSettlementSigner | |
| 14 | UnauthorizedStrategySigner | |
| 15 | InvalidRiskConfig | `RiskConfig::validate()` failed |
| 16 | InvalidShareScale | share_scale != 1_000_000 |
| 17 | InvalidTokenAccount | not an initialized SPL token account |
| 18 | InvalidMint | token account mint mismatch |
| 19 | InvalidTokenOwner | token account owner mismatch |
| 20 | InvalidDopplerFeed | feed key/owner/len/bytes invalid |
| 21 | InvalidSystemProgram | |
| 22 | InvalidTokenProgram | |
| 23 | InvalidPhoenixProgram | |
| 24 | InvalidEmberProgram | |
| 25 | InvalidHawkeyeProgram | |
| 26 | InvalidPhoenixGlobalConfig | owner/discriminant/len |
| 27 | InvalidPhoenixAccountGroup | perp map / gti / atb / vault / queue / spline / canonical mint mismatch |
| 28 | InvalidTraderAccount | trader PDA/key/discriminant mismatch |
| 29 | InvalidMarketAccount | orderbook key/owner/len mismatch |
| 30 | MathOverflow | checked arithmetic failed |
| 31 | ZeroAmount | zero amount/size where nonzero required |
| 32 | InvalidLotConfig | quote_lot_size/lot_notional_divisor invalid |
| 33 | InvalidEmberAccount | ember state/vault PDA mismatch |
| 40 | EpochSequence | epoch != current_epoch + 1 (open) / no epoch (close) |
| 41 | EpochNotOpen | EpochState.status != Open |
| 42 | EpochMismatch | args.epoch != config.current_epoch |
| 44 | BatchNotPending | settle on non-Pending batch (single-use guard) |
| 45 | BatchMismatch | batch fields/keys don't match args/accounts |
| 46 | DepositTooSmall | < 1 USDC |
| 47 | InitialSeedTooSmall | first deposit < 100 USDC |
| 48 | ZeroSignatureHash | settled_signature_hash all zero |
| 49 | WithdrawalCapExceeded | per-epoch cap |
| 50 | InsufficientVaultBalance | |
| 51 | InsufficientIdleLiquidity | idle floor after the move |
| 52 | SharesOutOfRange | zero/too many shares or share math error |
| 53 | NavTooStale | CloseEpoch without SyncNav within 25 slots |
| 54 | KeeperEquityMismatch | reported equity off by > 1% |
| 55 | IntakeBalanceInsufficient | |
| 56 | DepositsBlocked | deposits in ReduceOnly/Halted/Paused/Unwind |
| 60 | QuotingNotAllowed | state not Active/Wide |
| 61 | SequenceNotAdvanced | proposal replay |
| 62 | ProposalExpired | slot > valid_until_slot |
| 63 | ProposalTooLongLived | window > max_quote_age_slots |
| 64 | MarketMismatch | proposal.market != config market |
| 65 | OracleSequenceNotAdvanced | feed seq <= last consumed |
| 66 | OracleProposalAheadOfFeed | proposal claims future oracle seq |
| 67 | OracleInvalidPrice | feed price == 0 |
| 68 | OracleHalted | STATUS_HALTED |
| 69 | OracleDegraded | STATUS_DEGRADED_FOR_TRADING |
| 70 | OracleStale | older than max_oracle_age_slots (400 ms/slot) |
| 71 | OracleConfidenceTooWide | |
| 72 | InvalidQuoteMode | mode > 3 |
| 73 | CrossedQuotes | bid >= ask |
| 74 | PriceNotTickAligned | e6 price not divisible / zero ticks |
| 75 | QuoteDeviationExceeded | outside band vs oracle |
| 76 | MarginAtRisk | Hawkeye risk_tier != Safe or liquidatable |
| 77 | HaltFlagsSet | any halt flag nonzero |
| 80 | RiskPerOrderNotional | risk-engine violations, one code |
| 81 | RiskGrossNotional | per `RiskViolation` variant |
| 82 | RiskNetInventory | |
| 83 | RiskMarginBuffer | |
| 84 | RiskDrawdown | |
| 85 | RiskIdleLiquidity | |
| 86 | RiskCrossedQuote | |
| 87 | RiskZeroSize | |
| 88 | RiskPriceOutOfBand | |
| 89 | RiskInvalidInput | |
| 90 | NoInventory | reduce-only with flat book |
| 91 | WrongReduceSide | |
| 92 | ReduceSizeExceedsInventory | |
| 93 | CoSignerRequired | Halted reduce-only without admin co-sign |

## Halt flag bits (`VaultConfig::halt_flags`)

`1<<0` stale oracle · `1<<1` inventory breach · `1<<2` margin (set by
AcknowledgeFillState) · `1<<3` drawdown (set by SyncNav) · `1<<4` guardian
(set by Pause) · `1<<5` settlement mismatch · `1<<6` tx-failure burst.
v0 sets bits 2, 3, 4 on-chain; the others are reserved for services.

## State values (`VaultConfig::state`)

0 Uninitialized · 1 Active · 2 Wide · 3 ReduceOnly · 4 Halted · 5 Paused ·
6 EmergencyUnwind.
