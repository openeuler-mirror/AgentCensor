#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.."
if [[ $# -gt 0 ]]; then
  printf 'Usage: bash scripts/test/rust.sh\n' >&2
  exit 2
fi
cargo fmt -p censorprivacy -p censorprivacy-runtime-sys -- --check
cargo clippy --locked -p 'censorprivacy*' --all-targets --all-features -- -D warnings
cargo test --locked -p 'censorprivacy*' --all-targets
