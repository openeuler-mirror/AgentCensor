# AgentCensor

AgentCensor 为 Linux 上的 AI Agent 提供文件隔离、进程访问控制、模型数据隐私保护和运行观测。DeepSeek Harness（DSH）Web 是使用这些组件的主要会话入口。各组件也支持独立部署。

<a id="components"></a>

## 组件总览

| 组件 | 定义 | 用途 |
| --- | --- | --- |
| [CensorScope](CensorScope/README.md) | 旁路观测 | 跟踪进程树，将工具调用和系统事件关联到会话，支持查询与导出。 |
| [CensorGuard](CensorGuard/README.md) | 安全拦截 | 对进程树执行文件访问、程序执行和网络访问策略，记录拦截结果。 |
| [CensorPrivacy](CensorPrivate/README.md) | 隐私保护 | 在本机检测并遮蔽敏感文本，通过隐私网关连接上游模型。 |
| [CensorFS](CensorFs/README.md) | 文件回滚 | 为同一工作区创建隔离分支，比较、提交或放弃 Agent 的文件修改，也可回滚到已有版本。 |
| [CensorPivot](CensorPivot/README.md) | 编排组件 | 将 CensorFS、CensorGuard 和 CensorScope 组合用于批次任务。 |

<a id="quick-start"></a>

## 快速开始

### 1. 获取仓库

```bash
git clone https://gitcode.com/openeuler/AgentCensor.git
cd AgentCensor
```

### 2. 准备环境依赖

使用带 systemd 的 Linux 主机和具有 sudo 权限的开发用户。源码安装先准备构建依赖：

```bash
./agentcensor deps
```

使用二进制包时，在解压目录执行同名命令，只安装运行依赖。Guard 需要 BPF LSM/BTF，Scope 文件观测需要 eBPF/tracefs，FS 需要 FUSE 和本地 ext4/XFS。详细要求见部署指南。小内存主机可设置 `export CARGO_BUILD_JOBS=1`，依次进行编译、模型导出和浏览器体验。

<a id="源码安装"></a>
<a id="本地部署"></a>

### 3. 安装本机组件

#### 从源码安装

在仓库根目录执行，默认安装 Scope、Guard、Privacy 和 FS：

```bash
./agentcensor install
```

按需组合 `--scope`、`--guard`、`--private`、`--fs`，例如：

```bash
./agentcensor install --guard --scope
./agentcensor install --private
```

`--private` 兼容旧参数 `--privacy`。脚本在安装系统文件时通过 sudo 提权。

#### 使用二进制包

下载 [AgentCensor-0.1.0.tgz](dist/AgentCensor-0.1.0.tgz) 和 [校验文件](dist/AgentCensor-0.1.0.tgz.sha256)，在文件所在目录执行：

```bash
sha256sum -c AgentCensor-0.1.0.tgz.sha256
tar -xzf AgentCensor-0.1.0.tgz
cd AgentCensor-0.1.0
./agentcensor deps
./agentcensor install
```

包内包含四组件程序、Guard BPF 对象、Privacy 模型和 ONNX Runtime，支持相同的组件选项。当前包适用于 Linux x86_64、glibc ≥2.38，无需 Rust、Python 或模型导出。安装后回到源码仓库继续。

源码和二进制包使用相同的运行权限：系统依赖、写入 `/usr`/`/etc`、启动 Guard/Scope 的内核采集或拦截，以及 FS 的 FUSE/namespace 挂载需要 root/sudo。二进制包省去的是编译与模型导出。管理员先部署服务并授权 DSH 用户访问 socket、按需执行 FS mounter；之后用该普通用户安装插件、启动 DSH 和 Privacy 网关。`dsh plugin add` 不会自动取得这些系统权限。二进制包内启动 FS 使用 `sudo bash scripts/start-fs.sh`，后续源码示例使用 `CensorFs/scripts/start-local.sh`。

### 本机启动与验证

