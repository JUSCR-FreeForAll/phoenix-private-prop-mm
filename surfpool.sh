#!/usr/bin/env bash
# Launch a local Surfnet for interactive development (Blueshift doppler
# pattern, extended). Integration tests manage their own surfpool lifecycle —
# this script is for humans.
#
#   ./surfpool.sh            offline deterministic mode (Mode B, default)
#   ./surfpool.sh --mainnet  lazy mainnet-state mode (Mode A)
set -euo pipefail
cd "$(dirname "$0")"

# Build SBF programs if missing.
for so in prop_vault private_ledger mm_oracle; do
  [ -f "programs/target/deploy/$so.so" ] || { bash scripts/build-programs.sh; break; }
done

# Fetch + verify the mainnet Phoenix protocol programs.
bash scripts/fetch-phoenix-programs.sh

if ! command -v surfpool &> /dev/null; then
  echo "Surfpool is not installed (https://github.com/solana-foundation/surfpool)"
  exit 1
fi

MODE_ARGS=(--offline)
if [ "${1:-}" = "--mainnet" ]; then
  MODE_ARGS=(--network mainnet)
  shift
fi

echo "Starting Surfpool (${MODE_ARGS[*]})..."
surfpool start "${MODE_ARGS[@]}" --no-deploy "$@"
