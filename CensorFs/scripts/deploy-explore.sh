#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
profile_root=${DSH_HOME:-${HOME:?HOME is required}/.dsh}/profiles
package_dir=${1:-${CENSORFS_PACKAGE_DIR:-$root/dist/explore}}
bin_dir=${CENSORFS_BIN_DIR:-/usr/local/bin}
credentials_dest=${DSH_HOME:-$HOME/.dsh}/.credentials.yaml
credentials_file=${DSH_CREDENTIALS_FILE:-$credentials_dest}

if [[ ${1:-} == --help ]]; then
  echo "Usage: $0 [--from-source | PACKAGE_DIRECTORY]"
  exit 0
fi

command -v dsh >/dev/null || { echo 'dsh is required' >&2; exit 2; }
command -v pnpm >/dev/null || { echo 'pnpm is required' >&2; exit 2; }
node -e 'const [major, minor] = process.versions.node.split(".").map(Number); process.exit(major > 24 || (major === 24 && minor >= 9) ? 0 : 1)' || {
  echo 'DSH 0.2.2-rc.1 requires Node.js >=24.9' >&2; exit 2
}
[[ -f $credentials_file ]] || {
  echo "missing $credentials_file; set up DSH credentials or provide DSH_CREDENTIALS_FILE" >&2; exit 2
}

if [[ ${1:-} == --from-source ]]; then
  # Keep the packed files available for DSH's file: dependencies on upgrade.
  package_dir=${CENSORFS_PACKAGE_DIR:-$root/dist/explore}
  web_version=$(node -p 'require(process.argv[1]).version' "$root/integrations/deepseek-harness/package.json")
  worker_version=$(node -p 'require(process.argv[1]).version' "$root/integrations/deepseek-harness/event-exporter/package.json")
  package_dir="$package_dir/$web_version-$worker_version"
  bin_dir=${CENSORFS_BIN_DIR:-$HOME/.local/bin}
  export PATH="$PATH:/usr/local/bin:/usr/libexec/censorfs"
  export CENSORFS_COMMAND=${CENSORFS_COMMAND:-/usr/local/bin/censorfs}
  export CENSORFS_MOUNTER_BIN=${CENSORFS_MOUNTER_BIN:-/usr/libexec/censorfs/censorfs-mounter}
  if (( EUID != 0 )) && [[ -z ${CENSORFS_MOUNTER:-} ]]; then
    CENSORFS_MOUNTER="$root/scripts/dsh-mounter.sh"
  fi
  export CENSORFS_MOUNTER=${CENSORFS_MOUNTER:-$CENSORFS_MOUNTER_BIN}
  for binary in "$CENSORFS_COMMAND" "$CENSORFS_MOUNTER" "$CENSORFS_MOUNTER_BIN"; do
    command -v "$binary" >/dev/null || { echo "missing $binary; run bash agentcensor install --fs" >&2; exit 2; }
  done
  bash "$root/scripts/package-explore.sh" "$package_dir"
fi
[[ -d "$package_dir" ]] || { echo "package directory not found: $package_dir (use --from-source to build it)" >&2; exit 2; }

package_dir=$(realpath -- "$package_dir")
if [[ ${1:-} != --from-source ]]; then
  for binary in censorfs censorfsd censorfs-mounter; do
    command -v "$binary" >/dev/null || [[ -x "$bin_dir/$binary" ]] || { echo "missing deployed executable: $binary" >&2; exit 1; }
  done
fi
plugin=$(find "$package_dir" -maxdepth 1 -type f \
  \( -name 'censorfs-deepseek-harness-*.tgz' -o -name '@censorfs-deepseek-harness-*.tgz' \) -print -quit)
events=$(find "$package_dir" -maxdepth 1 -type f \
  \( -name 'censorfs-event-exporter-*.tgz' -o -name '@censorfs-event-exporter-*.tgz' \) -print -quit)
[[ -n "$plugin" && -n "$events" ]] || { echo 'both plugin tarballs are required' >&2; exit 2; }

mkdir -p "$bin_dir"
install -m 0755 "$root/integrations/deepseek-harness/bin/dsh-jsonrpc-agent" "$bin_dir/dsh-jsonrpc-agent"
install -m 0644 "$root/integrations/deepseek-harness/src/fuse-child.patch.yml" "$bin_dir/dsh-jsonrpc-agent.patch.yml"

if [[ ! "$credentials_file" -ef "$credentials_dest" ]]; then
  mkdir -p "$(dirname "$credentials_dest")"
  install -m 0600 "$credentials_file" "$credentials_dest"
fi

install_profile() {
  local profile=$1
  local archive=$2
  local directory="$profile_root/$profile"
  mkdir -p "$directory"
  dsh plugin --profile "$profile" add "$archive"
}

install_profile web "$plugin"
install_profile headless "$events"

{
  printf 'export DSH_HOME=%q\n' "${DSH_HOME:-$HOME/.dsh}"
  printf 'export CENSORFS_SOCKET=%q\n' "${CENSORFS_SOCKET:-/run/censorfs/control.sock}"
  printf 'export CENSORFS_COMMAND=%q\n' "${CENSORFS_COMMAND:-$bin_dir/censorfs}"
  printf 'export CENSORFS_MOUNTER=%q\n' "${CENSORFS_MOUNTER:-$bin_dir/censorfs-mounter}"
  printf 'export CENSORFS_MOUNTER_BIN=%q\n' "${CENSORFS_MOUNTER_BIN:-$bin_dir/censorfs-mounter}"
  printf 'export DSH_CENSORFS_CHILD_COMMAND=%q\n' "${DSH_CENSORFS_CHILD_COMMAND:-$bin_dir/dsh-jsonrpc-agent}"
} > "${CENSORFS_ENV_FILE:-$root/censorfs-explore.env}"
chmod 0600 "${CENSORFS_ENV_FILE:-$root/censorfs-explore.env}"

printf 'DEPLOYED explore plugin; source %s before starting the parent Harness\n' "${CENSORFS_ENV_FILE:-$root/censorfs-explore.env}"
