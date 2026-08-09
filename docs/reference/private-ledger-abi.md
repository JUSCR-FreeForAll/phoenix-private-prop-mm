# private-ledger + mm-oracle ABI reference

Wire-format source of truth: `crates/shared-types` (frozen contract) and
`crates/doppler-types`. All multi-byte integers are little-endian; u128 values
travel as `[u8; 16]` LE (`U128Le`).

## private-ledger

- Program ID: `5yzn86FmDn7f3RtMrf4LxT3ok4E8GysPKS4ne9DagsgQ`
- PER-compatible: plain Solana semantics only (system CPI, Clock/Rent
  sysvars). Runs unchanged on Surfpool or inside a MagicBlock Private
  Ephemeral Rollup.
- Instruction data = 1 tag byte (`PrivateLedgerInstruction`) ++ POD arg
  struct. Trailing bytes after the arg struct are ignored.
- Privacy: PDA seeds never contain a wallet key; no instruction logs receipt
  ids or identities (only static tags such as `pl:3 confirm_payment`).

### PDAs

| Account | Seeds | Size |
|---|---|---|
| LedgerConfig | `["ledger"]` | `LedgerConfig::LEN` (144) |
| PrivateInvestorReceipt | `["receipt", receipt_id(32)]` | `PrivateInvestorReceipt::LEN` (200) |
| PrivateDepositIntent | `["intent", receipt_id(32), client_ref_id.to_le_bytes()(8)]` | `PrivateDepositIntent::LEN` (96) |

All created on-chain via system `CreateAccount` CPI (`invoke_signed`, payer
signs, PDA signs with seeds+bump), rent-exempt, owned by this program.

Layout note (frozen-struct workaround): `PrivateInvestorReceipt.reserved[0..2]`
holds the pending `selected_lock_epochs` (u16 LE) between `ConfirmPayment`
and `ActivateShares` (max across all confirmed intents); it is reset to 0 at
activation.

### Instructions

Flags: `w` writable, `s` signer.

#### 0 — InitLedger (no args)

| # | Account | Flags |
|---|---|---|
| 0 | payer | w s |
| 1 | ledger config PDA | w |
| 2 | settlement_authority | |
| 3 | auditor (pass system program `1111...` key for "none") | |
| 4 | vault_config (prop-vault config, recorded only) | |
| 5 | system program | |

Creates the ledger config once; a second call fails with
`AlreadyInitialized (2)`. Records `settlement_authority`, `auditor`,
`vault_config` from the account keys; `next_batch_id` starts at 1 (batch ids
themselves are assigned by the settlement service; on-chain monotonicity is
enforced per receipt via `latest_batch_id`).

#### 1 — CreateDepositIntent (`CreateDepositIntentArgs`, 72 bytes)

`receipt_id[32] ++ client_ref_id u64 ++ amount_e6 u64 ++ selected_lock_epochs
u16 ++ pad[6] ++ target_batch_id u64 ++ expires_at i64`

| # | Account | Flags |
|---|---|---|
| 0 | deposit_identity (fresh browser key; pays rent) | w s |
| 1 | ledger config PDA | |
| 2 | receipt PDA | w |
| 3 | intent PDA | w |
| 4 | system program | |

- Creates the intent (`status=Created`); creates the receipt too if absent
  (`status=PendingPayment`, `deposit_identity` recorded).
- Rejects: `amount_e6 < 1_000_000` → `DepositTooSmall (9)`;
  `expires_at <= Clock.unix_timestamp` → `ExpiryInPast (10)`; existing receipt
  with a different identity → `ReceiptIdentityMismatch (11)`; duplicate
  `(receipt_id, client_ref_id)` → `AlreadyInitialized (2)` (and the create CPI
  itself fails — the on-chain replay guard for `client_ref_id`).

#### 2 — RecordPaymentSubmitted (no args)

| # | Account | Flags |
|---|---|---|
| 0 | deposit_identity | s |
| 1 | receipt PDA | |
| 2 | intent PDA | w |

Intent `Created → PaymentSubmitted`. Signer must equal
`receipt.deposit_identity`.

#### 3 — ConfirmPayment (`ConfirmPaymentArgs`, 32 bytes: `payment_sig_hash[32]`)

| # | Account | Flags |
|---|---|---|
| 0 | settlement_authority | s |
| 1 | ledger config PDA | |
| 2 | receipt PDA | w |
| 3 | intent PDA | w |

- Intent `PaymentSubmitted → PaymentConfirmed`; receipt
  `PendingPayment → PendingEpoch` (or stays `PendingEpoch`).
- `receipt.pending_deposit_e6 += intent.amount_e6`;
  `receipt.payment_sig_hash = args.payment_sig_hash`; strongest
  `selected_lock_epochs` parked in `reserved[0..2]`.
