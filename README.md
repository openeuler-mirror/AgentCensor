<a id="agentcensor"></a>

<h1 align="center">AgentCensor</h1>

<p align="center"><strong>观测每一步，掌控每次执行。</strong></p>

<p align="center">
  面向 Linux 的 AI Agent 运行防护与观测组件<br/>
  进程观测 · 安全拦截 · 隐私保护 · 文件回滚
</p>

<p align="center">
  <a href="#quick-start"><img src="https://img.shields.io/badge/Platform-Linux-2563eb?style=flat-square&amp;logo=linux&amp;logoColor=white" alt="Platform: Linux"/></a>
  <a href="#components"><img src="https://img.shields.io/badge/Core-Rust-334155?style=flat-square&amp;logo=rust&amp;logoColor=white" alt="Core: Rust"/></a>
  <a href="#dsh-setup"><img src="https://img.shields.io/badge/DSH-0.2.2--rc.1-0f766e?style=flat-square" alt="DSH: 0.2.2-rc.1"/></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MulanPSL--2.0-526071?style=flat-square" alt="License: MulanPSL-2.0"/></a>
</p>

<p align="center">
  <a href="#quick-start"><strong>快速开始</strong></a> &nbsp;·&nbsp;
  <a href="#components">组件总览</a> &nbsp;·&nbsp;
  <a href="#dsh-setup">接入 DSH Web</a> &nbsp;·&nbsp;
  <a href="#documentation">开发文档</a>
</p>

<p align="center">
  四个组件独立部署，通过 DeepSeek Harness（DSH）Web 统一体验。<br/>
  从 Agent 的工具调用，到进程访问、模型交互与文件修改。
</p>

<a id="components"></a>
<a id="组件总览"></a>

<h2 align="center">组件总览</h2>

<table>
  <tr>
    <td width="25%" align="center" valign="top">
      <sub>01 · OBSERVE</sub>
      <h3><a href="CensorScope/README.md">CensorScope</a></h3>
      <p><strong>旁路观测</strong></p>
      <p>跟踪进程树与系统事件<br/>将工具调用关联到会话，支持查询与导出。</p>
    </td>
    <td width="25%" align="center" valign="top">
      <sub>02 · GUARD</sub>
      <h3><a href="CensorGuard/README.md">CensorGuard</a></h3>
      <p><strong>安全拦截</strong></p>
      <p>约束文件、程序与网络访问<br/>为 Agent 进程树执行策略，记录拦截结果。</p>
    </td>
    <td width="25%" align="center" valign="top">
      <sub>03 · PRIVACY</sub>
      <h3><a href="CensorPrivate/README.md">CensorPrivacy</a></h3>
      <p><strong>隐私保护</strong></p>
      <p>在本机检测并遮蔽敏感文本<br/>通过隐私网关连接上游模型。</p>
    </td>
    <td width="25%" align="center" valign="top">
      <sub>04 · ROLLBACK</sub>
      <h3><a href="CensorFs/README.md">CensorFS</a></h3>
      <p><strong>文件回滚</strong></p>
      <p>为工作区创建隔离分支<br/>比较、采用或放弃文件修改，回滚到已有版本。</p>
    </td>
  </tr>
</table>

<p align="center">
  <a href="CensorPivot/README.md"><strong>CensorPivot · 编排组件</strong></a><br/>
  组合 CensorFS、CensorGuard 与 CensorScope，用于批次任务编排。
</p>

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

包内包含四组件程序、Guard BPF 对象、Privacy 模型、ONNX Runtime 和 DSH 接入脚本，支持相同的组件选项。当前包适用于 Linux x86_64、glibc ≥2.38，无需 Rust、Python 或模型导出。安装后可留在解压目录继续，不需要 AgentCensor 源码仓库；第四步的插件包需单独下载。

源码和二进制包使用相同的运行权限：安装系统文件和启动特权服务需要 root/sudo；服务准备并授权完成后，使用普通用户安装 DSH 插件、启动 DSH Web。Privacy 网关也由该普通用户配置和启动。

### 启动本机服务

以下命令由日常使用 DSH 的开发用户在仓库根目录或 `AgentCensor-0.1.0` 二进制解压目录执行，需要特权的命令带 `sudo`。只启动已安装的组件，后台服务在关闭 DSH 后仍会继续运行，体验结束时可按各节命令停止。

在当前终端优先使用本次安装的程序：

```bash
export PATH="/usr/local/bin:$PATH"
```

若 `sudo` 提示找不到命令，检查其 `secure_path` 是否包含 `/usr/local/bin`，也可临时使用安装日志中的绝对路径。

