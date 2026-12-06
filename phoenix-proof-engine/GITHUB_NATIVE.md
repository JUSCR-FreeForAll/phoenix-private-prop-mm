# GitHub-native development path

GitHub Actions replaces Replit for verification and packaging. The original engine and the existing market-making project remain unchanged. The workflow runs the standard-library tests, compilation, a real local Temporal test server with a synthetic activity that intentionally fails once, and a container test with networking disabled. It uploads the image archive only after checks succeed. No registry publishing or production deployment is configured. Python SDK 1.37.0 is pinned; transitive dependencies and the base image are not yet digest-locked.

GitHub-hosted runners are ephemeral. They are suitable for bounded tests, not an always-on worker or persistent SQLite service. Temporal Cloud stores workflow history but does not host this Python worker. For durable runtime use a separate approved dev host with persistent storage. Do not run the real dispatch worker until Fortress acceptance atomically checks the pause epoch/checkpoint and enforces idempotency.

## Optional manual Temporal Cloud smoke

After this workflow is reviewed and merged into master, configure the GitHub environment named temporal-dev. Set environment variables TEMPORAL_NAMESPACE (dedicated dev- namespace handle including account suffix) and TEMPORAL_ADDRESS (matching namespace-specific TLS endpoint on port 7233), and environment secret TEMPORAL_API_KEY. Use a least-privilege development credential. Never place it in a file or chat. Add environment reviewers if available.

In Actions, choose Phoenix Proof Engine dev, Run workflow on master, and select cloud_smoke. This runs a synthetic workflow in a unique queue, retries an intentionally failing synthetic activity, and prints the workflow ID. The actual dispatch activity is not registered in this Worker. No Fortress, Pause, wallet, trading, or Solana transaction operations occur. Do not claim live connectivity until the run succeeds.

The namespace and key have not been provisioned or verified by this change. No production resources should be configured.
