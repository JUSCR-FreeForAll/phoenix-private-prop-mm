# phoenix-rise-ix CPI reference (working notes)

Derived from `Ellipsis-Labs/rise-public` @ `38cc64a9cd7b7301639cf2df30b53e8a3747b723` (MIT).
These notes pin the exact ABI surface `prop-vault` builds against. Where the repo and
these notes disagree, the repo at the pinned rev wins.

## Compatibility

- `phoenix-rise-ix` v0.3.4, edition 2024, rust-version 1.89. The `cpi` feature depends on
  **pinocchio 0.9.2** (`AccountInfo`, `pinocchio::cpi::slice_invoke_signed`,
  `pinocchio::instruction::{AccountMeta, Instruction, Signer}`). Programs in this repo
  therefore use pinocchio 0.9.x. Do NOT mix with pinocchio 0.10/0.11 types.
- `phoenix-rise-accounts` and `phoenix-rise-math` have no pinocchio dependency.
- On `target_os = "solana"` the address statics resolve to PROD constants.

## Program IDs

| what | address |
|---|---|
| Phoenix (mainnet) | `EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih` |
| Phoenix log authority | `GdxfTLSsdSY37G6fZoYtdGDSfgFnbT2EmRpuePZxWShS` |
| Phoenix global configuration | `2zskx2iyCvb6Stg7RBZkt1f6MrF4dpYtMG3yMvKwqtUZ` |
| Ember | `EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy` |
| Hawkeye | `RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj` |
| USDC (mainnet) | `EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v` |

## PDAs

- trader account: `find_program_address([b"trader", authority, [pda_index, subaccount_index]], phoenix)`
  (the 2 index bytes are ONE seed). `subaccount_index` 0 = cross-margin.
- spline collection: `[b"spline", market]`; global vault: `[b"vault", mint]` (both vs phoenix).
- Ember state: `[phoenix_program_id, b"state"]` vs Ember; Ember vault: `[phoenix_program_id, b"vault"]` vs Ember.
- permission: `[b"permission", permission_authority, delegated_key]` vs phoenix.

## Discriminants

`sha256("global:" + snake_name)[0..8]`, written little-endian as-is. Key ones:
`register_trader`=4bf3e0a701053320, `delegate_trader`=03a4c06a775b7ae0,
`deposit_funds`=ca2734d33514fa58, `withdraw_funds`=f1241d6fd01f68d9,
`place_limit_order`=6cb021ba92e501c5, `cancel_all`=62bf4bdc732847ed,
`cancel_up_to`=1ad1f4fd3bafe336, ember `deposit`=f223c68952e1f2b6,
ember `withdraw`=b712469c946da122, hawkeye `view_margin`=b20a7cadecd27506.

## PDA-authority findings (PRD §5.4 / open question 1)

- `RegisterTrader`: the trader **authority does not sign** — only `payer` signs. An
  off-curve program PDA is accepted as authority (no on-curve check anywhere in the repo).
- Market actions (`place/cancel/deposit/withdraw/transfer`): account index 3 `trader` is a
  readonly **signer** and may be either the wallet authority or the delegated
  `position_authority` → a program supplies it via `invoke_signed`.
- `DelegateTrader` (8-byte data, no CPI wrapper — hand-rolled): accounts
  `[phoenix_program ro, log_authority ro, global_config ro, trader_wallet ro+signer,
  trader_account w, new_position_authority ro]`. Only the wallet authority can (re)delegate;
  position authority cannot re-delegate; reset by delegating back to the wallet itself.
- `WithdrawFunds`/`DepositFunds` require the **wallet authority** signer (index 3), so a
  delegated position authority cannot move collateral — the PRD separation holds.

## Account orders used by prop-vault

Every Phoenix instruction starts `[phoenix_program ro, log_authority ro, global_config ...]`.
"gti[..]" / "atb[..]" are the variable global-trader-index / active-trader-buffer groups
(header + arenas; arena count = u16 at offset 52 of the header account; all writable for
Phoenix ops, readonly for Hawkeye; both non-empty).

- `RegisterTrader` (7 accts, data 18): `[program, log, config, payer w+s, trader(authority) ro,
  trader_account w, system]`; data = disc ++ max_positions u32 ++ preference_bits u32 ++
  pda_index u8 ++ subaccount_index u8.
- `DepositFunds` (min 8, data 16): `[program, log, config w, trader ro+s, trader_token_account w,
  trader_account w, global_vault w, token_program, gti[..] w, atb[..] w, (permission w)]`;
  data = disc ++ amount u64 (canonical-mint base units, != 0).
