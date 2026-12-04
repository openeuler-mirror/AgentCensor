#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
用法
  ./agentcensor dsh 插件包目录 [--scope] [--guard] [--private] [--fs]
  ./agentcensor dsh pack [输出目录]（仅源码仓库）
  ./agentcensor dsh add 插件包目录 [组件选项]
  ./agentcensor dsh web [-- DSH Web 参数]
  ./agentcensor dsh web --privacy [-- --port 3081]

目录中放本地 .tgz，未指定组件时安装四个。默认安装后打开 Web，add 仅安装。
默认通过 npx 运行 DSH 0.2.2-rc.1。源码版可加 --dsh-root /路径/deepseek-harness。
profile 遵循 DSH_HOME，默认为 ~/.dsh。Web 参数示例：-- --no-open --port 3081。
web --privacy 启动 CensorPrivacy 自带的独立 Web，无需插件包。
EOF
}

fail() { printf '错误：%s\n' "$*" >&2; exit 1; }
[[ $# -gt 0 ]] || { usage; exit 0; }
if [[ $1 == pack ]]; then
  shift
  [[ $# -le 1 ]] || fail 'pack 只接收一个输出目录'
  [[ -f $(dirname -- "${BASH_SOURCE[0]}")/package-dsh-plugins.mjs ]] || fail '插件打包需要源码仓库；本机二进制包请使用单独下载的插件 .tgz'
  exec node "$(dirname -- "${BASH_SOURCE[0]}")/package-dsh-plugins.mjs" "$@"
fi
action=install-and-open
case $1 in
  add|web) action=$1; shift ;;
esac

package_dir=
dsh_root=
web_args=()
declare -A components=()
while (( $# )); do
  case $1 in
    -h|--help) usage; exit 0 ;;
    --scope|--guard|--privacy|--private|--fs)
      component=${1#--}; [[ $component != private ]] || component=privacy
      components[$component]=1; shift ;;
    --dsh-root) dsh_root=${2:?请输入 DSH 源码目录}; shift 2 ;;
    --) shift; web_args=("$@"); break ;;
    -*) fail "未知选项 $1；Web 参数请放在 -- 之后" ;;
    *) [[ -z $package_dir ]] || fail '只需指定一个插件包目录'; package_dir=$1; shift ;;
  esac
done

