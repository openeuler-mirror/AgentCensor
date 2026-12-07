#!/usr/bin/env bash
set -euo pipefail
if [[ ${1:-} == --help || ${1:-} == -h ]]; then
  echo '用法：./agentcensor package [输出目录]'; exit 0
fi
[[ $# -le 1 ]] || { echo '用法：./agentcensor package [输出目录]' >&2; exit 2; }
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
output=$(realpath -m -- "${1:-$root/dist}")
mkdir -p "$root/target" "$output"
work=$(mktemp -d "$root/target/native-package.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
bundle="$work/AgentCensor-0.1.0"
mkdir -p "$bundle/payload" "$bundle/scripts"
# Reuse source installation staging, one component at a time.
for component in fs guard privacy scope; do
  DESTDIR="$bundle/payload/$component" "$root/agentcensor" install "--$component"
done
install -m755 "$root/agentcensor" "$bundle/agentcensor"
install -m644 "$root/scripts/"{install-binary.sh,install-native.sh,dsh.sh,dsh-env.sh} "$bundle/scripts/"
install -m644 "$root/CensorFs/scripts/start-local.sh" "$bundle/scripts/start-fs.sh"
install -m644 "$root/CensorFs/scripts/demo-two-branch-isolation.sh" "$bundle/scripts/"
install -m644 "$root/LICENSE" "$bundle/LICENSE"
arch=$(uname -m)
glibc_min=$(
  find "$bundle/payload" -type f -perm /111 -exec readelf --version-info {} + 2>/dev/null |
    sed -n 's/.*Name: GLIBC_\([0-9][0-9.]*\) .*/\1/p' | sort -V | tail -n1
) || true
[[ -n $glibc_min ]] || { echo '无法确定 glibc 要求；请安装 readelf（binutils）' >&2; exit 1; }
printf 'AGENTCENSOR_ARCH=%s\nAGENTCENSOR_GLIBC_MIN=%s\n' "$arch" "$glibc_min" > "$bundle/release.env"
source_commit=$(git -C "$root" rev-parse HEAD)
printf 'AGENTCENSOR_SOURCE_COMMIT=%s\n' "$source_commit" >> "$bundle/release.env"
if git -C "$root" diff --quiet HEAD --; then source_dirty=0; else source_dirty=1; fi
printf 'AGENTCENSOR_SOURCE_DIRTY=%s\n' "$source_dirty" >> "$bundle/release.env"
cat > "$bundle/README.md" <<EOF
# AgentCensor 0.1.0 二进制安装包

构建平台：Linux $arch，glibc >=$glibc_min。内核仍需支持所选组件：
Guard 需要 BPF LSM/BTF，Scope 文件观测需要 eBPF/tracefs，FS 需要 FUSE 和本地 ext4/XFS。

在本目录执行：

\`\`\`bash
./agentcensor deps
./agentcensor install
# 按需组合：./agentcensor install --guard --scope
./agentcensor doctor
\`\`\`

默认安装四个组件。只安装运行依赖，不需要 Rust、Python、模型导出或源码仓库。
系统依赖、系统目录写入、Guard/Scope 的内核功能与 FS 挂载需要 root/sudo；安装不自动启动服务，不覆盖现有策略与 Privacy 配置。
管理员完成服务部署和 socket/mounter 授权后，DSH 插件安装、DSH Web 和用户 Privacy 网关可用普通用户运行。二进制包不会绕过系统权限。
程序位于 /usr/local/bin、/usr/bin 和 /usr/libexec，Guard daemon 位于 /usr/sbin。
Privacy 已含 ONNX 模型和 CPU ONNX Runtime；不含任何用户密钥、会话或存储数据。

独立部署的首次启动与检查（已有 agentcensord 管理时复用统一实例）：
曾使用 Pivot 且决定改为独立部署时，先执行 \`sudo systemctl disable --now censorpivot.service agentcensord.service\`，避免两个入口同时启动相同组件。

\`\`\`bash
sudo /usr/local/bin/censorscoped init
sudo /usr/local/bin/censorscoped status
# stopped 时运行 sudo /usr/local/bin/censorscoped start
sudo /usr/local/bin/censorscopectl doctor
sudo systemctl start censorguardd
sudo /usr/bin/censorguardctl doctor
/usr/local/bin/censorprivacy init
/usr/local/bin/censorprivacy start
sudo bash scripts/start-fs.sh
PATH="/usr/local/bin:\$PATH" bash scripts/demo-two-branch-isolation.sh
\`\`\`

Scope 显示 stale PID 时，先确认旧 supervisor 与 Scope 进程均已退出、socket 无监听，再清理配置指定的运行文件；保留 SQLite 数据库。
Guard 没有 socket 时查看 \`journalctl -u censorguardd -u agentcensord -n 30\`，确认未被旧统一服务反复启停。

Guard 的 DSH 策略示例安装在 /usr/share/doc/censorguard/policy.dsh-default.yaml。
DSH 插件另行安装；普通用户连接服务前需由管理员授予 socket 访问和 FS mounter 权限。

## 接入 DSH（官方 npm 方式）

先安装 Node.js >=24.9 和 pnpm 11.28.5，将四个 DSH 插件包及 SHA256SUMS 单独下载到本目录下的 dist/dsh/。
本包已包含 DSH 接入脚本，不需要 AgentCensor 源码仓库。以下命令在本解压目录执行：

\`\`\`bash
export DSH_HOME="\$HOME/.dsh-agentcensor"
plugin_dir="\$PWD/dist/dsh"
(cd "\$plugin_dir" && sha256sum -c SHA256SUMS)
sudo /usr/bin/censorguardctl policy apply --policy censorguard-dsh-default \\
  --file /usr/share/doc/censorguard/policy.dsh-default.yaml
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile web add --ignore-scripts "\$plugin_dir/"*.tgz
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless add \\
  "\$plugin_dir/censorscope-dsh-0.1.8.tgz" \\
  "\$plugin_dir/dsh-censorprivacy-0.3.2.tgz" \\
  "\$plugin_dir/censorfs-deepseek-harness-0.2.3.tgz"
source scripts/dsh-env.sh
npx @deepseek-ai/dsh@0.2.2-rc.1 web
\`\`\`

以后在本目录运行 \`export DSH_HOME="\$HOME/.dsh-agentcensor"\`，再执行 \`./agentcensor dsh web\`。
也可用 \`./agentcensor dsh dist/dsh\` 一次完成插件安装和 Web 启动。
\`pnpm dsh\` 只用于已构建的 deepseek-harness 源码根目录，不能在本解压目录运行。
DSH 源码安装步骤见项目 README 的第四步。
EOF
archive=AgentCensor-0.1.0.tgz
tar -C "$work" -czf "$work/$archive" AgentCensor-0.1.0
mv "$work/$archive" "$output/$archive"
(cd "$output" && sha256sum "$archive" > "$archive.sha256")
printf '已生成 %s（Linux %s，glibc >=%s）\n' "$output/$archive" "$arch" "$glibc_min"
