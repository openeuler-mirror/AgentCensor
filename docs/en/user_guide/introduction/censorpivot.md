# CensorPivot

## Installation from Scratch

CensorPivot depends at runtime on CensorFS, CensorGuard, and CensorScope. Running `cargo build` alone neither installs these three components nor creates the `censorpivot` system user. Run the following from the repository root:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh fs
sudo CensorPivot/scripts/install-agentcensor.sh guard
sudo CensorPivot/scripts/install-agentcensor.sh scope
sudo CensorPivot/scripts/install-agentcensor.sh pivot
sudo CensorPivot/scripts/install-agentcensor.sh start
```

You can also use `all` to install all four projects at once. For system requirements, the first baseline import, status checks, stopping, and troubleshooting, see [Installation and Usage from Scratch](../../../../CensorPivot/docs/INSTALL.zh-CN.md).

## Minimal Unified Daemon

`censord` is the current minimal runtime entry point. It manages only the lifecycles of CensorFS, CensorGuard, and CensorScope and does not execute the batch transaction flow described below. First modify `censord.example.json` for your deployment paths, then run:

```bash
sudo install -d -m 0750 /etc/agentcensor
sudo install -m 0640 censord.example.json /etc/agentcensor/censord.json
sudo target/release/censord init
sudo target/release/censord run
sudo target/release/censord doctor
```

`run` stays in the foreground and supervises the three components directly. On `SIGINT`/`SIGTERM`, on abnormal exit of any component, or when the startup health check fails, it first sends `SIGTERM` to the three independent process groups, then sends `SIGKILL` after a timeout and reaps the child processes. The components also set a parent-death signal so that they do not keep running after `censord` is forcibly terminated.

`init` is idempotent: if a CensorFS superblock already exists, it does not import the baseline again; it only performs static validation of the Guard configuration; it creates the Scope configuration if it does not exist and validates it if it exists. `doctor` checks local files and Unix sockets and calls FS `info`, Guard `doctor`, and Scope `doctor` respectively. It currently does not call the Variant or batch execution interfaces.

## DSH Composite Plugin

CensorPivot provides a DeepSeek Harness (DSH) installation entry point that combines the existing CensorFS, CensorGuard, and CensorScope plugins in a 1+1+1 manner. It does not merge or rewrite the implementations of the three plugins: the Web profile activates only the public `@agentcensor/censorpivot` aggregation layer, and the installation script also configures the internal `@agentcensor/censorpivot-headless` companion layer for the Headless profile. The component packages are still installed as ordinary runtime dependencies, so the original bundle patches are not applied twice, and the browser-side `dsh.client` declarations continue to take effect.

After Node.js 22+, pnpm, and DSH are installed, run the following from the repository root:

```bash
CensorPivot/scripts/install-dsh-censorpivot.sh
```

The script automatically generates eight local tarballs when needed and then configures the `web` and `headless` profiles. Use `DSH_HOME` to specify a separate DSH data directory, `DSH_BIN=/path/to/dsh` to specify the executable, or `DSH_ROOT=/root/deepseek-harness` to specify the source directory. Do not put spaces around the `=` in variable assignments. The installer also automatically looks for `deepseek-harness/` in the current directory and next to AgentCensor. Use `CENSORPIVOT_PACKAGE_DIR` to explicitly reuse pre-generated packages; if it is not set, every installation repackages from the current source to prevent a repeated installation from still using an old `dist/`. The installer uses the standard pnpm store by default; if the global store is not writable, use `DSH_PNPM_STORE_DIR` to specify a private directory. To generate packages only without installing, run:

```bash
CensorPivot/scripts/package-dsh-censorpivot.sh
```

Installing plugins does not replace deploying the system components. `censorfs`, `censorfs-mounter`, the CensorGuard and CensorScope daemons, and their sockets must already be installed and started according to their respective documentation. The installation script places CensorFS's `dsh-jsonrpc-agent` in `${AGENTCENSOR_BIN_DIR:-$HOME/.local/bin}`; that directory must be in `PATH` before you start DSH. Guard's whole-process-tree policy is inherited from the Web process by the Headless child processes, so no additional Guard Headless plugin is required.

CensorPivot is the orchestration and access layer of AgentCensor. A caller submits a batch of tool calls as a single request over a local Unix socket. CensorPivot executes them sequentially in a CensorFS private View, applies kernel enforcement to the entire process tree through CensorGuard, and marks each call in CensorScope. If the entire batch succeeds, it freezes the Candidate, persists the Commit decision, and publishes; if any step fails, it persists the Abort decision and cleans up.

The core constraint is: **persist the decision first and execute the second phase afterwards; once decided, you can only retry the original decision.**

## Build and Test

```bash
cd CensorPivot
cargo build --release
cargo test
cargo clippy --all-targets -- -D warnings
```

## Run

The unified installer deploys `config.example.json`. For manual deployment, modify it according to your actual paths. `censorpivot` should run as a trusted gateway identity with:

- Permission to connect to the CensorFS control socket and to execute the controlled `censorfs-mounter`.
- Permission to execute `censorguard-exec` and access the Guard launch socket.
- Permission to access the CensorScope control socket as configured.
- Exclusive write access to `state_dir`.

`serve` rejects the root UID, and the View owner UID/GID must also be non-zero. `censorguard.allowed_groups` is configured by the administrator, and requests can select only groups from that list. The default group is `censorguard-dsh-default`; the unified installer pushes it automatically during `start`, whereas manual deployment requires installing it in Guard first. The actual domain name is generated from the transaction UUID, and the `summary.guard_scope` field of the returned record stores that name.

Deployment also requires `/dev/fuse` and cgroup v2. The administrator must prepare the `cgroup_root` in the configuration (default `/sys/fs/cgroup/censorpivot`); the mounter uses its existing supervisor capability to create an independent leaf cgroup and cleans up descendants when the batch ends or the parent process exits. `cgroup_state_dir` must be managed by root and must not be writable by tools. `runner_timeout_ms` controls the startup handshake, send, and completion waits; `component_timeout_ms` controls the FS/Scope CLI. `doctor` checks these environment conditions and actually calls FS `info` and Scope `doctor`, but it does not proactively create a Guard domain.

Do not run an `install` command with `-o censorpivot` before the `censorpivot` user has been created. For a complete deployment, use `scripts/install-agentcensor.sh pivot`; for foreground debugging, run:

```bash
sudo -u censorpivot /usr/local/bin/censorpivot serve --config /etc/censorpivot/config.json
```

Submit a batch:

```bash
target/release/censorpivot submit --file examples/batch.json
target/release/censorpivot status <TRANSACTION_ID>
target/release/censorpivot recover
target/release/censorpivot doctor
```

CLI exit codes: `0` means the transaction was committed or recovery completed, `2` means the transaction terminated according to the rules, `3` means a Commit/Abort decision already exists but the second phase is still waiting to be retried, and `1` means a protocol or access error.

## Important Boundaries

- Transaction atomicity covers file modifications in CensorFS and CensorPivot's decisions. It does not promise to roll back out-of-band side effects such as network requests, external databases, and message sending.
- All tool programs must use absolute paths, and the working directory can only be a relative path under `/workspace`.
- CensorGuard is fail-closed by default. CensorScope can be configured as required; when it is not required, an observability failure does not change the security or file commit conclusion but is written to the transaction's `warnings`.
- `request_id` is the caller's idempotency key. The same ID with the same content returns the original transaction; the same ID with different content is rejected.

For the complete protocol, state machine, crash matrix, and deployment trust boundaries, see the [design document](../../../../CensorPivot/docs/DESIGN.zh-CN.md). For a step-by-step description from Guard policy taking effect and CensorFS private mounting to Scope process tree tracking, see the [Complete Run Flow](../../../../CensorPivot/docs/flow.md).

## Single-Scenario Demo

The demo first generates `demo/pivot-result.txt` in the same private View and then validates the file content. The Branch Head is published only if both steps succeed; a failure in either step aborts.

Prerequisites: the CensorFS, CensorGuard, CensorScope, and CensorPivot daemons have all started, `censorpivot doctor` returns ready, and the current Guard policy group allows the demo to read and write `/bin/sh` and `/workspace/demo`. The demo additionally requires all component items in doctor to be `ok` and verifies that the transaction returned a CensorScope trace ID.

```bash
cd CensorPivot
cargo build --release
CENSORPIVOT_DEMO_GUARD_GROUP=censorguard-dsh-default \
  scripts/run-atomic-code-change-demo.sh
```

You can override the defaults with `CENSORPIVOT_SOCKET`, `CENSORFS_SOCKET`, `CENSORPIVOT_DEMO_BIN`, `CENSORFS_BIN`, and `CENSORPIVOT_DEMO_BRANCH`. The script automatically reads the current Branch Head, generates a unique idempotency key, submits the batch, and then verifies the final transaction state and that the Head has indeed advanced.

Without a kernel environment, you can verify the real shell tool and launcher protocol in the same example:

```bash
cargo test two_call_artifact_example_runs_with_real_tools
CENSORGUARD_EXEC=../CensorGuard/target/debug/censorguard-exec \
  cargo test --test guard_launcher -- --ignored
```

The latter uses the real Guard launcher and Pivot runner, a temporary Unix socket, and a simulated registration service to verify that it does not exec when denied and that the PID is unchanged when allowed; it does not load eBPF or mount FUSE.
