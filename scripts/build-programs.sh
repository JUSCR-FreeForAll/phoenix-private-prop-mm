#!/usr/bin/env bash
# Build all SBF programs with the toolchain that supports the edition-2024
# dependency graph (cargo-build-sbf 4.1.0 / platform-tools v1.54 / rustc 1.89).
# The PATH default (Agave 2.1 / platform-tools v1.43 / rustc 1.79) cannot build
# phoenix-rise-ix or the pinocchio 0.9 stack — do not use it.
set -euo pipefail
cd "$(dirname "$0")/.."

SBF_RELEASE="$HOME/.local/share/solana/install/releases/stable-6a8c724a9ed8f093127ef6066e0bcfb074193cc3/solana-release/bin/cargo-build-sbf"
if [ -x "$SBF_RELEASE" ]; then
  BUILD_SBF="$SBF_RELEASE"
else
  BUILD_SBF="$(command -v cargo-build-sbf)"
  ver="$($BUILD_SBF --version | head -1)"
  case "$ver" in
    *" 4."*|*" 5."*) ;;
    *) echo "cargo-build-sbf >= 4.x required (got: $ver)"; exit 1 ;;
  esac
fi

for prog in prop-vault private-ledger mm-oracle; do
  echo "== building $prog =="
  "$BUILD_SBF" --manifest-path "programs/$prog/Cargo.toml" --sbf-out-dir programs/target/deploy
done
ls -la programs/target/deploy/*.so