本节使用独立部署。已有 `agentcensord` 管理的组件应复用现有实例；从旧 Pivot 统一服务切换的步骤见后面的[本机启动与验证](#本机启动与验证)，避免重复启动。

#### CensorScope · 旁路观测

初始化配置并查看状态：

```bash
sudo censorscoped init
sudo censorscoped status
```

仅在状态为 `stopped` 时启动；显示 `running` 时复用现有实例：

```bash
sudo censorscoped start
sudo censorscopectl doctor
```

关闭：

```bash
sudo censorscoped stop
```

#### CensorGuard · 安全拦截

启动服务，检查就绪状态，并发布 DSH 使用的策略组：

```bash
sudo systemctl start censorguardd
sudo censorguardctl doctor
sudo censorguardctl policy apply --policy censorguard-dsh-default \
  --file /usr/share/doc/censorguard/policy.dsh-default.yaml
```

关闭：

```bash
sudo systemctl stop censorguardd
```

#### CensorPrivacy · 隐私保护

使用将要运行 DSH 的普通用户配置上游模型和 Key，启动自己的网关：

```bash
censorprivacy init --upstream https://api.deepseek.com --model-id deepseek-flash
censorprivacy start
censorprivacy check
```

模型 Key 按 `init` 提示输入，配置和凭据保存在当前用户目录。关闭：

```bash
censorprivacy stop
```

#### CensorFS · 文件回滚

源码安装时，在仓库根目录启动本地服务；首次运行会初始化空的 `main` 分支：

```bash
sudo bash CensorFs/scripts/start-local.sh
```

二进制包用户在解压目录执行 `sudo bash scripts/start-fs.sh`。关闭：

```bash
sudo systemctl stop censorfsd
```

#### 授权普通用户访问服务

默认安装四组件时，将当前开发用户加入 Guard 和 FS 的服务组，然后重新登录：

```bash
sudo usermod -aG censorguard,censorfs "$USER"
```

按需安装时只添加对应组件的组。Scope 默认允许普通用户连接，并按进程身份限制其管理范围。

FS 的隔离执行还需要调用特权挂载助手。由管理员为可信开发用户配置授权：

```bash
sudo visudo -f /etc/sudoers.d/agentcensor-dsh
```

写入以下规则，将 `alice` 换成实际运行 DSH 的开发用户名：

```sudoers
alice ALL=(root) NOPASSWD: /usr/libexec/censorfs/censorfs-mounter
```

此后 DSH Web 使用普通用户运行，挂载时由助手按授权提权。完成以上准备后进入第四步；不使用 DSH 时可直接查看后面的[本机启动与验证](#本机启动与验证)。

<a id="deepseek-harness"></a>
<a id="dsh-setup"></a>
<a id="安装-deepseek-harness"></a>
<a id="在-dsh-web-中使用组件"></a>
<a id="3-一次安装四个组件的插件"></a>

### 4. 接入 DSH

准备 Node.js ≥24.9 和 pnpm 11.28.5，以前面已授权的普通用户操作。下面三种方式任选一种：方式一、二使用官方命令安装插件，方式三在 Web 中可视化添加。各节命令均从 AgentCensor 仓库根目录或 `AgentCensor-0.1.0` 二进制解压目录开始。

先准备以下四个插件包与 [SHA256SUMS](dist/dsh/SHA256SUMS)，共五个文件。本机二进制包不包含这些文件，需要单独下载；其中 `SHA256SUMS` 用于检查四个插件包是否完整。

| 组件 | 插件包 |
| --- | --- |
| CensorScope | [censorscope-dsh-0.1.8.tgz](dist/dsh/censorscope-dsh-0.1.8.tgz) |
| CensorGuard | [censorguard-dsh-0.5.0.tgz](dist/dsh/censorguard-dsh-0.5.0.tgz) |
| CensorPrivacy | [censorprivacy-dsh-0.3.2.tgz](dist/dsh/censorprivacy-dsh-0.3.2.tgz) |
| CensorFS | [censorfs-dsh-0.2.3.tgz](dist/dsh/censorfs-dsh-0.2.3.tgz) |

在 AgentCensor 仓库根目录或二进制解压目录执行，将 `/path/to/dsh` 替换为存放四个插件包和 `SHA256SUMS` 的绝对路径。以下变量在同一终端沿用：

```bash
agentcensor_dir="$PWD"
plugin_dir="/path/to/dsh"
(cd "$plugin_dir" && sha256sum -c SHA256SUMS)
```

安装步骤同时配置 `web` 页面和 `headless` 执行端，四组件显示在同一个 Web 中。前两种方式的 Web 安装命令保留 `--ignore-scripts`，避免 Guard 依赖的可选安装脚本被 pnpm 11 拦截。`scripts/dsh-env.sh` 加载已配置的 Privacy 网关和 FS 运行环境，FS 默认使用实验性的 Namespace Runner；策略改向与嵌套 Agent 需使用组件指南中的完整 FUSE child 模式。

无论采用哪种安装方式，都可在 DSH 左侧「插件」页面的「已安装插件」区域，通过开关启用或停用插件；进入插件详情还可管理其中的组件。页面开关管理当前 `web` profile，本机后台服务需按前面的关闭命令停止。

#### 方式一：从 DSH 源码运行（推荐）

安装 DSH：按 [DSH 官方源码运行说明](https://github.com/deepseek-ai/deepseek-harness#run-from-source)构建，从 AgentCensor 仓库根目录或二进制解压目录执行：

```bash
cd ..
git clone --branch dsh-v0.2.2-rc.1 https://github.com/deepseek-ai/deepseek-harness.git
cd deepseek-harness
pnpm install
pnpm run build
```

安装插件并启动：在同一终端、上一步进入的 `deepseek-harness` 源码根目录中继续执行。`pnpm dsh` 调用该目录的脚本，在 AgentCensor 目录执行会提示 `Command "dsh" not found`。

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
pnpm dsh plugin --profile web add --ignore-scripts "$plugin_dir/"*.tgz
pnpm dsh plugin --profile headless add \
  "$plugin_dir/censorscope-dsh-0.1.8.tgz" \
  "$plugin_dir/censorprivacy-dsh-0.3.2.tgz" \
  "$plugin_dir/censorfs-dsh-0.2.3.tgz"
source "$agentcensor_dir/scripts/dsh-env.sh"
pnpm dsh web
```

以后从 AgentCensor 仓库根目录或二进制解压目录开始，加载环境并切换到旁边的 DSH 源码目录启动：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
source scripts/dsh-env.sh
cd ../deepseek-harness
pnpm dsh web
```

#### 方式二：通过官方 npm 包运行

使用 [DSH 官方 npm 入口](https://github.com/deepseek-ai/deepseek-harness#run-from-npm)，在 AgentCensor 仓库根目录或二进制解压目录执行，不需要切换到 DSH 源码目录：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile web add --ignore-scripts "$plugin_dir/"*.tgz
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless add \
  "$plugin_dir/censorscope-dsh-0.1.8.tgz" \
  "$plugin_dir/censorprivacy-dsh-0.3.2.tgz" \
  "$plugin_dir/censorfs-dsh-0.2.3.tgz"
source "$agentcensor_dir/scripts/dsh-env.sh"
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

以后在 AgentCensor 仓库根目录或二进制解压目录启动：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
source scripts/dsh-env.sh
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

#### 方式三：在 DSH Web 中可视化添加插件

使用[官方 npm 入口](https://github.com/deepseek-ai/deepseek-harness#run-from-npm)先打开 Web，在 AgentCensor 仓库根目录或二进制解压目录执行：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

在浏览器中完成以下操作：

1. 打开左侧「插件」，点击「添加插件」。
2. 输入 DSH 所在主机上 `.tgz` 包的绝对路径，例如 `/home/alice/downloads/dsh/censorscope-dsh-0.1.8.tgz`，点击「安装」。路径来自前面设置的 `plugin_dir`，插件包需放在当前普通用户可读取的目录中。
3. 安装完成后点击「立即启用」。若提示依赖安装脚本审批，确认可信依赖后按界面提示重试。
4. 对上表的四个包逐一执行，确认它们在「已安装插件」中均已启用。通过 SSH 使用时，输入的是服务器路径。

Web 页面管理的是 `web` profile。Scope 的后台 Agent 运行在 `headless`，还需安装相同的 Scope、Privacy 和 FS 包；Guard 由父 DSH 进程树统一保护。在启动终端按 `Ctrl+C` 关闭第一次打开的 Web，再执行：

```bash
npx @deepseek-ai/dsh@0.2.2-rc.1 plugin --profile headless add \
  "$plugin_dir/censorscope-dsh-0.1.8.tgz" \
  "$plugin_dir/censorprivacy-dsh-0.3.2.tgz" \
  "$plugin_dir/censorfs-dsh-0.2.3.tgz"
source "$agentcensor_dir/scripts/dsh-env.sh"
npx @deepseek-ai/dsh@0.2.2-rc.1 web
```

以后在同一目录使用同一个 `DSH_HOME`，执行 `source scripts/dsh-env.sh` 和上面的 Web 启动命令即可。关闭 Web 时按 `Ctrl+C`，本机服务按前面的关闭命令分别停止。

### 在 Web 中体验

打开终端打印的完整网址，默认端口为 `3080`；远程主机可加 `--no-open`。完成插件安装后新建会话：

- **旁路观测**：让 Agent 读取测试工作区文件，在「观测」查看工具调用和事件。
- **安全拦截**：在「安全策略」确认 `protected`，在「安全」查看拒绝记录。默认仅展示 DENY；切换 ALLOW 或全部结果时会提示事件量和订阅队列丢失风险。
- **隐私保护**：选择 `CensorPrivacy / <已配置模型>`，在「隐私」查看原文和遮蔽结果。
- **文件回滚**：输入 `/censorfs-doctor`，再执行 `/explore 2 在各自分支创建 plan.txt`，在「回滚」预览、采用或放弃候选。

<a id="本机启动与验证"></a>

<details>
<summary><strong>本机启动与验证（点击展开）</strong></summary>

各组件也可独立使用。完成前面的服务启动后，在仓库根目录执行以下 CLI 验证，不需要 DSH；二进制包用户在解压目录执行，FS 演示脚本路径见下方说明。

若机器曾部署 Pivot 统一服务，先执行 `sudo systemctl status agentcensord --no-pager`。统一服务与前面的独立部署二选一；明确改用独立部署时，先停止并取消旧服务的开机启动：

```bash
sudo systemctl disable --now censorpivot.service agentcensord.service
```

统一服务若在重启循环中，不要继续单独启动组件，先查看 `journalctl -u agentcensord -n 50`。旧配置可能仍引用 `/usr/sbin/censorscoped`，本次统一安装使用 `/usr/local/bin/censorscoped`，勿混用不同版本。若已有独立 FS 同时运行，停止旧统一服务后需执行 `sudo systemctl restart censorfsd` 恢复可能被清理的共享 socket，再按前面的 FS 启动脚本等待就绪。

#### CensorScope · 旁路观测

检查服务并跟踪当前 shell：

```bash
sudo censorscopectl doctor
sudo censorscopectl track-add --root-pid "$$" --name first-run
cat /etc/os-release
sudo censorscopectl trace-list
```

`storage_ready=true` 表示存储就绪。只有 `procfs` 时可跟踪进程，文件事件需要 `ebpf`。

若状态为 `stale`，先确认旧 supervisor 已停止且无 Scope 进程、socket 监听，再清理残留并启动。具体检查与命令见 [Scope 启动故障排查](docs/zh/user_guide/deployment_guide/deployment.md#censorscope-stale-pid-或-query-is-not-read-only)。

#### CensorGuard · 安全拦截

检查就绪状态，再验证一条允许命令和一条拒绝命令：

```bash
sudo censorguardctl doctor
policy_file=$(mktemp)
printf '%s\n' 'rules:' '  - exec deny+audit /usr/bin/echo blocked' > "$policy_file"
sudo censorguardctl policy apply --policy first-run --file "$policy_file"
sudo censorguardctl bind --domain first-run --policy first-run
sudo censorguardctl spawn --domain first-run -- /usr/bin/echo allowed
sudo censorguardctl spawn --domain first-run -- /usr/bin/echo blocked
```

第一条输出 `allowed`，第二条应被拒绝。若没有 socket，查看 `sudo journalctl -u censorguardd -u agentcensord -n 30 --no-pager`。提示由 `agentcensord` 管理时，按本节开头选择部署方式；旧版 unit 若因 `/run/censorguard` 缺失而跳过启动，先执行 `sudo systemd-tmpfiles --create /usr/lib/tmpfiles.d/censorguard.conf` 再启动。

#### CensorPrivacy · 隐私保护

以启动网关的同一普通用户检查状态：

```bash
censorprivacy check
```

打开启动日志中的网关网址即可使用隐私检测页面。`check` 不调用上游。

#### CensorFS · 文件回滚

查看运行实例：

```bash
sudo censorfs --socket /run/censorfs/control.sock info
sudo censorfs --socket /run/censorfs/control.sock branch-list
```

再用临时实例体验两个分支的隔离写入和提交，结束时应输出 `PASS`。源码安装，在仓库根目录执行：

```bash
bash CensorFs/scripts/demo-two-branch-isolation.sh
```

二进制安装，在解压目录执行：

```bash
bash scripts/demo-two-branch-isolation.sh
```

体验结束时，按前面的组件关闭命令停止服务。

</details>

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
