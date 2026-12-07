# CensorScope

CensorScope 是被动式主机可观测性系统（version 0.1.1）：通过 procfs、eBPF tracepoint 与运行时动态 uprobe 采集进程、文件、网络、IPC、stdio 与应用负载观测，并把观测投影为可查询事件、负载分段与语义动作，落库 SQLite 供只读消费。

daemon 负责采集和数据库写入，其它程序通过文档化的只读视图或导出命令读取数据。

## 特性

- **采集等级（--level）**：能力集合按等级 L1/L2/L3 选择，默认 L1；等级通过启动参数设置。
- **TLS 明文被动采集**：运行时 uprobe 捕获 HTTPS 明文并按块落库（`payload_segments`），支持丢失审计重建；磁盘保留与容量需由部署者管理。
- **Tool Call 级调用归因(需插件配合)**：从进程环境识别会话与工具调用，事件可精确归属到会话/调用。
- **dsh 集成**：仓库自带三个 dsh 插件（host / ui / agentcensor-session-proxy），一条脚本安装。
- **只读数据面**：SQLite `*_read` 视图与 `censorscopectl export` 支持查询和导出已落库数据。

## 采集等级

能力只由 `--level` 决定；未指定时默认 **L1**。各等级其余采集参数与 operator 配置默认一致。

| 等级 | 采集内容 |
|---|---|
| `L1`（默认） | 进程基础（fork/exec/exit/signal + argv/executable）与文件基本操作（open/close/dup/read/write/路径） |
| `L2` | L1 + mmap、网络端点、TLS 明文负载 |
| `L3` | 全量：L2 + IPC（pipe/socketpair，作为审计事件输出）与命令 stdout/stderr 正文 |

## 架构

```
crates/
├── apps/            # daemon（censorscoped）+ ctl（censorscopectl）
├── adapters/        # eBPF collector、UDS 控制面
├── contracts/       # 采集器/控制面/语义动作/进程树等跨层契约
├── core/            # 配置、模型、ingest/trace/semantic/process 运行时
├── storage/         # storage 抽象 + sqlite 适配
plugins/             # dsh 插件（censorscope-host / censorscope-ui / agentcensor-session-proxy）
scripts/             # install-censorscope.sh（dsh 插件安装）
```

## 快速开始

