# CensorPivot

## Installing from Scratch

CensorPivot depends on CensorFS, CensorGuard, and CensorScope at runtime. Running `cargo build` on its own neither installs these three components nor creates the `censorpivot` system user. Running the following from the repository root is recommended:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh fs
sudo CensorPivot/scripts/install-agentcensor.sh guard
sudo CensorPivot/scripts/install-agentcensor.sh scope
sudo CensorPivot/scripts/install-agentcensor.sh pivot
sudo CensorPivot/scripts/install-agentcensor.sh start
```

You can also install all four projects at once with `all`. For system requirements, first-time baseline import, status checks, shutdown, and troubleshooting, see [Installing and Using from Scratch](../../../../CensorPivot/docs/INSTALL.zh-CN.md).

## Minimal Unified Daemon

`censord` is the current minimal runtime entry point. It manages only the lifecycles of CensorFS, CensorGuard, and CensorScope, and does not execute the batch transaction flow described below. Modify `censord.example.json` for your deployment paths first, and then run:

```bash
sudo install -d -m 0750 /etc/agentcensor
sudo install -m 0640 censord.example.json /etc/agentcensor/censord.json
sudo target/release/censord init
sudo target/release/censord run
sudo target/release/censord doctor
```

`run` stays in the foreground and supervises the three components directly. When it receives `SIGINT`/`SIGTERM`, when any component exits abnormally, or when a startup health check fails, it first sends `SIGTERM` to the three independent process groups, sends `SIGKILL` after the timeout, and reaps the child processes. The components also set a parent-death signal so that they do not keep running after `censord` has been forcibly terminated.

`init` is idempotent: when a CensorFS superblock already exists the baseline is not imported again; the Guard configuration is only statically validated; the Scope configuration is created when it does not exist and validated when it does. `doctor` checks local files and Unix sockets, and separately calls FS `info`, Guard `doctor`, and Scope `doctor`. It currently does not call the Variant or batch execution interfaces.

## CensorGuard 0.5.0 Integration and Upgrade

Both `censord.example.json` and `config.example.json` reference the same `/etc/censorguard/agentcensor.yaml` through `censorguard.config`. The `daemon` section of that YAML is the single source of configuration for sockets, BPF, gRPC, and switches, and `rules` holds the base policies that dynamic groups cannot override.

The execution chain is `censorfs-mounter -> censorpivot __batch-runner -> Tool`. After the trusted runner starts, it first registers its own PID through the reserved private `register_self` protocol; only after validation succeeds does it output Ready and accept tools. A separate launcher is no longer required. The group name must be in the administrator's `allowed_groups` and must already have been published with `censorguardctl --config /etc/censorguard/agentcensor.yaml policy apply --policy GROUP --file FILE`.

When upgrading an existing installation, first run the installer's `stop`, then update `guard` and `pivot`, and finally run `start`. The `pivot` installation step migrates the Guard parameters and launcher configuration from the old JSON, preserving rules, custom paths, and the allowlist, and saves a `.pre-guard-0.5.0.bak` file. Unknown old parameters cause an error and require manual inspection. For detailed commands, see the [Installation Guide](../../../../CensorPivot/docs/INSTALL.zh-CN.md).

Guard `reload` is a full restart and clears the PID registry. In a unified deployment, stop DeepSeek Harness (DSH) and restart Pivot and the data plane together through the installer's `stop/start`, then start DSH; do not reload Guard separately while a batch is running. Adjust dynamic groups with `policy apply`, which requires no restart. Pivot verifies the daemon boot ID and the runner registration before and after each call and at the end of the batch; if it detects a restart, loss of contact, or a lost registration, it aborts. That verification cannot cover every race between a single syscall and a restart, so maintenance still requires stopping all tools and then restarting.

## DSH Composite Plugin

CensorPivot provides a DSH installation entry point that combines the existing CensorFS, CensorGuard, and CensorScope plugins in a 1+1+1 manner. It does not merge or rewrite the implementations of the three plugins: the Web profile activates only the public `@agentcensor/censorpivot` aggregation layer, and the installation script also configures the internal `@agentcensor/censorpivot-headless` companion layer for the Headless profile. The component packages are still installed as ordinary runtime dependencies, so the original bundle patches are not applied twice, and the browser-side `dsh.client` declarations continue to take effect.

After Node.js 22+, pnpm, and DSH are installed, run the following from the repository root:

```bash
CensorPivot/scripts/install-dsh-censorpivot.sh
```

The script automatically generates eight local tarballs when needed and then configures the `web` and `headless` profiles. Use `DSH_HOME` to specify a separate DSH data directory, `DSH_BIN=/path/to/dsh` to specify the executable, or `DSH_ROOT=/root/deepseek-harness` to specify the source directory. Do not put spaces around the `=` in variable assignments. The installer also automatically looks for `deepseek-harness/` in the current directory and next to AgentCensor. `CENSORPIVOT_PACKAGE_DIR` explicitly reuses pre-generated packages; when it is not set, every installation repackages from the current source, so that a repeated installation does not still use an old `dist/`. The installer uses the standard pnpm store by default; when the global store is not writable, use `DSH_PNPM_STORE_DIR` to specify a private directory. To generate packages only without installing, run:

```bash
CensorPivot/scripts/package-dsh-censorpivot.sh
```

Installing plugins does not replace deploying the system components. `censorfs`, `censorfs-mounter`, the CensorGuard and CensorScope daemons, and their sockets must already be installed and started according to their respective documentation. The installation script places CensorFS's `dsh-jsonrpc-agent` in `${AGENTCENSOR_BIN_DIR:-$HOME/.local/bin}`; that directory must be in `PATH` before you start DSH. Guard's whole-process-tree policy is inherited from the Web process by the Headless child processes, so no additional Guard Headless plugin is required.

CensorPivot is the orchestration and access layer of AgentCensor. A caller submits a batch of tool calls as a single request over a local Unix socket; CensorPivot executes them in sequence inside a private CensorFS View, enforces kernel-level control over the entire process tree with CensorGuard, and marks each call for CensorScope. If the whole batch succeeds, it freezes the Candidate, persists the Commit decision, and publishes; if any step fails, it persists the Abort decision and cleans up.

The core constraint is: **decisions are persisted first and the second phase runs afterward; once a decision is made, only the original decision can be retried.**

## Build and Test

```bash
cd CensorPivot
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

