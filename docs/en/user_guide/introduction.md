# AgentCensor

AgentCensor is a host-level isolation, enforcement, and observability system for agent workloads. It hands an agent task that contains multiple tool calls to **CensorPivot** for orchestration, which provides all of the following within the same batch:

- **Isolated and rollback-capable file workspaces**: [CensorFS](../../../CensorFs/README.md) provides private Views, versioned commits, and crash recovery.
- **Kernel-level security boundaries**: [CensorGuard](../../../CensorGuard/README.md) enforces file, exec, and network policies across the entire process tree through eBPF LSM.
- **Passive runtime observability**: [CensorScope](../../../CensorScope/README.md) collects process, file, network, IPC, and tool call attribution data.
- **Unified entry point and transaction decisions**: [CensorPivot](../../../CensorPivot/README.md) handles the batch protocol, lifecycle, idempotency, Commit/Abort decisions, and failure recovery.

> **Let agents explore in isolated workspaces, let security policies take effect in the kernel, and make every change and call traceable.**

## Component Overview

AgentCensor is not four independent tools but a single execution chain that CensorPivot threads together:

```text
Agent Runtime
     │ BatchRequest
     ▼
┌──────────────┐
│ CensorPivot  │  validation, idempotency, state machine, recovery, Commit/Abort
└──────┬───────┘
       │
       ├── CensorFS    private View → /workspace → Prepare/Publish or Abort
       ├── CensorGuard censorguard-exec → eBPF LSM → process tree enforcement
       └── CensorScope track-add → CallStart/CallEnd → event and call attribution
```

| Component | Primary Responsibility | Documentation |
| --- | --- | --- |
| **CensorPivot** | Unified access layer and batch transaction orchestration; consolidates multiple tool calls into a single recoverable commit or abort decision. | [Component README](../../../CensorPivot/README.md) · [Installation and Usage](../../../CensorPivot/docs/INSTALL.zh-CN.md) · [Complete Run Flow](../../../CensorPivot/docs/flow.md) · [Design and State Machine](../../../CensorPivot/docs/DESIGN.zh-CN.md) |
| **CensorFS** | Branch-based, rollback-capable, recoverable file system; provides an isolated `/workspace` for each batch. | [Component README](../../../CensorFs/README.md) · [Architecture](../../../CensorFs/docs/ARCHITECTURE.md) · [CLI Guide](../../../CensorFs/docs/CENSORFS_CLI_GUIDE.md) |
| **CensorGuard** | eBPF LSM process-level security enforcement; policies cover files, execution, and network, and are inherited along the process tree. | [Component README](../../../CensorGuard/README.md) |
| **CensorScope** | Passive host observability and read-only export, without requiring the observed program to link an SDK. | [Component README](../../../CensorScope/README.md) · [Plugin Description](../../../CensorScope/plugins/README.md) |

## How CensorPivot Orchestrates a Batch

Each request can contain multiple tool calls. Pivot guarantees that these calls share the same file View, security process tree, and observability Trace, and follows the recovery principle of "persist the decision first, and in the second phase retry only the original decision".

```text
BatchRequest
    │
    ├─ Validate request_id, tool path, parameters, and resource limits
    ├─ CensorFS VariantOpen: create a private Ticket / View
    ├─ Start mounter and censorguard-exec
    │    ├─ Mount the private /workspace
    │    ├─ register_self: add the runner to the Guard domain
    │    └─ runner reports the real PID
    ├─ CensorScope track-add: start tracking from the real runner PID
    ├─ Run Tool 1..N sequentially
    │    ├─ CallStart → tool execution → Guard kernel check → Scope collection → CallEnd
    │    └─ If any step fails, the batch enters the Abort path
    ├─ CensorFS VariantPrepare: freeze the View and generate a Candidate
    └─ Persist the single decision
         ├─ Commit → VariantPublish → Branch Head advances
         └─ Abort  → VariantAbort   → discard private results
```

The three identities here are established by the three underlying components: CensorFS's Ticket/View decides the file world, CensorGuard's domain/group decides the executable boundary, and CensorScope's trace/session/call decides observability attribution. Pivot is responsible for ensuring that they use the same real runner and the same batch lifecycle.

## Quick Start

### Environment Requirements

A complete deployment requires Linux, systemd, cgroup v2, FUSE, BTF, and a kernel with BPF LSM enabled. Building CensorGuard and CensorScope additionally requires tools such as Rust, clang, and the libbpf headers. The CensorFS persistent directory should reside on a local ext4 or XFS file system. For the complete checklist, see [CensorPivot Installation](../../../CensorPivot/docs/INSTALL.zh-CN.md).

### One-Command Installation of Native Components

Run the following from the repository root. The installer builds and installs CensorFS, CensorGuard, CensorScope, the unified daemon, and the Pivot service in the order required by CensorPivot:

```bash
cd /path/to/AgentCensor
sudo CensorPivot/scripts/install-agentcensor.sh all
sudo CensorPivot/scripts/install-agentcensor.sh start
```

On the first installation or when troubleshooting, run the following first:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh doctor
```

Common O&M commands:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh status
sudo CensorPivot/scripts/install-agentcensor.sh doctor
sudo CensorPivot/scripts/install-agentcensor.sh stop
```

You can also install the components separately:

```bash
sudo CensorPivot/scripts/install-agentcensor.sh fs
sudo CensorPivot/scripts/install-agentcensor.sh guard
sudo CensorPivot/scripts/install-agentcensor.sh scope
sudo CensorPivot/scripts/install-agentcensor.sh pivot
```

The installer creates the `censorpivot` system user, configuration files, systemd units, and the required runtime directories. Do not start services as the `censorpivot` user before the `pivot` installation is complete.

