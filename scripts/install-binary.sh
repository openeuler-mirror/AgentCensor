#!/usr/bin/env bash
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
fail() { printf '错误：%s\n' "$*" >&2; exit 1; }
usage() {
  echo '用法：./agentcensor [install|deps|doctor] [--scope] [--guard] [--private] [--fs]'
  echo '默认安装四个预构建组件；仅需运行依赖，不编译、不导出模型。可用 DESTDIR 暂存安装。'
  echo 'DSH 接入：./agentcensor dsh --help（插件包需单独下载）。'
}
action=install
case ${1:-} in install|deps|doctor) action=$1; shift ;; esac
components=()
selected() { [[ " ${components[*]} " == *" $1 "* ]]; }
for arg in "$@"; do
  case $arg in
    -h|--help) usage; exit 0 ;;
    scope|guard|private|privacy|fs|--scope|--guard|--private|--privacy|--fs)
      name=${arg#--}; [[ $name != private ]] || name=privacy
      selected "$name" || components+=("$name") ;;
    *) usage >&2; fail "未知参数 $arg" ;;
  esac
done
(( ${#components[@]} )) || components=(fs guard privacy scope)
source "$root/release.env"
[[ $(uname -s) == Linux && $(uname -m) == "$AGENTCENSOR_ARCH" ]] || fail "本包需要 Linux $AGENTCENSOR_ARCH；其他架构请使用对应构建产物"
glibc=$(getconf GNU_LIBC_VERSION) || fail '需要 glibc Linux'
glibc=${glibc#glibc }
[[ $(printf '%s\n' "$AGENTCENSOR_GLIBC_MIN" "$glibc" | sort -V | head -n1) == "$AGENTCENSOR_GLIBC_MIN" ]] ||
  fail "本包需要 glibc >=$AGENTCENSOR_GLIBC_MIN，当前 $glibc；请在兼容构建环境重新打包或从源码安装"
dest=${DESTDIR:-}
[[ -z $dest || $dest == /* ]] || fail 'DESTDIR 需要绝对路径'
[[ -z $dest ]] || dest=$(realpath -m -- "$dest")
[[ $dest != / ]] || dest=
export PATH="$PATH:/usr/sbin:/sbin"
admin() { if (( EUID == 0 )); then "$@"; else sudo "$@"; fi; }
for name in "${components[@]}"; do [[ -d $root/payload/$name ]] || fail "包内缺少 $name"; done
commands=(tar flock ldd)
if selected scope || selected privacy; then commands+=(jq); fi
if selected privacy; then commands+=(curl openssl); fi
if selected fs; then commands+=(fusermount3 bwrap); fi
if [[ -z $dest ]]; then
  if selected fs || selected guard; then commands+=(systemctl); fi
  if selected guard; then commands+=(systemd-sysusers systemd-tmpfiles); fi
  if selected fs; then commands+=(groupadd getent); fi
fi
missing_tools() {
  local command file output
  for command in "${commands[@]}"; do command -v "$command" >/dev/null || echo "$command"; done
  for name in "${components[@]}"; do
    while IFS= read -r -d '' file; do
      [[ $(head -c4 "$file") == $'\x7fELF' ]] || continue
      if ! output=$(ldd "$file" 2>&1) || [[ $output == *'not found'* ]]; then
        printf '%s: %s\n' "${file#"$root/"}" "$output"
      fi
    done < <(find "$root/payload/$name" -type f -perm /111 -print0)
  done
}
missing=$(missing_tools)
if [[ -n $missing && $action != doctor ]]; then
  packages=(curl ca-certificates tar util-linux)
  if command -v apt-get >/dev/null; then
    packages+=(libgcc-s1)
    if selected guard; then packages+=(libbpf1); fi
    if selected scope || selected guard; then packages+=(libelf1 zlib1g); fi
    if selected privacy; then packages+=(libstdc++6 jq openssl); elif selected scope; then packages+=(jq); fi
    if selected fs; then packages+=(fuse3 bubblewrap passwd); fi
    if selected guard || selected fs; then packages+=(systemd); fi
    admin apt-get update
    admin apt-get install -y "${packages[@]}"
  elif command -v dnf >/dev/null; then
    packages+=(libgcc)
    if selected guard; then packages+=(libbpf); fi
    if selected scope || selected guard; then packages+=(elfutils-libelf zlib); fi
    if selected privacy; then packages+=(libstdc++ jq openssl); elif selected scope; then packages+=(jq); fi
    if selected fs; then packages+=(fuse3 bubblewrap shadow); fi
    if selected guard || selected fs; then packages+=(systemd); fi
    admin dnf install -y "${packages[@]}"
  else
    fail "请先安装运行依赖：$missing"
  fi
  missing=$(missing_tools)
fi
[[ -z $missing ]] || fail "缺少运行依赖：$missing"
printf 'AgentCensor 0.1.0 · %s · %s · 运行依赖检查通过\n' "$AGENTCENSOR_ARCH" "${components[*]}"
[[ $action == install ]] || exit 0
scratch=$(mktemp -d "${TMPDIR:-/tmp}/agentcensor-binary.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
stage="$scratch/image"
mkdir "$stage"
for name in "${components[@]}"; do cp -a "$root/payload/$name/." "$stage/"; done
source "$root/scripts/install-native.sh"
