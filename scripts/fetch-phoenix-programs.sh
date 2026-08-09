#!/usr/bin/env bash
# Fetch the mainnet-deployed Phoenix protocol programs into the local cache and
# verify them against the committed manifest. The .so files are gitignored;
# MANIFEST.sha256 is the integrity pin.
set -euo pipefail
cd "$(dirname "$0")/../fixtures/programs-cache"

RPC="${PHOENIX_MAINNET_RPC_URL:-https://api.mainnet-beta.solana.com}"
SOL="${SOLANA_CLI:-$HOME/.local/share/solana/install/active_release/bin/solana}"

declare -A PROGRAMS=(
  [phoenix_eternal]="EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih"
  [phoenix_ember]="EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy"
  [phoenix_hawkeye]="RiSeVw3ZjNfsaXPRb4mgaqYaEEt41pNNJoDvVh7pgQj"
  [phoenix_flight]="F1ightu9cujFYo34k9CabifLrJT8qzfDVM2Q7BqhJn2W"
)

for name in "${!PROGRAMS[@]}"; do
  if [ ! -f "$name.so" ]; then
    echo "fetching $name (${PROGRAMS[$name]})"
    "$SOL" program dump "${PROGRAMS[$name]}" "$name.so" --url "$RPC"
  fi
done

# Integrity check. Note: an upgrade of the mainnet program changes the hash;
# refresh the manifest deliberately, never automatically.
sha256sum -c MANIFEST.sha256
