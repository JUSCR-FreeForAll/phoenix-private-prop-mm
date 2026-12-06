# Phoenix Proof Engine — development prototype

Independent SHA-256 computational proof service core for Lost Legacies Live. It does not copy 1024hash code, issue credentials, prove human contribution, submit transactions, or move funds. No production deployment is approved. Local CLI is for a trusted operator, not public or multi-user exposure.

## Verify locally

Python 3.11+; core uses standard library only. Run `python -m unittest -v` and `python -m compileall -q engine.py adapters.py cli.py temporal_worker.py`. The tests use local test doubles and temporary SQLite. Temporal requires its separately installed Python SDK; it was not installed or executed in this build. No remote systems were contacted by the tests.

## Contracts and boundaries

- SHA-256 of compact sorted ASCII JSON array `["phoenix-proof/v1", challenge, nonce]`. Challenge ID is 32 random bytes encoded as hex; owner is a trusted caller identity, epoch and checkpoint bind the proof to a pause snapshot. Difficulty defaults to 10, range 1–24; TTL defaults to 120 seconds. Five unconsumed unexpired challenges per owner. This is not a network rate limiter; add authenticated quotas before a server deployment.
- SQLite transactions consume challenge and insert the audit outbox together. Retry uses the same event ID; the receiving service must enforce idempotency. Use a protected persistent local disk, backup, and a single database shared by the trusted operator and worker. No multi-host SQLite deployment.
- Fortress health matches the existing read-only interop adapter on `integration/phoenix-fortress`: service, READY, ledger_sync, chain_height, tip_hash. The commit contract is **proposed**, not verified: authenticated POST of the event, response `{ "id": event.id, "accepted": true }`. The receiver must enforce epoch/checkpoint, reject paused or stale state atomically with acceptance, and deduplicate by ID. Local prechecks cannot eliminate a distributed pause race. Until that receiving contract exists, do not start live dispatch.
- Universal Pause endpoint is **proposed**: authenticated GET returns `cluster: devnet`, `is_paused` boolean, `epoch` nonnegative integer, `checkpoint_hash` lowercase SHA-256 hex and `observed_at` Unix seconds no more than 15 seconds old. Must be backed by the authoritative devnet program; no fabricated state. A missing, stale, paused, or invalid response blocks the operation. No actual program ID or deployed endpoint has been verified.
- Solana RPC is hardcoded to official devnet endpoint, full genesis hash checked against archived Solana SDK source (https://github.com/solana-labs/solana/blob/master/sdk/src/genesis_config.rs). Only read methods are permitted. Actual live RPC and program-account decoding were not tested. No wallet, keys, mint or transaction preparation/submission.
- Temporal workflow and activity are scaffolds; retry-safe delivery requires receiver idempotency. Dedicated `dev-` namespace and TLS/API key required, not a substitute for verifying the actual account and namespace. No workflow starter or reconciliation scheduler yet; accepted events stay in the local outbox until a reviewed worker is invoked with their IDs. No live Temporal connection.

## Configuration (never commit real values)

`PROOF_DB`, `PAUSE_URL`, `PAUSE_TOKEN`, `FORTRESS_HEALTH_URL`, `FORTRESS_COMMIT_URL`, `FORTRESS_TOKEN`; worker additionally uses `TEMPORAL_NAMESPACE`, `TEMPORAL_ADDRESS`, `TEMPORAL_API_KEY`. Configure only verified development endpoints. HTTPS required except local loopback; redirects blocked. Keep secrets in local secret store. Do not point to production.

CLI: `python cli.py issue alice`, then `python cli.py accept alice ID NONCE`; use a trusted operator and a verified local/dev integration only. `python cli.py devnet-status` performs read-only network check if network is available. No frontend or hosted API is provided yet.

## Release gates

1. Create a private GitHub repository; import the bundle branch and inspect before opening a draft PR. Do not merge into production.
2. Confirm real Pause account layout and read-only adapter; verify Fortress receiving contract and atomic gating/idempotency; implement authentication, quotas, retention, backup and reconciliation.
3. Pin and install Temporal SDK in staging, execute workflow tests, verify devnet RPC against live endpoint and run integration tests using a dedicated test namespace and test services.
4. Build authenticated dev UI/API and Replit isolated preview once account access allows. No signing, minting, production writes or production deployment.