private_web=false
if [[ $action == web ]]; then
  if [[ ${#components[@]} == 1 && ${components[privacy]:-} ]]; then private_web=true; fi
  if [[ -n $package_dir ]] || { (( ${#components[@]} )) && ! "$private_web"; }; then
    fail 'web 仅启动已有 profile；安装时请指定插件包目录'
  fi
else
  [[ -n $package_dir && -d $package_dir ]] || fail '请指定存有插件 .tgz 的目录'
  package_dir=$(realpath -- "$package_dir")
  if (( ${#components[@]} == 0 )); then components=([scope]=1 [guard]=1 [privacy]=1 [fs]=1); fi
  if [[ $action == add && ${#web_args[@]} != 0 ]]; then fail 'add 仅安装插件，Web 参数请传给 web'; fi
fi

command -v node >/dev/null && node -e 'const [major, minor] = process.versions.node.split(".").map(Number); process.exit(major > 24 || (major === 24 && minor >= 9) ? 0 : 1)' || fail '需要 Node.js ≥24.9'
explicit_dsh_home=${DSH_HOME:-}
DSH_HOME=$(realpath -m -- "${DSH_HOME:-$HOME/.dsh}")
export DSH_HOME

has_bundle() {
  node -e '
    const fs = require("node:fs");
    const [file, name] = process.argv.slice(1);
    if (!fs.existsSync(file)) process.exit(1);
    const profile = JSON.parse(fs.readFileSync(file, "utf8"));
    process.exit(profile.dsh?.profile?.bundles?.includes(name) ? 0 : 1);
  ' "$DSH_HOME/profiles/$1/package.json" "$2"
}

has_pivot() { has_bundle web @agentcensor/censorpivot || has_bundle headless @agentcensor/censorpivot-headless; }
if ! "$private_web" && has_pivot; then
  if [[ -z $explicit_dsh_home ]]; then
    DSH_HOME="$HOME/.dsh-agentcensor"
    printf '默认 DSH profile 已有 CensorPivot，本次使用 %s\n' "$DSH_HOME"
  fi
  if has_pivot; then fail '当前 DSH_HOME 已启用 CensorPivot，请指定另一个 DSH_HOME'; fi
fi

archive() {
  local matches=("$package_dir/$1"-*.tgz)
  [[ ${#matches[@]} == 1 && -f ${matches[0]} ]] || fail "请在 $package_dir 中保留一份 $1-*.tgz"
  printf '%s\n' "${matches[0]}"
}

if [[ $action != web ]]; then
  shopt -s nullglob
  web_packages=() headless_packages=() add_options=()
  if [[ ${components[scope]:-} ]]; then
    if compgen -G "$package_dir/censorscope-dsh-*.tgz" >/dev/null; then
      scope=$(archive censorscope-dsh)
      web_packages+=("$scope")
      headless_packages+=("$scope")
    else
      scope_host=$(archive censorscope-host)
      scope_proxy=$(archive agentcensor-session-proxy)
      scope_ui=$(archive censorscope-ui)
      web_packages+=("$scope_host" "$scope_proxy" "$scope_ui")
      headless_packages+=("$scope_host")
    fi
  fi
  if [[ ${components[guard]:-} ]]; then
    guard=$(archive censorguard-dsh)
    web_packages+=("$guard")
    add_options+=(--ignore-scripts)
  fi
  if [[ ${components[privacy]:-} ]]; then
    privacy=$(archive dsh-censorprivacy)
    web_packages+=("$privacy")
    headless_packages+=("$privacy")
  fi
  if [[ ${components[fs]:-} ]]; then
    fs=$(archive censorfs-deepseek-harness)
    web_packages+=("$fs")
    headless_packages+=("$fs")
  fi
fi

dsh_version=0.2.2-rc.1
if [[ -n $dsh_root ]]; then
  dsh_entry=$(realpath -m -- "$dsh_root/apps/cli/lib/bin.js")
  [[ -x $dsh_entry ]] || fail 'DSH 源码尚未构建；在源码目录执行 pnpm install 和 pnpm run build'
  if [[ $action != web ]]; then command -v pnpm >/dev/null || fail '使用 DSH 源码安装插件需要 pnpm'; fi
else
  command -v npx >/dev/null || fail '需要随 Node.js 安装的 npm / npx'
  dsh_tools=$(npx --yes --package "@deepseek-ai/dsh@$dsh_version" --package pnpm@11.28.5 \
    --call 'command -v dsh && command -v pnpm') || fail '无法通过 npx 准备 DSH；请检查 npm 源和网络'
  mapfile -t dsh_paths <<< "$dsh_tools"
  [[ ${#dsh_paths[@]} == 2 && -x ${dsh_paths[0]} && -x ${dsh_paths[1]} ]] || fail 'npx 未返回可执行的 DSH 和 pnpm'
  dsh_entry=${dsh_paths[0]}
  export PATH="$(dirname -- "${dsh_paths[1]}"):$PATH"
fi
[[ $("$dsh_entry" --version) == "$dsh_version" ]] || fail "当前插件需要 DSH $dsh_version；源码请检出 dsh-v$dsh_version"
export AGENTCENSOR_DSH_BIN=$dsh_entry

if [[ $action != web ]]; then
  "$dsh_entry" plugin --profile web add "${add_options[@]}" "${web_packages[@]}"
  if (( ${#headless_packages[@]} )); then
    "$dsh_entry" plugin --profile headless add "${headless_packages[@]}"
  fi
  if [[ ${scope:-} ]]; then
    for profile in web headless; do
      legacy=()
      for bundle in censorscope-host agentcensor-session-proxy censorscope-ui; do
        if has_bundle "$profile" "$bundle"; then legacy+=("$bundle"); fi
      done
      if (( ${#legacy[@]} )); then
        "$dsh_entry" plugin --profile "$profile" remove "${legacy[@]}"
      fi
    done
  fi
  [[ $action != add ]] || exit 0
fi

source "$(dirname -- "${BASH_SOURCE[0]}")/dsh-env.sh" "$private_web"
if "$private_web"; then
  privacy_cli=/usr/local/bin/censorprivacy
  [[ -x $privacy_cli ]] || privacy_cli=$(command -v censorprivacy)
  config_dir=${CP_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/censorprivacy/managed}
  exec "$privacy_cli" dsh web --config-dir "$config_dir" --dsh-path "$dsh_entry" "${web_args[@]}"
fi
exec "$dsh_entry" web "${web_args[@]}"
