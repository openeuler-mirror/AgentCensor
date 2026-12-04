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
install -m644 "$root/scripts/"{install-binary.sh,install-native.sh} "$bundle/scripts/"
install -m644 "$root/CensorFs/scripts/start-local.sh" "$bundle/scripts/start-fs.sh"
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
\`\`\`

Guard 的 DSH 策略示例安装在 /usr/share/doc/censorguard/policy.dsh-default.yaml。
DSH 插件另行安装；普通用户连接服务前需由管理员授予 socket 访问和 FS mounter 权限。
完整步骤见源码仓库 README 和各组件指南。
EOF
archive=AgentCensor-0.1.0.tgz
tar -C "$work" -czf "$work/$archive" AgentCensor-0.1.0
mv "$work/$archive" "$output/$archive"
(cd "$output" && sha256sum "$archive" > "$archive.sha256")
printf '已生成 %s（Linux %s，glibc >=%s）\n' "$output/$archive" "$arch" "$glibc_min"