想通过 Web 快速体验，可[跳到第四步：接入 DSH](#dsh-setup)，接入前需确保所选本机服务已启动并就绪。

以下命令从仓库根目录执行，各组件均可独立使用。已有 `agentcensord` 管理的服务应复用现有实例，具体命令见对应组件文档。

#### CensorScope · 旁路观测

初始化并查看状态：

```bash
sudo /usr/local/bin/censorscoped init
sudo /usr/local/bin/censorscoped status
```

仅在状态为 `stopped` 时启动：

```bash
sudo /usr/local/bin/censorscoped start
```

检查服务并跟踪当前 shell：

```bash
sudo /usr/local/bin/censorscopectl doctor
sudo /usr/local/bin/censorscopectl track-add --root-pid "$$" --name first-run
cat /etc/os-release
sudo /usr/local/bin/censorscopectl trace-list
```

`storage_ready=true` 表示存储就绪。只有 `procfs` 时可跟踪进程，文件事件需要 `ebpf`。

#### CensorGuard · 安全拦截

启动服务并等待控制面就绪：

```bash
sudo systemctl start censorguardd
sudo /usr/bin/censorguardctl doctor
```

验证一条允许命令和一条拒绝命令：

```bash
policy_file=$(mktemp)
printf '%s\n' 'rules:' '  - exec deny+audit /usr/bin/echo blocked' > "$policy_file"
sudo /usr/bin/censorguardctl policy apply --policy first-run --file "$policy_file"
sudo /usr/bin/censorguardctl bind --domain first-run --policy first-run
sudo /usr/bin/censorguardctl spawn --domain first-run -- /usr/bin/echo allowed
sudo /usr/bin/censorguardctl spawn --domain first-run -- /usr/bin/echo blocked
```

第一条输出 `allowed`，第二条应被拒绝。

#### CensorPrivacy · 隐私保护

配置上游模型和 Key，启动网关并检查本机状态：

```bash
/usr/local/bin/censorprivacy init --upstream https://api.deepseek.com --model-id deepseek-flash
/usr/local/bin/censorprivacy start
/usr/local/bin/censorprivacy check
```

打开启动日志中的网关网址即可使用隐私检测页面。`check` 不调用上游；模型 Key 按 `init` 提示输入。

#### CensorFS · 文件回滚

启动本地服务并查看实例：

```bash
sudo bash CensorFs/scripts/start-local.sh
sudo /usr/local/bin/censorfs --socket /run/censorfs/control.sock info
sudo /usr/local/bin/censorfs --socket /run/censorfs/control.sock branch-list
```

再用临时实例体验两个分支的隔离写入和提交，结束时应输出 `PASS`：

```bash
PATH="/usr/local/bin:$PATH" bash CensorFs/scripts/demo-two-branch-isolation.sh
```

<a id="deepseek-harness"></a>
<a id="dsh-setup"></a>
<a id="安装-deepseek-harness"></a>
<a id="在-dsh-web-中使用组件"></a>
<a id="3-一次安装四个组件的插件"></a>

### 4. 接入 DSH

准备 Node.js ≥24.9 和 pnpm 11.28.5，以已获本机服务访问权限的用户操作。下面三种方式任选一种，各节命令均从 AgentCensor 仓库根目录开始。

将四个插件包与 `SHA256SUMS` 放到 `dist/dsh/`：

| 组件 | 插件包 |
| --- | --- |
| CensorScope | [censorscope-dsh-0.1.8.tgz](dist/dsh/censorscope-dsh-0.1.8.tgz) |
| CensorGuard | [censorguard-dsh-0.5.0.tgz](dist/dsh/censorguard-dsh-0.5.0.tgz) |
| CensorPrivacy | [dsh-censorprivacy-0.3.2.tgz](dist/dsh/dsh-censorprivacy-0.3.2.tgz) |
| CensorFS | [censorfs-deepseek-harness-0.2.3.tgz](dist/dsh/censorfs-deepseek-harness-0.2.3.tgz) |

```bash
(cd dist/dsh && sha256sum -c SHA256SUMS)
sudo /usr/bin/censorguardctl policy apply --policy censorguard-dsh-default \
  --file /usr/share/doc/censorguard/policy.dsh-default.yaml
```

安装步骤同时配置 `web` 页面和 `headless` 执行端，四组件显示在同一个 Web 中。Guard 依赖的可选安装脚本会被 pnpm 11 拦截，因此 Web 安装命令保留 `--ignore-scripts`。 FS 的封装环境默认启用实验性的 Namespace Runner；策略改向与嵌套 Agent 需使用组件指南中的完整 FUSE child 模式。

#### 方式一：从 DSH 源码运行（推荐）

安装 DSH：按 [DSH 官方源码运行说明](https://github.com/deepseek-ai/deepseek-harness#run-from-source)构建，从 AgentCensor 仓库根目录执行：

```bash
agentcensor_repo="$PWD"
cd ..
git clone --branch dsh-v0.2.2-rc.1 https://github.com/deepseek-ai/deepseek-harness.git
cd deepseek-harness
pnpm install
pnpm run build
```

安装插件并启动：在同一终端、DSH 源码目录中继续执行：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
plugin_dir="$agentcensor_repo/dist/dsh"
pnpm dsh plugin --profile web add --ignore-scripts "$plugin_dir/"*.tgz
pnpm dsh plugin --profile headless add \
  "$plugin_dir/censorscope-dsh-0.1.8.tgz" \
  "$plugin_dir/dsh-censorprivacy-0.3.2.tgz" \
  "$plugin_dir/censorfs-deepseek-harness-0.2.3.tgz"
source "$agentcensor_repo/scripts/dsh-env.sh"
pnpm dsh web
```

以后在 DSH 源码目录启动，先加载环境，再运行 Web：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
source ../AgentCensor/scripts/dsh-env.sh
pnpm dsh web
```

#### 方式二：通过官方 npm 包运行

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
plugin_dir="$PWD/dist/dsh"
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile web add --ignore-scripts "$plugin_dir/"*.tgz
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless add \
  "$plugin_dir/censorscope-dsh-0.1.8.tgz" \
  "$plugin_dir/dsh-censorprivacy-0.3.2.tgz" \
  "$plugin_dir/censorfs-deepseek-harness-0.2.3.tgz"
source scripts/dsh-env.sh
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

以后在 AgentCensor 仓库根目录启动：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
source scripts/dsh-env.sh
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

#### 方式三：使用 AgentCensor 封装脚本

脚本准备 npm 版 DSH 和 pnpm、安装插件、加载运行环境并打开 Web：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
./agentcensor dsh dist/dsh
```

以后启动：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
./agentcensor dsh web
```

按需安装可附加组件参数，例如 `./agentcensor dsh dist/dsh --guard --scope`。

### 在 Web 中体验

打开终端打印的完整网址，默认端口为 `3080`；远程主机可加 `--no-open`。完成插件安装后新建会话：

- **旁路观测**：让 Agent 读取测试工作区文件，在「CensorScope」查看工具调用和事件。
- **安全拦截**：在「安全策略」确认 `protected`，在「安全拦截审计」查看拒绝记录。
- **隐私保护**：选择 `CensorPrivacy / <已配置模型>`，在「隐私」查看原文和遮蔽结果。
- **文件回滚**：输入 `/censorfs-doctor`，再执行 `/explore 2 在各自分支创建 plan.txt`，在「Worlds」预览、采用或放弃候选。

<a id="documentation"></a>

## 更多文档

各组件的配置、命令和示例见上方组件 README。

- [本机部署与故障排查](docs/zh/user_guide/deployment_guide/deployment.md)
- [DSH profile、用户权限与插件升级](docs/zh/user_guide/deepseek_harness_guide/integration.md)

## 许可证

本项目采用木兰宽松许可证第 2 版。[MulanPSL-2.0](LICENSE)

<a id="acknowledgements"></a>

## 致谢

感谢 AcTrail 项目及其作者在进程树追踪、运行观测和事件生命周期管理方面提供的设计启发。感谢 Rust、Linux、eBPF、FUSE、systemd、SQLite 和 DeepSeek Harness 社区。
