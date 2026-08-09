# TEST-ONLY KEYPAIRS

Every keypair in this directory is a deterministic localnet/Surfpool test
fixture. They are committed on purpose so the integration suite is
reproducible. They must never hold value and must never be used outside a
local surfnet.

- `prop-vault.json`, `private-ledger.json`, `mm-oracle.json` — program deploy
  keys (their pubkeys are baked into the program binaries).
- `publisher.json` — the mm-oracle admin/publisher (its pubkey is compiled
  into mm-oracle as the ADMIN constant).
- `admin.json`, `guardian.json`, `strategy.json`, `settlement.json`,
  `payer.json` — vault role actors for tests.

Production deployments generate fresh keys and rebuild the programs with a
fresh publisher ADMIN; see the private infra repository.
