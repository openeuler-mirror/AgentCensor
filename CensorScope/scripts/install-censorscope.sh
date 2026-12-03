#!/usr/bin/env bash
set -euo pipefail
root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
export DSH_HOME="$(realpath -m -- "${DSH_HOME:-$HOME/.dsh}")"
mode="${1:-all}"
profiles=("web" "headless")
install_ui="0"
case "$mode" in
  host) install_ui="0" ;;
  all) install_ui="1" ;;
  *) printf 'usage: %s [all|host]\n' "$0" >&2; exit 2 ;;
esac
cache="${PNPM_STORE_DIR:-}"
cache_args=()
if [ -n "$cache" ]; then
  mkdir -p "$cache" "${PNPM_CACHE_DIR:-$cache/cache}"
  cache_args=(--store-dir="$cache" --cache-dir="${PNPM_CACHE_DIR:-$cache/cache}")
fi
pack() {
  local pkg="$1"
  local file
  file="$(cd "$root/plugins/$pkg" && npm pack --pack-destination . --cache "${NPM_CACHE_DIR:-$root/.cache/npm}" --silent)"
  printf '%s\n' "$root/plugins/$pkg/$file"
}
ensure() {
  local pkg="$1" profile="$2"
  local file="$DSH_HOME/profiles/$profile/package.json"
  if [ ! -f "$file" ]; then
    dsh plugin --profile "$profile" list --depth 0 >/dev/null
  fi
  local local_ver inst_ver
  local_ver="$(node -p 'require(process.argv[1]).version' "$root/plugins/$pkg/package.json")"
  inst_ver=""
  if [ -f "$DSH_HOME/profiles/$profile/node_modules/$pkg/package.json" ]; then
    inst_ver="$(node -p 'require(process.argv[1]).version' "$DSH_HOME/profiles/$profile/node_modules/$pkg/package.json")"
  elif [ -f "$DSH_HOME/profiles/node_modules/$pkg/package.json" ]; then
    inst_ver="$(node -p 'require(process.argv[1]).version' "$DSH_HOME/profiles/node_modules/$pkg/package.json")"
  fi
  local present
  present="$(node -p '(require(process.argv[1]).dsh?.profile?.bundles ?? []).includes(process.argv[2])' "$file" "$pkg")"
  if [ "$present" = "true" ] && [ "$inst_ver" = "$local_ver" ]; then
    printf '%s %s installed in profile %s\n' "$pkg" "$local_ver" "$profile"
    return 0
  fi
  if [ -n "$inst_ver" ]; then
    printf 'refreshing %s %s -> %s in profile %s\n' "$pkg" "$inst_ver" "$local_ver" "$profile"
  else
    printf 'installing %s %s into profile %s\n' "$pkg" "$local_ver" "$profile"
  fi
  local tgz
  tgz=$(pack "$pkg")
  dsh plugin --profile "$profile" add "${cache_args[@]}" "$tgz"
}
for profile in "${profiles[@]}"; do
  ensure censorscope-host "$profile"
done
ensure agentcensor-session-proxy web
if [ "$install_ui" = "1" ]; then
  ensure censorscope-ui web
fi
