# CensorScope × dsh 插件

本仓库提供三个需要安装到 dsh 的插件（不修改 dsh 源码，只做 profile 级插件安装）：

| 包 | 版本 | 作用 | 装入 profile |
|---|---|---|---|
| `censorscope-host` | 0.1.3 | main 角色：单 trace track-add(trace-id 复用；单次调用同步拿到终态或错误) + per-call cache writer + `/censorscope/call` 路由；worker 角色：注入 `DSH_CENSORSCOPE_CALL_ID` + call-start/end span（真实起止时刻） | web + headless |
| `agentcensor-session-proxy` | 0.1.8 | web 每会话 headless worker（agentcensor 拓扑）+ `CENSORSCOPE_SESSION_ID`；停止按钮 = 协议级取消（worker 内原生 `agent.cancel`）；审批 / `ask_user_question` 交互桥（worker→host→浏览器→回注，控制面不写会话数据） | web |
| `censorscope-ui` | 0.1.1 | 浏览器会话「CensorScope」Tab（替换原生轨迹视图） | web |

对外发布的 `censorscope-dsh-0.1.8.tgz` 将这三个部分合在同一个包内。已有包时，在 AgentCensor 仓库根目录执行：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"
plugin_dir="$PWD/dist/dsh"
dsh plugin --profile web add "$plugin_dir/censorscope-dsh-0.1.8.tgz"
dsh plugin --profile headless add "$plugin_dir/censorscope-dsh-0.1.8.tgz"
CENSORSCOPE_CTL=/usr/local/bin/censorscopectl dsh web
```

`web` 提供会话代理和轨迹界面，`headless` 在后台 worker 中记录调用。更新时使用相同版本的包；旧版三包安装与合并包避免在同一 profile 重复启用。

## 一键安装（推荐）

插件变更必须 bump 版本并重新打包后才能生效（安装器按版本号刷新），从源码安装三个部分时，在 AgentCensor 仓库根目录执行：

```bash
export DSH_HOME="$HOME/.dsh-agentcensor"     # 与启动 DSH 使用同一目录
bash CensorScope/scripts/install-censorscope.sh all        # host(web+headless) + agentcensor-session-proxy(web) + ui(web)
```

模式说明：

- `all`：安装/刷新全部三个插件。
- `host`：只装 `censorscope-host`（web+headless）与 `agentcensor-session-proxy`（web），不装 `censorscope-ui`。

其它要点：

- 脚本幂等：版本未变时输出 `installed` 并跳过；版本变化时自动 `npm pack` 并用 `dsh plugin --profile <p> add` 刷新。
- 默认 `npm` 缓存不可用（如沙箱/无默认 pnpm store）时，可显式指定：
  ```bash
  export PNPM_STORE_DIR=<writable-dir> PNPM_CACHE_DIR=<writable-dir> NPM_CACHE_DIR=<writable-dir>
  ```
- 插件安装不代替本机服务部署：先确认 `censorscopectl doctor` 能访问 daemon，再重启 dsh web。改动 eBPF 采集/daemon 侧仍需重建并重启 censorscoped。
- 手动打包（等价于脚本内动作）：
  ```bash
  cd CensorScope/plugins/<pkg> && npm pack --pack-destination . --cache <工作区 .cache/npm>
  ```