## Running

The unified installer deploys `config.example.json`. For a manual deployment, modify it for your actual paths; `censorpivot` should run as a trusted gateway with:

- permission to connect to the CensorFS control socket and to execute the controlled `censorfs-mounter`;
- permission to read the shared Guard YAML configuration, execute `censorguardctl`, and access the launch socket;
- access to the CensorScope control socket as configured;
- exclusive write access to `state_dir`.

`serve` rejects the root UID, and the View owner UID/GID must also be non-zero. `censorguard.allowed_groups` is configured by the administrator, and requests can select only groups from that list. The default group is `censorguard-dsh-default`; the unified installer pushes it automatically during `start`, whereas a manual deployment requires installing it in Guard first. The actual domain name is generated from the transaction UUID, and the `summary.guard_scope` field of the returned record stores that name.

Deployment also requires `/dev/fuse` and cgroup v2. The administrator must prepare the `cgroup_root` in the configuration (default `/sys/fs/cgroup/censorpivot`); the mounter uses its existing supervisor capability to create an independent leaf cgroup and cleans up descendants when the batch ends or the parent process exits. `cgroup_state_dir` must be managed by root and must not be writable by tools. `runner_timeout_ms` controls the startup handshake, send, and completion waits; `component_timeout_ms` controls the FS/Scope CLI. `doctor` checks these environment conditions and actually calls FS `info`, Guard `status --json`, and Scope `doctor`. Guard must be ready, its hooks must be healthy, and all permitted policy groups must be published; the diagnostics do not create a domain.

Do not run an `install` command with `-o censorpivot` directly while the `censorpivot` user has not been created yet. A complete deployment should use `scripts/install-agentcensor.sh pivot`; when you need foreground debugging, then run:

```bash
sudo -u censorpivot /usr/local/bin/censorpivot serve --config /etc/censorpivot/config.json
```

To submit a batch:

```bash
target/release/censorpivot submit --file examples/batch.json
target/release/censorpivot status <TRANSACTION_ID>
target/release/censorpivot recover
target/release/censorpivot doctor
```

CLI exit codes: `0` means the transaction was committed or recovery completed, `2` means the transaction terminated according to the rules, `3` means a Commit/Abort decision already exists but the second phase still awaits retry, and `1` means a protocol or access error.

## Important Boundaries

- Transaction atomicity covers file modifications in CensorFS and CensorPivot's decisions; it does not promise to roll back out-of-band side effects such as network requests, external databases, or message sends.
- All tool programs must use absolute paths; the working directory can only be a relative path under `/workspace`.
- CensorGuard is fail-closed by default. CensorScope can be configured as required; when it is not required, an observability failure does not change the security or file commit conclusion, but it is written to the transaction's `warnings`.
- `request_id` is the caller's idempotency key. The same ID with the same content returns the original transaction; the same ID with different content is rejected.

For the complete protocol, state machine, crash matrix, and deployment trust boundaries, see the [Design Document](../../../../CensorPivot/docs/DESIGN.zh-CN.md). For a step-by-step walkthrough from Guard policy enforcement through private CensorFS mounting to Scope process-tree tracking, see the [Complete Runtime Flow](../../../../CensorPivot/docs/flow.md).

## Single-Scenario Demo

The demo first generates `demo/pivot-result.txt` in the same private View, and then validates the file contents. Only when both steps succeed is the Branch Head published; if either step fails, it aborts.

Prerequisites: the CensorFS, CensorGuard, CensorScope, and CensorPivot daemons are all started, `censorpivot doctor` returns ready, and the current Guard policy group allows the demo's `/bin/sh` and `/workspace/demo` read and write access. The demo additionally requires all component items from doctor to be `ok` and verifies that the transaction returned a CensorScope trace ID.

```bash
cd CensorPivot
cargo build --release
CENSORPIVOT_DEMO_GUARD_GROUP=censorguard-dsh-default \
  scripts/run-atomic-code-change-demo.sh
```

You can override the defaults with `CENSORPIVOT_SOCKET`, `CENSORFS_SOCKET`, `CENSORPIVOT_DEMO_BIN`, `CENSORFS_BIN`, and `CENSORPIVOT_DEMO_BRANCH`. The script reads the current Branch Head automatically, generates a unique idempotency key, submits the batch, and then verifies the final transaction state and that the Head has indeed advanced.

When a complete kernel environment is not available, you can validate real shell tools and the runner registration protocol:

```bash
cargo test two_call_artifact_example_runs_with_real_tools
cargo test --test guard_launcher
cargo test --test guard_migration
```

The registration tests use a real Pivot runner, a temporary Unix socket, and a simulated Guard to verify that the registration receipt matches the `SO_PEERCRED` PID, and that on rejection, timeout, or a faulty receipt no Ready is output and no tools are processed. These tests do not load eBPF and do not mount FUSE.