- Rejects: expired intent (`Clock > expires_at`) → `IntentExpired (15)` (must
  crank ExpireIntent instead); all-zero hash → `PaymentSigHashZero (17)`;
  hash equal to the stored one → `PaymentSigHashReused (18)`; double confirm →
  `InvalidIntentStatus (14)`.

#### 4 — ActivateShares (`ActivateSharesArgs`, 40 bytes)

`batch_id u64 ++ activation_epoch u64 ++ shares U128Le ++ min_lock_epochs u16
++ pad[6]`

| # | Account | Flags |
|---|---|---|
| 0 | settlement_authority | s |
| 1 | ledger config PDA | |
| 2 | receipt PDA | w |
| 3 | intent PDA | w |

- Receipt `PendingEpoch → Active`; intent `PaymentConfirmed → Consumed`.
- `active_shares += shares`; `pending_deposit_e6 = 0`;
  `activation_epoch = args.activation_epoch`;
  `unlock_epoch = activation_epoch + max(selected_lock_epochs, args.min_lock_epochs)`;
  `latest_batch_id = batch_id`.
- Idempotence: only from `PendingEpoch`, and
  `batch_id <= latest_batch_id` → `BatchIdNotMonotonic (19)`.

#### 5 — RequestWithdrawal (`RequestWithdrawalArgs`, 24 bytes)

`shares U128Le ++ current_epoch u64`

| # | Account | Flags |
|---|---|---|
| 0 | deposit_identity | s |
| 1 | receipt PDA | w |

- Receipt `Active → WithdrawalRequested`; `active_shares -= shares`;
  `pending_withdraw_shares += shares`;
  `withdrawal_request_epoch = current_epoch`.
- Rejects: `current_epoch < unlock_epoch` → `ReceiptLocked (20)`
  (early-withdrawal guard, test C6); `shares == 0` → `ZeroShares (21)`;
  `shares > active_shares` → `InsufficientShares (22)`.
- `current_epoch` is attested downstream: a false value only yields a request
  the settlement authority refuses to include in a batch.

#### 6 — MarkWithdrawalIncluded (`MarkWithdrawalIncludedArgs`, 40 bytes)

`batch_id u64 ++ root[32]`

| # | Account | Flags |
|---|---|---|
| 0 | settlement_authority | s |
| 1 | ledger config PDA | |
| 2 | receipt PDA | w |

Receipt `WithdrawalRequested → WithdrawalIncluded`;
`latest_batch_id = batch_id`. `root` is the batch receipt root carried for
the audit trail; the receipt layout has no field for it and it is not stored.

#### 7 — MarkPayoutFunded (no args)

Accounts as instruction 6. Receipt `WithdrawalIncluded → PayoutFunded`.

#### 8 — MarkPaid (`ConfirmPaymentArgs` shape, 32 bytes: `payment_sig_hash[32]`)

Accounts as instruction 6. Receipt `PayoutFunded → Paid` exactly once:
`pending_withdraw_shares = 0`, payout sig hash recorded (zero / reused hash
rejected as in ConfirmPayment). If `active_shares > 0` (partial withdrawal)
the receipt returns to `Active` instead of `Paid`.

#### 9 — ExpireIntent (no args)

| # | Account | Flags |
|---|---|---|
| 0 | intent PDA | w |

Permissionless crank. After `Clock > expires_at`, intent
`Created | PaymentSubmitted → Expired`; before that → `IntentNotExpired (16)`.
Rolls back nothing else.

#### 10 — SetAuditor (`SetKeyArgs`, 32 bytes: `new_key[32]`)

| # | Account | Flags |
|---|---|---|
| 0 | settlement_authority | s |
| 1 | ledger config PDA | w |

Records the auditor key. The auditor is read-only membership: this program
only stores it; read-access enforcement is PER-side in production (the
Private Ephemeral Rollup grants the auditor visibility). On a public
validator (Surfpool) everything is world-readable anyway.

### Error codes (`ProgramError::Custom`)

| Code | Name | Raised when |
|---|---|---|
| 1 | InvalidInstructionData | missing/short args or unknown tag |
| 2 | AlreadyInitialized | ledger/intent PDA already exists |
| 3 | UninitializedAccount | expected program-owned state account |
| 4 | InvalidAccountData | wrong kind byte / size / corrupt status |
| 5 | InvalidPda | account key != derived PDA |
| 6 | MissingRequiredSignature | required signer did not sign |
| 7 | UnauthorizedSettlementAuthority | signer != `ledger.settlement_authority` |
| 8 | UnauthorizedDepositIdentity | signer != `receipt.deposit_identity` |
| 9 | DepositTooSmall | `amount_e6 < 1_000_000` |
| 10 | ExpiryInPast | `expires_at <= now` at intent creation |
| 11 | ReceiptIdentityMismatch | receipt exists with another identity |
| 12 | ReceiptIntentMismatch | `intent.receipt_id != receipt.receipt_id` |
| 13 | InvalidReceiptStatus | receipt in wrong state for instruction |
| 14 | InvalidIntentStatus | intent in wrong state for instruction |
| 15 | IntentExpired | confirm attempted after `expires_at` |
| 16 | IntentNotExpired | expire cranked before `expires_at` |
| 17 | PaymentSigHashZero | all-zero payment sig hash |
| 18 | PaymentSigHashReused | sig hash equals the stored one |
| 19 | BatchIdNotMonotonic | `batch_id <= receipt.latest_batch_id` |
| 20 | ReceiptLocked | withdrawal before `unlock_epoch` |
| 21 | ZeroShares | zero-share withdrawal request |
| 22 | InsufficientShares | request exceeds `active_shares` |
| 23 | MathOverflow | checked arithmetic overflow |

