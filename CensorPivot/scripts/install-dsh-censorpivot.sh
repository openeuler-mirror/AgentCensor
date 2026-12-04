#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
package_dir=${1:-${CENSORPIVOT_PACKAGE_DIR:-$root/dist/dsh-censorpivot}}
reuse_packages=false
if [[ $# -gt 0 || -n ${CENSORPIVOT_PACKAGE_DIR:-} ]]; then
  reuse_packages=true
fi
dsh_home=${DSH_HOME:-${HOME:?HOME is required}/.dsh}
bin_dir=${AGENTCENSOR_BIN_DIR:-$HOME/.local/bin}
dsh_command=()
pnpm_store_args=()

fail() {
  printf '[ERROR] %s\n' "$1" >&2
  [[ $# -lt 2 ]] || printf '[HINT] %s\n' "$2" >&2
  exit 2
}

is_dsh_source_root() {
  local candidate=$1
  [[ -f "$candidate/package.json" ]] && node -e \
    'const p=require(process.argv[1]); process.exit(p.scripts?.dsh ? 0 : 1)' \
    "$candidate/package.json"
}

use_dsh_source_root() {
  local candidate=$1
  is_dsh_source_root "$candidate" || fail \
    "not a DeepSeek Harness source tree: $candidate" \
    "set DSH_ROOT to a directory whose package.json defines the dsh script"
  dsh_command=(pnpm --dir "$candidate" dsh)
  printf '[INFO] using DeepSeek Harness source tree: %s\n' "$candidate"
}

resolve_dsh_command() {
  local workspace_parent
  workspace_parent=$(cd "$root/../.." && pwd)
  if [[ -n ${DSH_BIN:-} ]]; then
    if [[ -d "$DSH_BIN" ]]; then
      use_dsh_source_root "$DSH_BIN"
    elif [[ -x "$DSH_BIN" ]]; then
      dsh_command=("$DSH_BIN")
    elif command -v "$DSH_BIN" >/dev/null 2>&1; then
      dsh_command=("$DSH_BIN")
    else
      fail "DSH_BIN is not an executable command: $DSH_BIN" \
        "use DSH_BIN=/path/to/dsh or DSH_ROOT=/path/to/deepseek-harness (without spaces around =)"
    fi
  elif [[ -n ${DSH_ROOT:-} ]]; then
    use_dsh_source_root "$DSH_ROOT"
  elif command -v dsh >/dev/null 2>&1; then
    dsh_command=(dsh)
  elif is_dsh_source_root "$PWD"; then
    use_dsh_source_root "$PWD"
  elif is_dsh_source_root "$workspace_parent/deepseek-harness"; then
    use_dsh_source_root "$workspace_parent/deepseek-harness"
  else
    fail "dsh command and DeepSeek Harness source tree were not found" \
      "install dsh, or run with DSH_ROOT=/absolute/path/to/deepseek-harness"
  fi
}

for command in node pnpm tar; do
  command -v "$command" >/dev/null || fail "$command is required"
done
node -e 'const [a,b]=process.versions.node.split(".").map(Number); if(a<24||(a===24&&b<9)) process.exit(1)' || fail "Node 24.9+ is required"
resolve_dsh_command
expected_version=$(node -p 'require(process.argv[1]).engines.dsh' "$root/plugins/dsh-censorpivot/package.json")
# pnpm's source launcher may print a script banner before the CLI output.
if ! "${dsh_command[@]}" --version | grep -Fx "$expected_version" >/dev/null; then
  fail "CensorPivot requires DeepSeek Harness $expected_version" \
    "select the matching dsh executable with DSH_BIN or checkout dsh-v$expected_version under DSH_ROOT"
fi
mkdir -p "$dsh_home"
dsh_home=$(cd "$dsh_home" && pwd -P)
export DSH_HOME="$dsh_home"
mkdir -p "$package_dir"
package_dir=$(cd "$package_dir" && pwd -P)
if [[ -n ${DSH_PNPM_STORE_DIR:-} ]]; then
  mkdir -p "$DSH_PNPM_STORE_DIR"
  pnpm_store_args=(--store-dir "$DSH_PNPM_STORE_DIR")
fi

if [[ $(id -u) -ne 0 ]]; then
  getent group censorpivot >/dev/null 2>&1 || fail \
    "required system group is missing: censorpivot" \
    "install the native AgentCensor components before installing the DSH plugin"
  if ! id -nG | tr ' ' '\n' | grep -Fxq censorpivot; then
    fail "current user $(id -un) is not a member of censorpivot" \
      "run: sudo usermod -aG censorpivot $(id -un), then log out and log in again"
  fi
fi

required=(
  censorpivot-web.tgz censorpivot-headless.tgz
  censorfs-web.tgz censorfs-headless.tgz censorguard-web.tgz
  censorscope-host.tgz censorscope-session-proxy.tgz
)
censorguard_entries=(
  package/dist/bootstrap/index.js
  package/dist/host/index.js
  package/dist/ui/index.js
  package/lib/client.js
)
missing=false
for archive in "${required[@]}"; do
  [[ -f "$package_dir/$archive" ]] || missing=true
done
if [[ -f "$package_dir/censorguard-web.tgz" ]]; then
  for entry in "${censorguard_entries[@]}"; do
    if ! tar -tzf "$package_dir/censorguard-web.tgz" "$entry" >/dev/null 2>&1; then
      printf '[INFO] rebuilding incomplete CensorGuard DSH package: missing %s\n' "$entry"
      missing=true
      break
    fi
  done
fi
if [[ "$missing" == true || "$reuse_packages" == false ]]; then
  "$root/scripts/package-dsh-censorpivot.sh" "$package_dir"
fi

for entry in "${censorguard_entries[@]}"; do
  tar -tzf "$package_dir/censorguard-web.tgz" "$entry" >/dev/null 2>&1 || fail \
    "CensorGuard DSH package is incomplete: missing $entry" \
    "rebuild the plugin packages after checking the CensorGuard build output"
done

initialize_profile() {
  local profile=$1
  "${dsh_command[@]}" plugin --profile "$profile" list --depth 0 >/dev/null
}

# The composite bundle owns the patch set.  Retire component bundles from an
# existing profile before adding it, otherwise their browser modules can
# register duplicate tabs alongside Pivot.  Runtime packages are installed
# below and are deliberately retained as ordinary dependencies.
retire_component_bundles() {
  local profile=$1 profile_dir bundle
  profile_dir="$dsh_home/profiles/$profile"
  [[ -f "$profile_dir/package.json" ]] || return 0
  for bundle in \
    '@censorfs/deepseek-harness' \
    '@censorfs/event-exporter' \
    '@censorguard/dsh' \
    'censorscope-host' \
    'censorscope-ui' \
    'agentcensor-session-proxy'; do
    if node - "$profile_dir/package.json" "$bundle" <<'NODE'
const fs = require('node:fs')
const [file, wanted] = process.argv.slice(2)
const bundles = JSON.parse(fs.readFileSync(file, 'utf8')).dsh?.profile?.bundles ?? []
process.exit(bundles.includes(wanted) ? 0 : 1)
NODE
    then
      printf '[INFO] removing retired %s bundle from %s profile\n' "$bundle" "$profile"
      "${dsh_command[@]}" plugin --profile "$profile" remove "$bundle"
    fi
  done
}

install_runtime() {
  local profile=$1
  shift
  local profile_dir="$dsh_home/profiles/$profile"
  initialize_profile "$profile"
  # pnpm keeps the old lockfile integrity for a changed tarball at the same
  # file: path, even with --force. Remove the installed package first.
  local archive package_name
  for archive in "$@"; do
    package_name=$(tar -xOf "$archive" package/package.json | node -e \
      'let s="";process.stdin.on("data",c=>s+=c).on("end",()=>process.stdout.write(JSON.parse(s).name))')
    if node - "$profile_dir/package.json" "$package_name" <<'NODE'
const fs = require('node:fs')
const [file, name] = process.argv.slice(2)
const pkg = JSON.parse(fs.readFileSync(file, 'utf8'))
process.exit(pkg.dependencies?.[name] ? 0 : 1)
NODE
    then
      pnpm --dir "$profile_dir" "${pnpm_store_args[@]}" remove --config.ignore-scripts=true "$package_name"
    fi
  done
  pnpm --dir "$profile_dir" "${pnpm_store_args[@]}" \
    add --save-exact --force --ignore-scripts "$@"
}

refresh_meta() {
  local profile=$1 package_name=$2 archive=$3
  local profile_dir="$dsh_home/profiles/$profile"
  if node - "$profile_dir/package.json" "$package_name" <<'NODE'
const fs = require('node:fs')
const [file, name] = process.argv.slice(2)
const pkg = JSON.parse(fs.readFileSync(file, 'utf8'))
process.exit(pkg.dependencies?.[name] ? 0 : 1)
NODE
  then
    pnpm --dir "$profile_dir" "${pnpm_store_args[@]}" remove --config.ignore-scripts=true "$package_name"
  fi
  "${dsh_command[@]}" plugin --profile "$profile" add "${pnpm_store_args[@]}" \
    --force --ignore-scripts "$archive"
}

# Remove the retired split Guard packages through DSH so its bundle roster is
# reconciled too. The current aggregate runtime package is replaced below.
cleanup_legacy_guard() {
  local profile=$1 package
  local installed=()
  initialize_profile "$profile"
  while IFS= read -r package; do
    [[ -z "$package" ]] || installed+=("$package")
  done < <(node - "$dsh_home/profiles/$profile/package.json" <<'NODE'
const fs = require('node:fs')
const pkg = JSON.parse(fs.readFileSync(process.argv[2], 'utf8'))
for (const name of ['dsh-censorguard', '@censorguard/dsh-bundle', '@censorguard/dsh-bootstrap', '@censorguard/dsh-host', '@censorguard/dsh-client']) {
  if (pkg.dependencies?.[name] || pkg.devDependencies?.[name]) console.log(name)
}
NODE
  )
  if (( ${#installed[@]} )); then
    "${dsh_command[@]}" plugin --profile "$profile" remove "${pnpm_store_args[@]}" "${installed[@]}"
  fi
}
cleanup_legacy_guard web
cleanup_legacy_guard headless

retire_component_bundles web
install_runtime web \
  "$package_dir/censorfs-web.tgz" \
  "$package_dir/censorguard-web.tgz" \
  "$package_dir/censorscope-host.tgz" \
  "$package_dir/censorscope-session-proxy.tgz"
refresh_meta web '@agentcensor/censorpivot' "$package_dir/censorpivot-web.tgz"

retire_component_bundles headless
install_runtime headless \
  "$package_dir/censorfs-web.tgz" \
  "$package_dir/censorfs-headless.tgz" \
  "$package_dir/censorscope-host.tgz"
refresh_meta headless '@agentcensor/censorpivot-headless' "$package_dir/censorpivot-headless.tgz"

# CensorFS's full child-Harness path needs this adapter on PATH. The three
# native module daemons/binaries remain owned by their normal system install.
censorfs_root=${CENSORFS_ROOT:-$(cd "$root/../CensorFs" && pwd)}
mkdir -p "$bin_dir"
bin_dir=$(cd "$bin_dir" && pwd -P)
install -m 0755 "$censorfs_root/integrations/deepseek-harness/bin/dsh-jsonrpc-agent" \
  "$bin_dir/dsh-jsonrpc-agent"
install -m 0644 "$censorfs_root/integrations/deepseek-harness/src/fuse-child.patch.yml" \
  "$bin_dir/dsh-jsonrpc-agent.patch.yml"

node - "$dsh_home" <<'NODE'
const fs = require('node:fs')
const path = require('node:path')
const home = process.argv[2]
const expected = {
  web: '@agentcensor/censorpivot',
  headless: '@agentcensor/censorpivot-headless',
}
const retired = new Set([
  '@censorfs/deepseek-harness', '@censorfs/event-exporter', '@censorguard/dsh',
  'dsh-censorguard', '@censorguard/dsh-bundle', '@censorguard/dsh-bootstrap', '@censorguard/dsh-host', '@censorguard/dsh-client',
  'censorscope-host', 'censorscope-ui', 'agentcensor-session-proxy',
])
for (const [profile, active] of Object.entries(expected)) {
  const file = path.join(home, 'profiles', profile, 'package.json')
  const pkg = JSON.parse(fs.readFileSync(file, 'utf8'))
  const bundles = pkg.dsh?.profile?.bundles ?? []
  if (!bundles.includes(active)) throw new Error(`${profile}: missing ${active} bundle`)
  const duplicate = bundles.find(name => retired.has(name))
  if (duplicate) throw new Error(`${profile}: old component bundle still active: ${duplicate}`)
}
NODE

printf 'CensorPivot DSH plugin installed (web + internal headless companion).\n'
if [[ ":$PATH:" != *":$bin_dir:"* ]]; then
  printf 'Add %s to PATH before starting dsh.\n' "$bin_dir"
fi