从 AgentCensor 仓库根目录执行 `./agentcensor install --scope` 即可安装本组件。仅编译可用 `./agentcensor build --scope`。统一构建的程序位于仓库根目录的 `target/release/`。下文从组件目录手工构建时，程序位于组件自己的 `target/release/`。[统一安装说明](../README.md#源码安装)

从完整的 AgentCensor 仓库根目录开始。构建会引用同仓库的 `contracts/agentcensor-events`。使用 x86_64 或 AArch64 Linux，准备 [Rust 与 Cargo](https://www.rust-lang.org/tools/install)、支持 BPF target 的 clang、C 编译器、make、pkg-config 和 libbpf/libelf/zlib 开发包。首次 Cargo 构建需要联网。下面以 openEuler 为例：

```bash
sudo dnf install gcc make clang pkgconf-pkg-config libbpf-devel elfutils-libelf-devel zlib-devel jq
cd CensorScope
rustup toolchain install 1.96.0 --profile minimal
cargo build --release --locked -p daemon -p ctl
```

### 启动并跟踪一次文件读取

本地跟踪使用 daemon 和 CLI。要在浏览器中关联 DSH 工具调用，请完成本节后再安装 [DSH 插件](#dsh-集成)。

通过 AgentCensor 安装后，在同一 Bash 终端执行：

```bash
sudo /usr/local/bin/censorscoped init
sudo /usr/local/bin/censorscoped status
```

`init` 会保留已有的 `/etc/censorscope/censorscoped.conf`。状态为 `stopped` 时，运行 `sudo /usr/local/bin/censorscoped start`（默认 L1，后台运行）。状态为 `running` 或 `start` 提示 `already running pid=...` 时，直接检查现有实例。若显示 `stale` 或连接失败，先核对日志与配置。[Scope 故障排查](../docs/zh/user_guide/deployment_guide/deployment.md#5-状态检查和停止)；[stale PID 与旧版本数据库错误](../docs/zh/user_guide/deployment_guide/deployment.md#censorscope-stale-pid-或-query-is-not-read-only)。

确认 `storage_ready=true` 后再执行 `track-add`。`doctor` 属于客户端 `censorscopectl`。使用绝对路径可避开 `/usr/bin` 或 `/usr/sbin` 中残留的版本；手工构建时，将程序路径改为实际构建的两个文件。完整 eBPF 事件需要管理员权限、内核 BTF 和可用的 tracefs。`doctor` 的 `collectors` 会列出实际采集器。

```bash
ctl=/usr/local/bin/censorscopectl
sudo "$ctl" doctor
sudo "$ctl" track-add --root-pid "$$" --name first-run
sudo "$ctl" trace-list
```

若 `doctor` 列出 `ebpf`，但 `track-add` 报 `load_bpf`，请查看返回的内核 verifier 日志。若要先验证进程快照，可在自己的测试实例配置中将 `[ebpf]` 下的 `enabled` 改为 `"false"`，运行 `sudo /usr/local/bin/censorscoped restart`，再重试 `doctor`、`track-add` 和 `trace-list`。预期看到 `collectors=procfs storage_ready=true` 和当前 shell 的 trace。重新测试内核事件时恢复 `"auto"` 并重启。

确认 `storage_ready=true`，列表中出现当前 shell 的 PID 和 `first-run` 后，执行带会话标记的子进程。默认 snapshot 导出需要 trace ID、session ID 和输出路径：

```bash
trace_id=$(sudo "$ctl" --json trace-list | jq -er --argjson pid "$$" '.traces[] | select(.root_pid == $pid and .display_name == "first-run") | .trace_id')
CENSORSCOPE_SESSION_ID=first-read /usr/bin/cat /etc/os-release >/dev/null
sudo "$ctl" export --trace-id "$trace_id" --session-id first-read --out-path "$PWD/trace.json"
jq '.events | length' trace.json
```

启用 eBPF 时可在 `trace.json` 中查看该会话的事件。若刚执行完返回空列表，等待写入 SQLite 后重试导出。仅有进程快照时，以 `trace-list` 验证跟踪，文件读取需在支持 eBPF 的主机验收。结束时运行：

```bash
sudo "$ctl" track-remove --trace-id "$trace_id"
```

继续体验 DSH 时保持 daemon 运行。只体验本地跟踪时，可运行 `sudo /usr/local/bin/censorscoped stop` 停止为这次体验启动的实例。

与 CensorGuard 同时运行时，`censorscoped` 在 Guard 受管进程树外启动，以获得 eBPF 采集权限。
Guard 的管控规则对受管树内的 `bpf()` 和跨进程 ptrace 操作同样适用于 root 与 `censorguard` 组用户。
DSH host 插件 0.1.2 会显式传递自身 PID namespace，避免 ctl 子进程读取宿主
`/proc/PID/ns/pid` 时触发 ptrace 限制，需要同步重建安装 `censorscopectl`。

手动从受管 shell 观测自身时，可传入确切坐标：

```bash
pid_namespace=$(readlink /proc/self/ns/pid)
./target/release/censorscopectl track-add \
  --root-pid "$$" --root-pid-namespace "$pid_namespace"
```

显式 namespace 时，`--root-pid` 是该 namespace 中的 PID，客户端直接传递这组进程坐标。
Scope daemon 负责解析目标并校验 socket peer 的 UID、namespace 和授权。

## 配置

默认 operator 配置：`/etc/censorscope/censorscoped.conf`（`censorscoped init` 生成），TOML 段：

- `[daemon]` 路径/容量/超时；`[storage]` SQLite 路径；
- `[ebpf]` map/ring/TLS 相关；`[payload]` 旧配置兼容段（原有两个限额已弃用并忽略）；`[writer]` 落盘批处理
- `[profile]` 名称标签（运行能力由 `--level` 决定）

## 会话与调用归因

被观测进程通过环境变量关联会话与工具调用，内核与用户态按以下名称识别（写进子进程环境即可生效）：

- 会话：`CENSORSCOPE_SESSION_ID`（主），`DSH_SESSION_ID`（兜底，与 `[session] env_name` 一致）
- 工具调用：`DSH_CENSORSCOPE_CALL_ID`

缺少环境变量的事件按调用 span 时间窗做唯一回补；存在多个候选时保留原始归因状态。

## dsh 集成

完成本机服务准备后，使用发布的 `censorscope-dsh-*.tgz`，从 AgentCensor 根目录运行 `./agentcensor dsh dist/dsh --scope`。这个分发包包含下面三个部分，`web` 和 `headless` 都安装同一个包，Web 启用会话代理及轨迹界面。[统一安装与四个插件包](../README.md#quick-start)

三个插件均为 dsh profile 级安装，详见 [`plugins/README.md`](plugins/README.md)：

| 包 | 作用 | 装入 profile |
|---|---|---|
| `censorscope-host` | main：单 trace track-add/复用 + `/censorscope/call` 路由；worker：注入 `DSH_CENSORSCOPE_CALL_ID` + 上报 call span | web + headless |
| `censorscope-ui` | 浏览器会话「CensorScope」Tab（工具调用级观测视图） | web |
| `agentcensor-session-proxy` | web 每会话 headless worker + `CENSORSCOPE_SESSION_ID` | web |

`agentcensor-session-proxy` 为每个 Web 会话启动独立 worker，通过进程环境中的
`CENSORSCOPE_SESSION_ID` 关联该 worker 内执行的文件读写与子进程操作。
宿主同步根会话和子代理会话事件，浏览器通过 CensorScope 轨迹页查看工具调用及观测数据。
`censorscope-ui` 的 profile patch 将轨迹入口切换为 CensorScope 页面。

保持 Scope daemon 运行，以使用 DSH 的用户执行 `/usr/local/bin/censorscopectl doctor`，确认能连接 daemon。已有 `.tgz` 时按 [README 的插件安装命令](../README.md#在-dsh-web-中使用组件) 加入 `web` 和 `headless`。需要从当前源码打包并安装时，在 AgentCensor 仓库根目录执行：

```bash
bash CensorScope/scripts/install-censorscope.sh all
dsh plugin --profile web list --depth 0
dsh plugin --profile headless list --depth 0
CENSORSCOPE_CTL=/usr/local/bin/censorscopectl dsh --profile web
```

`web` 应列出 `censorscope-host`、`censorscope-ui` 和 `agentcensor-session-proxy`，`headless` 应列出 `censorscope-host`。用终端打印的完整网址打开 Web，选一个测试工作区并发起一次实际工具调用，再在「轨迹」查看。手工构建时，将 `CENSORSCOPE_CTL` 指向实际构建的客户端。使用自定义运行目录时，DSH 用户需要有目录和 socket 的访问权限。[DSH 凭据与接入检查](../docs/zh/user_guide/deepseek_harness_guide/integration.md)

## 数据访问

daemon 独占 SQLite 写入；读取两条路径：

- **只读 SQL 视图**：`events_read`、`sessions_read`、`semantic_actions_read`、`semantic_action_links_read`、`semantic_action_evidence_read`、`semantic_contents_read`
- **会话快照导出**：`censorscopectl export --trace-id ID --session-id SESSION --out-path FILE`。可加 `--call-id` 筛选调用，`--full` 包含 payload 十六进制，默认 lite。

## 开发与测试

```bash
cargo check --locked -p daemon -p ctl --all-targets
cargo test --locked -p daemon -p ctl -p ebpf_collector --lib --bins
node --check plugins/*/lib/*.mjs plugins/censorscope-ui/lib/client.js   # 插件语法
```

真实 eBPF 内核测试（普通用户执行，脚本会通过 sudo 运行特权测试）：

```bash
./scripts/test-ebpf.sh                   # 全部特权测试，串行运行
./scripts/test-ebpf.sh --case verifier   # 内核 verifier 与探针挂载
./scripts/test-ebpf.sh --case workload   # 真实文件、网络、IPC 等事件
./scripts/test-ebpf.sh --case exec       # exec 后 session/call 标签更新
./scripts/test-ebpf.sh --build-only      # 只编译，不提权
```

需要 Linux、内核 BTF 和可写 tracefs；未挂载时先执行
`sudo mount -t tracefs tracefs /sys/kernel/tracing`。请在 CensorGuard 受管进程树外运行。
脚本自动定位 Cargo 产物、检查所选测试存在，并保留编译、环境检查和测试日志。
`--case exec` 需要包含 Harness exec 上下文测试的分支，例如 `master-merged`。
内核测试通过不代表 daemon/SQLite 端到端归因或 HTTPS 明文采集已验证。

## 致谢

本项目 fork 自 [openEuler/AcTrail](https://gitcode.com/openeuler/AcTrail)。感谢 AcTrail 团队和原始贡献者所做的出色工作。


## 许可

Mulan Permissive Software License，Version 2（MulanPSL-2.0），见 [LICENSE](LICENSE)。
