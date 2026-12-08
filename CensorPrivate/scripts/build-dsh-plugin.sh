#!/usr/bin/env bash
set -euo pipefail
cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."
node plugins/dsh-censorprivacy/scripts/build-client.mjs
mkdir -p dist
# npm is only used for its standard package format; no registry access or install.
cache_dir=$(mktemp -d "${TMPDIR:-/tmp}/censorprivacy-pack.XXXXXX")
trap 'rm -rf -- "$cache_dir"' EXIT
archive=$(npm pack ./plugins/dsh-censorprivacy --silent --ignore-scripts --cache "$cache_dir" --pack-destination "$cache_dir")
version=$(node -p 'require("./plugins/dsh-censorprivacy/package.json").version')
mv "$cache_dir/$archive" "dist/censorprivacy-dsh-$version.tgz"
printf 'Plugin package ready: dist/censorprivacy-dsh-%s.tgz\n' "$version"
