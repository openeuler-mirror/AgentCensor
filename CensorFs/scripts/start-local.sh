#!/usr/bin/env bash
# Start the standalone systemd unit installed by ./agentcensor install --fs.
set -euo pipefail

state=/var/lib/censorfs
store="$state/.censorfs"
ctl=/usr/libexec/censorfs/censorfsctl
usage='用法：sudo bash CensorFs/scripts/start-local.sh [首次导入的目录]'
if [[ ${1:-} == --help ]]; then echo "$usage"; exit 0; fi
if (( $# > 1 )); then echo "$usage" >&2; exit 2; fi
(( EUID == 0 )) || { echo "请使用 sudo 运行" >&2; exit 1; }
[[ -x $ctl ]] || { echo "请先运行 ./agentcensor install --fs" >&2; exit 1; }
systemctl cat censorfsd.service >/dev/null
[[ -d $state ]] || install -d -o root -g censorfs -m 0750 "$state"
exec 9<"$state"
flock 9
if ! systemctl is-active --quiet censorfsd.service && [[ -S /run/censorfs/control.sock ]] && "$ctl" info >/dev/null 2>&1; then
  echo "已有其他 CensorFS 实例使用 /run/censorfs/control.sock，请使用该实例。" >&2; exit 1
fi
if [[ ! -e $store ]]; then
  work=$(mktemp -d "$state/.init.XXXXXXXX")
  trap 'rm -rf -- "$work"' EXIT
  mkdir "$work/empty"
  source_dir=$(realpath -e -- "${1:-$work/empty}")
  if [[ "$(realpath -- "$state")/" == "${source_dir%/}/"* ]]; then
    echo "导入目录不能包含 $state" >&2; exit 1
  fi
  "$ctl" init --storage-root "$work/store" --import-root "$source_dir" --branch main
  mv -T -- "$work/store" "$store"
elif (( $# )); then
  echo "实例已存在。启动现有实例时请省略导入目录。" >&2; exit 1
fi
systemctl start censorfsd.service
for _ in {1..50}; do
  if "$ctl" info 2>/dev/null; then exit 0; fi
  sleep 0.1
done
"$ctl" info
