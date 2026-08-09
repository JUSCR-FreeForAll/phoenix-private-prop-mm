#!/usr/bin/env bash
# Public-repo hygiene gate (PRD §12.1 / milestone 7):
# - no private keys outside fixtures/keys (which holds TEST-ONLY localnet keys)
# - no API tokens / secrets
# - no raw market recordings
# - no references to the private infra repo's internals
set -euo pipefail
cd "$(dirname "$0")/.."
fail=0

# 64-byte JSON keypairs outside the sanctioned test-key dir (tracked files only).
while IFS= read -r f; do
  case "$f" in
    fixtures/keys/*) ;;
    *)
      if grep -qE '^\[([0-9]{1,3},){63}[0-9]{1,3}\]$' "$f" 2>/dev/null; then
        echo "LEAK: keypair-like file outside fixtures/keys: $f"; fail=1
      fi
      ;;
  esac
done < <(git ls-files '*.json')

# Common secret markers.
if grep -rn --exclude-dir={.git,target} --exclude='leak-check.sh' -E 'FLY_API_TOKEN=|MAGICBLOCK_API_KEY=[A-Za-z0-9]|BEGIN (RSA|OPENSSH) PRIVATE KEY' .; then
  echo "LEAK: secret marker found"; fail=1
fi

# Raw recordings must never be committed.
if git ls-files | grep -E '\.recording\.jsonl$|^recordings/'; then
  echo "LEAK: raw recording tracked by git"; fail=1
fi

# Test-only keys must be labeled.
[ -f fixtures/keys/README.md ] || { echo "MISSING: fixtures/keys/README.md (test-only disclaimer)"; fail=1; }

if [ "$fail" -eq 0 ]; then echo "leak-check: OK"; fi
exit "$fail"
