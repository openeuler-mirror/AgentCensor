# CensorScope × DSH Plugins

This directory contains the three plugins that ship with DeepSeek Harness (DSH). They do not modify the DSH source; they only install plugins at the profile level:

| Package | Version | Purpose | Profile |
|---|---|---|---|
| `censorscope-host` | 0.1.1 | main role: single-trace `track-add` (trace-id reuse; a single call synchronously returns the final state or an error) + per-call cache writer + `/censorscope/call` routing; worker role: injects `DSH_CENSORSCOPE_CALL_ID` + call-start/end spans (actual start and end times) | web + headless |
| `agentcensor-session-proxy` | 0.1.1 | Per-session headless worker for the web profile (agentcensor topology) + `CENSORSCOPE_SESSION_ID`; the stop button is a protocol-level cancel (the native `agent.cancel` inside the worker); approval / `ask_user_question` interaction bridge (worker→host→browser→injected back; the control plane does not write session data) | web |
| `censorscope-ui` | 0.1.0 | **CensorScope** tab in the browser session (replaces the native trace view) | web |

## One-Command Installation (Recommended)

Plugin changes take effect only after the version is bumped and the plugin is repackaged (the installer refreshes by version number), so always install through the script:

```bash
export DSH_HOME=/path/to/dsh/home     # Required; the script does not set it itself
./scripts/install-censorscope.sh all        # host(web+headless) + agentcensor-session-proxy(web) + ui(web)
```

Modes:

- `all`: install or refresh all three plugins.
- `host`: install only `censorscope-host` (web+headless) and `agentcensor-session-proxy` (web), without `censorscope-ui`.

Other notes:

- The script is idempotent: when the version is unchanged it prints `installed` and skips the plugin; when the version changes it runs `npm pack` automatically and refreshes with `dsh plugin --profile <p> add`.
- When the default `npm` cache is unavailable (for example in a sandbox or without a default pnpm store), specify it explicitly:
  ```bash
  export PNPM_STORE_DIR=<writable-dir> PNPM_CACHE_DIR=<writable-dir> NPM_CACHE_DIR=<writable-dir>
  ```
- Installation is independent of `censorscoped`/the daemon: after the plugins are installed, restarting dsh web is enough. Changes to the eBPF collection or the daemon side still require you to rebuild the daemon and restart `censorscoped` yourself.
- Manual packaging (equivalent to what the script does):
  ```bash
  cd plugins/<pkg> && npm pack --pack-destination . --cache <workspace .cache/npm>
  ```