Standard `ProgramError`s (e.g. `NotEnoughAccountKeys`) are used where no
custom semantics apply.

### Receipt status transition table

Statuses: `0 Uninitialized, 1 PendingPayment, 2 PaymentConfirmed,
3 PendingEpoch, 4 Active, 5 WithdrawalRequested, 6 WithdrawalIncluded,
7 PayoutFunded, 8 Paid, 9 Voided`.

`x` = instruction accepts a receipt in that state (pure table
`private_ledger::transition::allowed`, exhaustively host-tested). For
instructions that never touch receipt state (0, 9, 10) the row is empty by
definition.

| Instruction \ from | Unin | PendPay | PayConf | PendEp | Active | WdReq | WdInc | PoFund | Paid | Void |
|---|---|---|---|---|---|---|---|---|---|---|
| 1 CreateDepositIntent | x | x | | x | | | | | | |
| 2 RecordPaymentSubmitted | | x | | x | | | | | | |
| 3 ConfirmPayment | | x | | x | | | | | | |
| 4 ActivateShares | | | | x | | | | | | |
| 5 RequestWithdrawal | | | | | x | | | | | |
| 6 MarkWithdrawalIncluded | | | | | | x | | | | |
| 7 MarkPayoutFunded | | | | | | | x | | | |
| 8 MarkPaid | | | | | | | | x | | |

Resulting states: `1 → PendingPayment` (new receipt), `3 → PendingEpoch`,
`4 → Active`, `5 → WithdrawalRequested`, `6 → WithdrawalIncluded`,
`7 → PayoutFunded`, `8 → Paid` (or back to `Active` when `active_shares > 0`).
`PaymentConfirmed(2)` and `Voided(9)` are reserved for PER-side tooling; no
instruction acts on them. `Paid` is terminal.

Intent lifecycle (`transition::intent_allowed`):
`Created → PaymentSubmitted → PaymentConfirmed → Consumed`, with
`Created | PaymentSubmitted → Expired` via the crank.

---

## mm-oracle

- Program ID: `6YZi3A4qs4sM7MppJmpRHUPUHcQ48SzquBZnQaecovag`
- Doppler-derived (vendored crate:
  `programs/mm-oracle/vendor/doppler`, upstream
  `blueshift-gg/doppler @ 8d42c87f483de59c7c58c2e6d7d5dbb16481b7fe`, MIT; see
  `PROVENANCE.md` there for the two local patches).
- No instruction dispatch: every invocation is "admin-check, then
  sequence-guarded payload update". Raw `entrypoint(input: *mut u8)`, no_std.

### Account convention (fixed offsets depend on it)

| # | Account | Flags | Requirement |
|---|---|---|---|
| 0 | admin (publisher) | s | non-duplicate signer, exactly 0 bytes of data |
| 1 | oracle feed | w | data length exactly 40 bytes, owned by mm-oracle |

Admin key (TEST-ONLY vendored patch):
`gK6wUe7seknNttsuAUuTb4qrwntcLxwsHg12MDUrMB5` — the local publisher
(`fixtures/keys/publisher.json`; pubkey = last 32 bytes of the 64-byte JSON
array). Wrong admin exits with code 1.

### Oracle account layout (40 bytes = `doppler_types::MmOracle`)

`sequence u64 ++ MmOraclePayload{ price_e6 u64, confidence_e6 u64,
publish_ts_ms i64, source_count u8, status_flags u8, reserved[6] }`

### Update instruction data (40 bytes)

`sequence u64 (LE) ++ payload MmOraclePayload (32 bytes)`

The update is applied only if `sequence` is strictly greater than the stored
sequence; otherwise the program exits with code 2. There are no other
instructions.

### Feed creation

Feeds are plain accounts created off-chain with `create_account_with_seed`:
base = publisher key, seed = human-readable feed name (e.g. `"SOL-PERP/IDX"`),
owner = mm-oracle program id, space = 40, rent-exempt. The derived address
(`create_with_seed(base, seed, owner)`) is what `prop-vault` stores as
`doppler_feed`.
