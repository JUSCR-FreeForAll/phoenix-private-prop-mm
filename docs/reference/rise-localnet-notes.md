# Rise localnet fixture + Surfpool harness notes

From `Ellipsis-Labs/rise-public` @ `38cc64a` (MIT). Drives tests/surfpool.

## Program binaries (no .so in repo)

All four protocol programs are deployed on mainnet-beta under the upgradeable
loader. Fetch: `programdata = find_program_address([program_id], BPFLoaderUpgradeab1e11111111111111111111111)`,
ELF = `account.data[45..]`.

| program | id |
|---|---|
| Phoenix Eternal | `EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih` |
| Ember | `EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy` |
| Hawkeye | `RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj` |
| Flight (unused here) | `F1ightu9cujFYo34k9CabifLrJT8qzfDVM2Q7BqhJn2W` |

Cache ELFs locally (gitignored) with a committed sha256 manifest.

## Two environment modes (PRD §14.2) — do not mix

- **Mode B (offline deterministic, primary):** boot surfpool with mainnet
  fetching disabled/avoided, install the four fetched programs at their
  canonical ids, replay the Rise fixture bootstrap
  (`rust/litesvm-test/test-fixtures/default-localnet.json`: 11 txs / 60
  serialized instructions, one instruction per tx, in file order). The fixture
  `payer` becomes root/risk/market/oracle authority, so tests fully control
  prices and liquidity.
- **Mode A (mainnet-state):** let surfpool JIT-fetch the live GlobalConfig
  `2zskx2iy…`, PerpAssetMap `2nHGAaEw…`, a market account, GTI header
  `HCrPXLBy…`, ATB header `2U32rSzz…`, vault `csZXgw2G…`. CANNOT replay the
  fixture bootstrap on top (rebirth collides with the existing GlobalConfig).
  Use for layout/read-path validation only.

## Fixture facts (Mode B)

- Signer derivation: `Keypair::from(sha256("rise-sdk-localnet-v1-" + seed))`;
  seeds: payer, priceOracle, orderbook-trader, spline-trader, taker0, taker1,
  stoploss-taker, mint/orderbook/queue account keypairs. Airdrops: payer 1000
  SOL, others 10 SOL.
- fakeUsdc mint `CN3tY5cGA7CwgEZsgdTW7FaLXkK9NkdtDbb9ix6U11vT` (6 dec, payer is
  mint authority — tests mint freely). Phoenix collateral mint (localnet)
  `3Jht9GbHnD4q4jdMuLs9Z4dBBwCkLjugrEBVh8SE2Bfz`. Mainnet collateral mint is
  PhUSD `PhUsd11YkbjSaWjFncfAAmatntsjx3MgDR9B6g1ks3A`.
- Markets: BTC/ETH/SOL. SOL: orderbook `CByKdU5zCv8Z6Wf99nv7AbfXiLk1fCptyhAkq7cTJgAD`,
  asset_id 2, tick_size 10 (quote lots/base lot/tick), base_lot_decimals 2
  (⇒ 100 lots per SOL), maker/taker fee 50/350 micro, seeded at ~$150 with
  maker levels 149/149.5 × 150.5/151.
- Price identity (quote decimals 6, quote lot = 1 atom ⇒ quote_lot_size_e6=1):
  `price_e6_per_base_unit = ticks * tick_size * lots_per_unit`
  (SOL: ticks 150_000 × 10 × 100 = 150_000_000 e6 = $150).
  Inverse: `ticks = price_e6 / (tick_size * lots_per_unit)`; require exact
  divisibility.
- Oracle: Phoenix-internal. `update_oracle_prices_with_ordering`
  (disc a4000efa3ac61918) signed by priceOracle (permission bit 1<<0 granted in
  bootstrap; permission PDA ["permission", payer, priceOracle]). Accounts:
  `[phoenix ro, log ro, global_config ro, priceOracle signer, permission w,
  perp_asset_map w]`. Data (borsh): update_timestamp u64 (STRICTLY increasing;
  helper uses 1_900_000_000+n) ++ Vec<{symbol [u8;16], Option<{value u64, expo
  u8}> perp, {value,expo} spot}> ++ flags u8=0. expo always 3.
- Spline surface must be moved together with the oracle:
  `update_spline_price` (disc 2d9bc83425d6bb8c), accounts `[phoenix, log,
  splineTrader signer, splineTrader trader account ro, spline_pda w]`, data
  `{new_mid_price: u64 ticks, user_update_slot: Option<u64>=None,
  refresh_regions: bool=true}`.
- Action templates replayable from the fixture JSON: oracleSetPrices,
  orderbookPlaceLevels, orderbookCancelLevels, splineUpdatePrices.
- Exchange comes up GATED (status 131): a fresh RegisterTrader is FROZEN until
  `set_trader_capabilities_delegated` (16-byte toggle payload, 6 pairs) is run
  for the trader account (fixture does this for each actor; replicate for the
  vault's trader PDA, signed per fixture pattern).
- Withdraw cooldown: 150 slots (set in bootstrap). Multi-CPI txs need
  ComputeBudget limit 1_400_000.
- Sizes if pre-creating accounts: orderbook 1_185_216 B, perp asset map
  1_622_064 B, withdraw queue 213_136 B.

## Copy-in fixtures

Copy `default-localnet.json` (and optionally `ts/tests/mocks/*.json` mainnet
snapshots) into `fixtures/rise/` with MIT attribution + provenance note.
