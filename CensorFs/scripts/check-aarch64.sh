#!/usr/bin/env bash
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
cd "$repo_root"

cargo +1.96.0 test -p 'censorfs*' --all-targets --locked
cargo +1.96.0 check -p 'censorfs*' --all-targets --target aarch64-unknown-linux-gnu --locked