- `WithdrawFunds` (min 10, data 16): `[program, log, config w, trader ro+s, trader_account w,
  perp_asset_map w, global_vault w, trader_token_account w, token_program, gti[..] w,
  atb[..] w, withdraw_queue w]`; data = disc ++ amount u64.
- `EmberDeposit`/`EmberWithdraw` (8 accts, target = Ember program):
  `[trader ro+s, ember_state, usdc_mint ro, canonical_mint w, trader_usdc_ata w,
  trader_phoenix_ata w, ember_vault w, token_program]`;
  deposit data = disc ++ amount u64; withdraw data = disc ++ borsh Option<u64>.
- Market-action group (place/cancel; min 8): `[program, log, config w, trader ro+s,
  trader_account w, perp_asset_map w, gti[..] w, atb[..] w, orderbook w, spline_collection w]`.
- `PlaceLimitOrder` post-only wire (46–54 bytes): disc(place_limit_order) ++ tag 0 ++
  side u8 (0 bid/1 ask) ++ price_in_ticks u64 ++ num_base_lots u64 ++ client_order_id [u8;16] ++
  slide u8 (**0 = reject on cross — required by PRD**) ++ Option<u64> last_valid_slot ++
  order_flags u8 (ReduceOnly = 128) ++ cancel_existing u8. There is no reject_post_only
  field; slide=false IS reject semantics.
- `CancelAll` (market-action accounts, data = disc only).
- `CancelUpTo` (max 27): disc ++ side u8 ++ Option<u64> num_orders ++ Option<u64> tick_limit.
- Hawkeye `ViewMargin` (min 4, all readonly, no signer): `[phoenix_program, global_config,
  gti[..], atb[..], perp_asset_map, trader_account]`; data = disc; result via return data,
  `ViewMarginReturn` repr(C) 112 bytes: magic u64@0, version u16@8, position_count u16@10,
  risk_state u8@12, risk_tier u8@13 (Safe=0/AtRisk=1/Cancellable=2/Liquidatable=3/
  BackstopLiquidatable=4/HighRisk=5), is_liquidatable u8@14, collateral i64@16,
  effective_collateral i64@24, free_collateral i64@32, withdrawable u64@40,
  initial_margin u64@48, maintenance_margin u64@56, cancel_margin u64@64, backstop u64@72,
  high_risk u64@80, upnl i64@88, discounted_upnl i64@96, unsettled_funding i64@104.
  All in quote lots. Use `cpi::hawkeye::ViewMargin::invoke_and_decode*`.

## Zero-copy account reads (offsets confirmed by trader-onboarder/account_view.rs)

TraderHeader (224B header): authority@56, TraderState.quote_lot_collateral i64@88,
flags u32@96, withdraw_queue_node u32@108, max_positions u32@112, position_authority@120,
pda_index u8@154, subaccount_index u8@155, funding_key@156, position map: len u64@224,
capacity u64@232, entries 40B each @240 {asset_id u64, base_lot_position i64,
virtual_quote_lot_position i64, cumulative_funding_snapshot i64, ...}.

GlobalConfig (776B prefix): canonical_token_mint_key@296, global_vault_key@328,
perp_asset_map_key@360, global_trader_index_header_key@392,
active_trader_buffer_header_key@424, withdraw_queue_key@472, exchange_status u8@504,
quote_decimals u8@505.

OrderbookHeader: market_status u8@8, base_lots_decimals i8@9, asset_id u32@32,
tick_size_in_quote_lots_per_base_lot u64@56, order_sequence u64@64,
default_taker_fee_micro u32@96, default_maker_fee_micro i32@100.

## Practical notes

- Use `CpiScratch<MAX_ACCOUNTS, MAX_DATA_LEN>` (stack buffers) — example programs use 16.
- Typed wrappers cover RegisterTrader, Deposit/Withdraw, EmberDeposit/Withdraw, CancelAll,
  CancelUpTo, CancelOrdersById, ViewMargin. Post-only and DelegateTrader are hand-rolled
  (layouts above) through `cpi::invoke_signed(program, accounts, metas, data, signers)`.
- CPI layer maps all encode errors to `InvalidInstructionData`; validate before invoking.
- Reference programs: `programs/trader-onboarder` (PDA invoke_signed registration),
  `programs/example-program` (market actions + hawkeye read + ember flows).
