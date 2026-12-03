#!/usr/bin/env bash
# Source before `pnpm dsh web` or `dsh web`; installation remains the official CLI.
agentcensor_dsh_has_bundle() {
  node -e '
    const fs = require("node:fs");
    const [file, name] = process.argv.slice(1);
    if (!fs.existsSync(file)) process.exit(1);
    const profile = JSON.parse(fs.readFileSync(file, "utf8"));
    process.exit(profile.dsh?.profile?.bundles?.includes(name) ? 0 : 1);
  ' "$DSH_HOME/profiles/$1/package.json" "$2"
}

agentcensor_dsh_env() {
  local private_web=${1:-false} privacy_cli config_dir bundle privacy_port
  export DSH_HOME=${DSH_HOME:-$HOME/.dsh}
  if agentcensor_dsh_has_bundle web agentcensor-session-proxy || agentcensor_dsh_has_bundle web censorscope-dsh; then
    for bundle in censorscope-dsh censorscope-host dsh-censorprivacy @censorfs/deepseek-harness; do
      if agentcensor_dsh_has_bundle web "$bundle" && ! agentcensor_dsh_has_bundle headless "$bundle"; then
        printf '错误：headless 缺少 %s；请把相同组件包加入 headless\n' "$bundle" >&2
        return 1
      fi
    done
    export CENSORSCOPE_CTL=${CENSORSCOPE_CTL:-/usr/local/bin/censorscopectl}
  fi
  if agentcensor_dsh_has_bundle web @censorfs/deepseek-harness; then
    export CENSORFS_COMMAND=${CENSORFS_COMMAND:-/usr/local/bin/censorfs}
    export CENSORFS_MOUNTER_BIN=${CENSORFS_MOUNTER_BIN:-/usr/libexec/censorfs/censorfs-mounter}
    if (( EUID == 0 )); then
      export CENSORFS_MOUNTER=${CENSORFS_MOUNTER:-$CENSORFS_MOUNTER_BIN}
    else
      export CENSORFS_MOUNTER=${CENSORFS_MOUNTER:-/usr/libexec/censorfs/dsh-mounter}
    fi
    export CENSORFS_FUSE_ONLY=0 CENSORFS_INPROCESS_ONLY=1
  fi
  if [[ $private_web == true ]] || agentcensor_dsh_has_bundle web dsh-censorprivacy; then
    privacy_cli=/usr/local/bin/censorprivacy
    [[ -x $privacy_cli ]] || privacy_cli=$(command -v censorprivacy) || {
      echo '错误：请先安装 CensorPrivacy 原生组件' >&2; return 1;
    }
    config_dir=${CP_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/censorprivacy/managed}
    [[ -f $config_dir/config.json ]] || {
      printf '错误：请先运行 %s init 配置上游模型与凭据\n' "$privacy_cli" >&2; return 1;
    }
    if [[ $private_web != true ]] && [[ $(jq -er .mode "$config_dir/config.json") != gateway ]]; then
      echo '错误：共享 DSH profile 需要 Privacy 的 gateway 实例' >&2; return 1
    fi
    if ! "$privacy_cli" check --config-dir "$config_dir" >/dev/null 2>&1; then
      "$privacy_cli" start --config-dir "$config_dir" || return
    fi
    if [[ $private_web != true ]]; then
      CP_DSH_MODEL=$(jq -er .model "$config_dir/config.json") || return
      privacy_port=$(jq -er .port "$config_dir/config.json") || return
      [[ -r $config_dir/gateway.token ]] || { echo '错误：无法读取 Privacy gateway.token' >&2; return 1; }
      export CP_DSH_MODE=gateway CP_DSH_MODEL
      export CP_DSH_BASE_URL="http://127.0.0.1:$privacy_port" CENSORPRIVACY_URL="http://127.0.0.1:$privacy_port"
      CENSORPRIVACY_TOKEN=$(<"$config_dir/gateway.token")
      export CENSORPRIVACY_TOKEN
    fi
  fi
  return 0
}

agentcensor_dsh_env "${1:-false}"
