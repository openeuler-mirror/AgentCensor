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
export PATH="/usr/local/bin:\$PATH"
sudo censorscoped init
sudo censorscoped status
# stopped 时运行 sudo censorscoped start
sudo censorscopectl doctor
sudo systemctl start censorguardd
sudo censorguardctl doctor
censorprivacy init --upstream https://api.deepseek.com --model-id deepseek-flash
censorprivacy start
sudo bash scripts/start-fs.sh
bash scripts/demo-two-branch-isolation.sh
\`\`\`

Scope 显示 stale PID 时，先确认旧 supervisor 与 Scope 进程均已退出、socket 无监听，再清理配置指定的运行文件；保留 SQLite 数据库。
Guard 没有 socket 时查看 \`journalctl -u censorguardd -u agentcensord -n 30\`，确认未被旧统一服务反复启停。
Privacy 的配置与启动使用将要运行 DSH 的普通用户。若 sudo 找不到命令，检查 secure_path 是否包含 /usr/local/bin。
command -v censorprivacy 应显示 /usr/local/bin/censorprivacy。新开终端后也需优先设置 PATH 并执行 hash -r；若管理命令不存在，用 type -a censorprivacy 检查是否命中 ~/.local/bin 中的旧程序，或直接执行 /usr/local/bin/censorprivacy help managed 核对。

Guard 的 DSH 策略示例安装在 /usr/share/doc/censorguard/policy.dsh-default.yaml。
DSH 插件另行安装；普通用户连接服务前需由管理员授予 socket 访问和 FS mounter 权限。

关闭 DSH Web 时按 Ctrl+C，只停止 Web 和会话 worker；四个本机服务独立运行。体验结束后分别关闭：

\`\`\`bash
sudo censorscoped stop
sudo systemctl stop censorguardd
censorprivacy stop
sudo systemctl stop censorfsd
\`\`\`

## 接入 DSH（官方 npm 方式）

先安装 Node.js >=24.9 和 pnpm 11.28.5。本包已包含 DSH 接入脚本，不需要 AgentCensor 源码仓库；四个插件包及 SHA256SUMS 需要单独下载。

在本解压目录执行，将 /path/to/dsh 替换为存放四个插件包和 SHA256SUMS 的绝对路径。以下命令在同一终端继续执行：

\`\`\`bash
agentcensor_dir="\$PWD"
plugin_dir="/path/to/dsh"
(cd "\$plugin_dir" && sha256sum -c SHA256SUMS)
export DSH_HOME="\$HOME/.dsh-agentcensor"
sudo censorguardctl policy apply --policy censorguard-dsh-default \\
  --file /usr/share/doc/censorguard/policy.dsh-default.yaml
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile web add --ignore-scripts "\$plugin_dir/"*.tgz
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless add \\
  "\$plugin_dir/censorscope-dsh-0.1.8.tgz" \\
  "\$plugin_dir/censorprivacy-dsh-0.3.2.tgz" \\
  "\$plugin_dir/censorfs-dsh-0.2.3.tgz"
source "\$agentcensor_dir/scripts/dsh-env.sh"
npx @deepseek-ai/dsh@0.2.2-rc.1 web
\`\`\`

也可先执行 \`npx @deepseek-ai/dsh@0.2.2-rc.1 web\`，在左侧“插件 → 添加插件”中逐个填写 plugin_dir 目录中四个 .tgz 包的绝对路径，安装后点击“立即启用”。
Web 页面只管理 web profile；仍需执行上面的 headless 安装命令，随后按 Ctrl+C 关闭首次打开的 Web，加载 scripts/dsh-env.sh 并重新启动。
无论采用哪种安装方式，都可在“插件 → 已安装插件”中开关插件。会话中的四个组件页签依次为“观测、安全、隐私、回滚”。
更新本机安装包或替换磁盘上的 .tgz 不会自动更新已安装的 DSH 插件。先关闭 DSH，卸载旧插件，再按上面的命令安装 web/headless；包名和版本号未变时重复 add 仍可能使用缓存。Web 页面也可先卸载再安装并启用，最后重启 DSH 并刷新浏览器。
使用 npm 入口卸载本包四个组件插件并清理未引用缓存时，在同一 DSH_HOME 下执行：

\`\`\`bash
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile web remove \\
  @censorfs/deepseek-harness @censorguard/dsh censorscope-dsh dsh-censorprivacy
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless remove \\
  @censorfs/deepseek-harness censorscope-dsh dsh-censorprivacy
pnpm store prune
\`\`\`

插件保存在 DSH_HOME/profiles/，与 DSH 源码目录分开；卸载不删除会话和凭据。缓存清理后，重新安装缺失的依赖可能需要联网。
以后在本目录设置相同的 DSH_HOME，执行 \`source scripts/dsh-env.sh\` 和 \`npx @deepseek-ai/dsh@0.2.2-rc.1 web\`。
\`pnpm dsh\` 只用于已构建的 deepseek-harness 源码根目录，不能在本解压目录运行。
DSH 源码安装步骤见项目 README 的第四步。
EOF
archive=AgentCensor-0.1.0.tgz
tar -C "$work" -czf "$work/$archive" AgentCensor-0.1.0
mv "$work/$archive" "$output/$archive"
(cd "$output" && sha256sum "$archive" > "$archive.sha256")
printf '已生成 %s（Linux %s，glibc >=%s）\n' "$output/$archive" "$arch" "$glibc_min"