### Manual Build

```bash
cd CensorFs && cargo build --release
cd ../CensorGuard && make bpf && cargo build --workspace --release
cd ../CensorScope && cargo build --release -p daemon -p ctl
cd ../CensorPivot && cargo build --release && cargo test
```

Building a component individually produces only that component's artifacts; it does not create the system user, install the daemon, or prepare the kernel environment. For production deployment, use the unified installer above and the [installation document](../../../CensorPivot/docs/INSTALL.zh-CN.md).

## Running CensorPivot

### DeepSeek Harness Integration

The primary use case of CensorPivot is to provide DeepSeek Harness (DSH) with isolated workspaces, security policies, and runtime observability. First prepare the [DeepSeek Harness repository](https://github.com/deepseek-ai/deepseek-harness) and pin version `0.1.5-rc.2` (corresponding to tag `dsh-v0.1.5-rc.2`). Do not use other DSH versions: the current CensorFS, CensorGuard, CensorScope, and CensorPivot plugins depend on the package interfaces of this version.

```bash
git clone https://github.com/deepseek-ai/deepseek-harness.git
cd deepseek-harness
git checkout dsh-v0.1.5-rc.2
pnpm install
```

After the native AgentCensor components are installed and the daemon is started, install the DSH composite plugin from the repository root:

```bash
CensorPivot/scripts/install-dsh-censorpivot.sh
```

Finally, return to the DSH repository root and start the web entry point with `pnpm web`:

```bash
cd /path/to/deepseek-harness
pnpm web
```

The composite plugin connects CensorFS, CensorGuard, and CensorScope to the `web` and `headless` profiles of DSH. For the complete environment variables, source directory detection, packaging, and troubleshooting, see [CensorPivot Installation](../../../CensorPivot/docs/INSTALL.zh-CN.md) and [DSH Integration](../../../CensorFs/integrations/deepseek-harness/README.md).

### Native CLI and Demo

When you are not using DSH, the main CLI entry points of Pivot after unified installation are:

```bash
censorpivot submit --file CensorPivot/examples/batch.json
censorpivot status <TRANSACTION_ID>
censorpivot recover
censorpivot doctor
```

Tools in the submission protocol must use absolute paths, and the working directory can only be a relative path under `/workspace`. For sample batches, see:

- [Atomic Code Change Example](../../../CensorPivot/examples/atomic-code-change.json)
- [Batch Request Example](../../../CensorPivot/examples/batch.json)
- [Run the Demo](../../../CensorPivot/scripts/run-atomic-code-change-demo.sh)

After the three components and the Pivot daemon have all started and `censorpivot doctor` returns ready, you can run the complete demo:

```bash
cd CensorPivot
CENSORPIVOT_DEMO_GUARD_GROUP=censorguard-dsh-default \
  scripts/run-atomic-code-change-demo.sh
```

The demo generates and validates files in a private View. The Branch Head is published only if both steps succeed; any failure in generation, policy, observability, or validation abandons the batch.

## Security Boundaries and Known Limitations

- CensorGuard is fail-closed by default. CensorScope is an observability component and cannot replace Guard's security conclusions.
- The atomicity of CensorPivot covers CensorFS file modifications and its own Commit/Abort decisions. It does not cover out-of-band side effects such as network requests, external databases, and message sending.
- CensorFS currently does not support symlinks, hardlinks, xattr, ACL, device nodes, FIFO, socket, chown, shared writable mmap, online GC, or cross-branch atomic commits.
- The component daemons and control planes depend on Unix sockets, appropriate UID/GID, `/dev/fuse`, cgroup v2, BTF, and BPF LSM. If these conditions are missing, check the `doctor` output and the [deployment document](../../../CensorPivot/docs/INSTALL.zh-CN.md) first.

For a more complete design document and run flow, see the [CensorPivot Design Document](../../../CensorPivot/docs/DESIGN.zh-CN.md) and the [Run Flow](../../../CensorPivot/docs/flow.md).

## Development and Testing

Each component has its own Cargo workspace and test entry point. When modifying cross-component protocols or Pivot orchestration logic, run at least the following:

```bash
(cd CensorFs && cargo test)
(cd CensorGuard && cargo test --workspace --offline)
(cd CensorScope && cargo test --workspace --lib --bins)
(cd CensorPivot && cargo test)
```

Acceptance tests that require real FUSE, eBPF, mount namespaces, or BPF LSM must run on a Linux host that meets the kernel requirements. Unit tests on an ordinary development machine cannot substitute for acceptance testing on such a host.

## License

Each component retains its own license declaration:

- [CensorFS Cargo.toml](../../../CensorFs/Cargo.toml): MulanPSL-2.0.
- [CensorGuard LICENSE](../../../CensorGuard/LICENSE): MulanPSL-2.0.
- [CensorScope LICENSE](../../../CensorScope/LICENSE): MulanPSL-2.0.
- [CensorPivot Cargo.toml](../../../CensorPivot/Cargo.toml): MulanPSL-2.0.

When using, distributing, or deploying the components together, comply with the license requirements of each component and its dependencies.

## Acknowledgments

Thanks to the **AcTrail** project and its authors for the design inspiration. AgentCensor draws on AcTrail's ideas for process tree tracking set maintenance, runtime observability, and event lifecycle management, and combines them with CensorFS's recoverable file state, CensorGuard's kernel enforcement, and CensorPivot's batch transaction model to form the current implementation. Related references remain traceable in code comments and design documents. For specific boundaries, see the [Complete Run Flow](../../../CensorPivot/docs/flow.md).

We also thank the Rust, Linux, eBPF, FUSE, systemd, SQLite, and DeepSeek Harness communities for the infrastructure and tools they provide.
